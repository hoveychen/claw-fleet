//! Single source of truth for the HTTP route paths of the `fleet serve`
//! router (`hooks_server::serve`).
//!
//! The router, the auth tiering (`hooks_server::auth`) and the HTTP-level
//! tests all reference the SAME constant, so renaming a path is a single
//! edit that either updates every reference or fails to compile. Paths
//! carrying query params (`?path=…`) or path segments
//! (`/sources/<name>/account`) store only the constant prefix; callers append
//! the query/segment as before.

pub const A2UI_RENDER_PENDING: &str = "/a2ui-render/pending";
pub const A2UI_RENDER_RESPOND: &str = "/a2ui-render/respond";
pub const ANALYZE: &str = "/analyze";
pub const APPLY_ELICITATION_HOOK: &str = "/apply_elicitation_hook";
pub const APPLY_GUARD_HOOK: &str = "/apply_guard_hook";
pub const RECONCILE_CODEX_GUIDANCE: &str = "/reconcile_codex_guidance";
pub const APPLY_INTERACTION_MODE: &str = "/apply_interaction_mode";
pub const APPLY_MODEL_GUIDANCE: &str = "/apply_model_guidance";
pub const APPLY_SESSION_TITLE_GUIDANCE: &str = "/apply_session_title_guidance";
pub const APPLY_PLAN_APPROVAL_HOOK: &str = "/apply_plan_approval_hook";
pub const APPLY_PRD_MODE: &str = "/apply_prd_mode";
pub const APPLY_RECENT_SESSIONS: &str = "/apply_recent_sessions";
pub const APPLY_NOTES_HINT: &str = "/apply_notes_hint";
pub const APPLY_LESSONS: &str = "/apply_lessons";
pub const APPLY_WIKI_GUIDANCE: &str = "/apply_wiki_guidance";
/// Artifact store (the output/deliverables page). `ARTIFACT_BLOB` is the only route here that
/// answers bytes rather than JSON, and the only one in this file that honours
/// a `Range` request header — a deliverable can be a video, and a viewer that
/// cannot seek has to buffer the whole thing first.
pub const ARTIFACTS: &str = "/artifacts";
pub const ARTIFACT: &str = "/artifact";
pub const ARTIFACT_ADD: &str = "/artifact_add";
pub const ARTIFACT_BLOB: &str = "/artifact_blob";
pub const ARTIFACT_DELETE: &str = "/artifact_delete";
pub const ARTIFACT_UPDATE: &str = "/artifact_update";
pub const ARTIFACT_USAGE: &str = "/artifact_usage";
/// The user's own folders. Separate records from the artifacts because an
/// empty folder has no artifact to hang off — see `artifacts::Folder`.
pub const ARTIFACT_ROLLBACK: &str = "/artifact_rollback";
pub const ARTIFACT_FOLDERS: &str = "/artifact_folders";
/// A folder packed as a zip. `ARTIFACT_FOLDER_ZIP` answers the bytes (streamed
/// — a folder of renders is exactly the case it exists for); the `_PLAN` twin
/// answers what it would contain, so the UI can name the file and refuse an
/// empty folder without downloading anything.
pub const ARTIFACT_FOLDER_ZIP: &str = "/artifact_folder_zip";
pub const ARTIFACT_FOLDER_ZIP_PLAN: &str = "/artifact_folder_zip_plan";
pub const ARTIFACT_FOLDER_CREATE: &str = "/artifact_folder_create";
pub const ARTIFACT_FOLDER_DELETE: &str = "/artifact_folder_delete";
pub const ARTIFACT_FOLDER_RENAME: &str = "/artifact_folder_rename";
/// Public share links for one artifact (see `crate::artifact_share`). These
/// three manage links and are admin-only — deliberately NOT on [`is_public`]'s
/// scoped whitelist. `/artifact_shares?id=` lists a given artifact's active
/// links; create takes `{artifactId, expiry}` and refuses a missing expiry.
pub const ARTIFACT_SHARES: &str = "/artifact_shares";
pub const ARTIFACT_SHARE_CREATE: &str = "/artifact_share_create";
pub const ARTIFACT_SHARE_REVOKE: &str = "/artifact_share_revoke";
pub const AUDIT: &str = "/audit";
/// The three host-settings pairs the Settings panel reads and writes: GET
/// returns the current config, POST saves it and answers with the stored value.
///
/// They exist for the **browser build**, which has no host of its own — a tab
/// served by `fleet webui` has to reach these settings over HTTP or show a
/// toggle that saves nowhere. The desktop reads the local files directly:
/// these three govern the machine the desktop runs on (its injector lock, its
/// decision-panel hooks, its resume scheduler).
pub const AUTO_RESUME_CONFIG: &str = "/auto_resume_config";
/// The plan reviver's on/off switch (`plan_revive::PlanReviveConfig`), same
/// GET/POST shape as the three above.
pub const PLAN_REVIVE_CONFIG: &str = "/plan_revive_config";
/// The remaining automatic-continuation switches
/// (`resume_triggers::ResumeTriggersConfig`), same GET/POST shape.
pub const RESUME_TRIGGERS_CONFIG: &str = "/resume_triggers_config";
pub const DECISION_PANEL_CONFIG: &str = "/decision_panel_config";
pub const AUDIT_CHECK_UPDATE: &str = "/audit/check-update";
pub const AUDIT_PATTERN_INFO: &str = "/audit/pattern-info";
pub const AUDIT_RULES: &str = "/audit/rules";
pub const AUDIT_RULES_DELETE: &str = "/audit/rules/delete";
pub const AUDIT_RULES_SAVE: &str = "/audit/rules/save";
pub const AUDIT_RULES_SUGGEST: &str = "/audit/rules/suggest";
pub const AUDIT_RULES_TOGGLE: &str = "/audit/rules/toggle";
pub const BROWSE_DIR: &str = "/browse_dir";
/// List directories on an rca executor host over ssh (GET `?target=&path=`).
/// The sibling of [`BROWSE_DIR`] one machine further out: `BROWSE_DIR` lists
/// the backend host's own disk, this lists a host the backend can ssh into.
pub const REMOTE_BROWSE_DIR: &str = "/remote_browse_dir";
/// Probe one rca executor host: ssh reachable, rca installed, `serve --stdio`
/// supported (GET `?target=`).
pub const REMOTE_HOST_HEALTH: &str = "/remote_host_health";
/// Create one directory on an rca executor host (POST `{target, path, name}`).
/// The sibling of [`CREATE_DIR`] one ssh hop out — a picker that can only walk
/// an existing tree has no answer on a freshly provisioned host.
pub const REMOTE_CREATE_DIR: &str = "/remote_create_dir";
/// Create one directory under a browsed path (POST `{path, name}`). The picker
/// is useless on a host whose tree is empty — a fresh cloud container has
/// nothing under `$HOME` to select.
pub const CREATE_DIR: &str = "/create_dir";
/// Directories the user explicitly added to the workspace browser page: list / add / remove.
/// These widen the explorer's `known_workspaces` beyond session-derived paths,
/// so registration is a deliberate server-side act rather than a per-read flag.
pub const BROWSE_PATHS: &str = "/browse_paths";
pub const BROWSE_PATHS_ADD: &str = "/browse_paths/add";
pub const BROWSE_PATHS_REMOVE: &str = "/browse_paths/remove";
pub const CHAT_WORKSPACE: &str = "/chat_workspace";
/// Fleet Cloud lean: consolidated per-container (== per-customer) token usage.
pub const CLOUD_USAGE: &str = "/cloud_usage";
pub const CLAUDE_BINARY_OVERRIDE: &str = "/claude_binary_override";
pub const DAILY_REPORT: &str = "/daily_report";
pub const DAILY_REPORT_ATTENTION: &str = "/daily_report/attention";
pub const DAILY_REPORT_APPEND_LESSON: &str = "/daily_report/append_lesson";
pub const DAILY_REPORT_GENERATE: &str = "/daily_report/generate";
pub const DAILY_REPORT_LESSONS: &str = "/daily_report/lessons";
pub const DAILY_REPORT_STATS: &str = "/daily_report_stats";
pub const TASK_REVIEWS: &str = "/task_reviews";
/// Managed lessons store (`~/.claude/fleet-lessons.md`): list + remove.
pub const MANAGED_LESSONS: &str = "/managed_lessons";
pub const MANAGED_LESSON_REMOVE: &str = "/managed_lessons/remove";
pub const DECISION_ASSET: &str = "/decision_asset";
/// Every outstanding decision card, all six channels in one payload — the
/// browser build's reconciliation poll. The per-channel `/…/pending` routes
/// stay for callers that want a single channel; this one exists so the page can
/// re-check "what is still waiting" on a timer without paying seven round trips
/// each time.
pub const DECISIONS_PENDING: &str = "/decisions/pending";
/// Images a Codex session generated (`?session=<thread id>`), JSON list.
pub const SESSION_IMAGES: &str = "/session_images";
/// Bytes of one of them (`?session=<thread id>&name=<file>`).
pub const SESSION_IMAGE: &str = "/session_image";
pub const ENQUEUE_MESSAGE: &str = "/enqueue_message";
pub const CANCEL_PENDING_MESSAGE: &str = "/cancel_pending_message";
pub const ELICITATION_PENDING: &str = "/elicitation/pending";
pub const ELICITATION_RESPOND: &str = "/elicitation/respond";
pub const ELICITATION_UPLOAD: &str = "/elicitation/upload";
pub const EXPLORER_DIR: &str = "/explorer_dir";
pub const EXPLORER_FILE: &str = "/explorer_file";
/// Read one absolute path outside every workspace (a path clicked in agent
/// prose). Admin-only, like `EXPLORER_FILE` — it carries no workspace gate.
pub const EXPLORER_EXTERNAL_FILE: &str = "/explorer_external_file";
/// List the top level of one absolute folder outside every workspace (a
/// `reviewDocs` `dir`). Admin-only, same reach as `EXPLORER_EXTERNAL_FILE`.
pub const EXPLORER_EXTERNAL_DIR: &str = "/explorer_external_dir";
/// Resolve a path as an agent wrote it into one that exists, trying each
/// reading in turn. Admin-only: it reports existence for paths outside any
/// workspace, which is the same widening `EXPLORER_EXTERNAL_FILE` carries.
pub const EXPLORER_RESOLVE: &str = "/explorer_resolve";
pub const EXPLORER_ROOTS: &str = "/explorer_roots";
/// Locate a file by the tail of its path, for when the literal path an agent
/// named does not exist. Same workspace gate as `EXPLORER_DIR`.
pub const EXPLORER_FIND: &str = "/explorer_find";
/// Find files and directories in a project by name (the Files page's search
/// box). Same workspace gate as `EXPLORER_DIR`.
pub const EXPLORER_SEARCH: &str = "/explorer_search";
/// Whole file as base64 + mime (PDF / Office previews). Same workspace gate
/// as `EXPLORER_FILE`; refuses files over 30 MiB.
pub const EXPLORER_BYTES: &str = "/explorer_bytes";
pub const FILE_SIZE: &str = "/file_size";
/// The bundled Fleet SKILL.md, verbatim.
///
/// A static asset rather than a Backend capability: the desktop compiles the
/// same text in via `include_str!` and has never needed to ask anyone for it.
/// It exists so the *browser* build can hand the file to the user — a tab holds
/// neither the constant nor a path to save it to.
pub const FLEET_SKILL: &str = "/fleet_skill";
pub const FLEET_ASK_PENDING: &str = "/fleet-ask/pending";
pub const FLEET_ASK_RESPOND: &str = "/fleet-ask/respond";
pub const FLEET_LLM_USAGE_DAILY: &str = "/fleet_llm_usage/daily";
pub const GIT_CLONE: &str = "/git_clone";
/// Start a clone as a streaming proc and return its record — the caller then
/// tails it through the ordinary `/proc_output` polling.
pub const GIT_CLONE_STREAM: &str = "/git_clone_stream";
pub const GIT_PULL: &str = "/git_pull";
pub const GIT_PUSH: &str = "/git_push";
pub const GIT_STATUS: &str = "/git_status";
pub const GUARD_ALLOW_RULES: &str = "/guard/allow-rules";
pub const GUARD_ALLOW_RULES_REMOVE: &str = "/guard/allow-rules/remove";
pub const GUARD_ANALYZE: &str = "/guard/analyze";
pub const GUARD_PENDING: &str = "/guard/pending";
pub const GUARD_RESPOND: &str = "/guard/respond";
pub const HANDOFF_CHAIN: &str = "/handoff_chain";
/// Start `fleet harness install <source>` as a streaming proc and return its
/// record — the caller tails it through `/proc_output`, same shape as
/// [`GIT_CLONE_STREAM`]. The typed outcome rides the last output line.
pub const HARNESS_INSTALL: &str = "/harness_install";
/// Same, for `fleet harness update <source>`.
pub const HARNESS_UPDATE: &str = "/harness_update";
/// Same, for `fleet harness install-node` (dsh's npm prerequisite).
pub const HARNESS_INSTALL_NODE: &str = "/harness_install_node";
pub const HARNESS_STATUSES: &str = "/harness_statuses";
pub const HEALTH: &str = "/health";
pub const HOOKS_PLAN: &str = "/hooks_plan";
pub const INTERACTION_DIAGNOSTICS: &str = "/interaction_diagnostics";
pub const INTERRUPT: &str = "/interrupt";
pub const INTERRUPT_AGENT_SESSION: &str = "/interrupt_agent_session";
/// 资料 (Library): the per-project folder schema and the merged wiki +
/// artifact tree (`crate::library`). `LIBRARY_TREE` takes an optional
/// `?workspace=`, and `&outline=1[&recent=N]` for the folders, their counts and
/// the newest few items of each; `LIBRARY_FOLDER_ITEMS`
/// (`?workspace=&folder=`) is one folder's items with summaries. The rest are
/// POSTs with a JSON body.
pub const LIBRARY_TREE: &str = "/library_tree";
pub const LIBRARY_FOLDER_ITEMS: &str = "/library_folder_items";
pub const LIBRARY_FOLDER_CREATE: &str = "/library_folder_create";
pub const LIBRARY_FOLDER_DESCRIBE: &str = "/library_folder_describe";
pub const LIBRARY_FOLDER_ACCEPT: &str = "/library_folder_accept";
pub const LIBRARY_FOLDER_DELETE: &str = "/library_folder_delete";
pub const LIBRARY_FOLDER_RENAME: &str = "/library_folder_rename";
pub const LIBRARY_MOVE: &str = "/library_move";
/// A folder, a selection or a whole project packed as a zip of its docs and
/// artifacts (`crate::library_export`):
/// `?workspace_path=&scope=folder|items|project&folder=&items=<k1>,<k2>&unfiled_label=&filename=`,
/// `items` being `doc:<slug>` / `artifact:<id>` keys. Answers the archive bytes.
pub const LIBRARY_EXPORT: &str = "/library_export";
/// Full-text search over both stores (`crate::library_index`):
/// `?q=&workspace=&kind=doc|artifact&limit=` → ranked `LibraryHit`s.
pub const LIBRARY_SEARCH: &str = "/library_search";
/// 资料 uploads (`crate::library_ingest`). A browser upload is
/// `LIBRARY_INGEST_CREATE` `{workspace_path}` → one `LIBRARY_INGEST_UPLOAD`
/// per file (`?batch=&path=`, raw body) → `LIBRARY_INGEST_START` `{batch_id}`.
/// `LIBRARY_INGEST_BATCHES` (`?workspace=`) lists summaries,
/// `LIBRARY_INGEST_BATCH` (`?id=`) one batch with its items; undo / move /
/// dismiss are POSTs with `{batch_id, item_id?, folder?}`.
pub const LIBRARY_INGEST_CREATE: &str = "/library_ingest_create";
pub const LIBRARY_INGEST_UPLOAD: &str = "/library_ingest_upload";
pub const LIBRARY_INGEST_START: &str = "/library_ingest_start";
pub const LIBRARY_INGEST_BATCHES: &str = "/library_ingest_batches";
pub const LIBRARY_INGEST_BATCH: &str = "/library_ingest_batch";
pub const LIBRARY_INGEST_UNDO: &str = "/library_ingest_undo";
pub const LIBRARY_INGEST_MOVE: &str = "/library_ingest_move";
pub const LIBRARY_INGEST_DISMISS: &str = "/library_ingest_dismiss";
/// The one-time summary backfill (`crate::library_summary`): GET status
/// (due count, estimated cost, the run record), POST start / stop.
pub const LIBRARY_BACKFILL_STATUS: &str = "/library_backfill_status";
pub const LIBRARY_BACKFILL_START: &str = "/library_backfill_start";
pub const LIBRARY_BACKFILL_STOP: &str = "/library_backfill_stop";
/// Re-filing a project's unfiled items (`crate::library_ingest::refile`):
/// GET plan `?workspace=` (counts and estimated cost), POST start
/// `{workspace_path, force?}` → the batch, reviewed like an upload's.
pub const LIBRARY_REFILE_PLAN: &str = "/library_refile_plan";
pub const LIBRARY_REFILE_START: &str = "/library_refile_start";
pub const LIST_CLAUDE_BINARIES: &str = "/list_claude_binaries";
pub const LIVE_THINKING: &str = "/live_thinking";
pub const LLM_CONFIG: &str = "/llm/config";
pub const LLM_PROVIDERS: &str = "/llm/providers";
pub const MEMORIES: &str = "/memories";
pub const MEMORY_CONTENT: &str = "/memory_content";
pub const MEMORY_HISTORY: &str = "/memory_history";
pub const LOOPS: &str = "/loops";
pub const SCHEDULES: &str = "/schedules";
pub const LOOP_CANCEL: &str = "/loop_cancel";
pub const SCHEDULE_CANCEL: &str = "/schedule_cancel";
pub const SCHEDULE_UPDATE: &str = "/schedule_update";
pub const LOOP_UPDATE: &str = "/loop_update";
pub const ROUTINES: &str = "/routines";
pub const PROJECTS: &str = "/projects";
pub const PROJECTS_ARCHIVE: &str = "/projects/archive";
pub const MESSAGES: &str = "/messages";
pub const TOOL_RESULT: &str = "/tool-result";
pub const MOBILE_RELAY_CONFIG: &str = "/mobile-relay/config";
pub const MOBILE_RELAY_QR: &str = "/mobile-relay/qr";
pub const MOBILE_RELAY_PAIRING_URL: &str = "/mobile-relay/pairing-url";
pub const MOBILE_RELAY_ROTATE: &str = "/mobile-relay/rotate";
pub const MOBILE_RELAY_STATUS: &str = "/mobile-relay/status";
/// The phone's whole data surface over plain HTTP: `POST {method, params}` onto
/// [`crate::mobile_relay::serve_request`], answering `{ok, data}` / `{ok, error}`.
///
/// One route rather than 48 because the dispatcher already *is* the contract —
/// mapping each method to its own path would fork it, and the two copies would
/// drift the moment a method is added on one side only.
///
/// Deliberately not `/mobile-relay/…`: nothing here involves the relay. It
/// exists so the browser build (`fleet webui`) can serve the mobile UI
/// same-origin with no relay connection, pairing secret or WebSocket at all.
pub const MOBILE_RPC: &str = "/mobile_rpc";
pub const PERMISSION_GRANTS: &str = "/permission-grants";
pub const PERMISSION_GRANTS_REMOVE: &str = "/permission-grants/remove";
pub const PERMISSION_PROMPT_PENDING: &str = "/permission-prompt/pending";
pub const PERMISSION_PROMPT_RESPOND: &str = "/permission-prompt/respond";
pub const PLAN_APPROVAL_PENDING: &str = "/plan-approval/pending";
pub const PLAN_APPROVAL_RESPOND: &str = "/plan-approval/respond";
pub const PLAN_FOREST: &str = "/plan_forest";
pub const PLUGINS: &str = "/plugins";
pub const PLUGINS_INSTALL: &str = "/plugins/install";
pub const PLUGINS_MARKETPLACES: &str = "/plugins/marketplaces";
pub const PLUGINS_MARKETPLACES_ADD: &str = "/plugins/marketplaces/add";
pub const PLUGINS_MARKETPLACES_REMOVE: &str = "/plugins/marketplaces/remove";
pub const PLUGINS_SET_ENABLED: &str = "/plugins/set_enabled";
pub const PLUGINS_UNINSTALL: &str = "/plugins/uninstall";
pub const PROC_CLEAR: &str = "/proc_clear";
/// One proc/job record by id, without its output (the job card's status poll).
pub const PROC_GET: &str = "/proc_get";
pub const PROC_INPUT: &str = "/proc_input";
pub const PROC_KILL: &str = "/proc_kill";
pub const PROC_OUTPUT: &str = "/proc_output";
pub const PROC_RESIZE: &str = "/proc_resize";
pub const PROC_RUN: &str = "/proc_run";
pub const PROCS: &str = "/procs";
/// The machine-global resource queue (`resource_queue`): the table, and the
/// hand adjustments the resource panel makes. Every write answers with the
/// table as it stands afterwards.
pub const RESOURCES: &str = "/resources";
pub const RESOURCES_MOVE: &str = "/resources/move";
pub const RESOURCES_CANCEL: &str = "/resources/cancel";
pub const RESOURCES_CAPACITY: &str = "/resources/capacity";
pub const RESOURCES_KICK: &str = "/resources/kick";
pub const RESOURCES_REMOVE: &str = "/resources/remove";
/// `POST /resources/history` `{resource?, requestId?, beforeMs?, limit?}` — the
/// queue's event log, newest first (`resource_queue::history`).
pub const RESOURCES_HISTORY: &str = "/resources/history";
/// `GET /host_features` — which optional surfaces this host exposes
/// ([`crate::feature_flags::HostFeatures`]). Read once at boot by the browser
/// build so its nav matches what this backend will allow, rather than offering
/// a terminal page whose first spawn is refused.
pub const HOST_FEATURES: &str = "/host_features";
/// `GET /host_identity` — what this host is called and its platform
/// ([`crate::host_identity::HostIdentity`]). Display-only: the phone (and the
/// same-origin browser build) uses it to give the paired device a recognizable name,
/// instead of "Device 1", "Device 2".
pub const HOST_IDENTITY: &str = "/host_identity";
/// The ssh host book (`remote_host::SshHost`): list / upsert / remove.
///
/// On the backend host, not this desktop. The book is spawn-time state —
/// `remote_workspace::transport` resolves a workspace's `hostId` through it
/// when the session launches — and sessions launch on the backend host, so
/// that is whose book governs and whose book the settings page must edit.
pub const SSH_HOSTS: &str = "/ssh_hosts";
pub const SSH_HOSTS_UPSERT: &str = "/ssh_hosts/upsert";
pub const SSH_HOSTS_REMOVE: &str = "/ssh_hosts/remove";
/// Remote-workspace registry (rca): list / upsert / remove.
pub const REMOTE_WORKSPACES: &str = "/remote_workspaces";
pub const REMOTE_WORKSPACES_UPSERT: &str = "/remote_workspaces/upsert";
pub const REMOTE_WORKSPACES_REMOVE: &str = "/remote_workspaces/remove";
pub const REMOVE_ELICITATION_HOOK: &str = "/remove_elicitation_hook";
pub const REMOVE_GUARD_HOOK: &str = "/remove_guard_hook";
pub const REMOVE_INTERACTION_MODE: &str = "/remove_interaction_mode";
pub const REMOVE_MODEL_GUIDANCE: &str = "/remove_model_guidance";
pub const REMOVE_SESSION_TITLE_GUIDANCE: &str = "/remove_session_title_guidance";
pub const REMOVE_PLAN_APPROVAL_HOOK: &str = "/remove_plan_approval_hook";
pub const REMOVE_PRD_MODE: &str = "/remove_prd_mode";
pub const REMOVE_RECENT_SESSIONS: &str = "/remove_recent_sessions";
pub const REMOVE_NOTES_HINT: &str = "/remove_notes_hint";
pub const REMOVE_LESSONS: &str = "/remove_lessons";
pub const REMOVE_WIKI_GUIDANCE: &str = "/remove_wiki_guidance";
pub const RESUME_SESSION: &str = "/resume_session";
pub const SCRATCHPAD_DIR: &str = "/scratchpad_dir";
pub const SCRATCHPAD_FILE: &str = "/scratchpad_file";
pub const SEARCH: &str = "/search";
pub const SESSION_DECISIONS: &str = "/session_decisions";
pub const SESSION_EXPLAIN: &str = "/session_explain";
pub const SESSION_EXPLAIN_DISMISS: &str = "/session_explain_dismiss";
pub const SESSION_EXPLAINS: &str = "/session_explains";
pub const SESSION_MARK: &str = "/session_mark";
pub const SESSION_NOTE: &str = "/session_note";
pub const SESSION_NOTES: &str = "/session_notes";
pub const SESSION_NOTES_SEARCH: &str = "/session_notes_search";
pub const SESSION_TITLE: &str = "/session_title";
pub const SESSIONS: &str = "/sessions";
/// The session list as a full `SessionsFrame` under the seq the SSE
/// `sessions-frame` deltas build on. What a client fetches on connect and
/// whenever a delta does not line up with the seq it holds.
pub const SESSIONS_SNAPSHOT: &str = "/sessions_snapshot";
pub const SET_SOURCE_ENABLED: &str = "/set_source_enabled";
pub const SETUP_STATUS: &str = "/setup-status";
pub const SKILL_CONTENT: &str = "/skill_content";
pub const SKILL_DELETE: &str = "/skill_delete";
pub const SKILL_FILES: &str = "/skill_files";
pub const SKILL_HISTORY: &str = "/skill_history";
pub const SKILL_SYNC: &str = "/skill_sync";
pub const SKILL_AUTOSYNC: &str = "/skill_autosync";
pub const SKILLS: &str = "/skills";
pub const SOURCES_CLAUDE_ACCOUNT: &str = "/sources/claude/account";
pub const SOURCES_CONFIG: &str = "/sources_config";
pub const SPAWN_SESSION: &str = "/spawn_session";
pub const STOP: &str = "/stop";
/// A coordinator's sub-tasks classified for recovery
/// (`subtask_recovery::descendants_of`), and the batch resume behind the task
/// page's "recover interrupted sub-tasks" action. Both POST a JSON body.
pub const SUBTASKS_RECOVERY: &str = "/subtasks/recovery";
pub const SUBTASKS_RESUME: &str = "/subtasks/resume";
pub const TAIL: &str = "/tail";
pub const TASK_PLANS: &str = "/task_plans";
/// The task profile (type + goal) of the task a session belongs to: read, and
/// the boss's rewrite. Both POST a JSON body (`task_profile::TaskProfileQuery`
/// / `SetTaskProfileRequest`).
pub const TASK_PROFILE_GET: &str = "/task_profile/get";
pub const TASK_PROFILE_SET: &str = "/task_profile/set";
pub const TASKS_ACCEPT: &str = "/tasks/accept";
pub const TASKS_REOPEN: &str = "/tasks/reopen";
pub const TEST_DECISION_END_TO_END: &str = "/test_decision_end_to_end";
pub const TEST_DECISION_VIA_CLAUDE_CLI: &str = "/test_decision_via_claude_cli";
pub const TODAY_USAGE: &str = "/today_usage";
pub const TODAY_USAGE_BREAKDOWN: &str = "/today_usage_breakdown";
pub const USAGE_RANGE_BREAKDOWN: &str = "/usage_range_breakdown";
pub const TOKEN_BREAKDOWN: &str = "/token_breakdown";
pub const CODEX_TOKEN_BREAKDOWN: &str = "/codex_token_breakdown";
pub const DSH_TOKEN_BREAKDOWN: &str = "/dsh_token_breakdown";
pub const DSH_SESSION_COST: &str = "/dsh_session_cost";
pub const DSH_MODELS: &str = "/dsh_models";
pub const MODEL_CATALOG: &str = "/model_catalog";
pub const USAGE_HISTORY: &str = "/usage_history";
pub const CODEX_USAGE_HISTORY: &str = "/codex_usage_history";
pub const CODEX_PROFILES: &str = "/codex_profiles";
pub const USAGE_SUMMARIES: &str = "/usage_summaries";
pub const USER_ATTACHMENT: &str = "/user_attachment";
pub const WIKI_DELETE: &str = "/wiki_delete";
pub const WIKI_DELETE_FOLDER: &str = "/wiki_delete_folder";
pub const WIKI_DOC: &str = "/wiki_doc";
pub const WIKI_DOCS: &str = "/wiki_docs";
pub const WIKI_EXPORT: &str = "/wiki_export";
pub const WIKI_FILE: &str = "/wiki_file";
pub const WIKI_MOVE: &str = "/wiki_move";
pub const WIKI_MOVE_FOLDER: &str = "/wiki_move_folder";
pub const WIKI_PUBLISH_TEXT: &str = "/wiki_publish_text";
pub const WIKI_SEARCH: &str = "/wiki_search";
pub const WORKFLOW_TREES: &str = "/workflow_trees";

