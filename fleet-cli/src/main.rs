mod commands;
mod fmt;
mod webui_embed;

use clap::{Parser, Subcommand, ValueEnum};
use std::io::IsTerminal;

// ── CLI definition ─────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(
    name = "fleet",
    version,
    about = "Claw Fleet CLI — monitor Claude Code agents",
    long_about = None
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// List agents (active only by default; use --all to include idle)
    #[command(alias = "ls")]
    Agents {
        /// Include idle sessions
        #[arg(short, long)]
        all: bool,
        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Show details for a specific agent (prefix-match on ID or workspace name)
    Agent {
        /// Session ID prefix or workspace name
        id: String,
        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Stop an agent and its whole process tree (SIGTERM, or SIGKILL with --force)
    Stop {
        /// Session ID prefix or workspace name
        id: String,
        /// Send SIGKILL instead of SIGTERM
        #[arg(short, long)]
        force: bool,
    },
    /// Interrupt an agent's in-flight tool call, leaving the session resumable
    Interrupt {
        /// Session ID prefix or workspace name
        id: String,
    },
    /// Queue a message for another Fleet-owned session, delivered as a new turn
    /// the moment its current turn ends. The way to steer a headless session
    /// that is already running: it has no live stdin to type into, and it never
    /// registers as a Claude Code cross-session peer.
    Send {
        /// Session ID prefix or workspace name
        id: String,
        /// The message (remaining arguments are joined with spaces)
        text: Vec<String>,
    },
    /// Show account info and rate-limit usage
    Account {
        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Install, update and probe the agent harnesses (Claude Code / Codex /
    /// DeepSeek Harness) on this machine
    Harness {
        #[command(subcommand)]
        action: HarnessCommands,
    },
    /// Show per-agent and aggregate token speed
    Speed {
        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },
    /// List and view agent memories across all workspaces
    #[command(alias = "mem")]
    Memory {
        /// Show content of a specific memory file (workspace/filename or full path)
        file: Option<String>,
        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Publish and browse docs in the Fleet wiki knowledge base (~/.fleet/wiki)
    /// Store and browse finished deliverables — the artifacts page. For files
    /// whose point is to be handed to a person (PDF, deck, spreadsheet, video,
    /// image), which the wiki cannot hold: it only renders html/markdown.
    Artifact {
        #[command(subcommand)]
        action: ArtifactCommands,
    },
    Wiki {
        #[command(subcommand)]
        action: WikiCommands,
    },
    /// The library (wiki docs + artifacts as one tree per project): full
    /// summary backfill, re-filing a project's existing items into its folder
    /// schema, and the per-project overview.
    Library {
        #[command(subcommand)]
        action: LibraryCommands,
    },
    /// Private incremental checkpoint notes for this session (survive context
    /// compaction and handoff relays). CLI face of the `fleet__notes` MCP tool.
    /// Reads FLEET_SESSION_ID / CLAUDE_CODE_SESSION_ID.
    Notes {
        #[command(subcommand)]
        action: NotesCommands,
        /// The session these commands act for. Normally read from the
        /// environment (FLEET_SESSION_ID / CLAUDE_CODE_SESSION_ID); name it here
        /// when your harness has no per-session environment — every dsh session
        /// runs inside one shared `dsh web`, so a dsh agent must pass its own
        /// session id (its per-turn Fleet context tells it what that is).
        #[arg(long, global = true)]
        session: Option<String>,
    },
    /// Search / read this session's own transcript (and its handoff
    /// predecessors') to recover details a compaction dropped. CLI face of the
    /// `fleet__history` MCP tool. Reads FLEET_SESSION_ID / CLAUDE_CODE_SESSION_ID.
    History {
        #[command(subcommand)]
        action: HistoryCommands,
    },
    /// Define this conversation's task (type + goal), read it, or split an
    /// unrelated request into a new top-level task. CLI face of the
    /// `fleet__task` MCP tool.
    Task {
        #[command(subcommand)]
        action: TaskCommands,
        /// The session these commands act for. Normally read from the
        /// environment (FLEET_SESSION_ID / CLAUDE_CODE_SESSION_ID); a dsh agent
        /// must pass its own session id.
        #[arg(long, global = true)]
        session: Option<String>,
    },
    /// Run a long shell command as a Fleet-hosted job that survives your turn
    /// and subagent, then wait on it by id. CLI face of the `fleet__job` MCP tool.
    Job {
        #[command(subcommand)]
        action: JobCommands,
    },
    /// Machine-global named resources (a test database, a device, a build
    /// slot) that commands queue for instead of inventing their own locks.
    Resource {
        #[command(subcommand)]
        action: ResourceCommands,
    },
    /// Start the HTTP probe server (used by Fleet app for remote monitoring)
    Serve {
        /// Port to listen on.  Pass 0 to let the OS pick a free ephemeral port;
        /// use `--port-file` to capture the actual port the server bound to.
        #[arg(short, long, default_value = "7007")]
        port: u16,
        /// Authentication token (required)
        #[arg(long)]
        token: String,
        /// If set, the actual bound port is written to this file after bind.
        #[arg(long)]
        port_file: Option<std::path::PathBuf>,
    },
    /// Serve the web UI (and the API it needs) — the browser build of the app.
    ///
    /// Distinct from `serve` on purpose: that one is the token-gated API probe,
    /// this one is a browser-facing port with no authentication of its own. It
    /// binds loopback unless --host says otherwise; anything wider belongs
    /// behind your own auth gateway, since these routes can start agent
    /// sessions.
    #[command(name = "webui")]
    WebUi {
        /// Port to listen on. 0 lets the OS pick; pair with --port-file.
        /// Env fallback: FLEET_WEBUI_PORT. Default: 4571.
        #[arg(short, long)]
        port: Option<u16>,
        /// Directory holding the web UI bundle (the `vite build` output).
        /// Env fallback: FLEET_WEB_ROOT.
        #[arg(long)]
        web_root: Option<std::path::PathBuf>,
        /// Address to bind; use 0.0.0.0 to expose it.
        /// Env fallback: FLEET_WEBUI_HOST. Default: 127.0.0.1 (loopback).
        #[arg(long)]
        host: Option<String>,
        /// Serve the phone on this LAN: bind 0.0.0.0, print the URLs and a
        /// scannable QR code. This port has no authentication — anyone on the
        /// network can start agent sessions.
        #[arg(long)]
        lan: bool,
        /// If set, the actual bound port is written to this file after bind.
        #[arg(long)]
        port_file: Option<std::path::PathBuf>,
    },
    /// Search session content (full-text search across all sessions)
    Search {
        /// Search query (supports multiple terms for AND matching)
        query: Vec<String>,
        /// Maximum number of results
        #[arg(short, long, default_value = "20")]
        limit: usize,
        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Audit agent sessions for risky commands (network, file mutations, etc.)
    Audit {
        /// Filter by minimum risk level: medium, high, critical
        #[arg(short = 'l', long, default_value = "medium")]
        level: String,
        /// Only show events for sessions matching this ID prefix or workspace name
        #[arg(short, long)]
        filter: Option<String>,
        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },
    /// View or generate daily reports
    Report {
        /// Date to view (YYYY-MM-DD, default: yesterday)
        #[arg(short, long)]
        date: Option<String>,
        /// Backfill all missing reports for the last 90 days
        #[arg(long)]
        backfill: bool,
        /// Regenerate a specific date's report (metrics only)
        #[arg(long)]
        regenerate: bool,
        /// Generate lessons from sessions (requires claude CLI)
        #[arg(long)]
        lessons: bool,
        /// Run the outsider drift check on every relay chain that is due
        #[arg(long)]
        drift: bool,
        /// Run the drift check on one relay chain now (id or unique prefix),
        /// ignoring the per-chain throttle
        #[arg(long, value_name = "CHAIN_ID")]
        drift_chain: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
        /// Language for AI-generated content (en, zh, etc. Default: en)
        #[arg(long, default_value = "en")]
        lang: String,
    },
    /// Manage Fleet skill for AI coding tools
    Skill {
        #[command(subcommand)]
        action: SkillCommands,
    },
    /// [internal] Guard hook — intercepts critical commands for user approval.
    /// With no subcommand: runs the hook stub (reads stdin from Claude Code).
    /// With a subcommand: manage persisted guard allow-list rules.
    #[command(hide = true)]
    Guard {
        #[command(subcommand)]
        action: Option<GuardCommands>,
    },
    /// [internal] Elicitation hook — intercepts AskUserQuestion for Fleet UI
    #[command(hide = true)]
    Elicitation,
    /// [internal] MCP server — exposes `fleet__ask` over stdio JSON-RPC
    #[command(hide = true)]
    Mcp,
    /// [internal] Write this build's claude launch files and print the launch
    /// args as a JSON array. A Fleet process that outlived an upgrade asks the
    /// binary on disk for these instead of rendering its own stale rules.
    #[command(name = "launch-args", hide = true)]
    LaunchArgs {
        /// Workspace the session runs in
        #[arg(long)]
        workspace: String,
        /// The argv the caller already built
        #[arg(last = true, allow_hyphen_values = true)]
        existing: Vec<String>,
    },
    /// Agent Client Protocol agent over stdio — point an ACP editor at this
    ///
    /// Register it as an agent in Zed, JetBrains, VS Code, Neovim, Emacs or any
    /// other ACP client. Without `--url` it drives this machine's workspace;
    /// with `--url` it proxies to a remote Fleet's `/acp` endpoint.
    Acp {
        /// Proxy to a remote Fleet instead of running locally, e.g.
        /// `wss://fleet.example.com/acp`
        #[arg(long)]
        url: Option<String>,
        /// Bearer token for `--url`. Falls back to `FLEET_PUBLIC_TOKEN` so it
        /// need not sit in an editor's settings file.
        #[arg(long)]
        token: Option<String>,
    },
    /// [internal] Plan-approval hook — intercepts ExitPlanMode for Fleet UI
    #[command(hide = true)]
    PlanApproval,
    /// [internal] Interrupt a session once its timed-out hook verdict is recorded.
    /// Started detached by the elicitation / plan-approval hooks.
    #[command(name = "parked-interrupt", hide = true)]
    ParkedInterrupt {
        #[arg(long)]
        session: String,
        #[arg(long)]
        tool_use_id: Option<String>,
        #[arg(long)]
        transcript: Option<std::path::PathBuf>,
        #[arg(long)]
        from: Option<u64>,
    },
    /// [internal] PRD-context hook — re-injects the workspace's TASKS.md on every UserPromptSubmit
    #[command(hide = true)]
    PrdContext,
    /// [internal] Context-pressure hook — on PostToolUse, announces 250K/500K/750K context use
    #[command(name = "ctx-reminder", hide = true)]
    CtxReminder,
    /// [internal] Notes-hint hook — on SessionStart (compact/resume/startup)
    /// injects a bounded summary of the session's private notes
    #[command(name = "notes-hint", hide = true)]
    NotesHint,
    /// [internal] Recent-sessions hook — on SessionStart (compact/resume/startup)
    /// injects what this workspace has been worked on lately
    #[command(name = "recent-sessions", hide = true)]
    RecentSessions,
    /// [internal] Antigravity CLI (agy) hook — answers one agy hook event (stdin JSON in, JSON out)
    #[command(name = "agy-hook", hide = true)]
    AgyHook {
        /// The hook event, kebab-case (`session-start`).
        event: String,
    },
    /// [internal] dsh plugin content source — the sections to inject on one `agent/pre-step`
    #[command(hide = true)]
    DshContext {
        /// The dsh session's working directory (defaults to the process cwd).
        #[arg(long)]
        cwd: Option<std::path::PathBuf>,
        /// The dsh session id, used to mark which plan this session owns.
        #[arg(long)]
        session: Option<String>,
        /// How the assistant addresses the user (interpolated into the guidance).
        #[arg(long, default_value = "Boss")]
        title: String,
        /// Guidance locale: `en` or `zh`.
        #[arg(long, default_value = "en")]
        locale: String,
        /// Context tokens the session's last request used, measured by the
        /// plugin off the dsh session log (`inputTokens + cacheReadTokens`).
        #[arg(long)]
        ctx_used: Option<u64>,
        /// That request's context window, from the log's `request/context`.
        #[arg(long)]
        ctx_window: Option<u64>,
        /// The model that request went to, named in the reminder.
        #[arg(long)]
        ctx_model: Option<String>,
    },
    /// [internal] Wakeup guard — denies ScheduleWakeup/CronCreate in Fleet sessions
    #[command(hide = true)]
    WakeupGuard,
    /// [internal] Incognito guard — keeps an incognito session's shell and file
    /// tools out of the user's history, memory and credential stores
    #[command(name = "incognito-guard", hide = true)]
    IncognitoGuard,
    /// [internal] Event-log hook — appends the hook JSON from stdin to
    /// ~/.fleet/hooks.jsonl (exec-form replacement for the unix `cat >>`
    /// one-liner, used on Windows where hooks may run under PowerShell)
    #[command(name = "hook-event", hide = true)]
    HookEvent,
    /// [internal] Windows graceful-interrupt helper: attach to <pid>'s hidden
    /// console and deliver CTRL_C (Node maps it to SIGINT). Spawned by the
    /// interrupt path; must run as its own process because AttachConsole
    /// mutates the caller's console state.
    #[command(name = "win-interrupt", hide = true)]
    WinInterrupt {
        /// Target process id (the root claude/codex CLI process).
        pid: u32,
    },
    /// [internal] Any subcommand this build does not know. Exists so an older
    /// `fleet` named by a newer `settings.json` fails *open* instead of dying
    /// with clap's exit 2 — see [`claw_fleet_core::hooks::unknown_subcommand_exit_code`].
    #[command(external_subcommand)]
    Unknown(Vec<String>),
    /// Manage the current fleet-managed session (called from inside a Claude session)
    Session {
        #[command(subcommand)]
        action: SessionCommands,
    },
    /// Manage this workspace's TASKS.md PRD plans (PRD Discipline mode). Use
    /// these instead of hand-editing TASKS.md so Fleet records which session is
    /// working which plan/P, with a timestamp. Reads FLEET_SESSION_ID.
    Plan {
        #[command(subcommand)]
        action: PlanCommands,
        /// Which workspace's TASKS.md to act on. Defaults to the current
        /// directory. Use it to file a plan into another project without
        /// `cd`-ing there — and because the `fleet__plan` MCP tool has no cwd
        /// of its own to change.
        #[arg(long, global = true)]
        workspace: Option<String>,
        /// The session these commands act for. Normally read from the
        /// environment (FLEET_SESSION_ID / CLAUDE_CODE_SESSION_ID); name it here
        /// when your harness has no per-session environment — every dsh session
        /// runs inside one shared `dsh web`, so a dsh agent must pass its own
        /// session id (its per-turn Fleet context tells it what that is).
        #[arg(long, global = true)]
        session: Option<String>,
    },
    /// Start a detached session RIGHT NOW, optionally in another workspace —
    /// the immediate sibling of `fleet schedule` (once, later) and `fleet loop`
    /// (repeatedly). Reach for this for "go work on that, over there": pass
    /// `--workspace <path>` and the new session runs in that project instead of
    /// this one. The new session is a sub-task of the creating session's task
    /// (it does not show up as a task of the project it runs in, and it cannot
    /// ask the boss); to start a new top-level task use `fleet task split`.
    /// Prints the new session id, which `fleet send` / `fleet
    /// interrupt` / `fleet agent` take. Model / effort / harness are inherited
    /// from the creating session unless overridden (reads FLEET_SESSION_ID).
    Spawn {
        /// The prompt the new session opens with — its full brief, since
        /// nobody is there to answer follow-up questions.
        #[arg(long)]
        prompt: String,
        /// Workspace (project directory) the session runs in. Defaults to the
        /// creating session's own workspace. `~/foo` and bare relative paths
        /// resolve against $HOME; the directory must already exist.
        #[arg(long)]
        workspace: Option<String>,
        /// Name the new session up front, so it is labelled in the task list
        /// before it has produced any output to name itself by.
        #[arg(long)]
        title: Option<String>,
        /// Model for the new session (e.g. `claude-opus-5`, `gpt-5.6-sol`).
        /// Overrides the inherited value, and a model belonging to another
        /// harness also switches the session to that harness.
        #[arg(long)]
        model: Option<String>,
        /// Reasoning effort for the new session (`low`..`max`). Overrides the
        /// inherited value.
        #[arg(long)]
        effort: Option<String>,
        /// The step of your plan (e.g. `P3`) the new session is dispatched to
        /// work on; the task rail hangs it under that step. The step must
        /// exist, or nothing is spawned.
        #[arg(long)]
        step: Option<String>,
        /// Plan id `--step` belongs to. Defaults to the plan the creating
        /// session is on.
        #[arg(long, requires = "step")]
        plan: Option<String>,
        /// The session this command acts for. Normally read from the
        /// environment (FLEET_SESSION_ID / CLAUDE_CODE_SESSION_ID); name it
        /// here when your harness has no per-session environment.
        #[arg(long)]
        session: Option<String>,
        /// Start the session incognito: a private Claude config dir, none of
        /// the user's memory, history or other sessions, and a fenced tool set.
        /// Claude Code only. A session spawned from an incognito session is
        /// always incognito.
        #[arg(long)]
        incognito: bool,
    },
    /// Register a session handoff: when this session next ends its turn, Fleet
    /// spawns a fresh successor session in the same workspace to continue the
    /// work, opening with your --note. Use when your context is running long
    /// mid-plan. Reads FLEET_SESSION_ID / CLAUDE_CODE_SESSION_ID.
    Handoff {
        /// The chain's handoff brief (required): conclusions aligned with the
        /// user, gotchas, what's done, what's next, key files. Revise the
        /// version you opened with rather than writing from scratch.
        #[arg(long)]
        note: Option<String>,
        /// TASKS.md plan id the successor should continue (optional).
        #[arg(long)]
        plan: Option<String>,
        /// Next P label for --plan, e.g. `P4` (optional).
        #[arg(long)]
        next: Option<String>,
        /// Pin the successor's model, e.g. `claude-opus-5[1m]`. Overrides the
        /// auto-inherited model — otherwise recovered from Fleet's launch-spec or,
        /// for sessions Fleet did not launch, the transcript's most recent turn,
        /// which is unreliable when that turn ran on a rate-limit fallback. The
        /// bracketed suffix (`[1m]`) is passed through verbatim. Naming another
        /// harness's model relays on that harness: `gpt-…` / `profile:<name>` →
        /// codex, `claude-…` → claude, `<provider>/<model>` → dsh.
        #[arg(long)]
        model: Option<String>,
        /// Pin the successor's reasoning effort (e.g. low|medium|high|max).
        /// Overrides the value otherwise inherited from CLAUDE_EFFORT.
        #[arg(long)]
        effort: Option<String>,
        /// The stage goal — one sentence of "this stage is done when ..." for
        /// the step the successor picks up. Stored on the relay chain only; it
        /// never becomes the task's goal (set that with `fleet task set
        /// --goal`). Omit, or repeat the same text, to leave it alone.
        #[arg(long)]
        goal: Option<String>,
        /// Optional: why the stage goal changed.
        #[arg(long)]
        goal_reason: Option<String>,
        #[command(subcommand)]
        action: Option<HandoffCommands>,
        /// The session handing off. Normally read from the environment
        /// (FLEET_SESSION_ID / CLAUDE_CODE_SESSION_ID); name it here when your
        /// harness has no per-session environment — every dsh session runs inside
        /// one shared `dsh web`, so a dsh agent must pass its own session id.
        #[arg(long, global = true)]
        session: Option<String>,
    },
    /// Manage PRD Discipline mode guidance (the generated
    /// ~/.claude/fleet-prd-discipline.md + its @import in ~/.claude/CLAUDE.md).
    PrdDiscipline {
        #[command(subcommand)]
        action: PrdDisciplineCommands,
    },
    /// Manage the model-selection cheat-sheet in ~/.claude/CLAUDE.md that tells
    /// agents how to pick a Claude/Codex model for subagents, workflow agents,
    /// and new sessions.
    ModelGuidance {
        #[command(subcommand)]
        action: ModelGuidanceCommands,
    },
    /// Manage the block in ~/.claude/CLAUDE.md that asks the agent to name its
    /// own session through the `fleet__set_session_title` MCP tool.
    SessionTitleGuidance {
        #[command(subcommand)]
        action: SessionTitleGuidanceCommands,
    },
    /// Recurring / cron-style scheduler: run something periodically. A prompt
    /// Fleet re-runs on an interval by spawning a fresh session each time — reach
    /// for this for any "do X every N minutes / hourly / daily / on a schedule"
    /// need. Unlike Claude Code's own CronCreate / ScheduleWakeup / `/loop` —
    /// in-process timers that silently die with a headless `claude -p` session —
    /// a Fleet loop is durable (survives the turn boundary; each iteration is a
    /// brand-new detached LOCAL session, so local creds like muveectl are
    /// present). Tip: `--until` is a cheap non-LLM gate — a shell probe checked
    /// each tick that only spawns the LLM session when it exits 0, so you can
    /// poll often but pay for an LLM only when there is real work. Create reads
    /// FLEET_SESSION_ID to inherit the current session's workspace/model/effort.
    #[command(alias = "cron")]
    Loop {
        #[command(subcommand)]
        action: LoopCommands,
        /// The session these commands act for. Normally read from the
        /// environment (FLEET_SESSION_ID / CLAUDE_CODE_SESSION_ID); name it here
        /// when your harness has no per-session environment — every dsh session
        /// runs inside one shared `dsh web`, so a dsh agent must pass its own
        /// session id (its per-turn Fleet context tells it what that is).
        #[arg(long, global = true)]
        session: Option<String>,
    },
    /// Monitor / background Bash / ScheduleWakeup — background tasks that silently
    /// die with a headless `claude -p` session — a Fleet watch survives the turn
    /// boundary: it polls a shell condition in a detached timer and, when the
    /// condition fires, resumes THIS session (`claude --resume`) so its next turn
    /// sees the result. Create reads FLEET_SESSION_ID to know which session to
    /// reanimate and to inherit its workspace/model/effort.
    Watch {
        #[command(subcommand)]
        action: WatchCommands,
        /// The session these commands act for. Normally read from the
        /// environment (FLEET_SESSION_ID / CLAUDE_CODE_SESSION_ID); name it here
        /// when your harness has no per-session environment — every dsh session
        /// runs inside one shared `dsh web`, so a dsh agent must pass its own
        /// session id (its per-turn Fleet context tells it what that is).
        #[arg(long, global = true)]
        session: Option<String>,
    },
    /// Schedule a one-shot prompt to fire at an absolute future time — the
    /// sibling of `fleet loop`. A loop repeats on an interval and is capped at
    /// Claude Code's 7-day cron horizon; a schedule fires exactly once, at a time
    /// you name (`--at "2026-07-25 09:00"` or `--in 5d`), with no 7-day ceiling,
    /// by spawning a fresh detached session — so it survives the turn boundary.
    /// Fired schedules stay in `list` as history. Create reads FLEET_SESSION_ID
    /// to inherit the current session's workspace/model/effort/source.
    Schedule {
        #[command(subcommand)]
        action: ScheduleCommands,
        /// The session these commands act for. Normally read from the
        /// environment (FLEET_SESSION_ID / CLAUDE_CODE_SESSION_ID); name it here
        /// when your harness has no per-session environment — every dsh session
        /// runs inside one shared `dsh web`, so a dsh agent must pass its own
        /// session id (its per-turn Fleet context tells it what that is).
        #[arg(long, global = true)]
        session: Option<String>,
    },
    /// Install a headless Fleet host's control plane: idempotently apply the
    /// guard / elicitation / plan-approval hooks + PRD / interaction / wiki /
    /// model CLAUDE.md guidance that a desktop Fleet installs via onboarding.
    /// `fleet serve` alone is only an HTTP probe + permissions/MCP injection;
    /// this makes the container a *controlled* Fleet host. Idempotent, so safe
    /// on every start.
    ///
    /// Hidden from `fleet --help` because no user should ever have to type it.
    /// All three ways of running Fleet install the control plane on their own:
    /// the desktop app through its onboarding UI, the Fleet Cloud container
    /// through `deploy/lean/entrypoint.sh` (which runs this before `fleet
    /// serve`), and `fleet webui` through its own first-run install. Listing it
    /// alongside the commands people do type invites the reading that the
    /// documented Linux quickstart — curl, chmod, `fleet webui` — is missing a
    /// step. It stays reachable by name as the manual repair entry point (a
    /// partially failed install, or re-running it after changing locale/model).
    #[command(hide = true)]
    Bootstrap {
        /// Locale for generated guidance (e.g. "en", "zh"). Defaults to
        /// $FLEET_LOCALE, else "en".
        #[arg(long)]
        locale: Option<String>,
        /// Title agents address the user as in interaction / PRD guidance. Empty
        /// (default) renders the locale-correct "Boss"; a literal value forces
        /// that string across all locales.
        #[arg(long)]
        title: Option<String>,
        /// Default Claude Code model for this host, written to
        /// ~/.claude/settings.json (alias like "opus" or a full id like
        /// "claude-opus-5"). A headless host has no /model picker, and Fleet
        /// only passes --model when a caller names one, so this is what a
        /// model-less spawn lands on. Defaults to $FLEET_CLAUDE_MODEL; omit
        /// both to leave the CLI's own default alone.
        #[arg(long)]
        model: Option<String>,
        /// Emit a JSON summary instead of human-readable lines.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum SkillCommands {
    /// Install Fleet skill to all detected AI tools
    Install,
    /// Show cross-runtime user-skill status
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Preview or apply projections for Fleet-managed skills
    Sync {
        /// Apply changes; without this flag the command is a dry run
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        json: bool,
    },
    /// Adopt one global Claude, Codex, or agy user skill and share it across installed runtimes
    Adopt {
        path: std::path::PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Remove one managed runtime projection, preserving the canonical copy
    Unlink {
        slug: String,
        #[arg(long, value_enum)]
        target: SkillRuntime,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum SkillRuntime {
    Claude,
    Codex,
    Agy,
}

impl From<SkillRuntime> for claw_fleet_core::skill_sync::SkillTarget {
    fn from(value: SkillRuntime) -> Self {
        match value {
            SkillRuntime::Claude => Self::ClaudeCode,
            SkillRuntime::Codex => Self::Codex,
            SkillRuntime::Agy => Self::Agy,
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum LoopCommands {
    /// Create a loop that re-runs <prompt> every <interval>, by default in this
    /// workspace (`--workspace` puts the iterations in another project).
    Create {
        /// Interval between iterations, e.g. `5m`, `30m`, `2h`, `1d` (min 60s).
        #[arg(long)]
        interval: String,
        /// Workspace (project directory) each iteration runs in. Defaults to
        /// the creating session's own workspace. `~/foo` and bare relative
        /// paths resolve against $HOME; the directory must already exist.
        #[arg(long)]
        workspace: Option<String>,
        /// The prompt each iteration runs.
        #[arg(long)]
        prompt: String,
        /// Short human label shown in `fleet loop list` and the desktop Schedule
        /// view instead of the first lines of the prompt. Strongly recommended —
        /// a list of prompts is unreadable.
        #[arg(long)]
        title: Option<String>,
        /// Stop after this many iterations (default: run until stopped, capped
        /// at 500).
        #[arg(long)]
        max: Option<u32>,
        /// Model each iteration runs on (e.g. `claude-opus-5-5`, `gpt-5.6-sol`).
        /// Overrides the value inherited from this session, and a model
        /// belonging to another harness also switches the loop to that harness
        /// (`gpt-…`/`profile:…` → codex, `claude-…` → claude,
        /// `<provider>/<model>` → dsh).
        #[arg(long)]
        model: Option<String>,
        /// Reasoning effort each iteration runs at (`low`/`medium`/`high`/
        /// `xhigh`/`max`). Overrides the inherited value.
        #[arg(long)]
        effort: Option<String>,
        /// Optional non-LLM gate: a shell command checked at each interval tick.
        /// The iteration spawns only when it exits 0; otherwise the tick is
        /// skipped (no session, no iteration consumed) and re-checked next
        /// interval. E.g. `test -f /tmp/ready`.
        #[arg(long)]
        until: Option<String>,
    },
    /// List all registered loops.
    #[command(alias = "ls")]
    List {
        /// Output raw JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Show one loop by its id (from `fleet loop list`).
    Get {
        /// The loop id.
        id: String,
        /// Output raw JSON instead of fields.
        #[arg(long)]
        json: bool,
    },
    /// Adjust a loop in place. Pass any of --interval / --prompt / --title /
    /// --max / --model / --effort; a changed interval reschedules the next fire
    /// one interval from now.
    Update {
        /// The loop id.
        id: String,
        /// New interval, e.g. `5m`, `2h`, `1d` (min 60s).
        #[arg(long)]
        interval: Option<String>,
        /// New prompt each iteration runs.
        #[arg(long)]
        prompt: Option<String>,
        /// New short human label. Pass an empty string to clear it back to
        /// showing the prompt.
        #[arg(long)]
        title: Option<String>,
        /// New iteration cap (capped at 500).
        #[arg(long)]
        max: Option<u32>,
        /// New model for later iterations. A model of another harness switches
        /// the loop to that harness. Pass an empty string to clear it back to
        /// the CLI default.
        #[arg(long)]
        model: Option<String>,
        /// New reasoning effort. Pass an empty string to clear it.
        #[arg(long)]
        effort: Option<String>,
    },
    /// Stop a loop by its id (from `fleet loop list`).
    Stop {
        /// The loop id.
        id: String,
    },
    /// Run one iteration now without advancing the schedule — the loop's own
    /// timer, next-fire time and iteration count are untouched. Spawns one extra
    /// session with the loop's prompt.
    Run {
        /// The loop id.
        id: String,
    },
    /// Internal: the detached timer body. Sleeps until the loop is due, fires
    /// one iteration, repeats. Spawned by `create` and the Stop-hook reconcile;
    /// not meant to be run by hand.
    #[command(hide = true)]
    Fire {
        /// The loop id.
        id: String,
        /// Generation this timer was armed for (staleness guard).
        generation: u64,
    },
}

#[derive(Subcommand)]
pub(crate) enum WatchCommands {
    /// Wait until <until> succeeds — or until other sessions finish
    /// (--sessions) — then resume this session with the result.
    Create {
        /// Shell command polled each interval; exit status 0 ⇒ the condition is
        /// met and the watch fires. E.g. `gh run view 123 --json status -q .status
        /// | grep -qx completed`. Pass exactly one of --until / --sessions.
        #[arg(long)]
        until: Option<String>,
        /// Session ids (full or a >=6-char prefix, comma separated) to wait on
        /// instead of a shell condition — any engine (claude / codex / dsh).
        /// A target that handed off is followed to the live end of its chain;
        /// one parked on a decision card is not done until its turn really
        /// ends; a real failure (403, process died mid-turn, retries exhausted)
        /// wakes this session at once. Not to be confused with the global
        /// --session, which names the waiting session itself.
        #[arg(long, value_delimiter = ',', num_args = 1.., visible_alias = "targets")]
        sessions: Vec<String>,
        /// With --sessions: fire when `all` targets are done (default) or as
        /// soon as `any` one is. A failed target always fires immediately.
        #[arg(long)]
        mode: Option<String>,
        /// Shell command whose stdout is handed to the resumed session as the
        /// event text. Omit to just say the watch fired. E.g. `gh run view 123
        /// --json conclusion -q .conclusion`.
        #[arg(long)]
        capture: Option<String>,
        /// Shell command sampled on every poll; its first stdout line is shown
        /// as the watch's live progress. Print `N/M` or `N%` for a progress bar,
        /// or a short status line. Display only — it never fires the watch.
        #[arg(long)]
        progress: Option<String>,
        /// Human note describing what is being waited for, shown to the woken
        /// session so it knows why it came back.
        #[arg(long)]
        note: Option<String>,
        /// Seconds between polls, e.g. `30s`, `2m` (min 5s, default 30s).
        #[arg(long)]
        poll: Option<String>,
        /// Give up after this long and resume with a timeout notice, e.g. `30m`,
        /// `2h` (default 2h, max 7d).
        #[arg(long)]
        timeout: Option<String>,
        /// When you expect the condition to hold: a duration from now (`8h`) or
        /// a local time (`"2026-09-23 14:30"`, `14:30`). If it still has not
        /// held by then, the session is woken once to check whether the
        /// `until` is wrong; the watch keeps running. Must fall before the
        /// timeout.
        #[arg(long)]
        expect_by: Option<String>,
    },
    /// List all registered watches.
    #[command(alias = "ls")]
    List {
        /// Output raw JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Stop a watch by its id (from `fleet watch list`).
    Stop {
        /// The watch id.
        id: String,
    },
    /// Add sessions to a session watch (created with --sessions).
    Add {
        /// The watch id.
        id: String,
        /// Session ids (full or a >=6-char prefix) to start waiting on.
        #[arg(required = true, value_delimiter = ',')]
        sessions: Vec<String>,
    },
    /// Stop waiting on some of a session watch's targets.
    #[command(alias = "rm")]
    Remove {
        /// The watch id.
        id: String,
        /// Session ids (or prefixes) to drop; dropping all of them is refused —
        /// use `fleet watch stop` instead.
        #[arg(required = true, value_delimiter = ',')]
        sessions: Vec<String>,
    },
    /// Internal: the detached timer body. Polls the condition, fires once, exits.
    /// Spawned by `create` and the Stop-hook reconcile; not meant to be run by hand.
    #[command(hide = true)]
    Fire {
        /// The watch id.
        id: String,
        /// Generation this timer was armed for (staleness guard).
        generation: u64,
    },
}

#[derive(Subcommand)]
pub(crate) enum ScheduleCommands {
    /// Register a one-shot schedule. Pass exactly one of --at / --in.
    Create {
        /// Absolute local time to fire, e.g. `"2026-07-25 09:00"`, the ISO
        /// `2026-07-25T09:00`, or a bare `09:00` (next occurrence today/tomorrow).
        #[arg(long)]
        at: Option<String>,
        /// Relative delay to fire, e.g. `5d`, `2h`, `90m` (min 60s). Same grammar
        /// as `fleet loop --interval`.
        #[arg(long)]
        r#in: Option<String>,
        /// The prompt the fired session runs — the schedule's full context.
        #[arg(long)]
        prompt: String,
        /// Workspace (project directory) the fired session runs in. Defaults to
        /// the creating session's own workspace. `~/foo` and bare relative
        /// paths resolve against $HOME; the directory must already exist.
        #[arg(long)]
        workspace: Option<String>,
        /// Short human label shown in `fleet schedule list` and the desktop
        /// Schedule view instead of the first lines of the prompt. Strongly
        /// recommended — a list of prompts is unreadable.
        #[arg(long)]
        title: Option<String>,
        /// Model the fired session runs on (e.g. `claude-opus-5`,
        /// `gpt-5.6-sol`). Overrides the value inherited from this session, and
        /// a model belonging to another harness also switches the session to
        /// that harness (`gpt-…`/`profile:…` → codex, `claude-…` → claude,
        /// `<provider>/<model>` → dsh).
        #[arg(long)]
        model: Option<String>,
        /// Reasoning effort for the fired session (`low`/`medium`/`high`/`xhigh`/
        /// `max`, or codex `minimal`..`high`). Overrides the inherited value.
        #[arg(long)]
        effort: Option<String>,
        /// Optional non-LLM gate: once the schedule is due, this shell command is
        /// polled and the session spawns only when it exits 0. If the gate never
        /// passes within --timeout, the schedule is abandoned (no session). E.g.
        /// `gh run view 123 --json status -q .status | grep -qx completed`.
        #[arg(long)]
        until: Option<String>,
        /// Seconds between gate polls once due, e.g. `30s`, `2m` (min 5s, default
        /// 30s). Only meaningful with --until.
        #[arg(long)]
        poll: Option<String>,
        /// Give up on an unmet gate after this long past the due time, e.g.
        /// `30m`, `2h` (default 2h, max 7d). Only meaningful with --until.
        #[arg(long)]
        timeout: Option<String>,
    },
    /// List all registered schedules (pending + fired history).
    #[command(alias = "ls")]
    List {
        /// Output raw JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Show one schedule by its id (from `fleet schedule list`).
    Get {
        /// The schedule id.
        id: String,
        /// Output raw JSON instead of fields.
        #[arg(long)]
        json: bool,
    },
    /// Adjust a pending schedule. Pass any of --at / --in (not both), --prompt,
    /// --title, --model, --effort. Pass `--model ""` / `--effort ""` to clear
    /// back to the inherited default, or `--title ""` to clear the label back to
    /// showing the prompt. A fired schedule cannot be updated.
    Update {
        /// The schedule id.
        id: String,
        /// New absolute local time, e.g. `"2026-07-25 09:00"`.
        #[arg(long)]
        at: Option<String>,
        /// New relative delay, e.g. `5d`, `2h`.
        #[arg(long)]
        r#in: Option<String>,
        /// New prompt the fired session runs.
        #[arg(long)]
        prompt: Option<String>,
        /// New short human label (or `""` to clear it back to showing the prompt).
        #[arg(long)]
        title: Option<String>,
        /// New model (or `""` to inherit the default).
        #[arg(long)]
        model: Option<String>,
        /// New reasoning effort (or `""` to inherit the default).
        #[arg(long)]
        effort: Option<String>,
    },
    /// Cancel a schedule (or forget a fired one) by its id.
    Cancel {
        /// The schedule id.
        id: String,
    },
    /// Run the schedule now without consuming it — the pending schedule and its
    /// timer are untouched, so it still fires at its scheduled time. Spawns one
    /// extra session with the schedule's prompt.
    Run {
        /// The schedule id.
        id: String,
    },
    /// Internal: the detached timer body. Sleeps until due, fires once, exits.
    /// Spawned by `create` and the Stop-hook reconcile; not meant to be run by hand.
    #[command(hide = true)]
    Fire {
        /// The schedule id.
        id: String,
        /// Generation this timer was armed for (staleness guard).
        generation: u64,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum GuardCommands {
    /// List persisted "always allow" rules for the Bash guard.
    ListRules {
        /// Output raw JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Remove an "always allow" rule by its id (use `list-rules` to find it).
    RemoveRule {
        /// The rule id (UUID).
        id: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum SessionCommands {
    /// [internal] Mark the current fleet session idle (turn ended, awaiting next user prompt).
    /// Wired to Claude Code's `Stop` hook by `apply_idle_hooks`. Silent no-op if
    /// FLEET_SESSION_ID is unset (non-fleet-managed sessions running with global hooks).
    #[command(hide = true)]
    Idle,
    /// [internal] Clear the idle sentinel for the current session (next prompt arrived).
    /// Wired to Claude Code's `UserPromptSubmit` hook.
    #[command(hide = true)]
    Resume,
    /// [internal] Codex `notify` callback (the codex analogue of Claude's `Stop`
    /// hook). Injected as `-c notify=[fleet,session,codex-notify]` on Fleet-spawned
    /// codex sessions; codex appends the `agent-turn-complete` JSON payload as the
    /// final arg. Parses the thread id and fires the turn-exit relay.
    #[command(hide = true)]
    CodexNotify {
        /// Codex appends the JSON payload (and possibly fixed args) here.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        payload: Vec<String>,
    },
}

#[derive(Subcommand)]
pub(crate) enum HandoffCommands {
    /// Cancel this session's pending handoff.
    Cancel,
    /// List recorded handoff chains.
    List,
    /// Show the relay chain containing a session id.
    Show { session_id: String },
}

#[derive(Subcommand)]
pub(crate) enum JobCommands {
    /// Start a command as a detached job; prints its id and log path.
    Run {
        /// Shell command line (run under your login shell on a pty).
        command: String,
        /// Directory to run in (defaults to the current directory).
        #[arg(long)]
        cwd: Option<String>,
        /// Resume this session with the job's result when it finishes
        /// (top-level sessions only).
        #[arg(long)]
        wake: bool,
        /// A machine-global resource the command needs exclusively while it
        /// runs: `test-db`, or `gpu:2` for two units. Repeat for several. The
        /// job waits in the queue until it can have all of them at once, and
        /// holds none of them while it waits. See `fleet resource ls`.
        #[arg(long = "need", value_name = "NAME[:UNITS]")]
        need: Vec<String>,
        /// Place in the resource queue: high, normal (default) or low.
        #[arg(long, requires = "need")]
        priority: Option<String>,
        /// Give up after this long in the queue (`30m`, `90s`, `2h`): the job
        /// ends with exit code 75 and its command never runs.
        #[arg(long = "max-wait", requires = "need", value_name = "DURATION")]
        max_wait: Option<String>,
    },
    /// Block until the job exits or the timeout passes (max 540s).
    Wait {
        id: String,
        /// Seconds to block.
        #[arg(long)]
        timeout: Option<u64>,
        /// Output lines to show.
        #[arg(long)]
        tail: Option<usize>,
    },
    /// Show a job's status and output tail without blocking.
    Status {
        id: String,
        #[arg(long)]
        tail: Option<usize>,
    },
    /// Terminate a job's whole process group.
    Stop { id: String },
    /// Jobs started in this workspace (or below it).
    List,
    /// Delete proc records that ended more than 7 days ago (running ones are
    /// never touched). The desktop and `fleet serve` already do this in the
    /// background; this runs one sweep now.
    Prune {
        /// Only report what would be deleted; delete nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// [internal] Exit 0 once the job has finished — the condition a `wake`
    /// watch polls.
    #[command(hide = true)]
    Done { id: String },
}

#[derive(Subcommand)]
pub(crate) enum ResourceCommands {
    /// Run a command in the foreground while holding resources: queue, run it
    /// with this terminal's stdin/stdout, release when it exits, and return
    /// its exit code. `fleet resource run --need cargo -- cargo test`.
    Run {
        /// `name` or `name:units`. Repeat for several; all are granted at once
        /// or none is held.
        #[arg(long = "need", value_name = "NAME[:UNITS]", required = true)]
        need: Vec<String>,
        /// Place in the queue: high, normal (default) or low.
        #[arg(long)]
        priority: Option<String>,
        /// Give up after this long in the queue (`30m`, `90s`, `2h`) and exit
        /// 75 without running the command.
        #[arg(long = "max-wait", value_name = "DURATION")]
        max_wait: Option<String>,
        /// The command and its arguments (run directly, not through a shell).
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Show every resource, who holds it, and the queue with what each
    /// request is waiting on.
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Move a queued request: `--to 1` puts it at the head, `--before <id>`
    /// directly ahead of another queued request.
    Move {
        /// Request id (a job id, or an `r…` id from `fleet resource ls`).
        id: String,
        /// 1-based queue position.
        #[arg(long, conflicts_with = "before", required_unless_present = "before")]
        to: Option<usize>,
        #[arg(long)]
        before: Option<String>,
    },
    /// Take a queued request out of the queue; its command never runs. A
    /// request that is already running is stopped with `fleet job stop`.
    Cancel { id: String },
    /// Set how many units a resource has (default 1), creating it if needed.
    Set {
        name: String,
        #[arg(long)]
        capacity: u32,
    },
    /// Evict a holder: stop the command running under this grant (SIGTERM,
    /// then SIGKILL) and hand its resources to the next request. A session
    /// lease (`l…`) is released on its session's behalf.
    Kick {
        /// Id of a holding request (a job id, an `r…` or `l…` id from `fleet
        /// resource ls`).
        id: String,
    },
    /// Take a session lease now: hold these resources across commands and
    /// turns until `release` (or until the session ends). Exits 2 without
    /// queueing when they are not available — use `queue` to wait in line.
    /// A session already holding some keeps them and adds the rest; a wait
    /// that could deadlock with other sessions is refused (exit 1).
    Take {
        #[arg(long = "need", value_name = "NAME[:UNITS]", required = true)]
        need: Vec<String>,
        /// What the lease is for, shown to everyone in `fleet resource ls`.
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        priority: Option<String>,
        /// Owning session (default: the calling agent session).
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Queue for a session lease (granted at once if nothing stands in the
    /// way). Poll `fleet resource mine` — e.g. from `fleet watch create
    /// --until` — to learn when it is yours. Queueing again updates the
    /// request and keeps its place. A session already holding some keeps them
    /// and queues for the rest, unless that could deadlock (refused, exit 1).
    Queue {
        #[arg(long = "need", value_name = "NAME[:UNITS]", required = true)]
        need: Vec<String>,
        /// Not before this: `30m`, `8h`, `21:00`, `11-24 09:00`,
        /// `2026-11-24 09:00` (local time). Until then it holds nobody up.
        #[arg(long)]
        after: Option<String>,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        priority: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Release the session's lease (or leave the queue if it only waits);
    /// the next in line gets the resources at once. With `--need`, release
    /// only those and keep the rest. With `--session` of another session,
    /// release on its behalf.
    Release {
        /// Release only these (repeatable); default: everything.
        #[arg(long = "need", value_name = "NAME[:UNITS]")]
        need: Vec<String>,
        #[arg(long)]
        session: Option<String>,
    },
    /// Leave the queue, keeping whatever the session holds.
    Unqueue {
        #[arg(long)]
        session: Option<String>,
    },
    /// The session's lease. Exit 0 = held (and waiting for nothing more),
    /// 1 = queued (for a first lease or for more on top), 2 = neither — so
    /// `fleet watch create --until 'fleet resource mine --session <id>'`
    /// wakes the session once it holds.
    Mine {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Delete a resource nothing holds or waits for — e.g. one a typo in
    /// `--need` created.
    Rm { name: String },
    /// Show what happened in the queue: enqueued, granted, released, kicked,
    /// cancelled, timed out, reaped, capacity changes. Oldest first.
    History {
        /// Only events touching this resource.
        #[arg(long)]
        resource: Option<String>,
        /// Only events of this request id.
        #[arg(long)]
        request: Option<String>,
        /// How many of the newest matching events to show (default 50).
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Only events older than this epoch-millisecond time (paging).
        #[arg(long)]
        before: Option<u64>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum TaskCommands {
    /// Set the task's goal. The type is not set here: only the boss settles it,
    /// via a kickoff card or the task list.
    Set {
        /// One sentence of "the work is done when ...".
        #[arg(long)]
        goal: Option<String>,
        /// Why you are replacing a goal the task already has.
        #[arg(long = "goal-reason")]
        goal_reason: Option<String>,
    },
    /// Print the profile of the task this session belongs to.
    Get,
    /// Start a NEW top-level task for a request unrelated to this task's goal.
    Split {
        /// The new task's complete brief.
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        goal: Option<String>,
        /// Project directory for the new task (defaults to this session's).
        #[arg(long)]
        workspace: Option<String>,
    },
}

#[derive(Subcommand)]
pub(crate) enum NotesCommands {
    /// Create or replace a note file (virtual path, e.g. `checkpoint.md`).
    Write {
        path: String,
        /// Full replacement text.
        text: String,
    },
    /// Replace exactly one occurrence of OLD_TEXT with NEW_TEXT in a note.
    Edit {
        path: String,
        old_text: String,
        /// Replacement text (empty deletes OLD_TEXT).
        new_text: String,
    },
    /// Append text exactly as provided (creates the file if absent).
    Append { path: String, text: String },
    /// Print a note, optionally a 1-based inclusive line range (negative counts
    /// from the end).
    Read {
        path: String,
        /// Negative values count back from the last line (`--start-line -1`).
        #[arg(long, allow_hyphen_values = true)]
        start_line: Option<i64>,
        #[arg(long, allow_hyphen_values = true)]
        stop_line: Option<i64>,
    },
    /// List note files visible to this session (own + handoff predecessors).
    List {
        /// Only paths starting with this prefix.
        #[arg(long)]
        prefix: Option<String>,
    },
    /// Case-sensitive literal substring search over note lines.
    Search {
        query: String,
        #[arg(long)]
        prefix: Option<String>,
        #[arg(long, default_value_t = 10)]
        max_files: usize,
        #[arg(long, default_value_t = 5)]
        max_matches_per_file: usize,
    },
}

#[derive(Subcommand)]
pub(crate) enum HistoryCommands {
    /// Full-text search this session's transcript (and handoff predecessors').
    Search {
        query: Vec<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Render one transcript record by the line number a search hit reported.
    Read {
        line_no: i64,
        /// Session id the line belongs to (default: this session).
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value_t = 0)]
        offset_chars: usize,
        #[arg(long)]
        limit_chars: Option<usize>,
    },
}

#[derive(Subcommand)]
pub(crate) enum PlanCommands {
    /// Tick a task done (`[ ]`→`[x]`) and record this session's focus.
    Check {
        /// Plan id (the sentinel `id="..."`).
        plan_id: String,
        /// Task label, e.g. `P3` (matched as the bold token `**P3**`).
        task: String,
    },
    /// Untick a task (`[x]`→`[ ]`).
    Uncheck { plan_id: String, task: String },
    /// Take over an existing plan: record that this session is now executing it
    /// (records focus only; no file change). Optional task label sets the
    /// current P explicitly, else the first pending one. Not needed after
    /// `create` (which claims focus) nor after a handoff (Fleet attributes the
    /// successor); use it when picking an existing plan back up.
    Resume {
        plan_id: String,
        task: Option<String>,
    },
    /// Create a new empty v2 plan block in the workspace TASKS.md, and record
    /// this session as its executor.
    Create {
        plan_id: String,
        #[arg(long)]
        title: String,
        /// Parent plan id. Marks this as a child (side-branch) plan: when it
        /// completes, Fleet points you back at the parent to keep going.
        /// Usually unnecessary — a plan authored while you are executing another
        /// plan already defaults to being that plan's child. Pass this only to
        /// attach it somewhere other than the plan you are currently on.
        #[arg(long)]
        parent: Option<String>,
        /// Start a new top-level tree instead of attaching to the plan you are
        /// currently executing. Needs --root-reason whenever you are on a plan;
        /// with no plan in flight it is the default anyway and this flag is a
        /// no-op.
        #[arg(long, conflicts_with = "parent")]
        root: bool,
        /// Why this work does not belong under the plan you are currently
        /// executing. Required alongside --root while you are on a plan, so
        /// leaving its tree costs a moment's thought instead of being the path of
        /// least resistance. Never valid with --parent.
        #[arg(long, conflicts_with = "parent")]
        root_reason: Option<String>,
        /// What the P-tasks are for: `exec` (default) changes code; `explore`
        /// investigates, and its deliverable is the exec child plans it spawns
        /// rather than edits of its own. Keeping the two apart stops an
        /// exploration's findings from silently redefining the implementation.
        /// `research` produces knowledge itself (a wiki report): no child plans
        /// required, replan as findings arrive, stop once the answer suffices.
        #[arg(long, value_parser = ["exec", "explore", "research"], default_value = "exec")]
        kind: String,
    },
    /// Replace a plan's still-pending P-tasks with new ones, recording why.
    /// Ticked P-tasks are kept as they are.
    Replan {
        plan_id: String,
        /// New P-task text; repeat for each task, in order, without `**Pn**`
        /// labels (they are numbered on from the last ticked P).
        #[arg(long = "task", required = true)]
        tasks: Vec<String>,
        /// What finding made the old P-tasks wrong.
        #[arg(long)]
        reason: String,
    },
    /// End a research plan before every box is ticked by recording why:
    /// budget spent, saturation, or the question is answered. Research plans
    /// only; the plan then counts as complete.
    Stop {
        plan_id: String,
        #[arg(long)]
        reason: String,
    },
    /// Append a pending task to a plan.
    Add {
        plan_id: String,
        /// Task label, e.g. `P4`.
        task: String,
        #[arg(long)]
        text: String,
    },
    /// Migrate v1 TASKS.md blocks to v2 in place (idempotent). Defaults to the
    /// workspace's main TASKS.md; pass a path to target a specific file.
    Migrate {
        #[arg(long)]
        path: Option<std::path::PathBuf>,
    },
    /// List all plans in the workspace with progress.
    List,
    /// Print one plan's tasks.
    Get { plan_id: String },
    /// Tell Fleet's orphan reviver to leave a genuinely blocked plan alone for
    /// a while. Without it, a plan with pending P-tasks and no responsible
    /// session gets a fresh session woken for it after 30 minutes.
    Snooze {
        plan_id: String,
        /// How long, one unit: `30m`, `8h`, `3d` (max 14d).
        #[arg(long = "for")]
        duration: String,
        /// What the plan is blocked on. Shown to the boss in the plan view.
        #[arg(long)]
        reason: String,
    },
    /// Lift a plan's snooze.
    Unsnooze { plan_id: String },
    /// Show what the orphan reviver would conclude right now for every
    /// recently claimed plan with pending work (read-only).
    Orphans {
        #[arg(long)]
        json: bool,
    },
}

/// Where `wiki publish` / `artifact add` file the item: one of the project's
/// library folders (see `folders`), or a new one with a reason.
#[derive(clap::Args, Clone, Debug, Default)]
pub(crate) struct FilingFlags {
    /// Library folder to file into: a path from `folders` (its doc prefix or
    /// a unique leaf name also work). Required unless re-publishing an
    /// existing item.
    #[arg(long)]
    pub folder: Option<String>,
    /// Create --folder because no existing folder fits (needs --description
    /// and --reason; the user reviews every folder an agent creates).
    #[arg(long)]
    pub new_folder: bool,
    /// With --new-folder: why none of the existing folders fits.
    #[arg(long)]
    pub reason: Option<String>,
    /// With --new-folder: one line on what belongs in the new folder.
    #[arg(long)]
    pub description: Option<String>,
}

impl FilingFlags {
    pub(crate) fn args(&self) -> claw_fleet_core::library_filing::FilingArgs {
        let clean = |v: &Option<String>| {
            v.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string)
        };
        claw_fleet_core::library_filing::FilingArgs {
            folder: clean(&self.folder),
            new_folder: self.new_folder,
            reason: clean(&self.reason),
            description: clean(&self.description),
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum ArtifactCommands {
    /// Store one file in the artifact library. Add it as soon as it is
    /// produced: deliverables are usually written inside a `.worktrees/<id>`
    /// checkout that is deleted when the plan merges.
    Add {
        /// Path to the file. One file, not a directory — zip a folder first.
        path: std::path::PathBuf,
        /// Display name on the card. Default: the filename.
        #[arg(long)]
        title: Option<String>,
        /// One line on what this is and who it is for.
        #[arg(long)]
        note: Option<String>,
        /// Workspace to tag it with. Default: current directory.
        #[arg(long)]
        workspace: Option<std::path::PathBuf>,
        /// Output the stored artifact's metadata as JSON
        #[arg(long)]
        json: bool,        #[command(flatten)]
        filing: FilingFlags,
    },
    /// List the project's library folders an artifact can be filed into
    Folders {
        /// Workspace whose project to list. Default: current directory.
        #[arg(long)]
        workspace: Option<std::path::PathBuf>,
    },
    /// List artifacts from the current workspace, newest first (--all for
    /// every workspace)
    #[command(alias = "ls")]
    List {
        /// List artifacts from every workspace
        #[arg(long)]
        all: bool,
        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Show one artifact's metadata
    Get {
        /// Artifact id
        id: String,
        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Copy an artifact's bytes out of the store to a path of your choosing
    Export {
        /// Artifact id
        id: String,
        /// Destination path
        dest: std::path::PathBuf,
    },
    /// Remove an artifact and its stored bytes
    #[command(alias = "rm")]
    Delete {
        /// Artifact id
        id: String,
    },
    /// Create a read-only public share link to one or more artifacts. Live
    /// immediately; anyone with the link can open it without logging in. One
    /// id links straight to the file; several make one package page with a
    /// download-all zip. Revocable on the deliverables page.
    Share {
        /// Artifact ids, in the order the recipient should see them
        #[arg(required = true)]
        ids: Vec<String>,
        /// How long the link lives: 1d, 7d, 30d or never. Required, no default.
        #[arg(long)]
        expiry: Option<String>,
        /// Package title shown on the link's page. Default: the first
        /// artifact's title.
        #[arg(long)]
        title: Option<String>,
        /// Output the created link as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum LibraryCommands {
    /// Summarize every library item that has no AI summary yet (docs, text
    /// artifacts, images, videos by their poster frame), at a bounded concurrency and without the background
    /// worker's hourly cap. Resumable: run it again after an interruption and it
    /// continues, with its cost and failures carried over.
    Backfill {
        /// Only show how many items are due and the estimated cost.
        #[arg(long)]
        dry_run: bool,
        /// Calls at once (at most 3).
        #[arg(long, default_value_t = 3)]
        concurrency: usize,
        /// Stop after this many items (a smoke run; the next run resumes).
        #[arg(long)]
        limit: Option<usize>,
        /// Output JSON.
        #[arg(long)]
        json: bool,
    },
    /// Every project in the library with its doc/artifact counts, how many
    /// are unfiled, whether it has a folder schema or a re-file batch, and
    /// whether re-filing would take it (temp dirs, the home dir, deleted
    /// projects and projects with under 5 unfiled items are skipped).
    Workspaces {
        /// Output JSON.
        #[arg(long)]
        json: bool,
    },
    /// Re-file a project's unfiled docs and artifacts into its folder schema
    /// (drafting one when it has none), as a batch that can be undone item by
    /// item or whole (`fleet library refile-undo <batch>`, or the desktop's
    /// batch view). Moved docs keep resolving at their old slugs.
    Refile {
        /// Project directory (default: the current directory).
        #[arg(long)]
        workspace: Option<std::path::PathBuf>,
        /// Every healthy project not re-filed yet, one after another.
        #[arg(long, conflicts_with = "workspace")]
        all: bool,
        /// Only show what would be re-filed and the estimated cost.
        #[arg(long)]
        dry_run: bool,
        /// Re-file a project the hygiene check would skip.
        #[arg(long)]
        force: bool,
        /// Output JSON.
        #[arg(long)]
        json: bool,
    },
    /// Undo a re-file (or upload) batch: every item goes back where it was
    /// and the folders the batch created are removed once empty.
    RefileUndo {
        batch: String,
    },
    /// Find AI summaries not written in their project's language (English
    /// summaries in a Chinese project, from before summaries followed the
    /// project) and write them again. The summaries it replaces are backed up
    /// first; `fleet library restore-summaries <backup>` puts them back.
    FixLanguage {
        /// Only list the mismatched summaries and the estimated cost.
        #[arg(long)]
        dry_run: bool,
        /// Calls at once (at most 3).
        #[arg(long, default_value_t = 3)]
        concurrency: usize,
        /// Rewrite at most this many.
        #[arg(long)]
        limit: Option<usize>,
        /// Output JSON.
        #[arg(long)]
        json: bool,
    },
    /// Put back the summaries a `fix-language` run replaced, from the backup
    /// file it printed (under ~/.fleet/library/summary-backups/).
    RestoreSummaries {
        backup: std::path::PathBuf,
    },
    /// Move docs filed before slugs were namespaced per project
    /// (`research/memo`) onto their folder's namespaced prefix
    /// (`<project>/research/memo`). The old slug keeps resolving through a
    /// redirect. Safe to run again; re-filing runs it for its project first.
    MigrateSlugs {
        /// Only this project (default: every project with a folder schema).
        #[arg(long)]
        workspace: Option<std::path::PathBuf>,
        /// Only list what would move.
        #[arg(long)]
        dry_run: bool,
        /// Output JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum WikiCommands {
    /// Publish a .html file, a .md file, or a directory containing an HTML
    /// entry. Re-publishing an existing slug creates a new version (old
    /// versions are kept and stay browsable in the Fleet app).
    Publish {
        /// Path to the .html file, .md file, or directory
        path: std::path::PathBuf,
        /// Doc name (lowercase letters/digits/hyphens). A new doc lands at
        /// `<folder prefix>/<last segment of this>`; naming an existing slug
        /// re-publishes it in place. Default: normalized file/dir name.
        #[arg(long)]
        slug: Option<String>,
        /// Display title. Default: <title> tag / first `# ` heading / slug.
        #[arg(long)]
        title: Option<String>,
        /// Workspace to tag the doc with. Default: current directory.
        #[arg(long)]
        workspace: Option<std::path::PathBuf>,
        /// Output the published doc metadata as JSON
        #[arg(long)]
        json: bool,        #[command(flatten)]
        filing: FilingFlags,
    },
    /// List the project's library folders a doc can be filed into
    Folders {
        /// Workspace whose project to list. Default: current directory.
        #[arg(long)]
        workspace: Option<std::path::PathBuf>,
    },
    /// List wiki docs published from the current workspace, newest first
    /// (--all for every workspace)
    #[command(alias = "ls")]
    List {
        /// Filter by workspace path substring instead of the current workspace
        #[arg(long)]
        workspace: Option<String>,
        /// List docs from every workspace
        #[arg(long, conflicts_with = "workspace")]
        all: bool,
        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Ranked full-text search over wiki docs AND artifacts: titles, folders,
    /// AI summaries, tags and body text (a doc's current version, an
    /// artifact's extracted text). Scoped to the current workspace unless --all.
    #[command(alias = "grep")]
    Search {
        /// Text to look for (case-insensitive; Chinese matches substrings)
        query: String,
        /// Filter by workspace path substring instead of the current workspace
        #[arg(long)]
        workspace: Option<String>,
        /// Search every workspace
        #[arg(long, conflicts_with = "workspace")]
        all: bool,
        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Show one doc's metadata and version history
    Show {
        slug: String,
        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Print a doc's content to stdout — the way to actually read a wiki doc.
    /// Defaults to the entry file of the current version.
    #[command(alias = "get")]
    Cat {
        slug: String,
        /// Version id to read (see `fleet wiki show <slug>`). Default: current.
        #[arg(long)]
        version: Option<String>,
        /// File inside the version, relative to its root (e.g. `assets/app.js`).
        /// Default: the doc's entry file.
        #[arg(long)]
        file: Option<String>,
    },
    /// Remove a doc (all versions), or a single old version with --version
    Rm {
        slug: String,
        /// Remove only this version (refused for the current version)
        #[arg(long)]
        version: Option<String>,
    },
    /// Move a doc into one of its project's library folders. Version history
    /// rides along and the old slug keeps resolving. The target must be in the
    /// schema: `fleet wiki mv overview arch/overview` (when `arch` is a
    /// folder's prefix) or `fleet wiki mv overview --folder 架构`; a new folder
    /// needs --new-folder --folder --description --reason.
    #[command(alias = "move")]
    Mv {
        /// Current slug
        from: String,
        /// New slug; its directory must be a folder's prefix. With --folder,
        /// only its last segment is used (default: the current name)
        to: Option<String>,
        #[command(flatten)]
        filing: FilingFlags,
    },
    /// Retag docs whose workspace was recorded as a session scratchpad
    /// directory (published before scratchpad decoding existed)
    FixWorkspaces {
        /// Output the fixed docs as JSON
        #[arg(long)]
        json: bool,
    },
    /// Manage the agent-guidance block in ~/.claude/CLAUDE.md that tells
    /// agents to publish durable reports/demos via `fleet wiki publish`
    Guidance {
        #[command(subcommand)]
        action: WikiGuidanceCommands,
    },
}

#[derive(Subcommand)]
pub(crate) enum WikiGuidanceCommands {
    /// Write ~/.claude/fleet-wiki-guidance.md and inject its @import into
    /// ~/.claude/CLAUDE.md (idempotent)
    Apply {
        /// Guidance locale: `en` or `zh`
        #[arg(long, default_value = "en")]
        locale: String,
    },
    /// Strip the sentinel block and delete the guidance file (idempotent)
    Remove,
    /// Print whether the guidance is enabled for Fleet sessions (exit 1 if not)
    Status,
}

/// `fleet harness …` — the environment panel's install actions, as commands.
///
/// These exist so all three clients of the data plane can run them, not just
/// the desktop: `/harness_install` and friends spawn these through
/// `proc_runner` and the caller tails `/proc_output` for live progress. The
/// last stdout line carries the typed outcome (see
/// `commands::harness::RESULT_MARKER`).
#[derive(Subcommand)]
pub(crate) enum HarnessCommands {
    /// Install a harness through its official channel, then verify by probing
    Install {
        /// Which harness: `claude-code`, `codex` or `dsh`
        source: String,
    },
    /// Update an installed harness through its own updater
    Update {
        /// Which harness: `claude-code`, `codex` or `dsh`
        source: String,
    },
    /// Bootstrap Node.js into ~/.fleet/node (dsh's npm prerequisite)
    #[command(name = "install-node")]
    InstallNode,
    /// Print the install/login status of every harness as JSON
    Status,
}

#[derive(Subcommand)]
pub(crate) enum PrdDisciplineCommands {
    /// Regenerate the guidance file with the current schema (e.g. after a Fleet
    /// upgrade) and ensure the @import in CLAUDE.md + the prd-context hook.
    /// Idempotent. The desktop app does this automatically; this is the CLI
    /// equivalent for headless / scripted refreshes.
    Apply {
        /// How the assistant addresses the user (interpolated into the guidance).
        #[arg(long, default_value = "Boss")]
        title: String,
        /// Guidance locale: `en` or `zh`.
        #[arg(long, default_value = "en")]
        locale: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum ModelGuidanceCommands {
    /// Write ~/.claude/fleet-model-guidance.md and inject its @import into
    /// ~/.claude/CLAUDE.md (idempotent)
    Apply {
        /// Guidance locale: `en` or `zh`
        #[arg(long, default_value = "en")]
        locale: String,
    },
    /// Strip the sentinel block and delete the guidance file (idempotent)
    Remove,
    /// Print whether the guidance is enabled for Fleet sessions (exit 1 if not)
    Status,
}

#[derive(Subcommand)]
pub(crate) enum SessionTitleGuidanceCommands {
    /// Write ~/.claude/fleet-session-title.md and inject its @import into
    /// ~/.claude/CLAUDE.md (idempotent)
    Apply {
        /// What agents call the user (defaults to the locale's "Boss")
        #[arg(long, default_value = "")]
        title: String,
        /// Guidance locale: `en` or `zh`
        #[arg(long, default_value = "en")]
        locale: String,
    },
    /// Strip the sentinel block and delete the guidance file (idempotent)
    Remove,
    /// Print whether the guidance is enabled for Fleet sessions (exit 1 if not)
    Status,
}

/// Subcommands an agent drives on purpose (the CLI twins of the `fleet__*`
/// MCP tools, plus steering other sessions). Hook entry points (`guard`,
/// `hook-event`, `prd-context`, …) are deliberately absent: they fire on every
/// tool call and `hooks.jsonl` / `hook-timing.jsonl` already record them.
const TRACED_SUBCOMMANDS: &[&str] = &[
    "plan", "spawn", "handoff", "loop", "cron", "watch", "schedule", "notes", "history", "wiki",
    "artifact", "send", "interrupt", "stop", "agents", "agent", "search", "memory",
];

/// Record a `start` [`claw_fleet_core::call_trace`] entry for an agent-facing
/// invocation made from inside a session. Only `start`: the command's many
/// `process::exit` paths skip any epilogue.
fn trace_agent_facing_invocation() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let Some(sub) = argv.first() else { return };
    if !TRACED_SUBCOMMANDS.contains(&sub.as_str()) {
        return;
    }
    let Some(sid) = claw_fleet_core::codex_launch::resolve_fleet_session_id_from_env() else {
        return;
    };
    let _ = claw_fleet_core::call_trace::CallTrace::begin(
        &sid,
        "cli",
        sub,
        &serde_json::json!({ "argv": argv }),
    );
}

/// Inside an incognito session (its environment carries
/// `claw_fleet_core::incognito::ENV`), refuse every subcommand that reads other
/// sessions, history, memory or the account — the CLI faces of the MCP tools
/// the session does not get.
fn refuse_in_incognito() {
    if std::env::var_os(claw_fleet_core::incognito::ENV).is_none_or(|v| v.is_empty()) {
        return;
    }
    let Some(sub) = std::env::args().nth(1) else {
        return;
    };
    let action = std::env::args().nth(2);
    if !claw_fleet_core::incognito::cli_allows(&sub, action.as_deref()) {
        eprintln!("{}", claw_fleet_core::incognito::cli_refusal(&sub));
        std::process::exit(1);
    }
}

fn main() {
    claw_fleet_core::console::init_utf8();

    // `fleet fleet-proc-host <id>` — re-exec target for detached workspace
    // command hosts (see `claw_fleet_core::proc_runner`). Intercepted before
    // clap so the marker never collides with real subcommands.
    {
        let args: Vec<String> = std::env::args().collect();
        if args.len() >= 3 && args[1] == claw_fleet_core::proc_runner::HOST_ARGV_MARKER {
            claw_fleet_core::proc_runner::host_main(&args[2]);
        }
        // Per-turn stdin holder for headless claude sessions (see
        // `claw_fleet_core::claude_host`).
        if args.len() >= 2 && args[1] == claw_fleet_core::claude_host::HOST_ARGV_MARKER {
            claw_fleet_core::claude_host::host_main();
        }
        if let Ok(exe) = std::env::current_exe() {
            claw_fleet_core::claude_host::register_host_exe(exe);
        }
    }

    trace_agent_facing_invocation();
    refuse_in_incognito();

    let cli = Cli::parse();

    if !matches!(
        cli.command,
        Commands::Serve { .. } | Commands::WebUi { .. } | Commands::Mcp | Commands::Acp { .. }
    ) {
        claw_fleet_core::dsh_source::disable_event_watcher();
    }

    match cli.command {
        Commands::Agents { all, json } => commands::agents::cmd_agents(all, json),
        Commands::Agent { id, json } => commands::agents::cmd_agent(&id, json),
        Commands::Stop { id, force } => commands::agents::cmd_stop(&id, force),
        Commands::Interrupt { id } => commands::agents::cmd_interrupt(&id),
        Commands::Send { id, text } => commands::agents::cmd_send(&id, &text.join(" ")),
        Commands::Account { json } => commands::account::cmd_account(json),
        Commands::Harness { action } => match action {
            HarnessCommands::Install { source } => commands::harness::cmd_harness_install(&source),
            HarnessCommands::Update { source } => commands::harness::cmd_harness_update(&source),
            HarnessCommands::InstallNode => commands::harness::cmd_harness_install_node(),
            HarnessCommands::Status => commands::harness::cmd_harness_status(),
        },
        Commands::Speed { json } => commands::agents::cmd_speed(json),
        Commands::Memory { file, json } => commands::memory::cmd_memory(file, json),
        Commands::Artifact { action } => commands::artifact::cmd_artifact(action),
        Commands::Wiki { action } => commands::wiki::cmd_wiki(action),
        Commands::Library { action } => commands::library::cmd_library(action),
        Commands::Job { action } => commands::job::cmd_job(action),
        Commands::Resource { action } => commands::resource::cmd_resource(action),
        Commands::Notes { action, session } => commands::notes::cmd_notes(action, session.as_deref()),
        Commands::History { action } => commands::notes::cmd_history(action),
        Commands::Task { action, session } => commands::notes::cmd_task(action, session.as_deref()),
        Commands::Search { query, limit, json } => commands::search::cmd_search(&query.join(" "), limit, json),
        Commands::Audit { level, filter, json } => commands::audit::cmd_audit(&level, filter.as_deref(), json),
        Commands::Report { date, backfill, regenerate, lessons, drift, drift_chain, json, lang } => {
            commands::report::cmd_report(date, backfill, regenerate, lessons, drift, drift_chain, json, &lang)
        }
        Commands::Serve { port, token, port_file } => {
            commands::serve::cmd_serve(port, token, port_file)
        }
        Commands::WebUi { port, web_root, host, lan, port_file } => {
            commands::serve::cmd_webui(port, web_root, host, lan, port_file)
        }
        Commands::Skill { action } => match action {
            SkillCommands::Install => commands::skill::cmd_skill_install(),
            SkillCommands::Status { json } => commands::skill::cmd_skill_status(json),
            SkillCommands::Sync { apply, json } => commands::skill::cmd_skill_sync(apply, json),
            SkillCommands::Adopt { path, json } => commands::skill::cmd_skill_adopt(&path, json),
            SkillCommands::Unlink { slug, target, json } => {
                commands::skill::cmd_skill_unlink(&slug, target.into(), json)
            }
        },
        Commands::Guard { action } => match action {
            None => commands::guard::cmd_guard(),
            Some(GuardCommands::ListRules { json }) => commands::guard::cmd_guard_list_rules(json),
            Some(GuardCommands::RemoveRule { id }) => commands::guard::cmd_guard_remove_rule(&id),
        },
        Commands::Elicitation => commands::guard::cmd_elicitation(),
        Commands::Mcp => commands::guard::cmd_mcp(),
        Commands::AgyHook { event } => {
            use std::io::Read;
            let mut input = String::new();
            let _ = std::io::stdin().read_to_string(&mut input);
            let payload = serde_json::from_str(&input).unwrap_or(serde_json::Value::Null);
            let out = claw_fleet_core::agy_hooks::handle_hook(&event, &payload);
            println!("{out}");
        }
        Commands::ParkedInterrupt {
            session,
            tool_use_id,
            transcript,
            from,
        } => claw_fleet_core::parked::ResultWatch {
            session_id: session,
            tool_use_id,
            transcript: transcript.zip(from),
        }
        .interrupt_once_recorded(),
        Commands::LaunchArgs { workspace, existing } => {
            let args = claw_fleet_core::claude_launch::fleet_launch_args_local(&existing, &workspace);
            println!("{}", serde_json::to_string(&args).unwrap_or_else(|_| "[]".into()));
        }
        Commands::Acp { url, token } => {
            commands::acp::cmd_acp(url.as_deref(), token.as_deref())
        }
        Commands::PlanApproval => commands::guard::cmd_plan_approval(),
        Commands::PrdContext => commands::prd::cmd_prd_context(),
        Commands::CtxReminder => commands::prd::cmd_ctx_reminder(),
        Commands::NotesHint => commands::notes::cmd_notes_hint(),
        Commands::RecentSessions => commands::recent_sessions::cmd_recent_sessions(),
        Commands::DshContext {
            cwd,
            session,
            title,
            locale,
            ctx_used,
            ctx_window,
            ctx_model,
        } => commands::dsh::cmd_dsh_context(
            cwd,
            session,
            &title,
            &locale,
            ctx_used,
            ctx_window,
            ctx_model,
        ),
        Commands::WakeupGuard => commands::guard::cmd_wakeup_guard(),
        Commands::IncognitoGuard => {
            use std::io::Read;
            let mut input = String::new();
            let _ = std::io::stdin().read_to_string(&mut input);
            if let Some(out) = claw_fleet_core::incognito::guard_hook_output(&input) {
                println!("{out}");
            }
        }
        // Best-effort like the unix `cat >>` hook it replaces: a failed append
        // must not surface as a hook error to Claude Code.
        Commands::HookEvent => {
            let _ = claw_fleet_core::hooks::append_hook_event(&mut std::io::stdin().lock());
        }
        Commands::WinInterrupt { pid } => {
            #[cfg(windows)]
            {
                if let Err(e) = claw_fleet_core::session::deliver_console_ctrl_c(pid) {
                    eprintln!("win-interrupt {pid}: {e}");
                    std::process::exit(1);
                }
            }
            #[cfg(not(windows))]
            {
                eprintln!("win-interrupt {pid}: Windows-only helper");
                std::process::exit(1);
            }
        }
        // A subcommand this build has never heard of. Hooks and the dsh plugin
        // bake an absolute fleet path into files that outlive the binary they
        // named, so this is the skew arrival point, not a typo arrival point.
        Commands::Unknown(argv) => {
            let name = argv.first().map(String::as_str).unwrap_or("");
            let code = claw_fleet_core::hooks::unknown_subcommand_exit_code(
                std::io::stdin().is_terminal(),
            );
            if code == 0 {
                claw_fleet_core::log_debug(&format!(
                    "fleet: ignoring unknown subcommand '{name}' from a non-interactive \
                     caller — this binary is older than the config that names it"
                ));
            } else {
                eprintln!(
                    "error: unrecognized subcommand '{name}'\n\n\
                     Usage: fleet <COMMAND>\n\n\
                     For more information, try '--help'."
                );
            }
            std::process::exit(code);
        }
        Commands::Session { action } => match action {
            SessionCommands::Idle => commands::session::cmd_session_idle(),
            SessionCommands::Resume => commands::session::cmd_session_resume(),
            SessionCommands::CodexNotify { payload } => {
                commands::session::cmd_codex_notify(&payload)
            }
        },
        Commands::Plan { action, workspace, session } => {
            commands::plan::cmd_plan(action, workspace.as_deref(), session.as_deref())
        }
        Commands::Spawn { prompt, workspace, title, model, effort, step, plan, session, incognito } => {
            commands::spawn::cmd_spawn(
                &prompt,
                workspace.as_deref(),
                title.as_deref(),
                model.as_deref(),
                effort.as_deref(),
                step.as_deref(),
                plan.as_deref(),
                session.as_deref(),
                incognito,
            )
        }
        Commands::Handoff {
            note,
            plan,
            next,
            model,
            effort,
            goal,
            goal_reason,
            action,
            session,
        } => commands::handoff::cmd_handoff(
            note.as_deref(),
            plan.as_deref(),
            next.as_deref(),
            model.as_deref(),
            effort.as_deref(),
            goal.as_deref(),
            goal_reason.as_deref(),
            action,
            session.as_deref(),
        ),
        Commands::Loop { action, session } => commands::loop_cmd::cmd_loop(action, session.as_deref()),
        Commands::Watch { action, session } => commands::watch::cmd_watch(action, session.as_deref()),
        Commands::Schedule { action, session } => commands::schedule::cmd_schedule(action, session.as_deref()),
        Commands::Bootstrap { locale, title, model, json } => {
            commands::bootstrap::cmd_bootstrap(locale, title, model, json)
        }
        Commands::PrdDiscipline { action } => match action {
            PrdDisciplineCommands::Apply { title, locale } => {
                commands::prd::cmd_prd_discipline_apply(&title, &locale)
            }
        },
        Commands::ModelGuidance { action } => match action {
            ModelGuidanceCommands::Apply { locale } => {
                match claw_fleet_core::model_guidance::apply_model_guidance(&locale) {
                    Ok(()) => println!(
                        "Model guidance installed (~/.claude/fleet-model-guidance.md + CLAUDE.md import)."
                    ),
                    Err(e) => {
                        eprintln!("Error: {e}");
                        std::process::exit(1);
                    }
                }
            }
            ModelGuidanceCommands::Remove => {
                match claw_fleet_core::model_guidance::remove_model_guidance() {
                    Ok(()) => println!("Model guidance removed."),
                    Err(e) => {
                        eprintln!("Error: {e}");
                        std::process::exit(1);
                    }
                }
            }
            ModelGuidanceCommands::Status => {
                if claw_fleet_core::control_plane_prefs::is_enabled(
                    claw_fleet_core::control_plane_prefs::Feature::ModelGuidance,
                ) {
                    println!("enabled");
                } else {
                    println!("disabled");
                    std::process::exit(1);
                }
            }
        },
        Commands::SessionTitleGuidance { action } => match action {
            SessionTitleGuidanceCommands::Apply { title, locale } => {
                match claw_fleet_core::session_title_guidance::apply_session_title_guidance(
                    &title, &locale,
                ) {
                    Ok(()) => println!(
                        "Session-title guidance installed (~/.claude/fleet-session-title.md + CLAUDE.md import)."
                    ),
                    Err(e) => {
                        eprintln!("Error: {e}");
                        std::process::exit(1);
                    }
                }
            }
            SessionTitleGuidanceCommands::Remove => {
                match claw_fleet_core::session_title_guidance::remove_session_title_guidance() {
                    Ok(()) => println!("Session-title guidance removed."),
                    Err(e) => {
                        eprintln!("Error: {e}");
                        std::process::exit(1);
                    }
                }
            }
            SessionTitleGuidanceCommands::Status => {
                if claw_fleet_core::control_plane_prefs::is_enabled(
                    claw_fleet_core::control_plane_prefs::Feature::SessionTitleGuidance,
                ) {
                    println!("enabled");
                } else {
                    println!("disabled");
                    std::process::exit(1);
                }
            }
        },
    }

    // A one-shot command may have started the authenticated machine-level dsh
    // service. Leave it for the desktop/next CLI process to adopt; terminating
    // it here would interrupt turns merely because `fleet agents` returned.
}

#[cfg(test)]
mod parked_interrupt_args_tests {
    use super::*;
    use clap::Parser;

    /// The hooks hand their wait to a detached child through
    /// `ResultWatch::to_args`; the subcommand must read back the same watch.
    #[test]
    fn parked_interrupt_parses_what_result_watch_emits() {
        let watch = claw_fleet_core::parked::ResultWatch {
            session_id: "sess-1".into(),
            tool_use_id: Some("toolu_X".into()),
            transcript: Some(("/tmp/t.jsonl".into(), 4096)),
        };
        let argv = std::iter::once("fleet".to_string()).chain(watch.to_args());
        let cli = Cli::try_parse_from(argv).expect("parked-interrupt args parse");
        match cli.command {
            Commands::ParkedInterrupt {
                session,
                tool_use_id,
                transcript,
                from,
            } => {
                assert_eq!(session, "sess-1");
                assert_eq!(tool_use_id.as_deref(), Some("toolu_X"));
                assert_eq!(transcript.zip(from), watch.transcript);
            }
            _ => panic!("expected the parked-interrupt subcommand"),
        }
    }
}
