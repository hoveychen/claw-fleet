//! Everything Fleet adds to a Claude Code session it starts, handed over as
//! launch arguments instead of written into the user's global config.
//!
//! Fleet used to govern Claude Code by editing `~/.claude/settings.json`
//! (hooks, `permissions.allow`, `model`, attribution), `~/.claude.json`
//! (`mcpServers.fleet`) and `~/.claude/CLAUDE.md` (guidance `@import`s). That
//! changed every `claude` on the machine, including the ones the user opens by
//! hand. This module builds the same control plane per launch:
//!
//! - `--settings <file>` — Fleet's hooks, the permission allow rules, and
//!   commit attribution off. Claude Code merges these with the user's own
//!   settings (hooks from both fire; deny beats allow across layers).
//! - `--mcp-config <file>` — the `fleet` MCP server, under the same server
//!   name so tool ids stay `mcp__fleet__fleet__*`.
//! - `--permission-prompt-tool` — only alongside the MCP config it names.
//! - `--append-system-prompt-file <file>` — the enabled guidance and lessons.
//! - `--model <m>` — Fleet's default model, unless the caller named one.
//!
//! Measured on Claude Code 2.1.284: hooks, permissions and MCP servers are read
//! per process, so every spawn *and* every resume has to pass them. The system
//! prompt is the opposite — it is frozen into the transcript when the session
//! is created, survives a `--resume` that omits the flag, and is ignored when
//! only a resume supplies it. So guidance reaches the sessions Fleet creates,
//! for their whole life, and a guidance edit reaches only sessions created
//! after it.
//!
//! Which features are on comes from [`crate::control_plane_prefs`].
//!
//! **Only what the global config does not already provide.** Until the one-shot
//! migration strips Fleet's old global writes, a host still carries them, and
//! handing the same hook or guidance over a second time would make it fire
//! twice (two `prd-context` injections per prompt, the whole guidance twice in
//! the system prompt). So each piece is skipped while its global counterpart is
//! in place — [`GlobalCarriers`] — and the launch arguments take over as the
//! migration removes them.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::control_plane_prefs::{is_enabled, Feature};
use crate::task_profile::TaskType;

const LAUNCH_DIR: &str = "claude-launch";
const SETTINGS_FILE: &str = "settings.json";
const MCP_FILE: &str = "mcp.json";
const SYSTEM_PROMPT_FILE: &str = "system-prompt.md";
const CONFIG_FILE: &str = "claude-launch.json";

fn fleet_dir() -> Option<PathBuf> {
    crate::session::get_fleet_dir()
}

fn launch_dir() -> Option<PathBuf> {
    fleet_dir().map(|d| d.join(LAUNCH_DIR))
}

fn config_path() -> Option<PathBuf> {
    fleet_dir().map(|d| d.join(CONFIG_FILE))
}

// ── Config: default model, guidance title/locale ─────────────────────────────

/// `~/.fleet/claude-launch.json`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeLaunchConfig {
    /// Model a Fleet session runs on when the caller names none. Replaces the
    /// `model` key Fleet used to write into the global settings.json.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// What the guidance calls the user, as last reconciled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_title: Option<String>,
    /// Guidance locale, as last reconciled. `None` = never reconciled here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
}