/// Prefix arm: `/sources/<name>/account|usage` is matched by prefix on the
/// server and built with `format!` on the client.
pub const SOURCES_PREFIX: &str = "/sources/";

/// Prefix arm: `/wiki_asset/<slug>/<version>/<relpath…>`, the browser build's
/// stand-in for the desktop's `fleet-wiki://` custom protocol (unknown to a
/// plain tab, where Chromium blocks the navigation and the iframe paints
/// nothing). Deliberately a path and not [`WIKI_FILE`]'s query form: a
/// published `index.html` reaches its bundle through relative refs, and the
/// browser resolves those against the URL's directory — collapsing the doc
/// into one query-bearing segment would send `assets/style.css` elsewhere.
/// The slug's own `/` travels percent-encoded so the tail still splits into
/// exactly slug / version / rel, matching the desktop protocol handler.
pub const WIKI_ASSET_PREFIX: &str = "/wiki_asset/";

/// Prefix arm: `/decision_asset/<id>/<qidx>/<relpath…>`, the browser build's
/// stand-in for `fleet-decision://`. Same reasoning as [`WIKI_ASSET_PREFIX`] —
/// the served `index.html` reaches the question's images through relative refs
/// (`<img src="chart.png">`, the documented `fleet__ask` `images` contract),
/// which [`DECISION_ASSET`]'s query form cannot support. Neither the card id
/// nor `q<idx>` may hold a separator, so unlike a wiki slug nothing here needs
/// percent-encoding to stay in one segment.
pub const DECISION_ASSET_PREFIX: &str = "/decision_asset/";

