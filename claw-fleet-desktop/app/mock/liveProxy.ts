/**
 * Live-proxy mode for the browser harness — REAL backend data, real UI.
 *
 * `?mock` alone runs the app on hand-written fixtures. Those fixtures are
 * constructed to be complete, so they hide exactly the class of bug that only
 * shows up on real session shapes (see the `mock-masks-ui-bug` lesson: a mock
 * board where every session had a tidy assistant text row hid two real gaps).
 *
 * `?mock&live` keeps the mock layer installed (so the hundreds of settings /
 * hooks / window commands still answer) but routes the *data* commands to a
 * real `fleet serve` probe over HTTP — the same endpoints RemoteBackend uses
 * in production. So the frontend under test renders real sessions, real
 * transcripts, real dsh sources from this machine.
 *
 * Transport: vite dev-server proxy at `/__live` (see vite.config.ts), which
 * forwards to `$FLEET_LIVE_PROBE` and injects `Authorization: Bearer
 * $FLEET_LIVE_TOKEN`. Going through the dev server keeps the fetches
 * same-origin (the probe sends no CORS headers) and keeps the token out of
 * the page.
 *
 * Anything not in `LIVE_ROUTES` falls back to the mock handler and is recorded
 * in the on-page proxy log, so a harness run can assert *which* commands were
 * real and which were faked instead of assuming.
 *
 * `LIVE_ROUTES` has a second consumer since the browser build shipped:
 * `webTransport.ts` installs this same table as the *only* IPC transport when
 * the bundle is opened outside the desktop webview. So the table is no longer
 * only a test harness — it is the browser build's data path, and a command
 * missing from it is a feature missing from the web UI, not just from a test.
 * That is why it covers the whole invoke surface rather than the handful of
 * data commands a screenshot run needed.
 */

import { emit } from "@tauri-apps/api/event";
import { runHarnessAction, type HarnessTransport } from "./harnessInstall";

/**
 * Path prefix every probe call is made under.
 *
 * `/__live` is the vite dev-server proxy (dev only — `vite build` drops
 * `server.proxy`). The shipped browser build calls `setProbeBase("")` instead:
 * there `fleet webui` serves both this page and the data routes, so they are
 * same-origin already and need no prefix. Same route table, same fetch,
 * different prefix — the alternative was a second mapping table that would
 * drift from this one.
 */
let LIVE_BASE = "/__live";

export function setProbeBase(base: string) {
  LIVE_BASE = base;
}

/** True when the page was opened with `?live` (implies `?mock`). */
export const LIVE_MODE =
  typeof window !== "undefined" &&
  new URLSearchParams(window.location.search).has("live");

/**
 * `?stall=get_messages_tail,...` — hold those commands pending forever.
 *
 * A wedged agent backend (the condition that produced the eternal "Loading..." state)
 * can be staged for real by SIGSTOPping the dsh web server, but that also
 * wedges `/sessions`, so the board never loads and there is nothing to click.
 * This knob wedges exactly one command instead, which is what the frontend's
 * deadline behaviour actually needs to be exercised against.
 */
const STALLED_COMMANDS = new Set(
  (typeof window === "undefined"
    ? ""
    : (new URLSearchParams(window.location.search).get("stall") ?? "")
  )
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean),
);

type LiveReq = {
  method: "GET" | "POST";
  path: string;
  query?: Record<string, string | number | undefined | null>;
  body?: unknown;
  /** Route answers with an empty body; resolve to `null` instead of parsing. */
  empty?: boolean;
  /**
   * Route answers with a JSON envelope but the command returns one field of it
   * (`RemoteBackend` unwraps it in Rust) — e.g. `/mobile-relay/qr` answers
   * `{ svg }` and `mobile_relay_qr_svg` returns the string.
   */
  pick?: string;
  /**
   * Response body is the value verbatim, not JSON. A wiki file whose contents
   * happen to be a JSON literal would otherwise arrive as an object where the
   * caller expects its text.
   */
  raw?: boolean;
  /**
   * Bytes to send as the whole request body, instead of `body` as JSON.
   *
   * `/elicitation/upload` is the one route shaped this way: the filename rides
   * the query string and the body is the attachment, read verbatim. Routing an
   * attachment through `body` would put a screenshot on the wire as a JSON
   * array of a few million integers — roughly 4x the bytes, for a route that
   * does not parse JSON at all.
   */
  rawBody?: BodyInit;
};

const q = (v: unknown) => (v == null ? undefined : String(v));

/**
 * Store filename for pasted bytes, which arrive with no name of their own.
 *
 * Mirrors what the desktop's `stage_pasted_attachment` writes into
 * `$TMPDIR/fleet-pasted` — a timestamped `pasted-*` stem — because that name
 * ends up in the store path, and the store path is what the user reads back in
 * the transcript. The *chip's* label is a separate, prettier value the composer
 * computes itself; this one only has to be recognisable and unique-ish.
 */
function pastedAttachmentName(extension: string): string {
  const ext = extension.replace(/^\./, "") || "bin";
  return `pasted-${Date.now()}.${ext}`;
}

/**
 * Pasted bytes reach this shim base64-encoded, because that is how they cross
 * the desktop's JSON IPC without being spelled out as an array of integers.
 * HTTP has no such constraint, so they are decoded straight back to bytes and
 * posted as the raw body.
 */