pub fn load_config() -> ClaudeLaunchConfig {
    config_path()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_config(cfg: &ClaudeLaunchConfig) -> Result<(), String> {
    let path = config_path().ok_or("cannot determine fleet dir")?;
    let json = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    write_if_changed(&path, &json)
}

/// Fleet's default Claude model: the recorded one, else `$FLEET_CLAUDE_MODEL`
/// (what `fleet bootstrap` and the cloud container are configured with).
pub fn default_model() -> Option<String> {
    load_config()
        .default_model
        .or_else(|| std::env::var("FLEET_CLAUDE_MODEL").ok())
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
}

/// Record Fleet's default Claude model. A blank value is a no-op, which leaves
/// sessions on the CLI's own default.
pub fn set_default_model(model: &str) -> Result<(), String> {
    let model = model.trim();
    if model.is_empty() {
        return Ok(());
    }
    let mut cfg = load_config();
    cfg.default_model = Some(model.to_string());
    save_config(&cfg)
}

// ── What the user's global config already carries ────────────────────────────

/// Which Fleet pieces the user's global Claude config still provides — Fleet
/// wrote them there before per-launch injection existed.
#[derive(Debug, Clone, Default)]
pub(crate) struct GlobalCarriers {
    /// `settings.json` hooks and `CLAUDE.md` guidance imports, per feature.
    plan: crate::hooks::HookSetupPlan,
    /// `mcpServers.fleet` in `~/.claude.json`, with a launchable command.
    mcp: bool,
    /// The lessons `@import` in `~/.claude/CLAUDE.md`.
    lessons: bool,
}

impl GlobalCarriers {
    pub(crate) fn probe() -> Self {
        Self {
            plan: crate::hooks::global_hook_setup(),
            mcp: crate::mcp_injector::fleet_server_registered(),
            lessons: crate::lessons_store::import_installed(),
        }
    }

    fn has(&self, feature: Feature) -> bool {
        crate::control_plane::is_installed(feature, &self.plan)
    }

    /// On for Fleet sessions and not already delivered globally.
    fn wants(&self, feature: Feature) -> bool {
        is_enabled(feature) && !self.has(feature)
    }
}

// ── Guidance ─────────────────────────────────────────────────────────────────

/// Render the guidance concepts `include` admits, in the order the old
/// CLAUDE.md imports used. Deterministic for a given input, which is what keeps
/// a fork's system prompt identical to its parent's (a fork is rendered for
/// its parent's role, see [`launch_session_id`]).
///
/// A sub-task gets the sub-task block in place of the interaction block: it
/// talks to its coordinator, never to the user, so the card rules are noise.
/// A sub-task of a typed task also gets that type's sub-task layer
/// (`subtask_layer`, see [`Shape::subtask_layer`]) right after it.
fn render_guidance_sections_with(
    user_title: &str,
    locale: &str,
    subtask: bool,
    subtask_layer: Option<TaskType>,
    include: impl Fn(Feature) -> bool,
) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    if include(Feature::InteractionMode) {
        parts.push(if subtask {
            crate::interaction_mode::render_subtask_guidance(user_title, locale)
        } else {
            crate::interaction_mode::render_guidance(user_title, locale)
        });
    }
    if let Some(t) = subtask_layer.filter(|_| subtask) {
        parts.extend(crate::task_workflow_guidance::render_block(
            t,
            crate::task_workflow_guidance::Role::Subtask,
            user_title,
            locale,
        ));
    }
    if include(Feature::PrdDiscipline) {
        parts.push(crate::prd_discipline::render_guidance(user_title, locale));
    }
    if include(Feature::WikiGuidance) {
        parts.push(crate::wiki_guidance::render_guidance(locale));
    }
    if include(Feature::ModelGuidance) {
        parts.push(crate::model_guidance::render_guidance(locale));
    }
    if include(Feature::SessionTitleGuidance) {
        parts.push(crate::session_title_guidance::render_guidance(
            user_title, locale,
        ));
    }
    parts
        .into_iter()
        .map(|p| p.trim_end().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

fn render_guidance_with(
    user_title: &str,
    locale: &str,
    subtask: bool,
    subtask_layer: Option<TaskType>,
    include: impl Fn(Feature) -> bool,
) -> String {
    join_sections(render_guidance_sections_with(
        user_title,
        locale,
        subtask,
        subtask_layer,
        include,
    ))
}

fn join_sections(parts: Vec<String>) -> String {
    parts
        .iter()
        .map(|p| p.trim_end())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Record the title and locale the guidance is rendered with. Called wherever
/// the codex/dsh carriers are reconciled — after a concept toggle and on
/// startup — since those are the callers that know them. Which concepts are on
/// is read from prefs at each launch, so a toggle needs no call here.
pub fn reconcile_guidance(user_title: &str, locale: &str) -> Result<(), String> {
    let mut cfg = load_config();
    cfg.user_title = Some(user_title.to_string());
    cfg.locale = Some(locale.to_string());
    save_config(&cfg)
}

/// Whether [`reconcile_guidance`] has ever run on this host.
pub fn guidance_rendered() -> bool {
    load_config().locale.is_some()
}

/// The `(user title, locale)` Fleet's guidance is rendered with, as last
/// reconciled. When no reconcile has run on this host yet (a `fleet serve`
/// nobody configured), the defaults — so a session starts with guidance rather
/// than none.
pub fn guidance_voice() -> (String, String) {
    let cfg = load_config();
    (
        cfg.user_title.unwrap_or_default(),
        cfg.locale.unwrap_or_else(|| "en".to_string()),
    )
}

/// The text handed to `--append-system-prompt-file`: lessons, then the
/// concept guidance. `None` when there is nothing to add.
fn system_prompt_text(
    global: &GlobalCarriers,
    subtask: bool,
    subtask_layer: Option<TaskType>,
) -> Option<String> {
    let lessons = if global.lessons || !is_enabled(Feature::Lessons) {
        String::new()
    } else {
        crate::lessons_store::managed_file_content().unwrap_or_default()
    };
    let (title, locale) = guidance_voice();
    let guidance =
        render_guidance_with(&title, &locale, subtask, subtask_layer, |f| global.wants(f));
    let text = join_sections(vec![lessons, guidance]);
    (!text.is_empty()).then_some(text)
}

/// The guidance sections Fleet hands a non-Claude harness that has no carrier
/// of its own yet (agy's `SessionStart` hook): lessons, then each enabled
/// concept in [`crate::control_plane_prefs`] as its own section so callers can
/// emit separate steps instead of tripping per-message truncation limits.
pub fn render_harness_guidance_sections() -> Vec<String> {
    let mut sections: Vec<String> = Vec::new();
    if is_enabled(Feature::Lessons) {
        if let Some(lessons) = crate::lessons_store::managed_file_content() {
            let trimmed = lessons.trim_end();
            if !trimmed.is_empty() {
                sections.push(trimmed.to_string());
            }
        }
    }
    let (title, locale) = guidance_voice();
    sections.extend(render_guidance_sections_with(
        &title,
        &locale,
        false,
        None,
        is_enabled,
    ));
    sections
}

/// The guidance Fleet hands a non-Claude harness that has no carrier of its
/// own yet (agy's `SessionStart` hook): lessons, then every concept switched on
/// in [`crate::control_plane_prefs`]. The text is the Claude rendering — agy's
/// tool names differ, so this is a first cut, not a tuned agy edition.
pub fn render_harness_guidance() -> Option<String> {
    let text = join_sections(render_harness_guidance_sections());
    (!text.is_empty()).then_some(text)
}

/// An incognito session's system prompt: the incognito block first, then only
/// the guidance that points at nothing outside this session — the card rules
/// (or the sub-task rules), the model sheet and the title rule. Lessons, PRD
/// discipline and the wiki guidance are left out: they are distilled from, or
/// steer the agent towards, the user's other sessions and stored knowledge.
/// `chat` keeps only the incognito block (the chat brief is its doctrine).
fn incognito_system_prompt_text(subtask: bool, chat: bool) -> String {
    let (title, locale) = guidance_voice();
    let kept = render_guidance_with(&title, &locale, subtask, None, |f| {
        !chat
            && matches!(
                f,
                Feature::InteractionMode | Feature::ModelGuidance | Feature::SessionTitleGuidance
            )
            && is_enabled(f)
    });
    join_sections(vec![crate::incognito::render_guidance(&title, &locale), kept])
}

// ── Settings / MCP files ─────────────────────────────────────────────────────

/// The `--settings` document. `fleet_bin` is `None` when no fleet binary
/// resolves, in which case only the settings that need no binary are kept.
fn settings_value(fleet_bin: Option<&str>, global: &GlobalCarriers, incognito: bool) -> Value {
    let mut v = json!({
        "permissions": { "allow": crate::permissions_injector::INJECT_RULES },
        // Both spellings. Measured against Claude Code 2.1.263 on 2026-09-10:
        // `attribution.commitTrailers: false` alone does not reach the
        // system-prompt assembly — a fresh session still got `End git commit
        // messages with: Co-Authored-By: …` — while `includeCoAuthoredBy:
        // false` did. They do not conflict, so write both until upstream wires
        // the new key up.
        "includeCoAuthoredBy": false,
        "attribution": { "commitTrailers": false, "sessionUrl": false },
    });
    if incognito {
        return incognito_settings(v, fleet_bin);
    }
    if let Some(bin) = fleet_bin {
        // A sub-task's per-turn role line rides the prd-context hook. With that
        // hook switched off (and not installed globally either), keep the hook
        // for the role line alone — the interaction rules point at that line.
        let role_only = is_enabled(Feature::InteractionMode)
            && !is_enabled(Feature::PrdContextHook)
            && !global.has(Feature::PrdContextHook);
        // The notes-hint hook is carried whether or not its summary is
        // switched on: the same firing records the session's messaging token
        // (`live_inject`), which every session needs. With `NotesHint` off the
        // command records the token and prints nothing.
        v["hooks"] = crate::hooks::launch_hooks(bin, !global.plan.already_installed, role_only, |f| {
            if f == Feature::NotesHint {
                !global.has(f)
            } else {
                global.wants(f)
            }
        });
    }
    v
}

/// Paths an incognito session's file tools are denied by Claude Code's own
/// permission layer — a backstop for `fleet incognito-guard` that needs no
/// fleet binary. `~/.fleet` is not listed: the session's own config dir lives
/// under it (tool-result spill files are read from there), and only the hook
/// can tell that dir apart from the rest.
const INCOGNITO_DENY_PATHS: [&str; 5] = [
    "~/.claude/**",
    "~/.claude.json",
    "~/.codex/**",
    "~/.dsh/**",
    "~/Library/Keychains/**",
];

/// The incognito `--settings`: no global carriers apply (the session's config
/// dir is empty), so every kept hook is handed over here. Dropped: the
/// recent-sessions block, plan re-injection and its context-pressure companion
/// (which points at handoff). The notes-hint hook stays because it records the
/// messaging token; under [`crate::incognito::ENV`] it prints nothing, and the
/// prd-context hook prints only a sub-task's role line.
fn incognito_settings(mut v: Value, fleet_bin: Option<&str>) -> Value {
    let mut deny = Vec::new();
    for tool in ["Read", "Edit"] {
        for p in INCOGNITO_DENY_PATHS {
            deny.push(json!(format!("{tool}({p})")));
        }
    }
    v["permissions"]["deny"] = Value::Array(deny);
    if let Some(bin) = fleet_bin {
        let role_only = is_enabled(Feature::InteractionMode);
        let mut hooks = crate::hooks::launch_hooks(bin, false, role_only, |f| match f {
            Feature::PrdContextHook | Feature::RecentSessions => false,
            Feature::NotesHint => true,
            other => is_enabled(other),
        });
        if let Some(m) = hooks.as_object_mut() {
            // The event log goes through `fleet hook-event`, which strips an
            // incognito payload down to the fields the scanner reads.
            for (event, group) in crate::hooks::incognito_event_hooks(bin) {
                if let Some(groups) = m.entry(event).or_insert_with(|| json!([])).as_array_mut() {
                    groups.insert(0, group);
                }
            }
            if let Some(Value::Array(groups)) = m.get_mut("PreToolUse") {
                groups.insert(0, crate::hooks::incognito_guard_group(bin));
            }
        }
        v["hooks"] = hooks;
    }
    v
}

/// The `--mcp-config` content: the user's forwarded servers (see
/// [`Shape::user_mcp`]) plus Fleet's own server when `fleet_bin` is given.
fn mcp_value(fleet_bin: Option<&str>, user_mcp: &serde_json::Map<String, Value>) -> Value {
    let mut servers = user_mcp.clone();
    if let Some(bin) = fleet_bin {
        servers.insert(
            crate::mcp_injector::FLEET_SERVER_KEY.to_string(),
            crate::mcp_injector::build_fleet_entry(bin),
        );
    }
    json!({ "mcpServers": servers })
}

/// Keep a launch file owner-only: a forwarded MCP server entry can carry the
/// same tokens (`env`, `headers`) `~/.claude.json` keeps to its owner.
fn restrict_to_owner(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
            crate::log_debug(&format!("claude_launch: chmod {}: {e}", path.display()));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Write `content` to `path` unless it already holds exactly that. Atomic, so
/// a concurrently starting `claude` never reads a half-written file.
fn write_if_changed(path: &Path, content: &str) -> Result<(), String> {
    if fs::read_to_string(path).is_ok_and(|old| old == content) {
        return Ok(());
    }
    let parent = path.parent().ok_or("path has no parent")?;
    fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    crate::atomic_json::write_atomic(path, content.as_bytes())
        .map_err(|e| format!("write {}: {e}", path.display()))
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter()
        .any(|a| a == flag || a.starts_with(&format!("{flag}=")))
}

/// Whether `args` names a `--setting-sources` list without the user layer —
/// the chat workspace's launch does. Such a session loads none of the user's
/// global settings, CLAUDE.md or MCP servers on its own; the launch hands the
/// user-scope MCP servers back over (see [`Shape::user_mcp`]).
fn excludes_user_settings(args: &[String]) -> bool {
    args.iter().enumerate().any(|(i, a)| {
        let list = if a == "--setting-sources" {
            args.get(i + 1).map(String::as_str)
        } else {
            a.strip_prefix("--setting-sources=")
        };
        list.is_some_and(|l| !l.split(',').any(|s| s.trim() == "user"))
    })
}

/// How one launch is shaped, beyond the argv the caller built.
struct Shape {
    global: GlobalCarriers,
    /// Hand over guidance and lessons. Off for the chat workspace, whose own
    /// `CLAUDE.md` brief is the whole of its doctrine.
    system_prompt: bool,
    /// Prefix on the launch file names. A launch that excludes the user layer
    /// gets different contents (every hook, not only the ones the global
    /// config lacks), and two launches starting at once must not overwrite
    /// each other's file between write and read. A sub-task's system prompt
    /// differs from its coordinator's, so it gets its own prefix for the same
    /// reason.
    file_prefix: String,
    /// The session is a sub-task (see [`launch_subtask_parent`]): sub-task
    /// guidance, and the native `AskUserQuestion` disallowed.
    subtask: bool,
    /// The type of the task a sub-task belongs to, when that type has a
    /// sub-task layer for its system prompt (see [`subtask_layer_for`]). A
    /// main conversation's type is settled mid-session, after its system
    /// prompt froze, so only a sub-task — whose task is typed before it is
    /// spawned — carries one; the main conversation gets its layer per turn.
    subtask_layer: Option<TaskType>,
    /// The session is incognito ([`crate::incognito`]): its own settings,
    /// system prompt and launch files, and no global carriers.
    incognito: bool,
    /// The chat workspace's launch.
    chat: bool,
    /// User-scope MCP servers from `~/.claude.json` to pass in the launch's
    /// `--mcp-config`. Filled only for a launch that excludes the user layer:
    /// `--setting-sources` without `user` is there to keep the global
    /// `CLAUDE.md` out, and dropping the user's MCP servers with it was a side
    /// effect nobody wanted. Empty for incognito, which carries nothing global,
    /// and for a normal launch, which loads them itself.
    user_mcp: serde_json::Map<String, Value>,
}

/// The session id a launch argv runs as, for picking its role. `--resume`
/// comes first: a fork carries both its parent's `--resume` and its own
/// `--session-id`, and must be rendered for the parent's role so its system
/// prompt — and with it the prompt cache — matches the parent's.
fn launch_session_id(args: &[String]) -> Option<&str> {
    let value_of = |flag: &str| {
        args.iter().enumerate().find_map(|(i, a)| {
            if a == flag {
                args.get(i + 1).map(String::as_str)
            } else {
                a.strip_prefix(flag).and_then(|v| v.strip_prefix('='))
            }
        })
    };
    value_of("--resume")
        .or_else(|| value_of("-r"))
        .or_else(|| value_of("--session-id"))
        .filter(|s| !s.trim().is_empty())
}

/// The task a sub-task's launch belongs to; `None` when the launch is not a
/// sub-task's. Works at first launch because the spawn path records the
/// sub-task edge under a pre-assigned id before launching
/// (`agent_source::spawn_session`), and for a relay successor because the
/// chain link is recorded before its spawn.
fn launch_subtask_parent(args: &[String]) -> Option<String> {
    launch_session_id(args).and_then(crate::task_roles_guidance::subtask_parent)
}

/// The sub-task layer a sub-task of `task_id` gets in its system prompt. Only
/// research has one so far; a dev task's sub-task layer stays per-turn until
/// the dev layer is split out (design `design/task-type-harness` v2 §5).
fn subtask_layer_for(task_id: &str) -> Option<TaskType> {
    crate::task_profile::read(task_id)
        .map(|p| p.task_type)
        .filter(|t| *t == TaskType::Research)
}

/// The arguments that make a `claude` launch in `workspace_path` a Fleet
/// session. `existing` is the argv the caller already built — including the
/// chat workspace's `--setting-sources`; flags it sets itself (`--model`,
/// `--permission-prompt-tool`) are not added twice.
///
/// Every spawn and resume must pass these: hooks, permissions and MCP servers
/// are read per process.
///
/// Best-effort: a file that cannot be written drops that one flag and is
/// logged, rather than failing the spawn — a session without Fleet's hooks is
/// degraded, a session that never starts is lost.
pub fn fleet_launch_args_for(existing: &[String], workspace_path: &str) -> Vec<String> {
    if let Some(args) = delegate_to_newer_binary(existing, workspace_path) {
        return args;
    }
    fleet_launch_args_local(existing, workspace_path)
}

/// Set on the delegated child so it never delegates again.
const DELEGATED_ENV: &str = "FLEET_LAUNCH_ARGS_DELEGATED";

/// Render the launch through the `fleet` binary on disk when it is newer than
/// this process. The launch files are shared by every Fleet process, and a
/// long-lived one that outlived an upgrade (a watch/loop timer, a handoff
/// relay, an old session's MCP server) would otherwise rewrite them from its
/// own stale compiled-in rules. Seen 2026-10-20: a watch timer armed before
/// the upgrade resumed its session with a permission allow list that predated
/// `fleet__task`, while the MCP server — started from the new binary —
/// advertised the tool, so every call raised a permission card.
fn delegate_to_newer_binary(existing: &[String], workspace_path: &str) -> Option<Vec<String>> {
    if std::env::var_os(DELEGATED_ENV).is_some() {
        return None;
    }
    let bin = crate::fleet_cli::resolve_fleet_binary()?;
    let started = crate::session::process_start_time(std::process::id())?;
    delegate_if_newer(&bin, started, existing, workspace_path)
}

fn delegate_if_newer(
    bin: &Path,
    started_secs: u64,
    existing: &[String],
    workspace_path: &str,
) -> Option<Vec<String>> {
    let modified = fs::metadata(bin)
        .and_then(|m| m.modified())
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    if modified <= started_secs {
        return None;
    }
    let out = crate::process_util::command(bin)
        .arg("launch-args")
        .arg("--workspace")
        .arg(workspace_path)
        .arg("--")
        .args(existing)
        .env(DELEGATED_ENV, "1")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    match out {
        Ok(o) if o.status.success() => match serde_json::from_slice::<Vec<String>>(&o.stdout) {
            Ok(args) => Some(args),
            Err(e) => {
                crate::log_debug(&format!("claude_launch: delegated launch-args output unreadable: {e}"));
                None
            }
        },
        Ok(o) => {
            crate::log_debug(&format!("claude_launch: delegated launch-args exited {}", o.status));
            None
        }
        Err(e) => {
            crate::log_debug(&format!("claude_launch: delegating launch-args failed: {e}"));
            None
        }
    }
}

/// [`fleet_launch_args_for`] rendered by this process's own build, never
/// delegated. The `fleet launch-args` command calls this.
pub fn fleet_launch_args_local(existing: &[String], workspace_path: &str) -> Vec<String> {
    let chat = crate::chat_workspace::is_chat_workspace(workspace_path);
    // Recognised from the argv's session id, so every launch of the session —
    // first spawn, resume, revive, fork — renders the same incognito files.
    let incognito = launch_session_id(existing).is_some_and(crate::incognito::is_incognito);
    let isolated = chat || excludes_user_settings(existing);
    let parent_task = (!chat).then(|| launch_subtask_parent(existing)).flatten();
    let subtask = parent_task.is_some();
    // The task-type ablation switches the layer off with the rest of the
    // workflow block.
    let subtask_layer = parent_task
        .as_deref()
        .and_then(subtask_layer_for)
        .filter(|_| !crate::task_workflow_guidance::flow_block_off(Path::new(workspace_path)))
        .filter(|_| !incognito);
    let shape = Shape {
        // The incognito config dir carries nothing global, whatever the
        // user's real one does.
        global: if isolated || incognito {
            GlobalCarriers::default()
        } else {
            GlobalCarriers::probe()
        },
        system_prompt: !chat || incognito,
        file_prefix: file_prefix(isolated, subtask, subtask_layer, incognito),
        subtask,
        subtask_layer,
        incognito,
        chat,
        user_mcp: if isolated && !incognito {
            crate::mcp_injector::user_mcp_servers()
        } else {
            Default::default()
        },
    };
    let fleet_bin = crate::hooks::resolve_fleet_binary();
    let mut out = launch_args_shaped(existing, fleet_bin.as_deref(), &shape);
    if let Some(name) = stable_agent_name(existing, workspace_path, crate::handoff::chain_root_of)
    {
        out.push("--name".to_string());
        out.push(name);
    }
    out
}

/// The `--name` a launch passes so the session keeps one peer-messaging
/// address (`ListAgents` / `SendMessage`) for its whole life.
///
/// Without it Claude Code derives a fresh `<cwd>-<xx>` name per *process*, so
/// every resume, auto-resume or revive renamed the session and messages
/// addressed to the old name went nowhere. The name comes from the relay
/// chain's first session, so a successor inherits its predecessor's name;
/// Claude Code tolerates two live holders of one name during the brief
/// handoff overlap.
///
/// `None` for a fork (`--fork-session`: it carries its parent's `--resume`
/// and would take the parent's name while the parent is still live), for an
/// argv that names itself, and for a launch with no session id.
fn stable_agent_name(
    existing: &[String],
    workspace_path: &str,
    chain_root: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let has = |flag: &str| {
        existing
            .iter()
            .any(|a| a == flag || a.starts_with(&format!("{flag}=")))
    };
    if has("--fork-session") || has("--name") || has("-n") {
        return None;
    }
    let sid = launch_session_id(existing)?;
    let root = chain_root(sid).unwrap_or_else(|| sid.to_string());
    let suffix: String = root
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(4)
        .collect::<String>()
        .to_ascii_lowercase();
    if suffix.is_empty() {
        return None;
    }
    let base = Path::new(workspace_path.trim_end_matches(['/', '\\']))
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut slug = String::new();
    for c in base.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug: String = slug.chars().take(32).collect();
    let slug = slug.trim_end_matches('-');
    Some(if slug.is_empty() {
        format!("fleet-{suffix}")
    } else {
        format!("{slug}-{suffix}")
    })
}

/// One launch-file prefix per distinct file content, so two launches starting
/// at once never overwrite each other's file between write and read.
fn file_prefix(isolated: bool, subtask: bool, layer: Option<TaskType>, incognito: bool) -> String {
    let research = subtask && layer == Some(TaskType::Research);
    let mut prefix = String::new();
    for (on, part) in [
        (incognito, "incognito-"),
        (isolated, "isolated-"),
        (subtask, "subtask-"),
        (research, "research-"),
    ] {
        if on {
            prefix.push_str(part);
        }
    }
    prefix
}

#[cfg(test)]
fn launch_args_with(
    existing: &[String],
    fleet_bin: Option<&str>,
    global: &GlobalCarriers,
) -> Vec<String> {
    let shape = Shape {
        global: global.clone(),
        system_prompt: true,
        file_prefix: String::new(),
        subtask: false,
        subtask_layer: None,
        incognito: false,
        chat: false,
        user_mcp: Default::default(),
    };
    launch_args_shaped(existing, fleet_bin, &shape)
}

fn launch_args_shaped(existing: &[String], fleet_bin: Option<&str>, shape: &Shape) -> Vec<String> {
    let global = &shape.global;
    let mut out: Vec<String> = Vec::new();
    let Some(dir) = launch_dir() else {
        return out;
    };
    let mut emit = |flag: &str, file: &str, value: String| {
        let path = dir.join(format!("{}{file}", shape.file_prefix));
        match write_if_changed(&path, &value) {
            Ok(()) => {
                out.push(flag.to_string());
                out.push(path.to_string_lossy().into_owned());
                true
            }
            Err(e) => {
                crate::log_debug(&format!("claude_launch: dropping {flag}: {e}"));
                false
            }
        }
    };

    let settings =
        serde_json::to_string_pretty(&settings_value(fleet_bin, global, shape.incognito))
            .unwrap_or_default();
    emit("--settings", SETTINGS_FILE, settings);

    // A second server under the same `fleet` key would clash with the global one.
    let fleet_entry = fleet_bin.filter(|_| !global.mcp);
    let mcp_emitted = (fleet_entry.is_some() || !shape.user_mcp.is_empty()) && {
        let mcp = serde_json::to_string_pretty(&mcp_value(fleet_entry, &shape.user_mcp))
            .unwrap_or_default();
        emit("--mcp-config", MCP_FILE, mcp)
    };
    if mcp_emitted && !shape.user_mcp.is_empty() {
        restrict_to_owner(&dir.join(format!("{}{MCP_FILE}", shape.file_prefix)));
    }
    let mcp_ok = global.mcp || (fleet_entry.is_some() && mcp_emitted);

    let prompt = if shape.incognito {
        Some(incognito_system_prompt_text(shape.subtask, shape.chat))
    } else {
        shape
            .system_prompt
            .then(|| system_prompt_text(global, shape.subtask, shape.subtask_layer))
            .flatten()
    };
    if let Some(text) = prompt {
        emit("--append-system-prompt-file", SYSTEM_PROMPT_FILE, text);
    }

    // A sub-task reports to its coordinator, never to the user: take the
    // native asking tool away (the MCP server withholds its own card tools).
    if shape.subtask {
        out.push("--disallowedTools".to_string());
        out.push("AskUserQuestion".to_string());
    }

    // Naming a tool the CLI cannot resolve aborts it at startup, so this rides
    // on the MCP config actually having been handed over.
    if mcp_ok && !has_flag(existing, "--permission-prompt-tool") {
        out.push("--permission-prompt-tool".to_string());
        out.push(crate::session_launch::PERMISSION_PROMPT_TOOL.to_string());
    }

    if !has_flag(existing, "--model") {
        if let Some(model) = default_model() {
            out.push("--model".to_string());
            out.push(model);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Home {
        dir: PathBuf,
        _fleet: crate::paths::FleetHomeGuard,
    }

    impl Home {
        fn new(tag: &str) -> Self {
            let fleet = crate::paths::fleet_home_guard_with(|| {
                let dir = std::env::temp_dir().join(format!(
                    "fleet-claude-launch-{tag}-{}-{}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos()
                ));
                fs::create_dir_all(&dir).unwrap();
                dir
            });
            Self {
                dir: fleet.home().to_path_buf(),
                _fleet: fleet,
            }
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    const BIN: &str = "/opt/fleet/bin/fleet";

    /// A host whose global config carries nothing of Fleet's.
    fn none() -> GlobalCarriers {
        GlobalCarriers::default()
    }

    fn value_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.windows(2)
            .find(|w| w[0] == flag)
            .map(|w| w[1].as_str())
    }

    fn read_json(path: &str) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    fn subcommands(settings: &Value) -> String {
        settings["hooks"].to_string()
    }

    #[test]
    fn a_fresh_host_gets_every_hook_permission_and_mcp_server() {
        let _h = Home::new("fresh");
        let args = launch_args_with(&[], Some(BIN), &none());

        let settings = read_json(value_after(&args, "--settings").expect("--settings"));
        let hooks = subcommands(&settings);
        for sub in [
            "guard",
            "elicitation",
            "plan-approval",
            "prd-context",
            "notes-hint",
            "recent-sessions",
            "ctx-reminder",
            "wakeup-guard",
            "session idle",
            "session resume",
            ".fleet/hooks.jsonl",
        ] {
            assert!(hooks.contains(sub), "missing `{sub}` hook in {hooks}");
        }
        let allow = settings["permissions"]["allow"].as_array().unwrap();
        assert!(allow.iter().any(|r| r == "Bash(*)"));
        assert!(allow.iter().any(|r| r == "mcp__fleet__fleet__ask"));
        assert_eq!(settings["includeCoAuthoredBy"], json!(false));
        assert_eq!(settings["attribution"]["commitTrailers"], json!(false));

        let mcp = read_json(value_after(&args, "--mcp-config").expect("--mcp-config"));
        assert_eq!(mcp["mcpServers"]["fleet"]["command"], json!(BIN));
        assert_eq!(
            value_after(&args, "--permission-prompt-tool"),
            Some(crate::session_launch::PERMISSION_PROMPT_TOOL)
        );
    }

    #[test]
    fn a_disabled_feature_leaves_its_hooks_out() {
        let _h = Home::new("disabled");
        crate::control_plane_prefs::mark_disabled(Feature::GuardHook).unwrap();
        crate::control_plane_prefs::mark_disabled(Feature::IdleHooks).unwrap();

        let args = launch_args_with(&[], Some(BIN), &none());
        let hooks = subcommands(&read_json(value_after(&args, "--settings").unwrap()));
        assert!(!hooks.contains("\" guard;"), "guard must be off: {hooks}");
        assert!(!hooks.contains("session idle"), "idle must be off: {hooks}");
        assert!(hooks.contains("elicitation"), "others stay on: {hooks}");
    }

    #[test]
    fn plan_injection_off_keeps_the_prompt_hook_for_the_role_line() {
        let _h = Home::new("roleonly");
        crate::control_plane_prefs::mark_disabled(Feature::PrdContextHook).unwrap();

        let args = launch_args_with(&[], Some(BIN), &none());
        let settings = read_json(value_after(&args, "--settings").unwrap());
        let prompt_hooks = settings["hooks"]["UserPromptSubmit"].to_string();
        assert_eq!(prompt_hooks.matches("prd-context").count(), 1, "{prompt_hooks}");
        let hooks = subcommands(&settings);
        assert!(!hooks.contains("ctx-reminder"), "companions stay off: {hooks}");
        assert!(hooks.contains("notes-hint"), "token recording rides on notes-hint: {hooks}");

        crate::control_plane_prefs::mark_disabled(Feature::InteractionMode).unwrap();
        let args = launch_args_with(&[], Some(BIN), &none());
        let hooks = subcommands(&read_json(value_after(&args, "--settings").unwrap()));
        assert!(!hooks.contains("prd-context"), "no interaction rules, no role line: {hooks}");
    }

    #[test]
    fn notes_hint_hook_stays_on_for_token_recording_when_its_summary_is_off() {
        // The switch silences the summary inside `fleet notes-hint`; the hook
        // itself must stay, or the session's messaging token is never recorded.
        let _h = Home::new("notesoff");
        crate::control_plane_prefs::mark_disabled(Feature::NotesHint).unwrap();
        let args = launch_args_with(&[], Some(BIN), &none());
        let hooks = subcommands(&read_json(value_after(&args, "--settings").unwrap()));
        assert!(hooks.contains("notes-hint"), "hook must stay for the token: {hooks}");
        assert!(hooks.contains("prd-context"), "plan injection stays on: {hooks}");
        assert!(hooks.contains("recent-sessions"), "recent sessions stay on: {hooks}");
    }

    #[test]
    fn recent_sessions_switches_independently_of_plan_injection() {
        let _h = Home::new("recentoff");
        crate::control_plane_prefs::mark_disabled(Feature::RecentSessions).unwrap();
        let args = launch_args_with(&[], Some(BIN), &none());
        let hooks = subcommands(&read_json(value_after(&args, "--settings").unwrap()));
        assert!(!hooks.contains("recent-sessions"), "recent-sessions must be off: {hooks}");
        assert!(hooks.contains("prd-context"), "plan injection stays on: {hooks}");
        assert!(hooks.contains("notes-hint"), "notes hint stays on: {hooks}");

        crate::control_plane_prefs::mark_enabled(Feature::RecentSessions).unwrap();
        crate::control_plane_prefs::mark_disabled(Feature::PrdContextHook).unwrap();
        let args = launch_args_with(&[], Some(BIN), &none());
        let hooks = subcommands(&read_json(value_after(&args, "--settings").unwrap()));
        assert!(hooks.contains("recent-sessions"), "survives PRD-context off: {hooks}");
    }

    #[test]
    fn without_a_fleet_binary_no_mcp_or_prompt_tool_is_named() {
        // Naming an unresolvable permission-prompt tool aborts the CLI.
        let _h = Home::new("nobin");
        let args = launch_args_with(&[], None, &none());
        assert!(value_after(&args, "--mcp-config").is_none());
        assert!(value_after(&args, "--permission-prompt-tool").is_none());
        let settings = read_json(value_after(&args, "--settings").unwrap());
        assert!(settings.get("hooks").is_none());
        assert!(settings["permissions"]["allow"].is_array());
    }

    #[test]
    fn the_default_model_is_added_only_when_the_caller_named_none() {
        let _h = Home::new("model");
        assert!(value_after(&launch_args_with(&[], Some(BIN), &none()), "--model").is_none());

        set_default_model("opus[1m]").unwrap();
        let args = launch_args_with(&[], Some(BIN), &none());
        assert_eq!(value_after(&args, "--model"), Some("opus[1m]"));

        let explicit = vec!["--model".to_string(), "sonnet".to_string()];
        assert!(value_after(&launch_args_with(&explicit, Some(BIN), &none()), "--model").is_none());
    }

    #[test]
    fn a_caller_supplied_prompt_tool_is_not_duplicated() {
        let _h = Home::new("ppt");
        let existing = vec![
            "--permission-prompt-tool".to_string(),
            crate::session_launch::PERMISSION_PROMPT_TOOL.to_string(),
        ];
        let args = launch_args_with(&existing, Some(BIN), &none());
        assert!(!args.iter().any(|a| a == "--permission-prompt-tool"));
    }

    #[test]
    fn the_system_prompt_carries_enabled_guidance_only() {
        let _h = Home::new("guidance");
        crate::control_plane_prefs::mark_disabled(Feature::WikiGuidance).unwrap();
        reconcile_guidance("老板", "zh").unwrap();

        let args = launch_args_with(&[], Some(BIN), &none());
        let text =
            fs::read_to_string(value_after(&args, "--append-system-prompt-file").unwrap()).unwrap();
        let interaction = crate::interaction_mode::render_guidance("老板", "zh");
        let prd = crate::prd_discipline::render_guidance("老板", "zh");
        assert!(text.contains(interaction.trim_end()));
        assert!(text.contains(prd.trim_end()));
        assert!(text.find(interaction.trim_end()) < text.find(prd.trim_end()));
        assert!(!text.contains(crate::wiki_guidance::render_guidance("zh").trim_end()));
    }

    #[test]
    fn a_subtask_launch_gets_subtask_guidance_and_no_asking_tool() {
        let _h = Home::new("subtask");
        reconcile_guidance("老板", "zh").unwrap();
        let shape = Shape {
            global: none(),
            system_prompt: true,
            file_prefix: "subtask-".to_string(),
            subtask: true,
            subtask_layer: None,
            incognito: false,
            chat: false,
            user_mcp: Default::default(),
        };
        let args = launch_args_shaped(&[], Some(BIN), &shape);
        let path = value_after(&args, "--append-system-prompt-file").unwrap();
        assert!(path.ends_with(&format!("subtask-{SYSTEM_PROMPT_FILE}")), "{path}");
        let text = fs::read_to_string(path).unwrap();
        let sub = crate::interaction_mode::render_subtask_guidance("老板", "zh");
        assert!(text.contains(sub.trim_end()));
        assert!(!text.contains("fleet__ask` 可用时"), "card rules leaked into a sub-task");
        assert_eq!(value_after(&args, "--disallowedTools"), Some("AskUserQuestion"));

        // The coordinator keeps the card rules and its asking tool.
        let main = launch_args_with(&[], Some(BIN), &none());
        assert!(value_after(&main, "--disallowedTools").is_none());
    }

    #[test]
    fn an_incognito_launch_drops_history_injections_and_fences_its_tools() {
        let _h = Home::new("incognito");
        reconcile_guidance("老板", "zh").unwrap();
        let shape = Shape {
            // Even a host whose global config still carries Fleet's MCP entry:
            // the incognito config dir does not, so the server is passed here.
            global: none(),
            system_prompt: true,
            file_prefix: file_prefix(false, false, None, true),
            subtask: false,
            subtask_layer: None,
            incognito: true,
            chat: false,
            user_mcp: Default::default(),
        };
        let args = launch_args_shaped(&[], Some(BIN), &shape);

        let settings_path = value_after(&args, "--settings").unwrap();
        assert!(settings_path.ends_with("incognito-settings.json"), "{settings_path}");
        let settings = read_json(settings_path);
        let hooks = subcommands(&settings);
        for kept in ["incognito-guard", "\" guard;", "elicitation", "session idle", "notes-hint", "hook-event"] {
            assert!(hooks.contains(kept), "missing `{kept}` in {hooks}");
        }
        // The raw `cat >>` event log would carry full payloads; `hook-event`
        // strips them.
        for dropped in ["recent-sessions", "ctx-reminder", ".fleet/hooks.jsonl"] {
            assert!(!hooks.contains(dropped), "`{dropped}` must be off: {hooks}");
        }
        // prd-context only as the role-line hook.
        assert_eq!(settings["hooks"]["UserPromptSubmit"].to_string().matches("prd-context").count(), 1);
        let deny = settings["permissions"]["deny"].to_string();
        assert!(deny.contains("Read(~/.claude/**)"), "{deny}");

        assert!(value_after(&args, "--mcp-config").is_some());
        let text = fs::read_to_string(value_after(&args, "--append-system-prompt-file").unwrap()).unwrap();
        assert!(text.starts_with("# Fleet 隐身模式"), "{text}");
        assert!(text.contains(crate::interaction_mode::render_guidance("老板", "zh").trim_end()));
        assert!(!text.contains(crate::prd_discipline::render_guidance("老板", "zh").trim_end()));
        assert!(!text.contains(crate::wiki_guidance::render_guidance("zh").trim_end()));
    }

    #[test]
    fn an_incognito_session_is_recognised_from_its_argv() {
        let _h = Home::new("incognito-argv");
        crate::incognito::register_new("inc-1").unwrap();
        let argv = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for existing in [
            argv(&["-p", "x", "--session-id", "inc-1"]),
            argv(&["-p", "x", "--resume", "inc-1"]),
            argv(&["--resume", "inc-1", "--fork-session", "--session-id", "f"]),
        ] {
            let args = fleet_launch_args_local(&existing, "/tmp");
            let path = value_after(&args, "--settings").unwrap();
            assert!(path.ends_with("incognito-settings.json"), "{existing:?} → {path}");
        }
        let args = fleet_launch_args_local(&argv(&["--session-id", "plain"]), "/tmp");
        let path = value_after(&args, "--settings").unwrap();
        assert!(Path::new(path).file_name().unwrap() == "settings.json", "{path}");
    }

    #[test]
    fn a_research_subtask_gets_the_research_layer_in_its_own_file() {
        let _h = Home::new("research-sub");
        reconcile_guidance("老板", "zh").unwrap();
        let layer = Some(TaskType::Research);
        let shape = Shape {
            global: none(),
            system_prompt: true,
            file_prefix: file_prefix(false, true, layer, false),
            subtask: true,
            subtask_layer: layer,
            incognito: false,
            chat: false,
            user_mcp: Default::default(),
        };
        let args = launch_args_shaped(&[], Some(BIN), &shape);
        let path = value_after(&args, "--append-system-prompt-file").unwrap();
        assert!(
            path.ends_with(&format!("subtask-research-{SYSTEM_PROMPT_FILE}")),
            "{path}"
        );
        let text = fs::read_to_string(path).unwrap();
        if std::env::var_os("FLEET_PRINT_RESEARCH_INJECTION").is_some() {
            println!("=== {path} ===\n{text}");
        }
        let sub = crate::interaction_mode::render_subtask_guidance("老板", "zh");
        let research = crate::task_workflow_guidance::render_block(
            TaskType::Research,
            crate::task_workflow_guidance::Role::Subtask,
            "老板",
            "zh",
        )
        .unwrap();
        assert!(text.contains(research.trim_end()), "{text}");
        assert!(text.find(sub.trim_end()) < text.find(research.trim_end()));

        // A plain sub-task's file is a different one and carries no layer.
        let plain = Shape {
            global: none(),
            system_prompt: true,
            file_prefix: file_prefix(false, true, None, false),
            subtask: true,
            subtask_layer: None,
            incognito: false,
            chat: false,
            user_mcp: Default::default(),
        };
        let args = launch_args_shaped(&[], Some(BIN), &plain);
        let plain_path = value_after(&args, "--append-system-prompt-file").unwrap();
        assert_ne!(plain_path, path);
        assert!(!fs::read_to_string(plain_path).unwrap().contains(research.trim_end()));
    }

    #[test]
    fn every_launch_shape_writes_its_own_files() {
        let mut seen = std::collections::HashSet::new();
        for incognito in [false, true] {
            for isolated in [false, true] {
                for (subtask, layer) in [(false, None), (true, None), (true, Some(TaskType::Research))] {
                    assert!(
                        seen.insert(file_prefix(isolated, subtask, layer, incognito)),
                        "shared prefix for incognito={incognito} isolated={isolated} \
                         subtask={subtask} layer={layer:?}"
                    );
                }
            }
        }
        // A layer only means something on a sub-task.
        assert_eq!(file_prefix(false, false, Some(TaskType::Research), false), "");
    }

    #[test]
    fn only_a_research_task_gives_its_subtasks_a_layer() {
        let _h = Home::new("layer-type");
        for (t, want) in [
            (TaskType::Research, Some(TaskType::Research)),
            (TaskType::Dev, None),
            (TaskType::General, None),
        ] {
            let task = format!("task-{t:?}");
            crate::task_profile::set(
                &task,
                Some(t),
                None,
                None,
                crate::task_profile::ProfileSetter::Boss,
            )
            .unwrap();
            assert_eq!(subtask_layer_for(&task), want);
        }
        assert_eq!(subtask_layer_for("no-profile"), None);
    }

    #[test]
    fn the_agent_name_is_stable_across_launches_and_relays() {
        let argv = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let no_chain = |_: &str| None;
        let sid = "54E48744-b6d7-48ab-951b-13b94cec5621";
        let first = stable_agent_name(
            &argv(&["-p", "x", "--session-id", sid]),
            "/w/claude-fleet",
            no_chain,
        );
        let resumed = stable_agent_name(
            &argv(&["-p", "y", "--resume", sid]),
            "/w/claude-fleet/",
            no_chain,
        );
        assert_eq!(first.as_deref(), Some("claude-fleet-54e4"));
        assert_eq!(resumed, first, "a resume keeps the first launch's name");

        // A relay successor takes its chain root's name.
        let successor = stable_agent_name(
            &argv(&["--session-id", "ffff0000"]),
            "/w/claude-fleet",
            |s: &str| (s == "ffff0000").then(|| sid.to_string()),
        );
        assert_eq!(successor, first);

        // Odd workspace names still give a valid slug.
        assert_eq!(
            stable_agent_name(&argv(&["--resume", "abcd"]), "/w/My Proj_中文", no_chain)
                .as_deref(),
            Some("my-proj-abcd")
        );
        assert_eq!(
            stable_agent_name(&argv(&["--resume", "abcd"]), "/w/中文", no_chain).as_deref(),
            Some("fleet-abcd")
        );

        // A fork, a caller-chosen name, and a launch without an id get none.
        for skip in [
            argv(&["--resume", sid, "--fork-session", "--session-id", "f"]),
            argv(&["--resume", sid, "-n", "mine"]),
            argv(&["--resume", sid, "--name=mine"]),
            argv(&["-p", "x"]),
        ] {
            assert_eq!(
                stable_agent_name(&skip, "/w/claude-fleet", no_chain),
                None,
                "{skip:?}"
            );
        }
    }

    #[test]
    fn the_role_is_read_off_the_resumed_session_before_the_new_id() {
        let argv = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(launch_session_id(&argv(&["-p", "x", "--session-id", "new"])), Some("new"));
        // A fork renders for its origin, so the cached prefix matches.
        assert_eq!(
            launch_session_id(&argv(&["--resume", "origin", "--fork-session", "--session-id", "f"])),
            Some("origin")
        );
        assert_eq!(launch_session_id(&argv(&["--resume=abc"])), Some("abc"));
        assert_eq!(launch_session_id(&argv(&["-r", "abc"])), Some("abc"));
        assert_eq!(launch_session_id(&argv(&["-p", "x"])), None);
    }

    #[test]
    fn launch_files_are_byte_stable_across_launches() {
        // A fork reuses its parent's prompt cache only if the system prompt it
        // is handed is byte-identical; nothing here may vary per launch.
        let _h = Home::new("stable");
        reconcile_guidance("Boss", "en").unwrap();
        let first = launch_args_with(&[], Some(BIN), &none());
        let snap = |args: &[String]| -> Vec<String> {
            args.windows(2)
                .filter(|w| {
                    w[0].starts_with("--settings")
                        || w[0].starts_with("--mcp")
                        || w[0].starts_with("--append")
                })
                .map(|w| fs::read_to_string(&w[1]).unwrap())
                .collect()
        };
        let before = snap(&first);
        let second = launch_args_with(&[], Some(BIN), &none());
        assert_eq!(first, second);
        assert_eq!(before, snap(&second));
    }

    #[test]
    fn what_the_global_config_still_carries_is_not_handed_over_twice() {
        // Before the migration strips Fleet's old global writes, a second copy
        // would fire every hook twice and repeat the guidance.
        let _h = Home::new("global");
        reconcile_guidance("Boss", "en").unwrap();
        let global = GlobalCarriers {
            plan: crate::hooks::HookSetupPlan {
                already_installed: true,
                guard_installed: true,
                interaction_mode_installed: true,
                ..Default::default()
            },
            mcp: true,
            lessons: false,
        };
        let args = launch_args_with(&[], Some(BIN), &global);

        let hooks = subcommands(&read_json(value_after(&args, "--settings").unwrap()));
        assert!(!hooks.contains("\" guard;"), "global guard: {hooks}");
        assert!(
            !hooks.contains(".fleet/hooks.jsonl"),
            "global events: {hooks}"
        );
        assert!(
            hooks.contains("elicitation"),
            "missing globally → per launch"
        );

        assert!(
            value_after(&args, "--mcp-config").is_none(),
            "same-name clash"
        );
        assert!(
            value_after(&args, "--permission-prompt-tool").is_some(),
            "the global server still resolves the prompt tool"
        );

        let text =
            fs::read_to_string(value_after(&args, "--append-system-prompt-file").unwrap()).unwrap();
        assert!(!text.contains(crate::interaction_mode::render_guidance("Boss", "en").trim_end()));
        assert!(text.contains(crate::prd_discipline::render_guidance("Boss", "en").trim_end()));
    }

    #[test]
    fn setting_sources_without_user_exclude_the_user_layer() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(excludes_user_settings(&v(&[
            "--setting-sources",
            "project"
        ])));
        assert!(excludes_user_settings(&v(&[
            "--setting-sources=project,local"
        ])));
        assert!(!excludes_user_settings(&v(&[
            "--setting-sources",
            "user,project"
        ])));
        assert!(!excludes_user_settings(&v(&["-p", "hi"])));
    }

    #[test]
    fn the_chat_workspace_gets_every_hook_and_no_guidance_in_its_own_files() {
        // The chat launch excludes the user layer, so nothing global reaches
        // it — even on a host whose global config still carries Fleet's hooks.
        let h = Home::new("chat");
        reconcile_guidance("Boss", "en").unwrap();
        let chat = crate::chat_workspace::ensure_chat_workspace().unwrap();
        let existing = crate::chat_workspace::chat_session_args();
        let args = fleet_launch_args_for(&existing, &chat);

        let settings_path = value_after(&args, "--settings").expect("--settings");
        assert!(
            settings_path.ends_with("isolated-settings.json"),
            "must not share the regular launch file: {settings_path}"
        );
        assert!(Path::new(settings_path).starts_with(&h.dir));
        if crate::hooks::resolve_fleet_binary().is_some() {
            let hooks = subcommands(&read_json(settings_path));
            assert!(hooks.contains("prd-context"), "every hook: {hooks}");
            assert!(value_after(&args, "--mcp-config").is_some());
        }
        assert!(
            value_after(&args, "--append-system-prompt-file").is_none(),
            "the chat brief replaces the guidance"
        );
    }

    #[test]
    fn an_isolated_launch_hands_the_user_mcp_servers_over() {
        let _h = Home::new("user-mcp");
        let mut user_mcp = serde_json::Map::new();
        user_mcp.insert(
            "sharp-search".to_string(),
            json!({ "type": "stdio", "command": "/bin/sharp-search", "env": { "K": "secret" } }),
        );
        let shape = |global: GlobalCarriers, prefix: &str| Shape {
            global,
            system_prompt: false,
            file_prefix: prefix.to_string(),
            subtask: false,
            subtask_layer: None,
            incognito: false,
            chat: true,
            user_mcp: user_mcp.clone(),
        };

        // With Fleet's own server alongside.
        let args = launch_args_shaped(&[], Some(BIN), &shape(none(), "isolated-"));
        let path = value_after(&args, "--mcp-config").expect("--mcp-config");
        let servers = read_json(path)["mcpServers"].clone();
        assert_eq!(servers["sharp-search"]["command"], json!("/bin/sharp-search"));
        assert_eq!(servers["fleet"]["command"], json!(BIN));
        assert!(has_flag(&args, "--permission-prompt-tool"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "forwarded entries can carry tokens");
        }

        // No fleet binary: the user's servers still arrive, but no tool of
        // Fleet's is named.
        let args = launch_args_shaped(&[], None, &shape(none(), "isolated-nobin-"));
        let path = value_after(&args, "--mcp-config").expect("--mcp-config");
        let servers = read_json(path)["mcpServers"].clone();
        assert!(servers.get("fleet").is_none());
        assert!(servers.get("sharp-search").is_some());
        assert!(!has_flag(&args, "--permission-prompt-tool"));
    }

    #[test]
    fn nothing_enabled_and_no_lessons_passes_no_system_prompt() {
        let _h = Home::new("empty");
        for f in [
            Feature::InteractionMode,
            Feature::PrdDiscipline,
            Feature::WikiGuidance,
            Feature::ModelGuidance,
            Feature::SessionTitleGuidance,
        ] {
            crate::control_plane_prefs::mark_disabled(f).unwrap();
        }
        reconcile_guidance("Boss", "en").unwrap();
        let args = launch_args_with(&[], Some(BIN), &none());
        assert!(value_after(&args, "--append-system-prompt-file").is_none());
    }

    /// A stand-in `fleet` that records its argv and answers with `reply`.
    #[cfg(unix)]
    fn stand_in(dir: &Path, reply: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("fleet-stand-in");
        let log = dir.join("argv");
        fs::write(
            &bin,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '%s' '{reply}'\n",
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    fn now_secs() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    #[cfg(unix)]
    #[test]
    fn a_process_older_than_the_binary_on_disk_takes_the_binarys_launch_args() {
        let h = Home::new("delegate");
        let bin = stand_in(&h.dir, r#"["--settings","/fresh/settings.json"]"#);
        let existing = vec!["--resume".to_string(), "abc".to_string()];

        let args = delegate_if_newer(&bin, now_secs() - 3600, &existing, "/ws").unwrap();

        assert_eq!(args, vec!["--settings", "/fresh/settings.json"]);
        let argv = fs::read_to_string(h.dir.join("argv")).unwrap();
        assert_eq!(argv, "launch-args\n--workspace\n/ws\n--\n--resume\nabc\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_process_not_older_than_the_binary_renders_its_own_launch() {
        let h = Home::new("no-delegate");
        let bin = stand_in(&h.dir, r#"["--settings","/fresh/settings.json"]"#);
        assert!(delegate_if_newer(&bin, now_secs() + 60, &[], "/ws").is_none());
        assert!(!h.dir.join("argv").exists());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_delegated_output_falls_back_to_the_local_render() {
        let h = Home::new("delegate-garbage");
        let bin = stand_in(&h.dir, "error: unrecognized subcommand");
        assert!(delegate_if_newer(&bin, now_secs() - 3600, &[], "/ws").is_none());
    }
}