/// Prefix arm: `/share/<token>` — one artifact's bytes behind a public share
/// link. No login: the unguessable token in the path is the capability (see
/// [`is_tokenless`] and `crate::artifact_share`).
pub const SHARE_PREFIX: &str = "/share/";

/// Paths `auth::authorize` admits with no bearer token at all, because the
/// path itself carries an unguessable capability and the URL is meant to be
/// opened in a plain browser that has no token to send.
///
/// - [`SHARE_PREFIX`] — the token is 32 random bytes; the handler 404s every
///   unknown, revoked or expired one alike and serves HTML/SVG under
///   `Content-Security-Policy: sandbox` so a shared page cannot script the
///   origin it is served from.
/// - [`DECISION_ASSET_PREFIX`] — the card id is a per-question UUID, opened by
///   an ACP client's browser for a URL-mode elicitation (see `is_public`). The
///   handler (`mcp_ipc::read_decision_asset`) rejects `/`, `\` and `..` in the
///   id segments and canonicalizes the relative path under the card's own
///   directory in `~/.fleet/decision-assets`.
///
/// This is the single source of truth for tokenless access; widening it is a
/// security decision, not a routing one.
pub fn is_tokenless(path: &str) -> bool {
    path.starts_with(SHARE_PREFIX) || path.starts_with(DECISION_ASSET_PREFIX)
}