function base64ToBytes(b64: string): Uint8Array {
  if (!b64) return new Uint8Array();
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

/**
 * Two host preferences the guidance routes need in their request body.
 *
 * The desktop reads them off `AppState` — which the frontend itself populated
 * via `set_locale` / `set_user_title` — so there is no argument on the IPC call
 * to take them from. The browser build keeps the same two values in its own
 * settings store, and `webTransport` installs a reader for them here.
 *
 * Absent until somebody installs one, and an installed one may still answer
 * with an empty `locale` (that client has no language choice on record yet).
 * Both mean "there is nobody to address this guidance to" — see
 * `GUIDANCE_COMMANDS`.
 */
let hostPrefsSource: (() => { userTitle: string; locale: string }) | null = null;

export function setHostPrefsSource(fn: () => { userTitle: string; locale: string }) {
  hostPrefsSource = fn;
}

/** Test seam: forget an installed source, so a suite can exercise both states. */
export function clearHostPrefsSource() {
  hostPrefsSource = null;
}

const hostPrefs = () => hostPrefsSource?.() ?? { userTitle: "", locale: "" };

/** Whether a guidance apply has a language to write it in. */
export function hasHostLocale(): boolean {
  return hostPrefs().locale !== "";
}

/**
 * The commands whose probe route rewrites the user's `~/.claude` guidance from
 * `hostPrefs()`. Skipped entirely while `hasHostLocale()` is false.
 *
 * Why this guard exists, from the day it bit: `?mock&live` (the `live-ui.sh`
 * harness) installs `tauri-mock`, not `webTransport` — so nothing ever called
 * `setHostPrefsSource`, and the old fallback quietly answered `locale: "en"`.
 * The since-removed `controlPlaneSelfHeal` posted these five on *every* App
 * mount, and the
 * harness's probe runs against the real `$HOME` (it has to: the whole point is
 * real session data, which is read out of `~/.claude/projects`). One headless
 * screenshot run therefore retranslated a Chinese user's entire control plane
 * into English — and since `fleet-interaction-mode.md` is where "speak
 * English throughout" lives, every session started afterwards answered in the
 * wrong language, until the desktop app's own `set_locale` wrote it back.
 *
 * A guess is worse than a skip here: the file on disk is already correct, and
 * only the real frontend knows which language the user chose.
 */
export const GUIDANCE_COMMANDS = new Set([
  "apply_interaction_mode",
  "apply_prd_mode",
  "apply_wiki_guidance",
  "apply_model_guidance",
  "apply_session_title_guidance",
  "reconcile_codex_guidance",
]);

/**
 * Tauri command → probe route. Mirrors `claw-fleet-desktop/src/remote.rs`,
 * which is the ground truth for how each Backend method maps onto the HTTP
 * surface (the Tauri commands in `gui/` delegate 1:1 to Backend methods).
 *
 * Two consequences of "mirrors remote.rs" that are easy to get wrong:
 *   - the *query* names come from remote.rs's `format!` templates, not from the
 *     IPC argument names, and they routinely differ (`jsonlPath` → `?path=`);
 *   - a POST body's key casing is whatever *that* request struct declares, and
 *     it is not uniform. The shared request types in `claw-fleet-core`
 *     (`SpawnSessionRequest`, `SetSessionMarkRequest`, …) are
 *     `rename_all = "camelCase"` and take the frontend's own casing verbatim.
 *     The one-off `struct Req` / `struct Body` declared inside a single
 *     `remote.rs` fn usually declares nothing, so those go out snake_case —
 *     `/apply_interaction_mode` wants `user_title`, `/plugins/*` want
 *     `plugin_id`. Guessing either way 400s; read the struct.
 *
 * `liveProxy.test.ts` pins every key to a command the frontend really invokes
 * and every `path` to a route `hooks_server::serve` really serves, which is how
 * a mistyped path gets caught instead of 404ing silently at runtime.
 */
export const LIVE_ROUTES: Record<string, (a: Record<string, unknown>) => LiveReq> = {
  add_browse_path: (a) => ({
    method: "POST",
    path: "/browse_paths/add",
    body: { path: a.path },
  }),

  add_marketplace: (a) => ({
    method: "POST",
    path: "/plugins/marketplaces/add",
    empty: true,
    body: { source: a.source },
  }),

  analyze_guard_command: (a) => ({
    method: "POST",
    path: "/guard/analyze",
    // `{ analysis }` on the wire, a bare string to the caller.
    pick: "analysis",
    body: { command: a.command, context: a.context, lang: a.lang },
  }),

  append_lesson_to_claude_md: (a) => ({
    method: "POST",
    path: "/daily_report/append_lesson",
    empty: true,
    body: a.lesson,
  }),

  apply_elicitation_hook: () => ({
    method: "POST",
    path: "/apply_elicitation_hook",
    empty: true,
  }),

  apply_guard_hook: () => ({
    method: "POST",
    path: "/apply_guard_hook",
    empty: true,
  }),

  apply_interaction_mode: () => ({
    method: "POST",
    path: "/apply_interaction_mode",
    empty: true,
    body: { user_title: hostPrefs().userTitle, locale: hostPrefs().locale },
  }),

  apply_model_guidance: () => ({
    method: "POST",
    path: "/apply_model_guidance",
    empty: true,
    body: { locale: hostPrefs().locale },
  }),

  apply_session_title_guidance: () => ({
    method: "POST",
    path: "/apply_session_title_guidance",
    empty: true,
    body: { user_title: hostPrefs().userTitle, locale: hostPrefs().locale },
  }),

  apply_plan_approval_hook: () => ({
    method: "POST",
    path: "/apply_plan_approval_hook",
    empty: true,
  }),

  apply_prd_mode: () => ({
    method: "POST",
    path: "/apply_prd_mode",
    empty: true,
    body: { user_title: hostPrefs().userTitle, locale: hostPrefs().locale },
  }),

  apply_recent_sessions: () => ({
    method: "POST",
    path: "/apply_recent_sessions",
    empty: true,
  }),

  apply_notes_hint: () => ({
    method: "POST",
    path: "/apply_notes_hint",
    empty: true,
  }),

  apply_lessons: () => ({
    method: "POST",
    path: "/apply_lessons",
    empty: true,
  }),

  apply_wiki_guidance: () => ({
    method: "POST",
    path: "/apply_wiki_guidance",
    empty: true,
    body: { locale: hostPrefs().locale },
  }),

  browse_dir: (a) => ({
    method: "GET",
    path: "/browse_dir",
    query: { path: q(a.path) },
  }),

  create_dir: (a) => ({
    method: "POST",
    path: "/create_dir",
    body: { path: q(a.path) ?? null, name: a.name },
  }),
  remote_host_health: (a) => ({
    method: "GET",
    path: "/remote_host_health",
    query: { target: q(a.sshTarget) },
  }),
  // The picker one ssh hop past `browse_dir`, plus the mkdir it needs to be
  // usable on a host whose tree is empty.
  remote_browse_dir: (a) => ({
    method: "GET",
    path: "/remote_browse_dir",
    query: { target: q(a.sshTarget), path: q(a.path) },
  }),

  remote_create_dir: (a) => ({
    method: "POST",
    path: "/remote_create_dir",
    body: { target: a.sshTarget, path: q(a.path) ?? null, name: a.name },
  }),

  cancel_loop: (a) => ({
    method: "POST",
    path: "/loop_cancel",
    empty: true,
    query: { id: q(a.id) },
  }),

  cancel_schedule: (a) => ({
    method: "POST",
    path: "/schedule_cancel",
    empty: true,
    query: { id: q(a.id) },
  }),

  cancel_session_pending_message: (a) => ({
    method: "POST",
    path: "/cancel_pending_message",
    empty: true,
    body: { sessionId: a.sessionId, index: a.index },
  }),

  chat_workspace: () => ({
    method: "GET",
    path: "/chat_workspace",
    // `{ path }` on the wire, a bare path string to the caller. Without this
    // the chat pill puts an object into `setWorkspace` and the page blanks.
    pick: "path",
  }),

  // gui's own `check_setup_status` probes this machine (CLI on PATH, keychain);
  // RemoteBackend::check_setup asks the host that serves the data instead, and
  // that is the honest answer for a browser tab.
  check_setup_status: () => ({ method: "GET", path: "/setup-status" }),

  // Same honesty rule: the environment panel in a tab reports the harness
  // state of the machine serving the page (install/login *actions* stay
  // desktop-only — see KNOWN_WEB_GAPS).
  harness_statuses: () => ({ method: "GET", path: "/harness_statuses" }),

  clear_workspace_procs: (a) => ({
    method: "POST",
    path: "/proc_clear",
    body: { id: a.id, workspacePath: a.workspacePath },
  }),

  delete_custom_audit_rule: (a) => ({
    method: "POST",
    path: "/audit/rules/delete",
    empty: true,
    body: { id: a.id },
  }),

  delete_skill: (a) => ({
    method: "POST",
    path: "/skill_delete",
    empty: true,
    body: { skill_path: a.skillPath },
  }),

  delete_wiki_doc: (a) => ({
    method: "POST",
    path: "/wiki_delete",
    empty: true,
    query: { slug: q(a.slug) },
  }),

  delete_wiki_folder: (a) => ({
    method: "POST",
    path: "/wiki_delete_folder",
    body: { prefix: a.prefix },
  }),

  delete_wiki_version: (a) => ({
    method: "POST",
    path: "/wiki_delete",
    empty: true,
    query: { slug: q(a.slug), version: q(a.version) },
  }),

  dsh_models: () => ({
    method: "GET",
    path: "/dsh_models",
  }),

  model_catalog: () => ({
    method: "GET",
    path: "/model_catalog",
  }),

  enqueue_session_message: (a) => ({
    method: "POST",
    path: "/enqueue_message",
    empty: true,
    body: { sessionId: a.sessionId, workspacePath: a.workspacePath, text: a.text },
  }),

  generate_daily_report: (a) => ({
    method: "POST",
    path: "/daily_report/generate",
    query: { date: q(a.date) },
  }),

  get_account_info: () => ({
    method: "GET",
    path: "/sources/claude/account",
  }),

  get_audit_events: () => ({
    method: "GET",
    path: "/audit",
  }),

  get_audit_rules: () => ({
    method: "GET",
    path: "/audit/rules",
  }),

  // ── Host settings (three GET/POST pairs) ───────────────────────────────
  // `RemoteBackend` answers these from the desktop's own files, on purpose —
  // over SSH they govern the desktop machine, not the probe host. A browser
  // tab has no machine of its own, so it asks the host that served it. The
  // POST bodies are the config object verbatim under the IPC arg name the
  // frontend uses (`cfg` for the decision panel, `config` for auto-resume), and each
  // route answers with the value as stored, which is not always what went in:
  // the decision-panel config is clamped on its way to disk.
  get_auto_resume_config: () => ({
    method: "GET",
    path: "/auto_resume_config",
  }),

  set_auto_resume_config: (a) => ({
    method: "POST",
    path: "/auto_resume_config",
    body: a.config,
  }),

  get_plan_revive_config: () => ({
    method: "GET",
    path: "/plan_revive_config",
  }),

  set_plan_revive_config: (a) => ({
    method: "POST",
    path: "/plan_revive_config",
    body: a.config,
  }),

  get_resume_triggers_config: () => ({
    method: "GET",
    path: "/resume_triggers_config",
  }),

  set_resume_triggers_config: (a) => ({
    method: "POST",
    path: "/resume_triggers_config",
    body: a.config,
  }),

  get_decision_panel_config: () => ({
    method: "GET",
    path: "/decision_panel_config",
  }),

  set_decision_panel_config: (a) => ({
    method: "POST",
    path: "/decision_panel_config",
    body: a.cfg,
  }),

  get_claude_binary_override: () => ({
    method: "GET",
    path: "/claude_binary_override",
    // `{ path }` on the wire; `null` when no override is set.
    pick: "path",
  }),

  get_codex_token_breakdown: (a) => ({
    method: "GET",
    path: "/codex_token_breakdown",
    query: { path: q(a.jsonlPath) },
  }),

  get_codex_usage_history: (a) => ({
    method: "GET",
    path: "/codex_usage_history",
    query: { from_ms: q(a.fromMs), to_ms: q(a.toMs) },
  }),

  get_daily_report: (a) => ({
    method: "GET",
    path: "/daily_report",
    query: { date: q(a.date) },
  }),

  get_dsh_session_cost: (a) => ({
    method: "GET",
    path: "/dsh_session_cost",
    query: { path: q(a.uri) },
  }),

  get_dsh_token_breakdown: (a) => ({
    method: "GET",
    path: "/dsh_token_breakdown",
    query: { path: q(a.uri) },
  }),

  get_handoff_chain: (a) => ({
    method: "GET",
    path: "/handoff_chain",
    query: { session: q(a.sessionId) },
  }),

  get_hooks_setup_plan: () => ({
    method: "GET",
    path: "/hooks_plan",
  }),

  get_interaction_diagnostics: () => ({
    method: "GET",
    path: "/interaction_diagnostics",
  }),

  get_llm_config: () => ({
    method: "GET",
    path: "/llm/config",
  }),

  get_memory_content: (a) => ({
    method: "GET",
    path: "/memory_content",
    query: { path: q(a.path) },
  }),

  get_memory_history: (a) => ({
    method: "GET",
    path: "/memory_history",
    query: { path: q(a.path) },
  }),

  get_messages: (a) => ({
    method: "GET",
    path: "/messages",
    query: { path: q(a.jsonlPath) },
  }),

  get_messages_tail: (a) => ({
    method: "GET",
    path: "/messages",
    query: { path: q(a.jsonlPath), tail: q(a.tail) },
  }),

  // Incremental follow. `offset: null` asks only where the transcript ends —
  // that is `/file_size`, a different route from the delta itself, so this one
  // command spans two endpoints and cannot be a plain route entry.
  // See LIVE_COMPOSITES below.

  get_mobile_relay_config: () => ({
    method: "GET",
    path: "/mobile-relay/config",
  }),

  get_skill_content: (a) => ({
    method: "GET",
    path: "/skill_content",
    query: { path: q(a.path) },
  }),

  get_skill_history: (a) => ({
    method: "GET",
    path: "/skill_history",
    query: { path: q(a.jsonlPath) },
  }),

  get_source_usage: (a) => ({
    method: "GET",
    path: `/sources/${String(a.source ?? "claude")}/usage`,
  }),

  get_sources_config: () => ({
    method: "GET",
    path: "/sources_config",
  }),

  get_task_plans: (a) => ({
    method: "GET",
    path: "/task_plans",
    query: { path: q(a.workspacePath), session: q(a.sessionId) },
  }),

  get_task_token_breakdown: (a) => ({
    method: "GET",
    path: "/token_breakdown",
    query: { path: q(a.jsonlPath), project_root: q(a.projectRoot) },
  }),

  get_tool_result_full: (a) => ({
    method: "GET",
    path: "/tool-result",
    query: { path: q(a.jsonlPath), tool_use_id: q(a.toolUseId) },
  }),

  get_usage_history: (a) => ({
    method: "GET",
    path: "/usage_history",
    query: { from_ms: q(a.fromMs), to_ms: q(a.toMs) },
  }),

  get_wiki_file_text: (a) => ({
    method: "GET",
    path: "/wiki_file",
    raw: true,
    query: { slug: q(a.slug), version: q(a.version), path: q(a.relpath) },
  }),

  get_workflow_trees: (a) => ({
    method: "GET",
    path: "/workflow_trees",
    query: { path: q(a.jsonlPath) },
  }),

  git_pull: (a) => ({
    method: "POST",
    path: "/git_pull",
    query: { ws: q(a.workspace), root: q(a.root) },
    body: {},
  }),

  git_push: (a) => ({
    method: "POST",
    path: "/git_push",
    query: { ws: q(a.workspace), root: q(a.root) },
    body: {},
  }),

  git_status: (a) => ({
    method: "GET",
    path: "/git_status",
    query: { ws: q(a.workspace), root: q(a.root) },
  }),

  install_plugin: (a) => ({
    method: "POST",
    path: "/plugins/install",
    empty: true,
    body: { plugin_id: a.pluginId },
  }),

  interrupt_agent_session: (a) => ({
    method: "POST",
    path: "/interrupt_agent_session",
    empty: true,
    query: { path: q(a.path) },
  }),

  interrupt_session: (a) => ({
    method: "POST",
    path: "/interrupt",
    empty: true,
    query: { pid: q(a.pid) },
  }),

  kill_session: (a) => ({
    method: "POST",
    path: "/stop",
    empty: true,
    query: { pid: q(a.pid), force: "false" },
  }),

  kill_workspace_proc: (a) => ({
    method: "POST",
    path: "/proc_kill",
    empty: true,
    query: { id: q(a.id), force: q(a.force) },
  }),

  list_browse_paths: () => ({
    method: "GET",
    path: "/browse_paths",
  }),

  list_claude_binaries: () => ({
    method: "GET",
    path: "/list_claude_binaries",
  }),

  list_codex_profiles: () => ({
    method: "GET",
    path: "/codex_profiles",
  }),

  list_daily_report_stats: (a) => ({
    method: "GET",
    path: "/daily_report_stats",
    query: { from: q(a.from), to: q(a.to) },
  }),

  list_task_reviews: (a) => ({
    method: "GET",
    path: "/task_reviews",
    query: { date: q(a.date) },
  }),

  get_daily_attention: (a) => ({
    method: "GET",
    path: "/daily_report/attention",
    query: { date: q(a.date) },
  }),

  find_explorer_path: (a) => ({
    method: "GET",
    path: "/explorer_find",
    query: { ws: q(a.workspace), root: q(a.root), rel: q(a.relSuffix) },
  }),

  // The resource panel. Every write answers with the table afterwards; the
  // bodies are the `routes_resource.rs` request structs (camelCase).
  resource_snapshot: () => ({ method: "GET", path: "/resources" }),
  resource_move: (a) => ({
    method: "POST",
    path: "/resources/move",
    body: { id: a.id, target: a.target },
  }),
  resource_cancel: (a) => ({ method: "POST", path: "/resources/cancel", body: { id: a.id } }),
  resource_set_capacity: (a) => ({
    method: "POST",
    path: "/resources/capacity",
    body: { name: a.name, capacity: a.capacity },
  }),
  resource_kick: (a) => ({ method: "POST", path: "/resources/kick", body: { id: a.id } }),
  resource_remove: (a) => ({ method: "POST", path: "/resources/remove", body: { name: a.name } }),
  resource_history: (a) => ({ method: "POST", path: "/resources/history", body: a.query ?? {} }),

  read_explorer_bytes: (a) => ({
    method: "GET",
    path: "/explorer_bytes",
    query: { ws: q(a.workspace), root: q(a.root), rel: q(a.relPath) },
  }),

  search_explorer_files: (a) => ({
    method: "GET",
    path: "/explorer_search",
    query: { ws: q(a.workspace), root: q(a.root), q: q(a.query), ignored: q(a.showIgnored) },
  }),

  list_explorer_dir: (a) => ({
    method: "GET",
    path: "/explorer_dir",
    query: { ws: q(a.workspace), root: q(a.root), rel: q(a.relPath), ignored: q(a.showIgnored) },
  }),

  list_explorer_roots: (a) => ({
    method: "GET",
    path: "/explorer_roots",
    query: { ws: q(a.workspace) },
  }),

  list_fleet_llm_usage_daily: (a) => ({
    method: "GET",
    path: "/fleet_llm_usage/daily",
    query: { from_ms: q(a.fromMs), to_ms: q(a.toMs) },
  }),

  list_guard_allow_rules: () => ({ method: "GET", path: "/guard/allow-rules" }),

  list_permission_grants: () => ({ method: "GET", path: "/permission-grants" }),

  list_llm_providers: () => ({
    method: "GET",
    path: "/llm/providers",
  }),

  list_loops: () => ({
    method: "GET",
    path: "/loops",
  }),

  list_managed_lessons: () => ({
    method: "GET",
    path: "/managed_lessons",
  }),

  list_marketplaces: () => ({
    method: "GET",
    path: "/plugins/marketplaces",
  }),

  list_memories: () => ({
    method: "GET",
    path: "/memories",
  }),

  list_plugins: () => ({
    method: "GET",
    path: "/plugins",
  }),

  list_remote_workspaces: () => ({
    method: "GET",
    path: "/remote_workspaces",
  }),

  // The ssh host book on the BACKEND host — the one a session resolves a
  // workspace's `hostId` against when it spawns there.
  list_ssh_hosts: () => ({
    method: "GET",
    path: "/ssh_hosts",
  }),

  remove_ssh_host: (a) => ({
    method: "POST",
    path: "/ssh_hosts/remove",
    body: { id: a.id },
  }),

  list_projects: () => ({
    method: "GET",
    path: "/projects",
  }),

  set_project_archived: (a) => ({
    method: "POST",
    path: "/projects/archive",
    body: { path: a.path, archived: a.archived },
  }),

  list_schedules: () => ({
    method: "GET",
    path: "/schedules",
  }),

  list_scratchpad_dir: (a) => ({
    method: "GET",
    path: "/scratchpad_dir",
    query: { ws: q(a.workspace), session: q(a.sessionId), rel: q(a.relPath) },
  }),

  list_session_decisions: (a) => ({
    method: "GET",
    path: "/session_decisions",
    query: { session_id: q(a.sessionId), jsonl_path: q(a.jsonlPath) },
  }),

  list_session_notes: (a) => ({
    method: "GET",
    path: "/session_notes",
    query: { session_id: q(a.sessionId) },
  }),

  // `sessionId` here is the note's OWNER, not the session on screen — see the
  // route's doc comment.
  read_session_note: (a) => ({
    method: "GET",
    path: "/session_note",
    query: { session_id: q(a.sessionId), path: q(a.path) },
  }),

  search_session_notes: (a) => ({
    method: "GET",
    path: "/session_notes_search",
    query: { session_id: q(a.sessionId), q: q(a.query) },
  }),

  explain_selection: (a) => ({
    method: "POST",
    path: "/session_explain",
    // The body *is* the ExplainRequest (camelCase, as the Rust struct declares).
    body: a.request,
  }),

  get_explanation: (a) => ({
    method: "GET",
    path: "/session_explain",
    query: { session_id: q(a.sessionId), id: q(a.id) },
  }),

  list_explanations: (a) => ({
    method: "GET",
    path: "/session_explains",
    query: { session_id: q(a.sessionId) },
  }),

  dismiss_explanation: (a) => ({
    method: "POST",
    path: "/session_explain_dismiss",
    body: { sessionId: a.sessionId, id: a.id, dismissed: a.dismissed },
  }),

  list_sessions: () => ({ method: "GET", path: "/sessions" }),
  sessions_snapshot: () => ({ method: "GET", path: "/sessions_snapshot" }),

  list_skill_files: (a) => ({
    method: "GET",
    path: "/skill_files",
    query: { path: q(a.skillPath) },
  }),

  list_skills: () => ({
    method: "GET",
    path: "/skills",
  }),

  // ── Artifacts ──────────────────────────────────────────────────────────────
  // Without these the browser build falls through to the fixtures and the page
  // renders "no artifacts yet" against a server that holds five — caught by
  // driving the real UI, which is exactly what ?mock would have hidden.
  list_artifacts: () => ({
    method: "GET",
    path: "/artifacts",
  }),
  // One artifact by id — what a transcript's ingest card asks for. Fetching the
  // whole list to find one entry would work but scales with the store, and the
  // route already exists.
  get_artifact: (a) => ({
    method: "GET",
    path: "/artifact",
    query: { id: q(a.id) },
  }),
  // Bytes for each entry come from `/session_image`, which `sessionImageUrl`
  // addresses directly in the web build rather than through this table.
  list_session_images: (a) => ({
    method: "GET",
    path: "/session_images",
    query: { session: q(a.sessionId) },
  }),

  artifact_usage: () => ({
    method: "GET",
    path: "/artifact_usage",
  }),

  update_artifact: (a) => ({
    method: "POST",
    path: "/artifact_update",
    body: { id: a.id, title: a.title, note: a.note, starred: a.starred, path: a.path },
  }),

  delete_artifact: (a) => ({
    method: "POST",
    path: "/artifact_delete",
    empty: true,
    body: { id: a.id },
  }),

  rollback_artifact: (a) => ({
    method: "POST",
    path: "/artifact_rollback",
    body: { id: a.id, version: a.version },
  }),

  // Read-only public share links. Web-only: there are no Tauri commands behind
  // these, since a link minted by the desktop's local server is unreachable.
  // No `id` lists every active link (the share manager); with one, the links
  // that contain that artifact.
  list_artifact_shares: (a) => ({
    method: "GET",
    path: "/artifact_shares",
    query: a.id ? { id: q(a.id) } : {},
  }),

  create_artifact_share: (a) => ({
    method: "POST",
    path: "/artifact_share_create",
    body: { artifactIds: a.artifactIds, title: a.title ?? null, expiry: a.expiry },
  }),

  revoke_artifact_share: (a) => ({
    method: "POST",
    path: "/artifact_share_revoke",
    empty: true,
    body: { token: a.token },
  }),

  artifact_folder_zip_plan: (a) => ({
    method: "GET",
    path: "/artifact_folder_zip_plan",
    query: { workspace_path: q(a.workspacePath), directory: q(a.directory) },
  }),

  list_artifact_folders: () => ({
    method: "GET",
    path: "/artifact_folders",
  }),

  create_artifact_folder: (a) => ({
    method: "POST",
    path: "/artifact_folder_create",
    body: { workspace_path: a.workspacePath, path: a.path },
  }),

  delete_artifact_folder: (a) => ({
    method: "POST",
    path: "/artifact_folder_delete",
    empty: true,
    body: { workspace_path: a.workspacePath, path: a.path },
  }),

  rename_artifact_folder: (a) => ({
    method: "POST",
    path: "/artifact_folder_rename",
    body: { workspace_path: a.workspacePath, from: a.from, to: a.to },
  }),

  library_search: (a) => ({
    method: "GET",
    path: "/library_search",
    query: { q: q(a.query), workspace: q(a.workspace), kind: q(a.kind), limit: q(a.limit) },
  }),

  library_tree: (a) => ({
    method: "GET",
    path: "/library_tree",
    query: {
      ...(a.workspace ? { workspace: q(a.workspace) } : {}),
      ...(a.outline ? { outline: "1", ...(a.recent != null ? { recent: q(a.recent) } : {}) } : {}),
    },
  }),

  library_folder_items: (a) => ({
    method: "GET",
    path: "/library_folder_items",
    query: { workspace: q(a.workspacePath), folder: q(a.folder ?? "") },
  }),

  library_create_folder: (a) => ({
    method: "POST",
    path: "/library_folder_create",
    body: { workspace_path: a.workspacePath, path: a.path, description: a.description ?? null },
  }),

  library_describe_folder: (a) => ({
    method: "POST",
    path: "/library_folder_describe",
    body: { workspace_path: a.workspacePath, path: a.path, description: a.description },
  }),

  library_accept_folder: (a) => ({
    method: "POST",
    path: "/library_folder_accept",
    body: { workspace_path: a.workspacePath, path: a.path },
  }),

  library_delete_folder: (a) => ({
    method: "POST",
    path: "/library_folder_delete",
    empty: true,
    body: { workspace_path: a.workspacePath, path: a.path },
  }),

  library_rename_folder: (a) => ({
    method: "POST",
    path: "/library_folder_rename",
    body: { workspace_path: a.workspacePath, from: a.from, to: a.to },
  }),

  library_move_item: (a) => ({
    method: "POST",
    path: "/library_move",
    body: { kind: a.kind, id: a.id, folder: a.folder },
  }),

  // Uploads. The desktop hands over local paths (`library_ingest_start_paths`,
  // no route — a tab has no host paths); a tab creates a batch, streams each
  // picked file's bytes into it, then starts it.
  library_ingest_create: (a) => ({
    method: "POST",
    path: "/library_ingest_create",
    body: { workspace_path: a.workspacePath },
  }),

  library_ingest_upload: (a) => ({
    method: "POST",
    path: "/library_ingest_upload",
    query: { batch: q(a.batchId), path: q(a.path) },
    rawBody: a.file as BodyInit,
  }),

  library_ingest_start: (a) => ({
    method: "POST",
    path: "/library_ingest_start",
    body: { batch_id: a.batchId },
  }),

  library_ingest_batches: (a) => ({
    method: "GET",
    path: "/library_ingest_batches",
    query: a.workspace ? { workspace: q(a.workspace) } : undefined,
  }),

  library_ingest_batch: (a) => ({
    method: "GET",
    path: "/library_ingest_batch",
    query: { id: q(a.id) },
  }),

  library_ingest_undo: (a) => ({
    method: "POST",
    path: "/library_ingest_undo",
    body: { batch_id: a.batchId, item_id: a.itemId ?? null },
  }),

  library_ingest_move: (a) => ({
    method: "POST",
    path: "/library_ingest_move",
    body: { batch_id: a.batchId, item_id: a.itemId, folder: a.folder },
  }),

  library_ingest_dismiss: (a) => ({
    method: "POST",
    path: "/library_ingest_dismiss",
    empty: true,
    body: { batch_id: a.batchId },
  }),

  // The one-time summary backfill and re-filing a project's unfiled items.
  library_backfill_status: () => ({ method: "GET", path: "/library_backfill_status" }),
  library_backfill_start: () => ({ method: "POST", path: "/library_backfill_start", body: {} }),
  library_backfill_stop: () => ({ method: "POST", path: "/library_backfill_stop", body: {} }),

  library_refile_plan: (a) => ({
    method: "GET",
    path: "/library_refile_plan",
    query: { workspace: q(a.workspace) },
  }),

  library_refile_start: (a) => ({
    method: "POST",
    path: "/library_refile_start",
    body: { workspace_path: a.workspacePath, force: a.force ?? false },
  }),

  list_wiki_docs: () => ({
    method: "GET",
    path: "/wiki_docs",
  }),

  list_workspace_procs: (a) => ({
    method: "GET",
    path: "/procs",
    // With `since` the route answers a ProcListing (null procs = unchanged).
    query: { since: q(a.since ?? 0) },
  }),

  // Browser build asks: "which features did the fleet serve that's serving this page enable?" —— terminal page
  // is determined by that host's FLEET_TERMINAL, not by this tab, so must go over HTTP,
  // not a locally-fabricated answer.
  host_features: () => ({
    method: "GET",
    path: "/host_features",
  }),

  // Direct connection (phone bypasses relay). Browser build uses the same HTTP routes —— without these,
  // those commands silently no-op in webui (see webTransport.test.ts coverage gate).




  mobile_relay_qr_svg: (a) => ({
    method: "GET",
    path: "/mobile-relay/qr",
    query: { lang: q(a.lang) },
    pick: "svg",
  }),


  mobile_relay_pairing_url: (a) => ({
    method: "GET",
    path: "/mobile-relay/pairing-url",
    query: { lang: q(a.lang) },
    pick: "url",
  }),

  mobile_relay_status: () => ({
    method: "GET",
    path: "/mobile-relay/status",
  }),

  move_wiki_doc: (a) => ({
    method: "POST",
    path: "/wiki_move",
    body: { from: a.from, to: a.to },
  }),

  move_wiki_folder: (a) => ({
    method: "POST",
    path: "/wiki_move_folder",
    body: { from: a.from, to: a.to },
  }),

  publish_wiki_text: (a) => ({
    method: "POST",
    path: "/wiki_publish_text",
    body: { slug: a.slug, title: a.title, text: a.text, workspacePath: a.workspacePath, mode: a.mode },
  }),

  read_explorer_file: (a) => ({
    method: "GET",
    path: "/explorer_file",
    query: { ws: q(a.workspace), root: q(a.root), rel: q(a.relPath) },
  }),

  read_external_file: (a) => ({
    method: "GET",
    path: "/explorer_external_file",
    query: { path: q(a.path) },
  }),

  list_external_dir: (a) => ({
    method: "GET",
    path: "/explorer_external_dir",
    query: { path: q(a.path) },
  }),

  resolve_prose_path: (a) => ({
    method: "GET",
    path: "/explorer_resolve",
    query: { ws: q(a.workspace), path: q(a.path) },
  }),

  read_live_thinking: (a) => ({
    method: "GET",
    path: "/live_thinking",
    query: { session_id: q(a.sessionId) },
  }),

  read_scratchpad_file: (a) => ({
    method: "GET",
    path: "/scratchpad_file",
    query: { ws: q(a.workspace), session: q(a.sessionId), rel: q(a.relPath) },
  }),

  get_workspace_proc: (a) => ({ method: "GET", path: "/proc_get", query: { id: q(a.id) } }),

  read_workspace_proc_output: (a) => ({
    method: "GET",
    path: "/proc_output",
    query: { id: q(a.id), offset: q(a.offset) },
  }),

  reconcile_codex_guidance: () => ({
    method: "POST",
    path: "/reconcile_codex_guidance",
    empty: true,
    body: { user_title: hostPrefs().userTitle, locale: hostPrefs().locale },
  }),

  remove_browse_path: (a) => ({
    method: "POST",
    path: "/browse_paths/remove",
    body: { path: a.path },
  }),

  remove_elicitation_hook: () => ({
    method: "POST",
    path: "/remove_elicitation_hook",
    empty: true,
  }),

  remove_permission_grant: (a) => ({
    method: "POST",
    path: "/permission-grants/remove",
    empty: true,
    body: { toolName: a.toolName },
  }),

  remove_guard_allow_rule: (a) => ({
    method: "POST",
    path: "/guard/allow-rules/remove",
    empty: true,
    body: { id: a.id },
  }),

  remove_guard_hook: () => ({
    method: "POST",
    path: "/remove_guard_hook",
    empty: true,
  }),

  remove_interaction_mode: () => ({
    method: "POST",
    path: "/remove_interaction_mode",
    empty: true,
  }),

  remove_managed_lesson: (a) => ({
    method: "POST",
    path: "/managed_lessons/remove",
    empty: true,
    body: { id: a.id },
  }),

  remove_marketplace: (a) => ({
    method: "POST",
    path: "/plugins/marketplaces/remove",
    empty: true,
    body: { name: a.name },
  }),

  remove_model_guidance: () => ({
    method: "POST",
    path: "/remove_model_guidance",
    empty: true,
  }),

  remove_session_title_guidance: () => ({
    method: "POST",
    path: "/remove_session_title_guidance",
    empty: true,
  }),

  remove_plan_approval_hook: () => ({
    method: "POST",
    path: "/remove_plan_approval_hook",
    empty: true,
  }),

  remove_prd_mode: () => ({
    method: "POST",
    path: "/remove_prd_mode",
    empty: true,
  }),

  remove_recent_sessions: () => ({
    method: "POST",
    path: "/remove_recent_sessions",
    empty: true,
  }),

  remove_notes_hint: () => ({
    method: "POST",
    path: "/remove_notes_hint",
    empty: true,
  }),

  remove_lessons: () => ({
    method: "POST",
    path: "/remove_lessons",
    empty: true,
  }),

  remove_remote_workspace: (a) => ({
    method: "POST",
    path: "/remote_workspaces/remove",
    body: { path: a.path },
  }),

  remove_wiki_guidance: () => ({
    method: "POST",
    path: "/remove_wiki_guidance",
    empty: true,
  }),

  resize_workspace_proc: (a) => ({
    method: "POST",
    path: "/proc_resize",
    empty: true,
    body: { id: a.id, cols: a.cols, rows: a.rows },
  }),

  respond_to_a2ui_render: (a) => ({
    method: "POST",
    path: "/a2ui-render/respond",
    empty: true,
    body: { id: a.id, actionName: a.actionName, actionContext: a.actionContext, cancelled: a.cancelled },
  }),

  respond_to_elicitation: (a) => ({
    method: "POST",
    path: "/elicitation/respond",
    empty: true,
    body: { id: a.id, declined: a.declined, answers: a.answers },
  }),

  // `taskOutcome` is the v3 terminal verdict ("Finish task" / "Abandon task"). Dropping it
  // here — as this arm did until 2026-09-08 — turned every terminal press in the
  // browser build (fleet-cloud, `fleet webui`) into a plain dismissal: the
  // server stamped no task outcome, left the session out of Done, and recorded
  // the card as `cancelled` instead of task-completed / task-abandoned.
  respond_to_fleet_ask: (a) => ({
    method: "POST",
    path: "/fleet-ask/respond",
    empty: true,
    body: {
      id: a.id,
      answers: a.answers,
      cancelled: a.cancelled,
      taskOutcome: a.taskOutcome ?? undefined,
    },
  }),

  respond_to_guard: (a) => ({
    method: "POST",
    path: "/guard/respond",
    empty: true,
    body: {
      id: a.id,
      decision: a.allow ? "allow" : "block",
      alwaysAllow: a.allow ? a.alwaysAllow : undefined,
      reason: a.allow ? undefined : a.reason,
    },
  }),

  respond_to_permission_prompt: (a) => ({
    method: "POST",
    path: "/permission-prompt/respond",
    empty: true,
    body: {
      id: a.id,
      decision: a.allow ? (a.alwaysAllow ? "always_allow" : "allow") : "deny",
      alwaysAllowServer: a.allow && a.alwaysAllowServer ? true : undefined,
      reason: a.reason,
    },
  }),

  respond_to_plan_approval: (a) => ({
    method: "POST",
    path: "/plan-approval/respond",
    empty: true,
    body: { id: a.id, decision: a.decision, editedPlan: a.editedPlan, feedback: a.feedback },
  }),

  resume_rate_limited_session: (a) => ({
    method: "POST",
    path: "/resume_session",
    empty: true,
    body: { sessionId: a.sessionId, workspacePath: a.workspacePath, prompt: a.prompt, model: a.model, effort: a.effort, permissionMode: a.permissionMode, agentSource: a.agentSource, rewindFromRefusal: a.rewindFromRefusal },
  }),

  rotate_mobile_relay_secret: () => ({
    method: "POST",
    path: "/mobile-relay/rotate",
    body: {},
  }),

  run_workspace_proc: (a) => ({
    method: "POST",
    path: "/proc_run",
    body: { workspacePath: a.workspacePath, command: a.command, cols: a.cols, rows: a.rows },
  }),

  save_custom_audit_rule: (a) => ({
    method: "POST",
    path: "/audit/rules/save",
    empty: true,
    body: a.rule,
  }),

  search_sessions: (a) => ({
    method: "GET",
    path: "/search",
    query: { q: q(a.query), limit: q(a.limit) },
  }),

  search_wiki_docs: (a) => ({
    method: "GET",
    path: "/wiki_search",
    query: { q: q(a.query) },
  }),

  set_audit_rule_enabled: (a) => ({
    method: "POST",
    path: "/audit/rules/toggle",
    empty: true,
    body: { id: a.id, enabled: a.enabled },
  }),

  set_claude_binary_override: (a) => ({
    method: "POST",
    path: "/claude_binary_override",
    empty: true,
    body: { path: a.path },
  }),

  set_llm_config: (a) => ({
    method: "POST",
    path: "/llm/config",
    empty: true,
    body: a.config,
  }),

  set_mobile_relay_config: (a) => ({
    method: "POST",
    path: "/mobile-relay/config",
    body: a.cfg,
  }),

  set_plugin_enabled: (a) => ({
    method: "POST",
    path: "/plugins/set_enabled",
    empty: true,
    body: { plugin_id: a.pluginId, enabled: a.enabled },
  }),

  accept_tasks: (a) => ({
    method: "POST",
    path: "/tasks/accept",
    body: { sessionIds: a.sessionIds },
    pick: "accepted",
  }),

  set_task_profile: (a) => ({
    method: "POST",
    path: "/task_profile/set",
    body: {
      sessionId: a.sessionId,
      type: a.taskType ?? undefined,
      goal: a.goal ?? undefined,
      goalReason: a.goalReason ?? undefined,
    },
  }),

  list_subtask_recovery: (a) => ({
    method: "POST",
    path: "/subtasks/recovery",
    body: { sessionId: a.sessionId },
  }),

  resume_subtasks: (a) => ({
    method: "POST",
    path: "/subtasks/resume",
    body: { sessionIds: a.sessionIds, prompt: a.prompt },
  }),

  reopen_tasks: (a) => ({
    method: "POST",
    path: "/tasks/reopen",
    body: { sessionIds: a.sessionIds },
    pick: "reopened",
  }),

  set_session_title: (a) => ({
    method: "POST",
    path: "/session_title",
    empty: true,
    body: { sessionId: a.sessionId, workspacePath: a.workspacePath, title: a.title },
  }),

  set_skill_autosync: (a) => ({
    method: "POST",
    path: "/skill_autosync",
    empty: true,
    body: { enabled: a.enabled },
  }),

  set_source_enabled: (a) => ({
    method: "POST",
    path: "/set_source_enabled",
    empty: true,
    query: { name: q(a.name), enabled: q(a.enabled) },
  }),

  skill_sync_adopt: (a) => ({
    method: "POST",
    path: "/skill_sync",
    body: { operation: "adopt", path: a.path },
  }),

  skill_sync_apply: () => ({
    method: "POST",
    path: "/skill_sync",
    body: { operation: "sync" },
  }),

  skill_sync_inventory: () => ({
    method: "GET",
    path: "/skill_sync",
  }),

  skill_sync_unlink: (a) => ({
    method: "POST",
    path: "/skill_sync",
    body: { operation: "unlink", slug: a.slug, target: a.target },
  }),

  spawn_new_claude_session: (a) => ({
    method: "POST",
    path: "/spawn_session",
    body: {
      workspacePath: a.workspacePath,
      prompt: a.prompt,
      model: a.model ?? null,
      effort: a.effort ?? null,
      permissionMode: a.permissionMode ?? null,
      sessionId: null,
      tool: a.tool ?? null,
      incognito: a.incognito ?? false,
    },
  }),

  start_git_clone: (a) => ({
    method: "POST",
    path: "/git_clone_stream",
    body: { url: a.url, dest: a.dest },
  }),

  /**
   * A pasted screenshot is the one attachment with no path anywhere — not on
   * the host, not in the page. The desktop parks the bytes in
   * `$TMPDIR/fleet-pasted` and lets `upload_elicitation_attachment` move them
   * into the store as a second step; a tab has no host temp dir to park in, so
   * this single POST has to land them in the store directly. That is what
   * `from_clipboard=1` selects on the route's side, and it matters because the
   * path returned here is spliced into the prompt and frozen into the
   * transcript — the temp dir's reaper would come for it later.
   */
  stage_pasted_attachment: (a) => ({
    method: "POST",
    path: "/elicitation/upload",
    query: {
      name: pastedAttachmentName(String(a.extension ?? "bin")),
      from_clipboard: "1",
    },
    rawBody: base64ToBytes(String(a.bytesB64 ?? "")),
    pick: "path",
  }),

  suggest_audit_rules: (a) => ({
    method: "POST",
    path: "/audit/rules/suggest",
    body: { concern: a.concern, lang: a.lang },
  }),

  test_decision_end_to_end: () => ({
    method: "POST",
    path: "/test_decision_end_to_end",
  }),

  test_decision_via_claude_cli: () => ({
    method: "POST",
    path: "/test_decision_via_claude_cli",
  }),

  today_usage: () => ({
    method: "GET",
    path: "/today_usage",
  }),

  uninstall_plugin: (a) => ({
    method: "POST",
    path: "/plugins/uninstall",
    empty: true,
    body: { plugin_id: a.pluginId },
  }),

  create_routine: (a) => ({
    method: "POST",
    path: "/routines",
    body: a.spec,
  }),

  update_schedule: (a) => ({
    method: "POST",
    path: "/schedule_update",
    body: a.update,
  }),
  update_loop: (a) => ({
    method: "POST",
    path: "/loop_update",
    body: a.update,
  }),

  upsert_remote_workspace: (a) => ({
    method: "POST",
    path: "/remote_workspaces/upsert",
    body: a.entry,
  }),

  usage_range_breakdown: (a) => ({
    method: "GET",
    path: "/usage_range_breakdown",
    query: { from_ms: q(a.fromMs), to_ms: q(a.toMs), workspace: q(a.workspace) },
  }),

  write_workspace_proc_input: (a) => ({
    method: "POST",
    path: "/proc_input",
    empty: true,
    body: { id: a.id, dataB64: a.dataB64 },
  }),

};

// ── On-page proxy log ───────────────────────────────────────────────────────
// A harness must be able to tell "this pixel came from real data" from "this
// pixel came from a fixture". `page.evaluate` runs in an isolated world under
// patchwright, so the log has to live in the DOM to be readable — see the
// `desktop-mock-screenshots` memory.

const LOG_ID = "fleet-live-proxy-log";
const log: string[] = [];

function logLine(line: string) {
  log.push(line);
  if (log.length > 400) log.shift();
  const el = document.getElementById(LOG_ID);
  if (el) el.textContent = log.join("\n");
}

function installLogNode() {
  if (document.getElementById(LOG_ID)) return;
  const el = document.createElement("pre");
  el.id = LOG_ID;
  // Present in the DOM, invisible to screenshots.
  el.style.cssText =
    "position:fixed;left:-99999px;top:0;width:1px;height:1px;overflow:hidden;";
  document.body.appendChild(el);
  el.textContent = log.join("\n");
}

/** Commands that fell through to the mock, deduped — the harness's blind-spot list. */
const fellBack = new Set<string>();

export function liveProxyReport() {
  return { log: [...log], fellBack: [...fellBack].sort() };
}

// ── Fetch ───────────────────────────────────────────────────────────────────

/**
 * Absolute URL for one request, under the current probe base.
 *
 * The query is built by hand rather than through `searchParams.set`, which
 * serializes a space as `+` (it is the *form* encoder). `hooks_server::
 * parse_query` splits on `&`/`=` and percent-decodes each value, and
 * percent-decoding leaves `+` alone — so `/Users/x/My Project` would be looked
 * up as `/Users/x/My+Project` and answer 404 or empty, which the UI shows as
 * "no data". `RemoteBackend`, the surface this table mirrors, percent-encodes
 * (`NON_ALPHANUMERIC`).
 */
function probeUrl(req: LiveReq): string {
  const url = new URL(LIVE_BASE + req.path, window.location.origin);
  const pairs: string[] = [];
  for (const [k, v] of Object.entries(req.query ?? {})) {
    if (v != null && v !== "") {
      pairs.push(`${encodeURIComponent(k)}=${encodeURIComponent(String(v))}`);
    }
  }
  if (pairs.length > 0) url.search = pairs.join("&");
  return url.toString();
}

/**
 * One string off `/health`, or `""` when it cannot be had.
 *
 * `/health` is the browser build's only source for the version and commit it
 * shows in settings — verified against a real `fleet webui`, whose port carries
 * no auth of its own, so this needs no token that `callProbe` does not send. (A
 * token-gated `fleet serve` denies it exactly as it denies every other data
 * route, so nothing regresses there.)
 *
 * `""` on any failure rather than a placeholder: the settings rows hide
 * themselves on an empty value, which beats printing something that is not a
 * version or a commit where one belongs.
 */
async function healthField(field: "version" | "commit"): Promise<string> {
  try {
    const health = (await callProbe({ method: "GET", path: "/health" })) as Record<
      string,
      unknown
    > | null;
    const value = health?.[field];
    return typeof value === "string" ? value : "";
  } catch {
    return "";
  }
}

async function callProbe(req: LiveReq): Promise<unknown> {
  const url = probeUrl(req);
  const started = performance.now();
  const resp = await fetch(url, {
    method: req.method,
    headers:
      req.rawBody != null
        ? { "Content-Type": "application/octet-stream" }
        : req.body != null
          ? { "Content-Type": "application/json" }
          : undefined,
    body: req.rawBody ?? (req.body != null ? JSON.stringify(req.body) : undefined),
  });
  const ms = Math.round(performance.now() - started);
  const text = await resp.text();
  if (!resp.ok) {
    logLine(`ERR ${req.method} ${req.path} → ${resp.status} (${ms}ms) ${text.slice(0, 200)}`);
    throw new Error(`HTTP ${resp.status}: ${text.slice(0, 300)}`);
  }
  logLine(`OK  ${req.method} ${req.path} → 200 (${ms}ms, ${text.length}B)`);
  if (req.empty || text.trim() === "") return null;
  if (req.raw) return text;
  let value: unknown;
  try {
    value = JSON.parse(text);
  } catch {
    // Every route in the table answers JSON (even the ones returning a plain
    // string do it as a JSON string literal), and the one that answers bytes
    // sets `raw`. So a 200 that will not parse means something *between* this
    // page and `fleet serve` answered instead — which now has a concrete
    // cause: `fleet-cloud.muveeai.com` sits behind an OAuth gateway, and an
    // expired session turns every data call into a login page served as 200.
    //
    // Handing that HTML back as a string would put it where the caller expects
    // an array or an object, i.e. the same crash-on-render family as the
    // missing `pick`. Fail loudly instead, and say what to do about it.
    const looksLikeHtml = /^\s*<(?:!doctype|html|head|body|a\b)/i.test(text);
    logLine(`ERR ${req.method} ${req.path} → 200 but not JSON (${text.length}B)`);
    throw new Error(
      looksLikeHtml
        ? `${req.path} answered HTML, not JSON — an auth gateway or proxy ` +
          "intercepted the call (sign in again and reload)"
        : `${req.path} answered a body that is not JSON: ${text.slice(0, 120)}`,
    );
  }
  if (req.pick) {
    return (value as Record<string, unknown> | null)?.[req.pick] ?? null;
  }
  return value;
}

/**
 * POST one file's bytes into the host's persistent attachment store and return
 * the path the agent will read it from.
 *
 * Shares `callProbe` (and therefore the probe base and the on-page proxy log)
 * with the route table rather than fetching by hand, so a picked-file upload
 * shows up in the same trace as every other call. Kept here rather than in
 * `webAttachments.ts` because `LIVE_BASE` is this module's business.
 *
 * `from_clipboard=1` for the same reason `stage_pasted_attachment` uses it: in
 * a tab the store is the file's only home, so the temp dir would be a path
 * that stops resolving.
 */
export async function uploadAttachmentBytes(
  name: string,
  bytes: BodyInit,
): Promise<string> {
  const path = await callProbe({
    method: "POST",
    path: "/elicitation/upload",
    query: { name, from_clipboard: "1" },
    rawBody: bytes,
    pick: "path",
  });
  if (typeof path !== "string" || !path) {
    throw new Error(`/elicitation/upload accepted "${name}" but returned no path`);
  }
  return path;
}

/**
 * Fetch a route's raw bytes and hand them to the user as a file download.
 *
 * The browser build's stand-in for the desktop's "pick a destination, then
 * write there" pair. A tab cannot be given a host path to write to — but the
 * artifact itself is already reachable over HTTP, and a download is the
 * browser's own version of the same intent.
 *
 * Goes through `callProbe`'s base and query encoding rather than fetching by
 * hand, so a slug with a space is percent-encoded the way the route expects.
 */
async function downloadFromProbe(
  path: string,
  query: Record<string, string | number | undefined | null>,
  filename: string,
): Promise<void> {
  const bytes = await callProbeBlob({ method: "GET", path, query });
  const url = URL.createObjectURL(bytes);
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  a.style.display = "none";
  document.body.appendChild(a);
  a.click();
  a.remove();
  // Not immediate: revoking before the browser has started reading the blob
  // cancels the download in Safari. One turn of the event loop is enough.
  setTimeout(() => URL.revokeObjectURL(url), 0);
}

/**
 * Download one wiki doc's export artifact — the browser build's replacement for
 * the desktop's `save()` + `export_wiki_doc` pair.
 *
 * The path literal lives here, beside the route table, rather than in
 * `WikiView`: `/wiki_export` is the same route `RemoteBackend::export_wiki_doc`
 * reads through, and it answers the finished bytes for every doc kind — a zip
 * for a bundle included — so nothing about the artifact has to be rebuilt on
 * this side.
 */
/**
 * Download an artifact's blob — the browser build's replacement for the
 * desktop's save-dialog + `export_artifact`.
 *
 * A tab has no destination to be handed, so `save()` answers null there and the
 * export button would do nothing at all (the same trap `downloadWikiExport`
 * exists for). `/artifact_blob` is already the route the page previews through,
 * and with no `Range` header it answers the whole file.
 */
export async function downloadArtifact(id: string, filename: string): Promise<void> {
  await downloadFromProbe("/artifact_blob", { id }, filename);
}

/**
 * Download a folder's archive — the browser build's replacement for the
 * desktop's save-dialog + `export_artifact_folder`.
 *
 * A link the browser follows, like `downloadLibraryZip`: the server streams the
 * zip, and a fetch into a Blob would still hold all of it in the tab first.
 */
export async function downloadFolderZip(
  workspacePath: string,
  directory: string,
  filename: string,
): Promise<void> {
  followDownloadLink(
    probeUrl({
      method: "GET",
      path: "/artifact_folder_zip",
      query: { workspace_path: workspacePath, directory },
    }),
    filename,
  );
}

function followDownloadLink(url: string, filename: string): void {
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  a.style.display = "none";
  document.body.appendChild(a);
  a.click();
  a.remove();
}

/**
 * Download a 资料 export (a folder, a selection or a whole project) — the
 * browser build's replacement for the desktop's save-dialog + `library_export`.
 *
 * A link the browser follows rather than a fetch into a Blob: a whole project
 * can be gigabytes of renders, and the browser's own download streams it to
 * disk (with its own progress) where a Blob would first hold it all in the tab.
 * `/library_export` answers a `filename*` disposition, so the CJK name survives.
 */
export function downloadLibraryZip(
  query: {
    workspacePath: string;
    scope: string;
    folder?: string;
    items?: string[];
    unfiledLabel?: string;
  },
  filename: string,
): void {
  const url = probeUrl({
    method: "GET",
    path: "/library_export",
    query: {
      workspace_path: query.workspacePath,
      scope: query.scope,
      folder: query.folder,
      items: query.items?.join(","),
      unfiled_label: query.unfiledLabel,
      filename,
    },
  });
  followDownloadLink(url, filename);
}

export async function downloadWikiExport(
  slug: string,
  version: string,
  filename: string,
): Promise<void> {
  await downloadFromProbe("/wiki_export", { slug, version }, filename);
}

/**
 * Download the bundled Fleet SKILL.md — the browser build's replacement for the
 * desktop's `save_skill_file`.
 *
 * That command writes an `include_str!` constant the frontend never holds, to a
 * path a tab cannot be given, so this is the one member of the export family
 * that needed a route added rather than an existing one re-pointed.
 */
export async function downloadFleetSkill(): Promise<void> {
  await downloadFromProbe("/fleet_skill", {}, "SKILL.md");
}

/**
 * The two probe calls `harnessInstall.ts` composes an install out of. Kept as
 * a value here (rather than that module importing `callProbe`) so the module
 * stays transport-free and its tests can drive it without a fetch.
 */
const harnessTransport: HarnessTransport = {
  start: async (path, body) => (await callProbe({ method: "POST", path, body })) as never,
  output: async (id, offset) =>
    (await callProbe({
      method: "GET",
      path: "/proc_output",
      query: { id, offset: String(offset) },
    })) as never,
};

/** `callProbe` for a route that answers bytes rather than JSON. */
async function callProbeBlob(req: LiveReq): Promise<Blob> {
  const url = probeUrl(req);
  const started = performance.now();
  const resp = await fetch(url, { method: req.method });
  const ms = Math.round(performance.now() - started);
  if (!resp.ok) {
    const text = await resp.text();
    logLine(`ERR ${req.method} ${req.path} \u2192 ${resp.status} (${ms}ms) ${text.slice(0, 200)}`);
    throw new Error(`HTTP ${resp.status}: ${text.slice(0, 300)}`);
  }
  const blob = await resp.blob();
  logLine(`OK  ${req.method} ${req.path} \u2192 200 (${ms}ms, ${blob.size}B)`);
  return blob;
}

/**
 * How far back `get_guard_context` reads looking for the last assistant text.
 * Same window as [`startTailPoll`], which is the other place we decided how
 * much recent transcript is "enough". A long run of tool calls can push the
 * text further back than this, in which case the analysis degrades to `""` —
 * the same value that function already returns for a session it can't read.
 */
const GUARD_CONTEXT_TAIL = 200;

/**
 * Commands the desktop answers by *composing* other Backend calls rather than
 * by hitting one endpoint. There is no route to mirror, so the composition is
 * re-done here over the routes that do exist.
 */
export const LIVE_COMPOSITES: Record<
  string,
  (a: Record<string, unknown>) => Promise<unknown>
> = {
  /**
   * `gui::get_guard_context` — the last assistant text in a session, fed to the
   * guard's LLM analysis as context. Two calls: find the session, read its
   * messages. Returns `""` on any miss, exactly as the Rust does, so a failure
   * degrades the analysis instead of breaking the card.
   *
   * The Rust truncates to 2000 *bytes* (char-boundary safe); this truncates to
   * 2000 UTF-16 units, so a CJK context can carry more here. It is a prompt
   * hint either way.
   */
  /**
   * `gui::get_messages_since` — one step of a live follow, mirroring
   * `RemoteBackend::get_messages_since`. Two endpoints, not one, which is why
   * it cannot be a plain route: `offset: null` asks only where the transcript
   * ends (`/file_size`), while an offset asks for the delta (`/tail`).
   */
  /**
   * The environment panel's three install actions. Each is a POST that spawns
   * a proc plus a `/proc_output` tail — not one route — so the desktop's
   * "resolves with the typed outcome, streams progress meanwhile" shape is
   * reassembled in `harnessInstall.ts`. See that file for the wire contract.
   */
  install_harness: (a) =>
    runHarnessAction(harnessTransport, "/harness_install", { source: a.source }, String(a.source ?? "")),

  update_harness: (a) =>
    runHarnessAction(harnessTransport, "/harness_update", { source: a.source }, String(a.source ?? "")),

  // Progress files under "node", matching the desktop emitter's source key.
  install_node_runtime: () => runHarnessAction(harnessTransport, "/harness_install_node", {}, "node"),

  get_messages_since: async (a) => {
    const path = String(a.jsonlPath ?? "");
    if (a.offset === null || a.offset === undefined) {
      const size = (await callProbe({
        method: "GET",
        path: "/file_size",
        query: { path },
      })) as { size?: number } | null;
      return { messages: [], offset: size?.size ?? 0 };
    }
    const delta = (await callProbe({
      method: "GET",
      path: "/tail",
      query: { path, offset: String(a.offset) },
    })) as { lines?: unknown[]; newOffset?: number } | null;
    return { messages: delta?.lines ?? [], offset: delta?.newOffset ?? Number(a.offset) };
  },

  /**
   * `gui::list_pending_decisions` — the card set the page reconciles against.
   * Not just a mount catch-up any more: `useDecisionEvents` re-asks on a timer,
   * on SSE reconnect and when the tab becomes visible, because a card that only
   * ever arrives as a one-shot push is a card that vanishes for good the first
   * time the stream hiccups.
   *
   * One route, `/decisions/pending`, answered by the same
   * `pending_decisions::collect` the desktop's Tauri command calls. It used to
   * fan out to all six `/…/pending` endpoints and stitch the buckets (plus the
   * display-field resolution) back together here — three copies of that union
   * meant a new channel could be forgotten in one of them, and the hook's
   * `p.guard?.forEach` guards turn a missing bucket into silence rather than an
   * error. Server-side there is exactly one copy, and the poll costs one round
   * trip instead of seven.
   */
  list_pending_decisions: async () => {
    const v = await callProbe({ method: "GET", path: "/decisions/pending" });
    return v && typeof v === "object" ? v : {};
  },

  /**
   * `gui::get_app_version` — on the desktop this is the binary's own
   * `CARGO_PKG_VERSION`; a tab has no compile-time constant to read, so it asks
   * the process that served the page. Release CI stamps the tag into
   * `claw-fleet-core/Cargo.toml` alongside the desktop's, so it is the same
   * number the app would show. See [`healthField`] for the fetch itself.
   */
  get_app_version: () => healthField("version"),

  /**
   * `gui::desktop_build_commit` — the same story as the version, off the same
   * route. The commit is `claw-fleet-core`'s build stamp, i.e. the build of the
   * process serving this page, which is the one whose behaviour a bug report is
   * about.
   *
   * `"unknown"` (a build with no git source) comes back as-is; the settings row
   * filters it, exactly as it does for the desktop's own command.
   */
  desktop_build_commit: () => healthField("commit"),

  get_guard_context: async (a) => {
    const sessions = (await callProbe({ method: "GET", path: "/sessions" })) as
      | Array<{ id?: string; jsonlPath?: string }>
      | null;
    const session = Array.isArray(sessions)
      ? sessions.find((s) => s?.id === a.sessionId)
      : undefined;
    if (!session?.jsonlPath) return "";
    let messages: unknown;
    try {
      messages = await callProbe({
        method: "GET",
        path: "/messages",
        // Tailed, because the scan below only ever reads the LAST assistant
        // text. Asking for the whole transcript made this the single largest
        // egress source on the muvee host: 747 fetches averaging 344KB —
        // 263MB in 45 minutes — on 2026-09-21. 200 rows matches
        // startTailPoll's window and also buys the server-side trim of
        // oversized tool output, which the untailed route skips.
        query: { path: session.jsonlPath, tail: GUARD_CONTEXT_TAIL },
      });
    } catch {
      return "";
    }
    if (!Array.isArray(messages)) return "";
    for (let i = messages.length - 1; i >= 0; i--) {
      const msg = messages[i] as Record<string, unknown> | null;
      if (msg?.type !== "assistant") continue;
      const content = (msg.message as { content?: unknown } | undefined)?.content;
      if (!Array.isArray(content)) continue;
      const texts = content
        .filter((b): b is { type: string; text: string } =>
          !!b && (b as { type?: string }).type === "text" &&
          typeof (b as { text?: unknown }).text === "string",
        )
        .map((b) => b.text);
      if (texts.length > 0) return texts.join("\n").slice(0, 2000);
    }
    return "";
  },
};

/**
 * Try to answer `cmd` from the real probe.
 * Returns `{ handled: false }` when the command has no live mapping, so the
 * caller can fall back to the mock.
 */
export async function liveInvoke(
  cmd: string,
  args: Record<string, unknown>,
): Promise<{ handled: boolean; value?: unknown }> {
  if (STALLED_COMMANDS.has(cmd)) {
    logLine(`STALL ${cmd} (held pending by ?stall=)`);
    return { handled: true, value: await new Promise<never>(() => {}) };
  }

  // Watching is a push channel in the real app; here it is a poller.
  if (cmd === "start_watching_session") {
    startTailPoll(String(args.jsonlPath ?? ""));
    return { handled: true, value: 0 };
  }
  if (cmd === "stop_watching_session") {
    stopTailPoll();
    return { handled: true, value: null };
  }

  const composite = LIVE_COMPOSITES[cmd];
  if (composite) return { handled: true, value: await composite(args) };

  // A guidance apply with nobody to address it to is a no-op, not a write.
  if (GUIDANCE_COMMANDS.has(cmd) && !hasHostLocale()) {
    if (!fellBack.has(cmd)) {
      fellBack.add(cmd);
      logLine(`SKIP ${cmd} (no host locale — would rewrite the host's guidance in a guessed language)`);
    }
    return { handled: true, value: null };
  }

  const mapper = LIVE_ROUTES[cmd];
  if (!mapper) {
    if (!fellBack.has(cmd)) {
      fellBack.add(cmd);
      logLine(`MOCK ${cmd} (no live route — answered from fixtures)`);
    }
    return { handled: false };
  }
  const value = await callProbe(mapper(args));
  if (cmd === "sessions_snapshot") noteFrame(value);
  return { handled: true, value };
}

// ── Pollers (stand-ins for the app's push channels) ─────────────────────────

let tailTimer: number | null = null;
let tailPath: string | null = null;
let tailSeen = 0;

function startTailPoll(jsonlPath: string) {
  stopTailPoll();
  if (!jsonlPath) return;
  tailPath = jsonlPath;
  // The store already fetched INITIAL_TAIL rows itself; only emit what arrives
  // after that. Seed the watermark from the first poll.
  tailSeen = -1;
  tailTimer = window.setInterval(async () => {
    if (!tailPath) return;
    try {
      const rows = (await callProbe({
        method: "GET",
        path: "/messages",
        query: { path: tailPath, tail: 200 },
      })) as unknown[];
      if (!Array.isArray(rows)) return;
      if (tailSeen < 0) {
        tailSeen = rows.length;
        return;
      }
      if (rows.length > tailSeen) {
        const fresh = rows.slice(tailSeen);
        tailSeen = rows.length;
        emit("session-tail", fresh);
      }
    } catch {
      /* transient probe error — next tick retries */
    }
  }, 2000);
}

function stopTailPoll() {
  if (tailTimer != null) window.clearInterval(tailTimer);
  tailTimer = null;
  tailPath = null;
  tailSeen = 0;
}

/** Seq of the newest `sessions-frame` this page has seen, from SSE or the
 *  poll below, and when the last one arrived. */
let lastFrameSeq: number | null = null;
let lastFrameAt = 0;

function noteFrame(frame: unknown) {
  const seq = (frame as { seq?: unknown } | null)?.seq;
  if (typeof seq !== "number") return;
  lastFrameSeq = seq;
  lastFrameAt = Date.now();
  announceScanReady();
}

let scanReadyAnnounced = false;

/**
 * Stand-in for the desktop's one-shot `scan-ready` event. The store only
 * flips `scanReady` on a non-empty list, because on the desktop an empty one
 * can come from before the first scan; with no sessions at all the home list
 * then sat on its skeleton forever, since nothing in this build ever sent
 * `scan-ready`. Here any frame proves the scan finished — `fleet serve`'s
 * `/sessions_snapshot` blocks on the first scan, and its SSE broadcaster
 * frames only a scanned list. Deferred a tick so the frame is applied first
 * and a non-empty board never flashes its empty state.
 */
function announceScanReady() {
  if (scanReadyAnnounced) return;
  scanReadyAnnounced = true;
  window.setTimeout(() => void emit("scan-ready", true), 0);
}

/** How long SSE may stay silent before the poll below steps in. */
const SESSIONS_POLL_QUIET_MS = 10_000;

/**
 * The board normally rides SSE `sessions-frame` deltas. This poll is the
 * fallback for a stream that is down or held back by a buffering proxy: once
 * no frame has arrived for a while it asks for the list with `since`, which
 * answers 204 while nothing changed — so a quiet board costs a status line
 * every 3s, not the whole list.
 */
/** Set when `/events` is not used at all: then the poll is the only channel,
 *  and its own frames must not count as "SSE is delivering, stay quiet". */
let pollOnly = false;

/** Whether a transport-supplied event stream (`installLiveProxy`'s
 *  `eventStream: LiveEventStream`) currently holds a live subscription. */
let customStreamUp = false;
let lastPollAt = 0;

/**
 * Poll cadence while a transport stream is up: only after this long with
 * neither a frame nor a poll. Frames ride the stream, so the poll is a safety
 * net for a silently lost frame on a quiet board, where `since` answers 204.
 *
 * Not a fixed timer: `/sessions_snapshot` frames the current list before it
 * compares `since`, so on a busy board a poll nearly always lands on a change
 * the broadcaster has not pushed yet and comes back as the whole list —
 * measured 2.2MB per poll over the relay on a 1,470-row fleet.
 */
export const SESSIONS_POLL_STREAM_MS = 30_000;

/** Whether this 3s tick should poll. Exported for the test. */
export function shouldPollSessions(s: {
  now: number;
  pollOnly: boolean;
  streamUp: boolean;
  lastFrameAt: number;
  lastPollAt: number;
}): boolean {
  if (s.streamUp) return s.now - Math.max(s.lastPollAt, s.lastFrameAt) >= SESSIONS_POLL_STREAM_MS;
  if (s.pollOnly) return true;
  return s.now - s.lastFrameAt >= SESSIONS_POLL_QUIET_MS;
}

function startSessionsPoll() {
  window.setInterval(async () => {
    const now = Date.now();
    if (!shouldPollSessions({ now, pollOnly, streamUp: customStreamUp, lastFrameAt, lastPollAt }))
      return;
    lastPollAt = now;
    try {
      const frame = await callProbe({
        method: "GET",
        path: "/sessions_snapshot",
        query: lastFrameSeq == null ? undefined : { since: String(lastFrameSeq) },
      });
      if (frame && typeof frame === "object") {
        noteFrame(frame);
        emit("sessions-frame", frame);
      }
    } catch {
      /* transient */
    }
  }, 3000);
}

// ── Decision stream ─────────────────────────────────────────────────────────

/**
 * SSE events forwarded verbatim into the app's own event bus.
 *
 * `hooks_server` broadcasts these under exactly the names `useDecisionEvents`
 * listens for, payload included, so the bridge is a rename-free pass-through.
 *
 * Deliberately NOT forwarded:
 *   - `waiting-alert` — the server sends *one* alert; the app's
 *     `waiting-alerts-updated` carries the whole list, and there is no removal
 *     event to keep an accumulated list honest. `get_waiting_alerts` answers
 *     `[]` in this build for the same reason.
 *   - `sessions-updated` — no longer sent; the board rides `sessions-frame`,
 *     with the poll above as its fallback.
 */
export const FORWARDED_SSE_EVENTS = [
  "guard-request",
  "guard-dismissed",
  "elicitation-request",
  "elicitation-dismissed",
  "fleet-ask-request",
  "fleet-ask-dismissed",
  "a2ui-render-request",
  "a2ui-render-dismissed",
  "plan-approval-request",
  "plan-approval-dismissed",
  "permission-prompt-request",
  "permission-prompt-dismissed",
  // A card whose wait timed out. It is NOT dismissed — the backend parked the
  // question and interrupted the turn, and the card stays until answered. Miss
  // this and the card keeps counting down forever with no "Timed Out" badge.
  "decision-parked",
  // The session list, as numbered deltas the store merges.
  "sessions-frame",
];

let eventStream: EventSource | null = null;
/** Consecutive failed attempts — resets on `onopen`. Drives the backoff. */
let eventStreamFailures = 0;
/** Pending reconnect, so a double failure cannot schedule two streams. */
let eventStreamRetry: number | null = null;

/**
 * How many consecutive failures before the log stops being chatty about it.
 *
 * It used to be how many before *giving up*: after three the stream was closed
 * for the life of the tab. That is wrong in both directions. A deployment whose
 * proxy cannot pass SSE at all is not fixed by stopping, and a deployment that
 * merely restarted (or a laptop that slept, or a wifi switch) gets a permanent
 * outage from a transient one — 24 seconds of bad luck for a page that then
 * silently never shows another decision card and stops counting as a consumer
 * for the server's heartbeat. Reconnection is now unbounded; this only caps how
 * loud it is about it.
 */
const EVENT_STREAM_NOISY_FAILURES = 3;

/** Backoff between reconnects: 1s, 2s, 4s … capped. */
const EVENT_STREAM_RETRY_MIN_MS = 1000;
const EVENT_STREAM_RETRY_MAX_MS = 30_000;

/** Delay before attempt number `failures + 1`. Exported for the test. */
export function eventStreamRetryDelayMs(failures: number): number {
  const backoff = EVENT_STREAM_RETRY_MIN_MS * 2 ** Math.max(0, failures - 1);
  return Math.min(backoff, EVENT_STREAM_RETRY_MAX_MS);
}

/**
 * How long to wait for `onopen` before treating the attempt as failed.
 *
 * Needed because "cannot serve this" does not always surface as an error.
 * Measured, direct vs. through the deployment's reverse proxy:
 *
 *   `fleet webui` on localhost → `200`, `Connection: upgrade`, `Upgrade: sse`,
 *     `Content-Type: text/event-stream`, and the 13-byte `: connected` preamble
 *     arrives immediately.
 *   the same server behind `fleet-cloud.muveeai.com` → no response headers at
 *     all; the request just hangs until the client times out.
 *
 * A hung request fires neither `onopen` nor `onerror`, so a failure counter
 * alone never trips: the page would sit there holding a connection, no cards,
 * no heartbeat, and nothing in the log to say why. `tiny_http`'s upgrade names
 * a non-WebSocket protocol (`Upgrade: sse`), which is the likely thing the
 * proxy declines to forward. Locally the stream opens in single-digit ms, so
 * this budget is generous by orders of magnitude.
 */
const EVENT_STREAM_OPEN_TIMEOUT_MS = 8000;

/**
 * Attach to `GET /events` so decision cards reach this page.
 *
 * Two things ride on this connection, and the second one is the load-bearing
 * one:
 *
 *  1. **Live delivery.** Cards arrive as events; `useDecisionEvents` reconciles
 *     against `list_pending_decisions` every 10s, so a stream that is down
 *     costs latency (up to that interval) rather than the card itself. It used
 *     to cost the card: the catch-up ran only on mount.
 *
 *  2. **Consumer presence.** `hooks_server`'s watcher loop writes
 *     `~/.fleet/consumer.heartbeat` only while `client_count() > 0` (or a phone
 *     is on the relay) — the heartbeat means "a UI is actually watching". The
 *     `fleet guard` / `fleet elicitation` / `fleet mcp` hooks check it before
 *     blocking, and fall through to Claude Code's own terminal prompt when it
 *     is stale. So a browser build that only polls gets no cards *and* silently
 *     pushes every agent question back to the terminal. Being a real SSE client
 *     is what makes this page count as the head.
 *
 * Reconnection is ours, not `EventSource`'s. Its own retry covers a stream that
 * *errored*, but not one that hung before answering (see the open timeout
 * above) — and mixing the two made the failure paths asymmetric: a timeout
 * restarted the stream while an error left it to the browser, on a counter that
 * eventually gave up on both. Now every failure takes the same route: close,
 * back off, try again, forever.
 */
function startEventStream() {
  if (eventStream) return;
  if (eventStreamRetry != null) {
    window.clearTimeout(eventStreamRetry);
    eventStreamRetry = null;
  }
  try {
    eventStream = new EventSource(`${LIVE_BASE}/events`);
  } catch (e) {
    // Constructing it threw (a malformed base, say). Still not terminal — the
    // page has no other live channel, so keep trying on the same backoff.
    logLine(`SSE unavailable: ${String(e).slice(0, 120)}`);
    eventStreamFailures += 1;
    eventStreamRetry = window.setTimeout(
      startEventStream,
      eventStreamRetryDelayMs(eventStreamFailures),
    );
    return;
  }
  // Fires whether the attempt errored or simply hung.
  const attemptFailed = (why: string) => {
    eventStream?.close();
    eventStream = null;
    eventStreamFailures += 1;
    const delay = eventStreamRetryDelayMs(eventStreamFailures);
    // Once past the noisy threshold, say what the deployment is actually
    // costing itself. Not fatal any more — the decision panel reconciles over
    // HTTP — but with no SSE client the server stops writing the consumer
    // heartbeat, so `fleet guard` / `fleet elicitation` fall through to the
    // agent's own terminal prompt, and cards arrive a poll late instead of
    // instantly.
    if (eventStreamFailures === EVENT_STREAM_NOISY_FAILURES) {
      logLine(
        `SSE still failing after ${eventStreamFailures} attempts (${why}) — ` +
          "cards now arrive on the reconcile poll, and this page is not counted " +
          "as a consumer; retrying every " +
          `${Math.round(EVENT_STREAM_RETRY_MAX_MS / 1000)}s`,
      );
    } else if (eventStreamFailures < EVENT_STREAM_NOISY_FAILURES) {
      logLine(`SSE ${why} (attempt ${eventStreamFailures}) — retrying in ${delay}ms`);
    }
    eventStreamRetry = window.setTimeout(startEventStream, delay);
  };

  const openDeadline = window.setTimeout(
    () => attemptFailed("timeout"),
    EVENT_STREAM_OPEN_TIMEOUT_MS,
  );

  eventStream.onopen = () => {
    window.clearTimeout(openDeadline);
    eventStreamFailures = 0;
    logLine("SSE open → /events (consumer heartbeat now live)");
  };
  eventStream.onerror = () => {
    window.clearTimeout(openDeadline);
    attemptFailed("error");
  };
  for (const name of FORWARDED_SSE_EVENTS) {
    eventStream.addEventListener(name, (ev) => {
      const raw = (ev as MessageEvent).data;
      let payload: unknown = raw;
      try {
        payload = JSON.parse(String(raw));
      } catch {
        /* a non-JSON body is forwarded as the string it is */
      }
      logLine(`SSE ${name}`);
      if (name === "sessions-frame") noteFrame(payload);
      emit(name, payload);
    });
  }
}

/** What a transport-supplied event stream reports into. */
export interface LiveEventSink {
  /** One event, under the same name and payload `/events` would carry. */
  event(name: string, payload: unknown): void;
  /** Subscription live: the sessions poll drops to its slow cadence. */
  up(): void;
  /** Subscription lost: the sessions poll goes back to every tick. */
  down(why: string): void;
}

/** An `/events` stand-in for a transport that cannot carry SSE (the relay). */
export interface LiveEventStream {
  start(sink: LiveEventSink): void;
}

/** Feed a transport stream's events into the app bus, as `/events` would. */
function startCustomStream(stream: LiveEventStream) {
  const forwarded = new Set(FORWARDED_SSE_EVENTS);
  stream.start({
    event(name, payload) {
      if (!forwarded.has(name)) return;
      if (name === "sessions-frame") noteFrame(payload);
      emit(name, payload);
    },
    up() {
      customStreamUp = true;
      logLine("live stream up — sessions poll slowed to a safety net");
    },
    down(why) {
      customStreamUp = false;
      logLine(`live stream down (${why}) — polling every tick`);
    },
  });
}

/**
 * `eventStream: false` skips `/events` entirely — for transports that cannot
 * carry a long-lived stream (the relay tunnel answers one request with one
 * reply). The board then rides the sessions poll from its first tick and cards
 * the decision reconcile poll, instead of retrying an EventSource that can
 * never open.
 *
 * A `LiveEventStream` replaces `/events` with the transport's own push (the
 * relay socket). The poll runs every tick only while that stream is down.
 */
export function installLiveProxy(opts: { eventStream?: boolean | LiveEventStream } = {}) {
  if (document.body) installLogNode();
  else window.addEventListener("DOMContentLoaded", installLogNode);
  logLine(`live proxy armed → ${LIVE_BASE}`);
  const custom = typeof opts.eventStream === "object" ? opts.eventStream : null;
  pollOnly = opts.eventStream === false || custom != null;
  startSessionsPoll();
  if (custom) startCustomStream(custom);
  else if (pollOnly) logLine("SSE disabled for this transport — polling only");
  else startEventStream();
  (window as unknown as Record<string, unknown>).__liveProxyReport = liveProxyReport;
}