/// Routes with side effects whose dispatch arm does not check the method
/// itself. The router answers anything but `POST` on these with 405 before
/// dispatch (`hooks_server::serve`).
///
/// Why: `hooks_server::origin_guard` refuses cross-site *non-GET* requests, so
/// a route that acts on GET could still be fired by a no-cors `<img>`/`fetch`
/// from any page in the same browser — a scripted `/share/` page included —
/// against a no-auth `fleet webui`. `/stop?pid=` killing a process is the
/// example that motivated this.
///
/// Routes that split on the method themselves (GET reads, POST writes — the
/// settings config pairs, `/llm/config`, `/claude_binary_override`,
/// `/skill_sync`, `/session_explain`, `/mobile-relay/config`) are not listed;
/// neither are arms already guarded with `if method == Post` in the router.
pub const POST_ONLY: &[&str] = &[
    // Process control.
    INTERRUPT,
    INTERRUPT_AGENT_SESSION,
    STOP,
    TEST_DECISION_END_TO_END,
    TEST_DECISION_VIA_CLAUDE_CLI,
    // Scheduling and projects.
    ROUTINES,
    LOOP_CANCEL,
    SCHEDULE_CANCEL,
    SCHEDULE_UPDATE,
    LOOP_UPDATE,
    PROJECTS_ARCHIVE,
    // Host config, hooks and injected guidance.
    SET_SOURCE_ENABLED,
    APPLY_GUARD_HOOK,
    REMOVE_GUARD_HOOK,
    APPLY_ELICITATION_HOOK,
    REMOVE_ELICITATION_HOOK,
    APPLY_PLAN_APPROVAL_HOOK,
    REMOVE_PLAN_APPROVAL_HOOK,
    APPLY_INTERACTION_MODE,
    REMOVE_INTERACTION_MODE,
    APPLY_WIKI_GUIDANCE,
    REMOVE_WIKI_GUIDANCE,
    APPLY_MODEL_GUIDANCE,
    REMOVE_MODEL_GUIDANCE,
    APPLY_SESSION_TITLE_GUIDANCE,
    REMOVE_SESSION_TITLE_GUIDANCE,
    APPLY_PRD_MODE,
    REMOVE_PRD_MODE,
    APPLY_RECENT_SESSIONS,
    REMOVE_RECENT_SESSIONS,
    APPLY_NOTES_HINT,
    REMOVE_NOTES_HINT,
    APPLY_LESSONS,
    REMOVE_LESSONS,
    RECONCILE_CODEX_GUIDANCE,
    // Answering decision cards, and their grants.
    GUARD_RESPOND,
    ELICITATION_RESPOND,
    FLEET_ASK_RESPOND,
    PLAN_APPROVAL_RESPOND,
    PERMISSION_PROMPT_RESPOND,
    A2UI_RENDER_RESPOND,
    ELICITATION_UPLOAD,
    PERMISSION_GRANTS_REMOVE,
    GUARD_ALLOW_RULES_REMOVE,
    // Task and session state.
    TASKS_ACCEPT,
    TASKS_REOPEN,
    TASK_PROFILE_SET,
    SUBTASKS_RESUME,
    SESSION_MARK,
    SESSION_TITLE,
    SESSION_EXPLAIN_DISMISS,
    // Audit rules.
    AUDIT_CHECK_UPDATE,
    AUDIT_RULES_TOGGLE,
    AUDIT_RULES_SAVE,
    AUDIT_RULES_DELETE,
    // Report generation (writes the report store) and lessons.
    DAILY_REPORT_GENERATE,
    DAILY_REPORT_LESSONS,
    DAILY_REPORT_APPEND_LESSON,
    MANAGED_LESSON_REMOVE,
    // Paid LLM calls on the host's key.
    ANALYZE,
    GUARD_ANALYZE,
    AUDIT_RULES_SUGGEST,
];

/// Whether `path` is in [`POST_ONLY`].
pub fn requires_post(path: &str) -> bool {
    POST_ONLY.contains(&path)
}

/// Public API surface exposed to per-customer **scoped** tokens in the Fleet
/// Cloud deployment (one customer per container).
///
/// A scoped token reaches four things and nothing else:
///
/// - [`HEALTH`], the container check.
/// - [`ACP`] — the Agent Client Protocol surface. Not a path on this HTTP
///   server (ACP listens on its own port; see [`crate::acp::ws`]), but routed
///   through the same `authorize` decision so the socket does not grow a second
///   auth scheme.
/// - `/v1/files/*` — uploads and artifacts. ACP carries files inline and has no
///   REST file API, so this exists to give `resource_link` something to point
///   at and to take uploads too large for a JSON-RPC frame.
/// - [`DECISION_ASSET_PREFIX`] — the rendered preview behind a URL-mode
///   elicitation.
///
/// Everything else — internal routes, settings, guidance injectors, command
/// exec, filesystem browse, source and credential surfaces — needs the full
/// **admin** token, which bypasses this whitelist entirely.
///
/// The confinement properties that motivated the original collapse still hold,
/// and now hold on the ACP side too:
///
/// - No route takes a client-supplied workspace path. ACP's `session/new`
///   *does* carry a `cwd`, and the agent rejects any value that is not the
///   server-bound [`crate::hooks_server::public_files::public_workspace`] —
///   honouring it would be exactly the hole this whitelist exists to close.
/// - Nothing leaks raw `SessionInfo`. `session/list` projects to ACP's own
///   `SessionInfo` (id, cwd, title, updatedAt) with no `pid` or `jsonlPath`,
///   and filters to the bound workspace.
pub fn is_public(path: &str) -> bool {
    path == HEALTH
        || path == ACP
        || path.starts_with("/v1/")
        // A card carrying `html`/`images` goes out as a URL-mode elicitation
        // pointing at the existing `/decision_asset/` handler — ACP has no way
        // to put HTML in a form. The card id in the path is a per-question
        // UUID, so the URL is an unguessable capability: a client's browser can
        // open it without a bearer token riding in the query string, where it
        // would land in history and proxy logs — which only works because the
        // prefix is also in `is_tokenless`. The handler already confines
        // itself to `~/.fleet/decision-assets`.
        || path.starts_with(DECISION_ASSET_PREFIX)
}

/// The Agent Client Protocol surface.
///
/// Not a path on this HTTP server: ACP listens on its own port (see
/// [`crate::acp::ws`] for why it cannot share tiny_http's). It appears here so
/// an ACP connection's token goes through the same [`is_public`] /
/// `auth::authorize` decision as every HTTP route, rather than growing a second
/// auth scheme to keep in sync. The confinement argument is the same: the
/// workspace is bound server-side and the connection speaks only ACP methods,
/// so there is no route through it to command exec, settings or credentials.
pub const ACP: &str = "/acp";
