//! MCP tool defs + handlers for the Fleet *control* commands (plan / handoff /
//! watch / loop / schedule / wiki), the "remote-necessary set" an agent drives
//! during a PRD plan.
//!
//! # Why these are MCP tools
//!
//! In an rca **remote** workspace session, an agent's `Bash` `fleet …` is
//! wrapped as `/bin/zsh -c '…'` and routed by cwd to the remote executor, which
//! has no `fleet` → exit 127. An MCP `tools/call` never touches the shell or
//! `spawn_route`: it is JSON-RPC to the local `fleet mcp` server, which owns the
//! local `~/.fleet/*` state and the local TASKS.md (managed by the local
//! `prd-context` hook). So the control commands work remotely only as MCP tools.
//!
//! # Conditional registration
//!
//! [`control_tool_defs`] is appended to `tools/list` **only for Fleet-owned
//! sessions** (`launch_spec::was_fleet_spawned`). A user's hand-launched
//! `claude` never sees these tools and keeps using the `fleet` CLI — so "Fleet
//! sessions go through MCP, non-Fleet through the CLI" holds at the
//! tool-visibility layer with zero per-session guidance.
//!
//! Each group is one tool (`fleet__plan`, …) with an `action` discriminator plus
//! flat params, mirroring the CLI subcommand structure the guidance already
//! teaches. Handlers resolve inherited launch context and session focus exactly
//! as the CLI does (they share [`crate::plan_ops`] and
//! [`crate::session::inherit_launch_context`]), so behavior is identical across
//! the two front ends.

use serde_json::{json, Value};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Names of the control tools, in `tools/list` order.
pub const CONTROL_TOOL_NAMES: [&str; 15] = [
    "fleet__spawn",
    "fleet__plan",
    "fleet__handoff",
    "fleet__watch",
    "fleet__loop",
    "fleet__schedule",
    "fleet__wiki",
    "fleet__artifact",
    "fleet__inspect",
    "fleet__control",
    "fleet__notes",
    "fleet__history",
    "fleet__job",
    "fleet__task",
    "fleet__resource",
];

/// True when `name` is one of the control tools this module owns.
pub fn is_control_tool(name: &str) -> bool {
    CONTROL_TOOL_NAMES.contains(&name)
}

/// Control tools that write against the **calling session's id**, paired with a
/// clause naming what such a write does to the parent. A subagent shares its
/// parent's session id (see [`crate::subagent_caller`]), so for these — and only
/// these — a sidechain call lands on the parent and must be refused.
///
/// The rest are workspace- or content-scoped: `fleet__wiki` / `fleet__artifact`
/// publish into the workspace's library, `fleet__inspect` / `fleet__history`
/// read, `fleet__control` drives other sessions explicitly by id, and
/// `fleet__notes` writes the shared per-session scratchpad a subagent is welcome
/// to append to. `parent_scoped_control_tools_are_classified` keeps the split
/// honest when a tool is added.
pub const PARENT_SCOPED_CONTROL_TOOLS: [(&str, &str); 5] = [
    ("fleet__plan", "moved your PARENT session's plan focus"),
    (
        "fleet__handoff",
        "registered a relay on your PARENT session — it would be replaced by a fresh session \
         carrying your note the moment it ends its turn",
    ),
    (
        "fleet__watch",
        "registered a watch that resumes your PARENT session",
    ),
    (
        "fleet__loop",
        "attached a recurring loop to your PARENT session",
    ),
    (
        "fleet__schedule",
        "attached a scheduled run to your PARENT session",
    ),
];

/// `Some(effect clause)` when `name` writes against the calling session's id.
pub fn parent_scoped_effect(name: &str) -> Option<&'static str> {
    PARENT_SCOPED_CONTROL_TOOLS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, e)| *e)
}

/// The control-tool definitions, appended to `tools/list` for Fleet-owned
/// sessions only.
pub fn control_tool_defs() -> Vec<Value> {
    vec![
        spawn_tool_def(),
        plan_tool_def(),
        handoff_tool_def(),
        watch_tool_def(),
        loop_tool_def(),
        schedule_tool_def(),
        wiki_tool_def(),
        artifact_tool_def(),
        crate::mcp_inspect::inspect_tool_def(),
        crate::mcp_inspect::control_tool_def(),
        notes_tool_def(),
        history_tool_def(),
        job_tool_def(),
        task_tool_def(),
        resource_tool_def(),
    ]
}

// ── Tool definitions ─────────────────────────────────────────────────────────

fn notes_tool_def() -> Value {
    json!({
        "name": "fleet__notes",
        "description": "Private notes that survive context compaction and handoff relays (Fleet's local analogue of Codex's `notes` tool). They exist so what the user asked for is not lost across a long relay. Keep `checkpoint.md` to exactly two kinds of entry, recorded as they come up: (1) requirements, preferences and conclusions the user stated or agreed to (keep their own words where you can); (2) traps you hit that are likely to bite again (symptom, cause, how to avoid). Never record progress, what you did, next steps or TODOs — TASKS.md, git and the handoff note hold those. Rewrite, do not append: when a requirement changes, `edit` that entry instead of appending a contradicting one; merge duplicates; delete only what the user explicitly withdrew. Keep it under ~5,000 bytes: after a compaction and at the start of each relay hop Fleet re-injects checkpoint.md, and only that much fits whole. Other paths are for reference material read on demand. Paths are virtual (relative, `/`-separated, no `.`/`..`); every file stays ≤ 1,000,000 bytes. Reads see this session's notes plus its handoff predecessors'; writes go to this session only (a successor's first edit/append of an inherited path starts from the predecessor's copy). Internal bookkeeping: do not narrate notes to the user. Actions: write (replace whole file), edit (replace one exact occurrence of old_text with new_text), append, read (optional start_line/stop_line, 1-based inclusive, negative counts from the end), list (optional prefix), search (case-sensitive literal substring).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["write", "edit", "append", "read", "list", "search"]},
                "path": {"type": "string", "description": "Virtual note path, e.g. `checkpoint.md` or `bugs/tokenizer.md`. Required for write/edit/append/read."},
                "text": {"type": "string", "description": "Text to write or append, exactly as provided. Required for write/append."},
                "old_text": {"type": "string", "description": "edit: exact text to replace; must occur exactly once in the note."},
                "new_text": {"type": "string", "description": "edit: replacement text (empty string deletes old_text)."},
                "start_line": {"type": "integer", "description": "read: first line to return (1-based, inclusive; negative = from the end)."},
                "stop_line": {"type": "integer", "description": "read: last line to return (1-based, inclusive; negative = from the end)."},
                "prefix": {"type": "string", "description": "list/search: only paths starting with this prefix."},
                "query": {"type": "string", "description": "search: case-sensitive literal substring. Required for search."},
                "max_files": {"type": "integer", "description": "search: max matching files (default 10)."},
                "max_matches_per_file": {"type": "integer", "description": "search: max matching lines per file (default 5)."}
            },
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

fn history_tool_def() -> Value {
    json!({
        "name": "fleet__history",
        "description": "Read-only recovery of this session's own transcript — and its handoff predecessors', plus any session the boss referenced with an @ mention — after context compaction (Fleet's local analogue of Codex's `history` tool). `search` full-text-searches user/assistant text, thinking and tool names and returns hits with a session id and line number; `read` renders one record by that line number, including tool inputs and tool results, paged by offset_chars/limit_chars. Use it to recover details a compaction summary dropped (\"what exactly did that build print\", \"what did the boss say verbatim\"). Covers Claude Code transcripts and Codex rollouts on this machine (not an rca remote workspace's). Internal bookkeeping: do not narrate this tool to the user. Actions: search (query, optional limit), read (line_no, optional session/offset_chars/limit_chars).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["search", "read"]},
                "query": {"type": "string", "description": "search: terms (implicit AND; CJK substrings work). Required for search."},
                "limit": {"type": "integer", "description": "search: max hits (default 20)."},
                "session": {"type": "string", "description": "read: session id the line belongs to (from a search hit). Defaults to this session; must be this session or a handoff predecessor."},
                "line_no": {"type": "integer", "description": "read: 1-based transcript line from a search hit. Required for read."},
                "offset_chars": {"type": "integer", "description": "read: character offset to start at (default 0); the previous read tells you the next one."},
                "limit_chars": {"type": "integer", "description": "read: max characters to return (default 4000)."}
            },
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

fn plan_tool_def() -> Value {
    json!({
        "name": "fleet__plan",
        "description": "Manage this workspace's TASKS.md PRD plans (the durable macro plan) and record which session works which plan/P. Use this instead of the `fleet plan` CLI. Actions: check/uncheck (tick a P's checkbox), create (new plan block), add (append a task), resume (claim focus on an existing plan), replan (replace the plan's still-pending P-tasks with `tasks`, recording `reason`; ticked ones stay — for when findings make the old split wrong, the normal move in a research plan), stop (research plans only: end the plan early by recording `reason` — budget spent, saturation, or question answered; it then counts as complete), migrate (v1→v2), list, get, snooze (tell Fleet's orphan reviver to leave a genuinely blocked plan alone for `duration`, with a `reason` the boss will read), unsnooze.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["check", "uncheck", "create", "add", "resume", "replan", "stop", "migrate", "list", "get", "snooze", "unsnooze"]},
                "plan_id": {"type": "string", "description": "Plan sentinel id (kebab-case). Required for check/uncheck/create/add/resume/replan/stop/get/snooze/unsnooze."},
                "task": {"type": "string", "description": "P-task id like \"P2\". Required for check/uncheck/add; optional for resume."},
                "title": {"type": "string", "description": "Plan title. Required for create."},
                "parent": {"type": "string", "description": "Parent plan id (create only). Usually unnecessary: a plan authored while you are executing another plan already defaults to being that plan's child, and Fleet points you back at the parent once this plan completes. Pass this only to attach it somewhere other than the plan you are currently on."},
                "root": {"type": "boolean", "description": "Start a new top-level tree instead of attaching to the plan you are currently executing (create only). Needs root_reason whenever you are on a plan; with no plan in flight it is the default anyway and this flag is a no-op."},
                "root_reason": {"type": "string", "description": "Why this work does not belong under the plan you are currently executing (create only). Required alongside root while you are on a plan, so leaving its tree costs a moment's thought instead of being the path of least resistance. Never valid with parent."},
                "kind": {"type": "string", "enum": ["exec", "explore", "research"], "description": "What the P-tasks are for (create only, default exec). `exec` changes code; `explore` investigates and its deliverable is the exec child plans it spawns, not edits of its own — use it so an exploration's findings can't silently redefine the implementation; `research` produces knowledge itself (a wiki report with conclusions, evidence, confidence), needs no child plans or worktree, may be replanned as findings arrive and stopped once the answer is good enough."},
                "text": {"type": "string", "description": "Task text. Required for add."},
                "tasks": {"type": "array", "items": {"type": "string"}, "description": "replan only: the new P-task texts, in order, without `**Pn**` labels — Fleet numbers them on from the last ticked P."},
                "duration": {"type": "string", "description": "snooze only: how long, one unit — `30m`, `8h`, `3d` (max 14d). Pick the time by which the blocker could plausibly clear."},
                "reason": {"type": "string", "description": "Required for snooze/replan/stop and recorded where the boss reads it. snooze: what the plan is blocked on (the boss's decision, a login, a deploy window, a real device...). replan: what finding made the old P-tasks wrong. stop: why the research is done — budget spent, saturation (the last round produced no new finding), or the question is answered."},
                "workspace": workspace_arg_schema("whose TASKS.md to act on")
            },
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

fn handoff_tool_def() -> Value {
    json!({
        "name": "fleet__handoff",
        "description": "Register a session relay (接力), or read the relay chain this session sits on. The successor is spawned by the Stop hook the moment this session yields its turn. Use this instead of the `fleet handoff` CLI. Actions: register (--note is required; --plan/--next/--model/--effort optional), show, cancel, list. Reach for `show` whenever the work predates your own session — a relayed session's plan is often NOT where the chain started, so \"what did the boss originally ask?\" is answered by hop 1 of `show`, not by the plan you happen to be executing.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["register", "show", "cancel", "list"], "default": "register"},
                "session": {"type": "string", "description": "Session whose chain to show (show only; defaults to this session)."},
                "note": {"type": "string", "description": "The chain's handoff brief — conclusions aligned with the user, gotchas, what's done, what's next, key files. It is one document every hop revises: start from the version you opened with (or `show`), keep the alignment and gotchas, rewrite progress and next step. Required for register."},
                "plan": {"type": "string", "description": "Plan id to attribute the successor to."},
                "next": {"type": "string", "description": "P-task the successor resumes at (requires plan)."},
                "model": {"type": "string", "description": "Override the successor's model (else inherits this session's). Naming another harness's model relays on THAT harness: `gpt-…` / `profile:<name>` → codex, `claude-…` → claude, `<provider>/<model>` → dsh. Effort then resets to that harness's default unless you pass one."},
                "effort": {"type": "string", "description": "Override the successor's effort (low|medium|high|max)."},
                "goal": {"type": "string", "description": "The STAGE goal — one sentence of \"this stage is done when …\" for the step the successor picks up. It is stored on the relay chain only and never becomes the task's goal: the task's goal (the finish line, set by the kickoff card or `fleet__task set`) is what every hop is judged against, and a stage is one step toward it. Omit (or repeat the same text) to leave the current stage goal alone; state a new one whenever the work moves to the next stage. If the task has no goal yet, write it with `fleet__task action=set` before handing off — this field cannot stand in for it."},
                "goalReason": {"type": "string", "description": "Optional: why the stage goal changed, kept with the chain's stage history."}
            },
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

fn task_tool_def() -> Value {
    json!({
        "name": "fleet__task",
        "description": "Define the task this conversation is working on. A task starts undecided; you never label its type yourself — the boss settles it. Once the conversation has made clear what the job is, and before you start researching (looking things up, spawning sub-tasks, running experiments), call `kickoff` with the task's goal and the research plan's first step: it raises a kickoff card offering 开工 / 改一下再开 / 还没聊完 and waits for the answer. Only 开工 makes this a research task, records the task goal shown on the card, creates its `kind=research` plan (one P per sub-question, with an empty findings ledger) and returns the research workflow; any other answer comes back to you as-is and writes nothing. `set` writes the task goal (one sentence of \"the work is done when …\" for the WHOLE task, not the stage in hand — it is the finish line every relay hop is judged against; replacing a goal needs `goalReason`). A task that did not go through a kickoff card gets its goal from `set`, as soon as the job is clear and before the first handoff. Only the task's main conversation may `kickoff` or `set`; a sub-task can `get`. When the boss asks for something unrelated to the current goal, `split` it into a NEW top-level task instead of mixing two goals in one; `split` (with `workspace`) is also how work moves on to its own project as a task the boss sees there — `fleet__spawn` only ever starts a sub-task of yours. Actions: kickoff (goal, question, subquestions, budget, stop, deliverable — all required), set (goal; goalReason when replacing a goal), get, split (prompt required — the new task's full brief; title/goal/workspace optional).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["kickoff", "set", "get", "split"]},
                "question": {"type": "string", "description": "kickoff: the research question, one sentence."},
                "subquestions": {"type": "array", "items": {"type": "string"}, "minItems": 1, "description": "kickoff: how the question splits; each becomes a P-task of the research plan."},
                "budget": {"type": "string", "enum": ["self", "2-4", "5+"], "description": "kickoff: fan-out tier — self = look it up yourself; 2-4 sub-agents for a comparison; 5+ for complex research."},
                "stop": {"type": "string", "description": "kickoff: the stop condition — when the answer is good enough to end."},
                "deliverable": {"type": "string", "enum": ["wiki", "reply"], "description": "kickoff: where the result goes — a wiki report, or a conclusion in the conversation."},
                "goal": {"type": "string", "description": "kickoff/set/split: the task's goal — one sentence of \"the work is done when …\" for the whole task (not one stage of it)."},
                "goalReason": {"type": "string", "description": "set only: why you are replacing a goal the task already has. Required for a change; tell the boss you changed it."},
                "prompt": {"type": "string", "description": "split only: the new task's complete brief, including whatever context it needs from this conversation. Required for split."},
                "title": {"type": "string", "description": "split only: a short title for the new task."},
                "workspace": workspace_arg_schema("the new task runs in (split only)")
            },
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

fn job_tool_def() -> Value {
    json!({
        "name": "fleet__job",
        "description": "Run a long shell command (a full test suite, a build, a render — anything that may take more than a few minutes) as a Fleet-hosted JOB, then wait on it by id. Use this instead of a foreground Bash that may hit its 600s cap, a background Bash / Monitor (killed when your turn ends — for a subagent, when it returns), or `nohup … &` + `ps | grep` + tail-the-log polling. A job runs detached under Fleet, survives your turn, your subagent and your session, and keeps a real exit code and a log. Typical use: `run`, keep working, then `wait` (blocks up to 540s per call; call it again while it reports running) — a subagent must not return while its job is still running. A top-level session that would rather end its turn can pass `wake: true` on run to be resumed when the job finishes. If the command needs something exclusive (a test database, a port, a device, an e2e environment, a GPU), declare ALL of it in one `need` list on run: the job queues machine-wide, starts only once every resource is granted at the same time, and releases them when it exits — never hand-roll lock files or ask other sessions by message whether they are using it. A job started inside another job may only `need` what the outer one already holds; anything more is refused. Actions: run (--command required; --cwd/--wake/--note/--need/--priority/--max_wait optional — give a note whenever you pass wake), wait (--id required; --timeout seconds, default and max 540), status (--id required), stop (--id required), list (this workspace's jobs). wait/status show the last `tail` lines of output (default 20).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["run", "wait", "status", "stop", "list"]},
                "command": {"type": "string", "description": "Shell command line (run only). Runs under your login shell on a pty."},
                "cwd": {"type": "string", "description": "Directory to run in (run only) — e.g. your plan's `.worktrees/<id>` checkout. Defaults to the session's workspace."},
                "wake": {"type": "boolean", "description": "Resume THIS session with the job's result when it finishes, so you can end your turn now (run only; top-level sessions only — a subagent waits instead)."},
                "note": {"type": "string", "description": "With wake: one short sentence, in the boss's language, of what the job is doing (e.g. \"整局 bot 长跑抓贴纸错位现场\"). It is what the boss sees on the task's waiting condition instead of the raw command — always pass it with wake."},
                "need": {"type": "array", "items": {"type": "string"}, "description": "Resources the command must hold exclusively while it runs (run only), each `name` or `name:units` — e.g. [\"test-db\", \"usb-board\"]. Machine-global names; prefix project-specific ones (`myproj/e2e`), and reuse a name `fleet resource ls` already shows for the same thing. Local processes only: remote or team-shared machines (a GPU cluster) belong to their own scheduler. A resource named for the first time is created with capacity 1. Granted all at once or not at all; status is `queued` until then."},
                "priority": {"type": "string", "enum": ["high", "normal", "low"], "description": "Queue priority for a job with `need` (run only); default normal."},
                "max_wait": {"type": "string", "description": "Give up if the resources are not granted within this long (run only, with `need`): `30m`, `90s`, or seconds. The job then ends with exit 75 and the command never runs. Default: wait indefinitely."},
                "id": {"type": "string", "description": "Job id. Required for wait/status/stop."},
                "timeout": {"type": "integer", "description": "Seconds to block (wait only), max 540."},
                "tail": {"type": "integer", "description": "Output lines to show (wait/status), default 20, max 200."}
            },
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

fn resource_tool_def() -> Value {
    json!({
        "name": "fleet__resource",
        "description": "Session LEASES on machine-global resources: hold something exclusive (a dev board, a phone, a test device) across many commands and turns, until you release it — not just for one command. For ONE command use fleet__job's `need` instead; it releases when the command exits. A lease belongs to this session: it moves to your successor on a handoff, and is released automatically about 2 minutes after the session has ended (no process, watch, card or handoff left); someone can also release it on your behalf. Actions: take (grant now or refuse — nothing is queued), queue (wait in line, optionally not before `after`; granted at once if free — then register `fleet__watch` with until `fleet resource mine --session <your id>`, which exits 0 once it is yours), release (let go of everything, or with `need` only those resources and keep the rest; the next in line gets them at once), unqueue (leave the queue, keeping what you hold), mine (held / queued / none), ls (the whole table). While holding some you may take or queue for more — what you hold is kept and the rest is added; a wait that could deadlock with another session (each holding what the other waits for) is refused, so then release first and queue for everything at once. Commands you run for resources your lease holds (fleet__job need, `fleet resource run`) run under the lease without queueing.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["take", "queue", "release", "unqueue", "mine", "ls"]},
                "need": {"type": "array", "items": {"type": "string"}, "description": "Resources (take/queue; release: only these), each `name` or `name:units` — e.g. [\"esp-board\"]. Same names as fleet__job's need; `fleet resource ls` shows the existing ones."},
                "note": {"type": "string", "description": "What you hold it for, shown to everyone (take/queue), e.g. \"flashing firmware for the e2e run\"."},
                "after": {"type": "string", "description": "queue only: not granted before this — `30m`, `8h`, `21:00`, `11-24 09:00` or `2026-11-24 09:00` (local). Until then it holds nobody up."},
                "priority": {"type": "string", "enum": ["high", "normal", "low"], "description": "Queue priority (take/queue); default normal."},
                "session": {"type": "string", "description": "release / mine: another session's id (or an ≥8-char prefix) instead of yours — releasing another session's lease is a hand-over on its behalf, logged as such."}
            },
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

fn watch_tool_def() -> Value {
    json!({
        "name": "fleet__watch",
        "description": "Register a one-shot wait that resumes THIS session when a shell condition succeeds OR when other sessions finish — the survivable replacement for Monitor / background Bash / ScheduleWakeup, and for scripts that poll other sessions' transcripts. Use this instead of the `fleet watch` CLI. Actions: create (exactly one of --until or --sessions; --mode/--capture/--progress/--note/--poll/--timeout/--expect_by optional), add / remove (--id + --sessions: change which sessions a session watch waits on), stop, list.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["create", "add", "remove", "stop", "list"], "default": "create"},
                "sessions": {"type": "array", "items": {"type": "string"}, "description": "Session ids (full or a ≥6-char prefix) to wait on instead of an until command — any engine (claude / codex / dsh). Fleet probes them natively: a target that handed off is followed to the live end of its chain; one parked on a decision card is NOT done until the boss answers and its turn really ends; rate limits / 5xx / network blips that Fleet auto-retries keep it waiting, while a real failure (403 / account error, process died mid-turn, retries exhausted, interrupted) wakes you at once with the reason and the other targets' state. Required for create when until is absent, and for add / remove."},
                "mode": {"type": "string", "enum": ["all", "any"], "description": "With sessions: fire when ALL targets are done (default) or as soon as ANY one is. A failed target always fires immediately."},
                "until": {"type": "string", "description": "Shell command that exits 0 when the condition is met. Required for create unless sessions is given. It is RUN ONCE at registration: a command the shell cannot run (missing binary, bad quoting) is rejected on the spot, and one that already exits 0 comes back with a warning that the watch will fire immediately. Assert a FACT that will become true (an artifact exists, a run's status is 'completed'), not a transient phenomenon (a line scrolling past in a log you may already have missed). The registration run cannot catch a condition that will NEVER become true — that looks exactly like 'not yet' — so before registering, run it yourself against a real sample where the condition already holds and confirm it exits 0. Keep it side-effect free: it only tests, it does not start the work."},
                "capture": {"type": "string", "description": "Shell command whose stdout is reported back on the resumed turn."},
                "progress": {"type": "string", "description": "Shell command sampled on every poll; its first stdout line is shown to the boss as the watch's live progress. Print `N/M` (steps done / total, e.g. `3/8`) or `N%` to get a progress bar, or a short status line. Display only — it never fires or wakes you. Pass it whenever the wait is countable (steps finished, items processed, jobs green); a wait with no progress makes the boss ask you how far along it is. Keep it cheap and side-effect free, like until."},
                "note": {"type": "string", "description": "What you're waiting for."},
                "poll": {"type": "string", "description": "Poll interval, e.g. 30s / 5m (default 30s)."},
                "timeout": {"type": "string", "description": "Give-up deadline, e.g. 2h (default 2h)."},
                "expect_by": {"type": "string", "description": "When you expect the condition to hold: a duration from now (8h) or a local time (\"2026-09-23 14:30\", 14:30). If it still has not held by then, this session is woken ONCE to check whether the until is wrong; the watch keeps running. Must fall before the timeout. Pass it whenever you know roughly when the event should happen (a match start time, a CI run's usual length)."},
                "id": {"type": "string", "description": "Watch id. Required for stop / add / remove."}
            },
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

fn loop_tool_def() -> Value {
    json!({
        "name": "fleet__loop",
        "description": "A recurring / cron-style scheduler (CLI alias: `fleet cron`): re-runs a prompt on an interval by spawning a fresh detached LOCAL session each time. Reach for this for any 'do X every N minutes / hourly / daily / periodically / on a schedule' need. Durable — survives the session, unlike Claude Code's own `/loop`, ScheduleWakeup, or CronCreate, which silently die in a headless `claude -p` turn. Because each tick is a local session, local creds (e.g. muveectl) are present. Tip: `until` is a cheap non-LLM gate — a shell probe run each tick that only spawns the (paid) LLM session when it exits 0, so you can poll often yet pay for an LLM only when there is real work. Use this instead of the `fleet loop` CLI. Actions: create (--prompt and --interval required; --title strongly recommended, --model/--effort/--max/--until optional), stop, list, update, get, run.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["create", "stop", "list", "update", "get", "run"], "default": "create"},
                "prompt": {"type": "string", "description": "The prompt to re-run each interval. Required for create."},
                "title": {"type": "string", "description": "Short human label (a handful of words) naming what this loop is for — shown in the desktop Schedule view and `fleet loop list` instead of the first lines of the prompt. Always pass one on create; a list of raw prompts is unreadable. On update, an empty string clears it back to showing the prompt."},
                "interval": {"type": "string", "description": "Interval between runs, e.g. 5m / 1h. Required for create."},
                "max": {"type": "integer", "description": "Optional cap on iterations."},
                "until": {"type": "string", "description": "Optional non-LLM gate: a shell command checked at each interval tick. The iteration spawns only when it exits 0; otherwise the tick is skipped (no session, no iteration consumed) and re-checked next interval."},
                "model": {"type": "string", "description": "Model each iteration runs on (create/update; else inherits this session's). Naming another harness's model fires on THAT harness: `gpt-…` / `profile:<name>` → codex, `claude-…` → claude, `<provider>/<model>` → dsh. Effort then resets to that harness's default unless you pass one. On update, an empty string clears it back to the CLI default."},
                "effort": {"type": "string", "description": "Reasoning effort each iteration runs at (create/update; else inherits this session's). On update, an empty string clears it."},
                "id": {"type": "string", "description": "Loop id. Required for stop/update/get/run."},
                "workspace": workspace_arg_schema("each iteration runs in (create only)")
            },
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

fn schedule_tool_def() -> Value {
    json!({
        "name": "fleet__schedule",
        "description": "A one-shot scheduler: fires a prompt ONCE at an absolute future time by spawning a fresh detached session — for recurring / periodic runs use `fleet__loop` instead. Durable — survives the session, unlike Claude Code's ScheduleWakeup / CronCreate. Tip: `until` is a cheap non-LLM gate — once due, a shell probe is polled and the (paid) LLM session spawns only when it exits 0. Use this instead of the `fleet schedule` CLI. Actions: create (--prompt required, exactly one of --at/--in; --title strongly recommended, --model/--effort/--until optional), cancel, list, update, get, run.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["create", "cancel", "list", "update", "get", "run"], "default": "create"},
                "prompt": {"type": "string", "description": "The prompt to fire. Required for create."},
                "title": {"type": "string", "description": "Short human label (a handful of words) naming what this schedule is for — shown in the desktop Schedule view and `fleet schedule list` instead of the first lines of the prompt. Always pass one on create; a list of raw prompts is unreadable. On update, an empty string clears it back to showing the prompt."},
                "at": {"type": "string", "description": "Absolute time, e.g. \"2026-07-25 09:00\"."},
                "in": {"type": "string", "description": "Relative delay, e.g. 5d."},
                "model": {"type": "string", "description": "Override model (else inherits this session's). Naming another harness's model fires on THAT harness: `gpt-…` / `profile:<name>` → codex, `claude-…` → claude, `<provider>/<model>` → dsh. Effort then resets to that harness's default unless you pass one."},
                "effort": {"type": "string", "description": "Override effort."},
                "until": {"type": "string", "description": "Optional non-LLM gate: once due, this shell command is polled and the session spawns only when it exits 0. If it never passes within the timeout the schedule is abandoned (no session)."},
                "poll": {"type": "string", "description": "Seconds between gate polls once due, e.g. 30s / 2m (min 5s, default 30s). Only with `until`."},
                "timeout": {"type": "string", "description": "Give up on an unmet gate after this long past due, e.g. 30m / 2h (default 2h, max 7d). Only with `until`."},
                "id": {"type": "string", "description": "Schedule id. Required for cancel/update/get/run."},
                "workspace": workspace_arg_schema("the fired session runs in (create only)")
            },
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

fn wiki_tool_def() -> Value {
    json!({
        "name": "fleet__wiki",
        "description": "Publish and browse docs in the Fleet wiki knowledge base — knowledge you are banking for yourself and for later sessions. The split against `fleet__artifact` is AUDIENCE, not file format: a doc you are handing to a person belongs in the artifact store even when it is html or markdown, and a doc later sessions will read back belongs here. Use this instead of the `fleet wiki` CLI. Every doc is FILED in one of the project's library folders: run action=folders first to see them (path, doc prefix, what belongs there), then publish with folder=<path>. Without a folder, or with one the project does not have, publish is refused with that list. Only if no folder fits, create one with new_folder=true plus folder, description and reason — the user is shown every folder an agent creates. Re-publishing an existing slug keeps its folder and needs none. Actions: folders, publish (--path and --folder required; --slug/--title optional — the slug becomes <folder prefix>/<name>), cat (--slug required; --version/--file optional), show (--slug required — version history + entry filename), mv (--slug required, plus --folder <path> or a --to slug whose directory is a folder's doc prefix — move a doc into another library folder; versions move with it and the old slug keeps resolving; moving out of every folder is refused), list, search (--query required — ranked full-text over docs AND artifacts: titles, folders, AI summaries, tags and body text; each hit line says which). `list`/`search` are scoped to the current workspace; pass `all: true` to reach every workspace — do that before writing a `[[slug]]` cross-reference, since an unpublished target renders as a dead link. Note: `publish` reads a LOCAL file path; in a remote workspace the file the agent wrote may live on the remote fs.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["folders", "publish", "cat", "show", "mv", "list", "search"]},
                "to": {"type": "string", "description": "New slug (mv only). Its directory must be a folder's doc prefix; with folder, only its last segment is used."},
                "all": {"type": "boolean", "description": "Reach every workspace instead of just this one (list/search only)."},
                "path": {"type": "string", "description": "File or dir to publish. Required for publish."},
                "slug": {"type": "string", "description": "Doc slug. Required for cat. For publish: an existing slug re-publishes in place; otherwise only its last segment is used, under the folder's prefix."},
                "title": {"type": "string", "description": "Doc title (publish only)."},
                "version": {"type": "string", "description": "Version id (cat only; defaults to current)."},
                "file": {"type": "string", "description": "Relative file within a dir doc (cat only; defaults to entry)."},
                "folder": {"type": "string", "description": "Library folder to file into: a path from action=folders (its doc prefix or a unique leaf name also work). Required for publish/add unless re-publishing an existing item."},
                "new_folder": {"type": "boolean", "description": "Create `folder` because no existing folder fits. Needs description and reason; the user reviews it."},
                "description": {"type": "string", "description": "With new_folder: one line on what belongs in the new folder — later agents file by it."},
                "reason": {"type": "string", "description": "With new_folder: why none of the existing folders fits. Shown to the user."},
                "query": {"type": "string", "description": "Search terms. Required for search."}
            },
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

fn artifact_tool_def() -> Value {
    json!({
        "name": "fleet__artifact",
        "description": "Store a finished DELIVERABLE in the Fleet artifact library (the desktop's 产出 page) so the user can find it, preview it and hand it to someone. Use this instead of the `fleet artifact` CLI. This is for files whose point is to be given to a person — a PDF, a slide deck, a spreadsheet, a rendered video or image, an exported dataset, and equally an outward-facing html report or a markdown spec you are delivering. The split against `fleet__wiki` is AUDIENCE, not file format: there is no format filter here (`add` takes any single file), so pick by whether the thing is being handed over (here) or banked for later sessions to read back (`fleet__wiki`). NOT for source code — that lives in the repo. Add the artifact as soon as you produce it: the file is usually written inside a `.worktrees/<task-id>` checkout that gets deleted when the plan merges, and once that happens the deliverable is gone. Every artifact is FILED in one of the project's library folders: run action=folders first to see them, then add with folder=<path>. Without a folder, or with one the project does not have, add is refused with that list. Only if no folder fits, create one with new_folder=true plus folder, description and reason — the user is shown every folder an agent creates. Adding the same file again makes a new version that keeps its folder. Actions: folders, add (--path and --folder required; --title/--note optional and worth filling in — they are what the user reads on the card), list, get (--id required), search (--query required — ranked full-text over titles, notes, AI summaries, tags and the files' extracted text; this workspace unless all:true), delete (--id required), share (ids + expiry required, title optional — mints a read-only public link to one or more stored artifacts, live immediately with no approval step; one id links straight to that file, several make one package page with per-file preview/download and a download-all zip; anyone holding the link can open it without logging in, so share only what the user asked to hand over; expiry is required, one of 1d / 7d / 30d / never — pick the shortest that fits; returns the full URL, or the path when the host has no public base URL; the user sees and can revoke every link on the 产出 page). `add` reads a path on the host serving this session.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["folders", "add", "list", "get", "search", "delete", "share"]},
                "path": {"type": "string", "description": "File to store. Required for add. One file, not a directory — zip a folder first."},
                "title": {"type": "string", "description": "Display name on the card (add only). Defaults to the filename; a real title is much more useful."},
                "note": {"type": "string", "description": "One line on what this is and who it is for (add only). Shown under the preview."},
                "folder": {"type": "string", "description": "Library folder to file into: a path from action=folders (its doc prefix or a unique leaf name also work). Required for publish/add unless re-publishing an existing item."},
                "new_folder": {"type": "boolean", "description": "Create `folder` because no existing folder fits. Needs description and reason; the user reviews it."},
                "description": {"type": "string", "description": "With new_folder: one line on what belongs in the new folder — later agents file by it."},
                "reason": {"type": "string", "description": "With new_folder: why none of the existing folders fits. Shown to the user."},
                "id": {"type": "string", "description": "Artifact id. Required for get and delete."},
                "query": {"type": "string", "description": "Search terms. Required for search."},
                "all": {"type": "boolean", "description": "Reach every workspace's artifacts instead of just this one (list/search only)."},
                "ids": {"type": "array", "items": {"type": "string"}, "description": "Artifact ids to share, in the order the recipient should see them (share only; from add/list). One id = a direct file link; several = one package link."},
                "expiry": {"type": "string", "enum": ["1d", "7d", "30d", "never"], "description": "How long the share link lives (share only, required — there is no default)."}
            },
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

// ── Dispatch ─────────────────────────────────────────────────────────────────

/// Execute a control tool. Returns `Ok(text)` for the agent on success, or
/// `Err(text)` on a user/logic error (the caller renders it as an MCP tool error
/// with `isError:true`). `session_id` is the invoking session (None when the env
/// carries no id); `cwd` is the resolved workspace (CLAUDE_PROJECT_DIR, else the
/// server's current dir) used to locate TASKS.md and scope wiki listings.
pub fn handle(
    name: &str,
    args: &Value,
    session_id: Option<&str>,
    cwd: &Path,
) -> Result<String, String> {
    match name {
        "fleet__spawn" => handle_spawn(args, session_id),
        "fleet__plan" => handle_plan(args, session_id, cwd),
        "fleet__handoff" => handle_handoff(args, session_id, cwd),
        "fleet__watch" => handle_watch(args, session_id),
        "fleet__loop" => handle_loop(args, session_id),
        "fleet__schedule" => handle_schedule(args, session_id),
        "fleet__wiki" => handle_wiki(args, session_id, cwd),
        "fleet__artifact" => handle_artifact(args, session_id, cwd),
        "fleet__inspect" => crate::mcp_inspect::handle_inspect(args, &action_of(args)?),
        "fleet__control" => crate::mcp_inspect::handle_control(args, &action_of(args)?),
        "fleet__notes" => handle_notes(args, session_id),
        "fleet__history" => handle_history(args, session_id),
        "fleet__job" => handle_job(args, session_id, cwd),
        "fleet__task" => handle_task(args, session_id),
        "fleet__resource" => handle_resource(args, session_id, cwd),
        other => Err(format!("unknown control tool: {other}")),
    }
}

// ── notes / history ──────────────────────────────────────────────────────────

const NO_SESSION_ID: &str =
    "no session id (neither FLEET_SESSION_ID nor CLAUDE_CODE_SESSION_ID set)";

fn int_arg(args: &Value, key: &str) -> Result<Option<i64>, String> {
    match arg(args, key) {
        None => Ok(None),
        Some(s) => s
            .parse::<i64>()
            .map(Some)
            .map_err(|_| format!("`{key}` must be an integer, got `{s}`")),
    }
}

fn usize_arg(args: &Value, key: &str, default: usize) -> Result<usize, String> {
    match int_arg(args, key)? {
        None => Ok(default),
        Some(v) if v >= 0 => Ok(v as usize),
        Some(v) => Err(format!("`{key}` must be ≥ 0, got {v}")),
    }
}

/// Shared by the `fleet__notes` MCP tool and the `fleet notes` CLI so both
/// front ends print byte-identical output.
pub fn render_note_files(files: &[crate::session_notes::NoteFile], own: &str) -> String {
    if files.is_empty() {
        return "No notes yet. Use action=write or append to start a checkpoint.".to_string();
    }
    let mut out = format!("{} note file(s):\n", files.len());
    for f in files {
        let owner = if f.session_id == own {
            "own"
        } else {
            "predecessor"
        };
        out.push_str(&format!(
            "  {}  {} bytes  {}  [{owner} {}]\n",
            f.path,
            f.bytes,
            fmt_ms(f.updated_ms),
            &f.session_id[..f.session_id.len().min(8)]
        ));
    }
    out.trim_end().to_string()
}

pub fn render_note_matches(matches: &[crate::session_notes::NoteMatch], query: &str) -> String {
    if matches.is_empty() {
        return format!("No note line contains '{query}'.");
    }
    let mut out = format!("{} matching line(s) for '{query}':\n", matches.len());
    for m in matches {
        out.push_str(&format!("  {}:{}  {}\n", m.path, m.line, m.text));
    }
    out.trim_end().to_string()
}

fn note_write_result(action: &str, file: &crate::session_notes::NoteFile) -> String {
    let mut out = format!("ok: {} {} ({} bytes)", action, file.path, file.bytes);
    if let Some(warning) = crate::session_notes::over_budget_warning(file) {
        out.push('\n');
        out.push_str(&warning);
    }
    out
}

fn handle_notes(args: &Value, sid: Option<&str>) -> Result<String, String> {
    use crate::session_notes as notes;
    let sid = sid.ok_or(NO_SESSION_ID)?;
    let action = action_of(args)?;
    match action.as_str() {
        "write" | "append" => {
            let path = req(args, "path")?;
            let text = args
                .get("text")
                .and_then(Value::as_str)
                .ok_or("`text` is required for this action")?;
            let file = if action == "write" {
                notes::write(sid, &path, text)?
            } else {
                notes::append(sid, &path, text)?
            };
            Ok(note_write_result(&action, &file))
        }
        "edit" => {
            let path = req(args, "path")?;
            let text_of = |key: &str| {
                args.get(key)
                    .and_then(Value::as_str)
                    .ok_or(format!("`{key}` is required for edit"))
            };
            let file = notes::edit(sid, &path, text_of("old_text")?, text_of("new_text")?)?;
            Ok(note_write_result(&action, &file))
        }
        "read" => {
            let path = req(args, "path")?;
            notes::read(
                sid,
                &path,
                int_arg(args, "start_line")?,
                int_arg(args, "stop_line")?,
            )
        }
        "list" => {
            let files = notes::list(sid, arg(args, "prefix").as_deref())?;
            Ok(render_note_files(&files, sid))
        }
        "search" => {
            let query = req(args, "query")?;
            let hits = notes::search(
                sid,
                &query,
                arg(args, "prefix").as_deref(),
                usize_arg(args, "max_files", 10)?,
                usize_arg(args, "max_matches_per_file", 5)?,
            )?;
            Ok(render_note_matches(&hits, &query))
        }
        other => Err(format!("unknown notes action: {other}")),
    }
}

pub fn render_history_hits(hits: &[crate::session_history::HistoryHit], query: &str) -> String {
    if hits.is_empty() {
        return format!("No transcript record in this session's scope matches '{query}'.");
    }
    let mut out = format!(
        "{} hit(s) for '{query}' — read one with action=read, session=<id>, line_no=<n>:\n",
        hits.len()
    );
    for h in hits {
        out.push_str(&format!(
            "  {} line {}  {}\n",
            &h.session_id[..h.session_id.len().min(8)],
            h.line_no,
            h.snippet.replace("<mark>", "").replace("</mark>", "")
        ));
    }
    // The 8-char prefix is for the eye; `read` wants the full id, so list them once.
    let mut ids: Vec<&str> = hits.iter().map(|h| h.session_id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    out.push_str("sessions: ");
    out.push_str(&ids.join(", "));
    out
}

fn handle_history(args: &Value, sid: Option<&str>) -> Result<String, String> {
    use crate::session_history as history;
    let sid = sid.ok_or(NO_SESSION_ID)?;
    let action = action_of(args)?;
    match action.as_str() {
        "search" => {
            let query = req(args, "query")?;
            let hits = history::search(sid, &query, usize_arg(args, "limit", 20)?)?;
            Ok(render_history_hits(&hits, &query))
        }
        "read" => {
            let line_no = int_arg(args, "line_no")?.ok_or("`line_no` is required for read")?;
            let limit = int_arg(args, "limit_chars")?.map(|v| v.max(1) as usize);
            history::read(
                sid,
                arg(args, "session").as_deref(),
                line_no,
                usize_arg(args, "offset_chars", 0)?,
                limit,
            )
        }
        other => Err(format!("unknown history action: {other}")),
    }
}

// ── job ──────────────────────────────────────────────────────────────────────

/// What a subagent's `fleet__job` call with `wake: true` would do to its parent;
/// `mcp_server` refuses that one flag for subagents with this clause.
pub const JOB_WAKE_EFFECT: &str =
    "registered a watch that resumes your PARENT session when the job ends";

/// Longest command prefix shown when a waking job carries no `note`.
const JOB_WAKE_COMMAND_PREVIEW_CHARS: usize = 60;

/// The wake watch's note — the line the boss reads on the task's waiting
/// condition. The agent's own `note` when given; otherwise the command's first
/// line, cut short, since a full command line is unreadable there.
fn job_wake_note(note: Option<&str>, command: &str) -> String {
    if let Some(n) = note.map(str::trim).filter(|n| !n.is_empty()) {
        return n.to_string();
    }
    let first = command.trim().lines().next().unwrap_or("").trim();
    let mut preview: String = first.chars().take(JOB_WAKE_COMMAND_PREVIEW_CHARS).collect();
    if preview.len() < first.len() || command.trim().lines().nth(1).is_some() {
        preview.push('…');
    }
    format!("job: {preview}")
}

/// `wake: true` on run: a watch on `fleet job done <id>` that resumes `sid`
/// with the job's status and tail once it exits.
fn register_job_wake(
    sid: Option<&str>,
    exe: &Path,
    rec: &crate::proc_runner::ProcRecord,
    note: Option<&str>,
) -> Result<String, String> {
    use crate::watch;
    let sid = sid.ok_or("cannot resolve this session's id, so nothing could be woken; use action=wait instead")?;
    if sid.starts_with("agent-") {
        return Err("subagents cannot be woken — use action=wait".into());
    }
    let fleet = shell_words::quote(&exe.to_string_lossy()).into_owned();
    let ctx = crate::session::inherit_launch_context(Some(sid));
    let (w, _probe) = watch::create(
        sid,
        &ctx.workspace,
        &format!("{fleet} job done {}", rec.id),
        Some(&format!("{fleet} job status {} --tail 40", rec.id)),
        Some(&job_wake_note(note, &rec.command)),
        watch::DEFAULT_POLL_SECS,
        24 * 60 * 60,
        ctx.model.as_deref(),
        ctx.effort.as_deref(),
        ctx.source.as_deref(),
        None,
        Some(&format!("{fleet} job status {} --tail 0", rec.id)),
    )?;
    let armed = match watch::arm_timer(&w) {
        Ok(_) => String::new(),
        Err(e) => format!(" (timer failed to start: {e}; Fleet re-arms it within 30s while the desktop or fleet serve runs)"),
    };
    Ok(format!(
        "wake: watch {} resumes this session when the job ends{armed}. You may end your turn now.",
        w.id
    ))
}

/// A report that showed an exited job's output is its delivery: an incognito
/// session's job is deleted right after. `tail == 0` (the wake watch's
/// progress probe) shows no output, so it delivers nothing.
fn deliver_job(mut report: String, rec: &crate::proc_runner::ProcRecord, tail: usize) -> String {
    if tail > 0 && crate::job::forget_if_private(rec) {
        report.push_str("(incognito: this job's record and log are deleted now that its result is delivered)\n");
    }
    report
}

fn handle_job(args: &Value, sid: Option<&str>, cwd: &Path) -> Result<String, String> {
    use crate::job;
    let tail = usize_arg(args, "tail", job::DEFAULT_TAIL_LINES)?;
    match action_of(args)?.as_str() {
        "run" => {
            let command = req(args, "command")?;
            let dir = match arg(args, "cwd") {
                Some(d) => {
                    let p = Path::new(&d);
                    if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) }
                }
                None => cwd.to_path_buf(),
            };
            let exe = std::env::current_exe().map_err(|e| format!("cannot locate fleet: {e}"))?;
            let opts = job_run_options(args)?;
            let rec = job::run(&exe, &dir.to_string_lossy(), &command, sid, &opts)?;
            let queued = match rec.queue.as_ref() {
                None => String::new(),
                Some(q) if q.inherited_from.is_some() => format!(
                    "resources: {} — already held by the enclosing grant {}, so it did not queue.\n",
                    crate::resource_queue::format_needs(&q.needs),
                    q.inherited_from.as_deref().unwrap_or_default()
                ),
                Some(q) => format!(
                    "resources: {} — the command starts once all of them are granted to this job \
                     at the same time; until then its status is `queued` (see `fleet resource ls`).\n",
                    crate::resource_queue::format_needs(&q.needs)
                ),
            };
            if flag(args, "wake") {
                let wake = match register_job_wake(sid, &exe, &rec, arg(args, "note").as_deref()) {
                    Ok(t) => t,
                    Err(e) => {
                        // Don't leave a job running that nobody was told about.
                        let _ = job::stop(&rec.id);
                        return Err(format!("job {} stopped: wake failed: {e}", rec.id));
                    }
                };
                return Ok(format!(
                    "ok: job {} started in {}.\nlog: {}\n{queued}{wake}",
                    rec.id,
                    rec.workspace_path,
                    job::log_path(&rec.id)?.display()
                ));
            }
            Ok(format!(
                "ok: job {id} started in {dir}.\nlog: {log}\n{queued}\
                 Keep working; collect it with action=wait id={id} (blocks up to {max}s per call — \
                 call again while it is still running). Do not end your turn or return from a \
                 subagent while it runs unless you registered wake.",
                id = rec.id,
                dir = rec.workspace_path,
                log = job::log_path(&rec.id)?.display(),
                max = job::MAX_WAIT_SECS,
            ))
        }
        "wait" => {
            let id = req(args, "id")?;
            let secs = match int_arg(args, "timeout")? {
                Some(v) if v > 0 => v as u64,
                Some(v) => return Err(format!("`timeout` must be > 0, got {v}")),
                None => job::MAX_WAIT_SECS,
            };
            // agy cuts a tool call at 3 minutes; return a still-running status
            // under that, whose footer already says to wait again.
            let secs = match crate::ask_preempt::client_call_ceiling() {
                Some(c) => secs.min(c.as_secs()),
                None => secs,
            };
            // Give way to a message injected into this session's turn, the same
            // way a waiting fleet__ask card does: while this call blocks, the
            // CLI cannot absorb the message, and the boss sees it queued.
            let mut preempt = sid.map(crate::ask_preempt::Preempter::new);
            let (rec, end) = job::wait(&id, secs, || preempt.as_mut().is_some_and(|p| p.poll()))?;
            if end == job::WaitEnd::SteppedAside {
                return Ok(crate::ask_preempt::job_wait_stepped_aside_notice(&id));
            }
            let mut out = job::render(&rec, tail);
            out.push_str(&job_wait_footer(&rec));
            Ok(deliver_job(out, &rec, tail))
        }
        "status" => {
            let rec = job::get(&req(args, "id")?)?;
            Ok(deliver_job(job::render(&rec, tail), &rec, tail))
        }
        "stop" => {
            let id = req(args, "id")?;
            let was_queued = job::get(&id).is_ok_and(|r| r.status == crate::proc_runner::ProcStatus::Queued);
            job::stop(&id)?;
            if was_queued {
                return Ok(format!(
                    "ok: job {id} was still queued for its resources; its request is cancelled and the command will not run."
                ));
            }
            Ok(format!("ok: sent SIGTERM to job {id}'s process group (SIGKILL after 2s)."))
        }
        "list" => {
            let ws = cwd.to_string_lossy();
            let jobs = job::list(&ws, sid);
            if jobs.is_empty() {
                return Ok(format!("no jobs under {ws}"));
            }
            Ok(jobs
                .iter()
                .map(|r| format!("{}  {}  {}  ({})", r.id, job::status_line(r), r.command, r.workspace_path))
                .collect::<Vec<_>>()
                .join("\n"))
        }
        other => Err(format!("unknown job action: {other}")),
    }
}

/// The last line of a `wait` that returned before the job exited. A queued job
/// is told apart from a running one: its command has not started, and the
/// report above already names what it waits on (`job::render`'s queue line).
fn job_wait_footer(rec: &crate::proc_runner::ProcRecord) -> String {
    use crate::proc_runner::ProcStatus;
    let id = &rec.id;
    match rec.status {
        ProcStatus::Exited => String::new(),
        ProcStatus::Queued => format!(
            "still queued for its resources — the command has not started yet. Call action=wait \
             id={id} again; it starts on its own once every resource is granted (`fleet resource ls` \
             shows the whole queue).\n"
        ),
        _ => format!("still running — call action=wait id={id} again.\n"),
    }
}

fn handle_resource(args: &Value, sid: Option<&str>, cwd: &Path) -> Result<String, String> {
    use crate::resource_queue::{self as rq, lease};
    let action = action_of(args)?;
    if action == "ls" {
        return Ok(rq::render_snapshot(&rq::snapshot()?));
    }
    let me = sid.filter(|s| !s.is_empty());
    let target = || -> Result<String, String> {
        arg(args, "session")
            .or_else(|| me.map(str::to_string))
            .ok_or_else(|| NO_SESSION_ID.to_string())
    };
    let spec = |after_ms: Option<u64>| -> Result<lease::LeaseSpec, String> {
        let needs = rq::parse_needs(&need_list(args)?)?;
        if needs.is_empty() {
            return Err("`need` is required for this action".into());
        }
        Ok(lease::LeaseSpec {
            session_id: me.ok_or(NO_SESSION_ID)?.to_string(),
            needs,
            priority: match arg(args, "priority") {
                Some(p) => p.parse()?,
                None => Default::default(),
            },
            after_ms,
            note: arg(args, "note"),
            workspace: Some(cwd.to_string_lossy().into_owned()),
        })
    };
    match action.as_str() {
        "take" => {
            let st = lease::take(&spec(None)?)?;
            Ok(st.describe())
        }
        "queue" => {
            let after = match arg(args, "after") {
                Some(a) => Some(lease::parse_after(&a, now_ms())?),
                None => None,
            };
            let sp = spec(after)?;
            let st = lease::queue(&sp)?;
            let mut out = st.describe();
            if st.waiting() {
                out.push_str(&format!(
                    "\nWait for it with fleet__watch: until `fleet resource mine --session {}`                      (exits 0 once the lease is yours).",
                    sp.session_id
                ));
            }
            Ok(out)
        }
        "release" => {
            let who = target()?;
            let only = rq::parse_needs(&need_list(args)?)?;
            let only = (!only.is_empty()).then_some(only);
            Ok(lease::release(&who, me, only.as_ref())?.describe())
        }
        "unqueue" => Ok(lease::unqueue(&target()?)?.describe()),
        "mine" => Ok(lease::status(&target()?)?.describe()),
        other => Err(format!("unknown resource action: {other}")),
    }
}

/// `need` as a list of `name[:units]` strings (a single string is accepted).
fn need_list(args: &Value) -> Result<Vec<String>, String> {
    match args.get("need") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(s)) => Ok(vec![s.clone()]),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| "`need` must be a list of strings like \"test-db\" or \"gpu:2\"".to_string())
            })
            .collect(),
        Some(_) => Err("`need` must be a list of strings like \"test-db\" or \"gpu:2\"".into()),
    }
}

/// The resource side of `fleet__job run`: `need` (a list of `name[:units]`, or
/// one such string), `priority` (high / normal / low) and `max_wait` (`30m`,
/// `90s`, or bare seconds).
fn job_run_options(args: &Value) -> Result<crate::job::RunOptions, String> {
    let specs = need_list(args)?;
    let needs = crate::resource_queue::parse_needs(&specs)?;
    let priority = match arg(args, "priority") {
        Some(p) => p.parse()?,
        None => Default::default(),
    };
    let max_wait = match arg(args, "max_wait") {
        Some(w) => Some(std::time::Duration::from_secs(crate::watch::parse_duration_secs(&w)?)),
        None => None,
    };
    if needs.is_empty() && (arg(args, "priority").is_some() || max_wait.is_some()) {
        return Err("`priority` and `max_wait` only apply to a job that declares resources with `need`".into());
    }
    Ok(crate::job::RunOptions { needs, priority, max_wait })
}

// ── arg helpers ──────────────────────────────────────────────────────────────

/// A non-empty string arg, coercing a JSON number to its decimal string so
/// `interval: 300` and `interval: "300"` both work.
pub(crate) fn arg(args: &Value, key: &str) -> Option<String> {
    match args.get(key) {
        Some(Value::String(v)) if !v.trim().is_empty() => Some(v.trim().to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

pub(crate) fn req(args: &Value, key: &str) -> Result<String, String> {
    arg(args, key).ok_or_else(|| format!("`{key}` is required for this action"))
}

fn action_of(args: &Value) -> Result<String, String> {
    arg(args, "action").ok_or_else(|| "`action` is required".to_string())
}

/// A `bool`-ish flag arg: JSON `true` or the string "true"/"1"/"yes".
pub(crate) fn flag(args: &Value, key: &str) -> bool {
    match args.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => matches!(s.trim(), "true" | "1" | "yes"),
        _ => false,
    }
}

/// Epoch ms as local wall-clock, for the timestamps agents read in tool output.
fn fmt_ms(ms: u64) -> String {
    chrono::DateTime::from_timestamp_millis(ms as i64)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "-".to_string())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Render a [`crate::plan_ops::PlanOutcome`] into agent text: warnings first
/// (prefixed like the CLI's stderr), then the message.
fn render_plan_outcome(o: crate::plan_ops::PlanOutcome) -> String {
    let mut out = String::new();
    for w in &o.warnings {
        out.push_str(&format!("warning: {w}\n"));
    }
    out.push_str(&o.message);
    out
}

// ── spawn ────────────────────────────────────────────────────────────────────

fn spawn_tool_def() -> Value {
    json!({
        "name": "fleet__spawn",
        "description": "Start a detached session RIGHT NOW — optionally in another workspace. The immediate sibling of `fleet__schedule` (fires once, later) and `fleet__loop` (fires repeatedly): reach for this when a piece of YOUR task's work should begin immediately, here or in another workspace. The new session is always your SUB-TASK: it rolls up under your task (not as a task of the project it runs in) and it cannot ask the boss anything. To hand the boss a NEW task — moving work to its own project, starting the next stage somewhere else, anything the boss should see and drive as its own task — use `fleet__task action=split` instead. The new session is Fleet-owned, so `fleet__control` can steer (send) or interrupt it by the session id this returns. Model / effort / harness are inherited from you unless overridden. Use this instead of the `fleet spawn` CLI. Required: prompt.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "prompt": {"type": "string", "description": "The brief the new session opens with. It is the same model as you, with the same knowledge and judgement, so write only what it could not work out from the repo and common sense: the boss's own words and settled decisions, pitfalls already hit and paths ruled out, non-obvious constraints and trade-offs, what 'done' means, what is out of scope, the plan id and docs to read first. Skip what one sentence conveys. When it investigates, ask it for facts with file locations, not for a plan — planning stays with you. It cannot ask the boss; open questions come back to you in its final reply."},
                "workspace": workspace_arg_schema("the new session runs in"),
                "title": {"type": "string", "description": "Name the new session up front, so it is labelled in the task list before it has produced any output to name itself by. Strongly recommended."},
                "model": {"type": "string", "description": "Override model (else inherits yours). Pick a stronger one (e.g. Fable) for a step that needs deep reasoning or long investigation; inherit for mechanical work. Naming another harness's model spawns on THAT harness: `gpt-…` / `profile:<name>` → codex, `claude-…` → claude, `<provider>/<model>` → dsh."},
                "effort": {"type": "string", "description": "Override reasoning effort (low/medium/high/xhigh/max). Raise it for the hard steps you found by working backwards from the goal; lower it for mechanical ones."},
                "step": {"type": "string", "description": "The step of YOUR plan this sub-task is dispatched to work on, e.g. `P3`. Fleet hangs the sub-task under that step in the task rail, so the boss sees which step has someone on it. Pass it whenever the sub-task carries out (part of) one of your plan's steps; omit it for work outside your plan. The step must exist, or the spawn is refused."},
                "plan": {"type": "string", "description": "Plan id `step` belongs to. Defaults to the plan you are currently on; only needed when you are not on one or mean another."}
            },
            "required": ["prompt"],
            "additionalProperties": false
        }
    })
}

fn handle_spawn(args: &Value, sid: Option<&str>) -> Result<String, String> {
    let prompt = req(args, "prompt")?;
    let ctx = crate::session::inherit_launch_context(sid);
    let workspace = crate::session_launch::resolve_workspace_override(
        workspace_arg(args)?.as_deref(),
        &ctx.workspace,
    )?;
    let route = crate::agent_source::route_launch(
        &ctx,
        arg(args, "model").as_deref(),
        arg(args, "effort").as_deref(),
    )?;
    // Resolved before spawning: a bad step must refuse the call, not leave a
    // sub-task running that hangs under nothing.
    let for_step = match arg(args, "step").filter(|s| !s.trim().is_empty()) {
        Some(step) => Some(crate::plan_ops::resolve_spawn_step(
            std::path::Path::new(&ctx.workspace),
            arg(args, "plan").as_deref(),
            &step,
            sid,
        )?),
        None => None,
    };
    let resp = crate::agent_source::spawn_session(
        &route.agent_source,
        &crate::agent_source::SpawnSpec {
            workspace_path: workspace.clone(),
            prompt,
            model: route.model.clone(),
            effort: route.effort.clone(),
            permission_mode: None,
            session_id: None,
            entrypoint: crate::session_launch::NEW_SESSION_ENTRYPOINT.to_string(),
            images: Vec::new(),
            spawned_by: sid.map(str::to_string),
        },
    )?;
    if let (Some(title), Some(new_sid)) = (
        arg(args, "title").filter(|t| !t.trim().is_empty()),
        resp.session_id.as_deref(),
    ) {
        let _ = crate::session_title::set_title(new_sid, &workspace, Some(title));
    }
    if let (Some((plan_id, step)), Some(new_sid)) = (&for_step, resp.session_id.as_deref()) {
        crate::launch_spec::note_spawned_for(new_sid, plan_id, step);
        // The new session replaces whoever died on this step before it.
        crate::session_driver::retire_step_predecessors(
            new_sid,
            &ctx.workspace,
            plan_id,
            step,
            "spawn_step",
        );
    }
    let ws_name = crate::wiki::workspace_name_of(&workspace);
    Ok(match resp.session_id.as_deref() {
        // An incognito caller has no fleet__control, and its child is
        // incognito too; say so instead of pointing at a missing tool.
        Some(new_sid) if crate::incognito::is_incognito(new_sid) => format!(
            "ok: incognito session {new_sid} started in {ws_name} ({workspace}), model={}{}, pid {}。\
             它同样是隐身会话。要等它跑完，用 fleet__watch（sessions=[{new_sid}]）。",
            route.model.as_deref().unwrap_or("<CLI 默认>"),
            route.switch_note(),
            resp.pid,
        ),
        Some(new_sid) => format!(
            "ok: session {new_sid} started in {ws_name} ({workspace}), model={}{}, pid {}。\
             要转达或打断它用 fleet__control（send / interrupt，id={new_sid}）。",
            route.model.as_deref().unwrap_or("<CLI 默认>"),
            route.switch_note(),
            resp.pid,
        ),
        // Only when Codex printed no `thread.started` within the launcher's
        // timeout (`codex_launch::spawn_new_codex_session`); the scanner still
        // picks the session up once its rollout file appears.
        None => format!(
            "ok: session started in {ws_name} ({workspace}), model={}{}, pid {}。",
            route.model.as_deref().unwrap_or("<CLI 默认>"),
            route.switch_note(),
            resp.pid,
        ),
    })
}

/// Read the optional `workspace` argument the spawn-flavoured tools share.
/// `Ok(None)` means the caller did not override it, so the default — the
/// session's own workspace / cwd — stands.
fn workspace_arg(args: &Value) -> Result<Option<String>, String> {
    match arg(args, "workspace") {
        None => Ok(None),
        Some(raw) => crate::session_launch::resolve_workspace_override(Some(&raw), "").map(Some),
    }
}

/// JSON-schema blurb for that argument, so all four tools describe it the same.
fn workspace_arg_schema(what: &str) -> Value {
    json!({
        "type": "string",
        "description": format!(
            "Workspace (project directory) {what}. Defaults to this session's own workspace. \
             `~/foo` and bare relative paths resolve against $HOME; the directory must already exist."
        )
    })
}

// ── task ─────────────────────────────────────────────────────────────────────

/// What a subagent's `fleet__task action=set` would do to its parent;
/// `mcp_server` refuses that one action for subagents with this clause.
pub const TASK_SET_EFFECT: &str = "redefined your PARENT session's task (type/goal)";

/// Same for `kickoff`, which raises a card in the parent's name and settles
/// its task's type.
pub const TASK_KICKOFF_EFFECT: &str =
    "raised a kickoff card in your PARENT session's name and settled its task's type";

/// Refuse a `type` argument: agents no longer label a task. A task starts
/// undecided and only the boss settles it — through a kickoff card
/// (`fleet__task action=kickoff`) or the task list. `general` is let through
/// as the no-op it is.
fn refuse_agent_type(args: &Value) -> Result<(), String> {
    let Some(t) = arg(args, "type").filter(|t| !t.trim().is_empty()) else {
        return Ok(());
    };
    match crate::task_profile::TaskType::parse(&t) {
        Some(crate::task_profile::TaskType::General) => Ok(()),
        _ => Err(format!(
            "`type` is no longer set by the agent (got `{t}`): a task stays undecided until the \
             boss settles it. Once the job is clear and before you start researching, call \
             `fleet__task action=kickoff` with question / subquestions / budget / stop / \
             deliverable — the boss pressing 开工 on that card makes it a research task. \
             `set` still takes `goal`."
        )),
    }
}

fn handle_task(args: &Value, sid: Option<&str>) -> Result<String, String> {
    use crate::task_profile as tp;
    let action = action_of(args)?;
    let sid = sid.ok_or(NO_SESSION_ID)?;
    match action.as_str() {
        "set" => {
            refuse_agent_type(args)?;
            let p = tp::set_for_session(
                sid,
                None,
                arg(args, "goal").as_deref(),
                arg(args, "goalReason").as_deref(),
                tp::ProfileSetter::Agent,
            )?;
            Ok(render_task_set(&p))
        }
        // The card lives in the MCP server (`mcp_server::handle_task_kickoff_call`),
        // which intercepts this action before it gets here; only the CLI does.
        "kickoff" => Err("kickoff raises a Decision Card, so it is only available as the \
             `fleet__task` MCP tool, not from the `fleet task` CLI."
            .to_string()),
        "get" => {
            let task_id = tp::owning_task_id(sid);
            Ok(tp::render(&task_id, tp::read(&task_id).as_ref()))
        }
        "split" => handle_task_split(args, sid),
        other => Err(format!(
            "unknown fleet__task action `{other}` (kickoff / set / get / split)"
        )),
    }
}

/// The return of `fleet__task action=set`: the confirmation line the desktop
/// and mobile cards show. `set` no longer changes the type, so it never
/// carries a workflow block — that comes with `kickoff`.
fn render_task_set(p: &crate::task_profile::TaskProfile) -> String {
    format!(
        "ok: task {} saved (type={}, goal={})",
        p.task_id,
        p.task_type.as_str(),
        p.goal.as_deref().unwrap_or("-"),
    )
}

/// `fleet__task action=split`: start a NEW top-level task for a request whose
/// goal is unrelated to the current one. Same launch path as the desktop's
/// "new session" button (`spawned_by: None`), so the task model files it as
/// its own task rather than a sub-task; the launch note records where it came
/// from, and the new task's profile is pre-written from `type` / `goal`.
fn handle_task_split(args: &Value, sid: &str) -> Result<String, String> {
    use crate::task_profile as tp;
    let prompt = req(args, "prompt")?;
    // The new task starts undecided like any other; it kicks off on its own.
    refuse_agent_type(args)?;
    let task_type: Option<tp::TaskType> = None;
    let goal = arg(args, "goal");
    let place = tp::place_of(sid);
    if place.parent_task_id.is_some() {
        return Err("this session is a sub-task: only the task's main conversation can split \
             off a new task. Put the unrelated request in your final reply instead."
            .to_string());
    }
    let from_task = place.task_id;
    let ctx = crate::session::inherit_launch_context(Some(sid));
    let workspace = crate::session_launch::resolve_workspace_override(
        workspace_arg(args)?.as_deref(),
        &ctx.workspace,
    )?;
    let route = crate::agent_source::route_launch(&ctx, None, None)?;
    // The profile below is written once the new id is back; a codex thread's
    // first prompt is rendered before that, so it is handed the type here. A
    // goal-only split still files a profile (of the default type), so it too
    // must not be told to report one.
    let has_goal = goal.as_deref().is_some_and(|g| !g.trim().is_empty());
    let preset = task_type.or(has_goal.then(tp::TaskType::default));
    let resp = crate::codex_launch::with_split_preset(preset, || {
        crate::agent_source::spawn_session(
            &route.agent_source,
            &crate::agent_source::SpawnSpec {
                workspace_path: workspace.clone(),
                prompt,
                model: route.model.clone(),
                effort: route.effort.clone(),
                permission_mode: None,
                session_id: None,
                entrypoint: crate::session_launch::NEW_SESSION_ENTRYPOINT.to_string(),
                images: Vec::new(),
                spawned_by: None,
            },
        )
    })?;
    let ws_name = crate::wiki::workspace_name_of(&workspace);
    let Some(new_sid) = resp.session_id.as_deref() else {
        // Codex reports its thread id from its first stdout event; this is
        // only the fallback where that never arrived within the launcher's
        // timeout (`codex_launch::spawn_new_codex_session`). Nothing to key
        // the launch note or the profile on, so the new task sets its own
        // profile on its first turn.
        return Ok(format!(
            "ok: new task started in {ws_name} ({workspace}), pid {}. Its session id is not \
             known yet, so its type/goal were not pre-set — it will declare them itself.",
            resp.pid
        ));
    };
    crate::launch_spec::note_split_from(new_sid, &from_task);
    if let Some(title) = arg(args, "title") {
        let _ = crate::session_title::set_title(new_sid, &workspace, Some(title));
    }
    let profile_note = if task_type.is_some() || goal.is_some() {
        match tp::set(new_sid, task_type, goal.as_deref(), None, tp::ProfileSetter::Agent) {
            Ok(p) => format!(
                " type={}, goal={}.",
                p.task_type.as_str(),
                p.goal.as_deref().unwrap_or("-")
            ),
            Err(e) => format!(" (profile not pre-set: {e})"),
        }
    } else {
        String::new()
    };
    Ok(format!(
        "ok: new task {new_sid} split off task {from_task}, started in {ws_name} ({workspace}).{profile_note}"
    ))
}

// ── plan ─────────────────────────────────────────────────────────────────────

fn handle_plan(args: &Value, sid: Option<&str>, cwd: &Path) -> Result<String, String> {
    use crate::plan_ops as po;
    let action = action_of(args)?;
    // `workspace` re-points every plan action at another project's TASKS.md.
    // The CLI can `cd`; this tool cannot, so without the argument a plan that
    // belongs to another repo could only be filed by dropping to Bash.
    let cwd_owned;
    let cwd: &Path = match workspace_arg(args)? {
        Some(w) => {
            cwd_owned = std::path::PathBuf::from(w);
            &cwd_owned
        }
        None => cwd,
    };
    match action.as_str() {
        "check" => po::mutate_checkbox(cwd, &req(args, "plan_id")?, &req(args, "task")?, true, sid)
            .map(render_plan_outcome),
        "uncheck" => {
            po::mutate_checkbox(cwd, &req(args, "plan_id")?, &req(args, "task")?, false, sid)
                .map(render_plan_outcome)
        }
        "create" => po::create(
            cwd,
            &req(args, "plan_id")?,
            &req(args, "title")?,
            arg(args, "parent").as_deref(),
            args.get("root").and_then(|v| v.as_bool()).unwrap_or(false),
            arg(args, "root_reason").as_deref(),
            crate::prd_tasks::PlanKind::from_attr(arg(args, "kind").as_deref()),
            sid,
        )
        .map(render_plan_outcome),
        "add" => po::add(
            cwd,
            &req(args, "plan_id")?,
            &req(args, "task")?,
            &req(args, "text")?,
        )
        .map(render_plan_outcome),
        "resume" => po::resume(
            cwd,
            &req(args, "plan_id")?,
            arg(args, "task").as_deref(),
            sid,
        )
        .map(render_plan_outcome),
        "replan" => {
            let tasks: Vec<String> = args
                .get("tasks")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|t| t.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            po::replan(cwd, &req(args, "plan_id")?, &tasks, &req(args, "reason")?, sid)
                .map(render_plan_outcome)
        }
        "stop" => po::stop(cwd, &req(args, "plan_id")?, &req(args, "reason")?, sid)
            .map(render_plan_outcome),
        "migrate" => po::migrate(cwd, None).map(render_plan_outcome),
        "snooze" => po::snooze(
            cwd,
            &req(args, "plan_id")?,
            &req(args, "duration")?,
            &req(args, "reason")?,
            sid,
        )
        .map(render_plan_outcome),
        "unsnooze" => po::unsnooze(cwd, &req(args, "plan_id")?).map(render_plan_outcome),
        "list" => {
            let plans = crate::prd_tasks::list_workspace_task_plans(cwd, None);
            if plans.is_empty() {
                return Ok("(no plans)".to_string());
            }
            let mut out = String::new();
            for p in plans {
                let done = p.items.iter().filter(|i| i.done).count();
                let src = p.source.map(|s| format!(" — {s}")).unwrap_or_default();
                out.push_str(&format!(
                    "{} [{}/{}]{}\n",
                    p.id.as_deref().unwrap_or("(anonymous)"),
                    done,
                    p.items.len(),
                    src
                ));
            }
            Ok(out.trim_end().to_string())
        }
        "get" => {
            let plan_id = req(args, "plan_id")?;
            let plans = crate::prd_tasks::list_workspace_task_plans(cwd, None);
            let p = plans
                .iter()
                .find(|p| p.id.as_deref() == Some(plan_id.as_str()))
                .ok_or_else(|| format!("plan '{plan_id}' not found"))?;
            let mut out = String::new();
            for it in &p.items {
                out.push_str(&format!(
                    "{} {}\n",
                    if it.done { "[x]" } else { "[ ]" },
                    it.text
                ));
            }
            Ok(out.trim_end().to_string())
        }
        other => Err(format!("unknown plan action: {other}")),
    }
}

// ── handoff ──────────────────────────────────────────────────────────────────

fn handle_handoff(args: &Value, sid: Option<&str>, cwd: &Path) -> Result<String, String> {
    use crate::handoff;
    let action = action_of(args)?;
    match action.as_str() {
        "register" => {
            let sid = sid
                .ok_or("no session id (neither FLEET_SESSION_ID nor CLAUDE_CODE_SESSION_ID set)")?;
            let note = req(args, "note").map_err(|_| {
                "`note` is required — the successor only knows what you write here.".to_string()
            })?;
            let plan = arg(args, "plan");
            let next = arg(args, "next");
            if next.is_some() && plan.is_none() {
                return Err("`next` requires `plan`.".to_string());
            }
            if let Some(plan_id) = plan.as_deref() {
                if crate::prd_tasks::find_plan_source(cwd, plan_id).is_none() {
                    return Err(format!(
                        "plan '{plan_id}' not found in any TASKS.md reachable from {}.",
                        cwd.display()
                    ));
                }
            }
            let ctx = crate::session::inherit_launch_context(Some(sid));
            // Naming another harness's model re-points the relay at that harness
            // (see `agent_source::route_launch`) — otherwise the successor would
            // be launched by this session's tool with a model it cannot serve.
            let route = crate::agent_source::route_launch(
                &ctx,
                arg(args, "model").as_deref(),
                arg(args, "effort").as_deref(),
            )?;
            let rec = handoff::register(
                sid,
                &ctx.workspace,
                Some(&ctx.shell_cwd),
                &note,
                plan.as_deref(),
                next.as_deref(),
                route.model.as_deref(),
                route.effort.as_deref(),
                arg(args, "goal").as_deref(),
                arg(args, "goalReason").as_deref(),
                &route.agent_source,
            )?;
            Ok(format!(
                "ok: handoff registered (chain {}, 第 {} 棒, model={}, effort={}){}. \
                 接力 session 将在本 session 结束 turn 后由 Stop hook 自动启动；请尽快结束当前 turn。",
                rec.chain_id,
                rec.hop,
                rec.model.as_deref().unwrap_or("<CLI 默认>"),
                rec.effort.as_deref().unwrap_or("<CLI 默认>"),
                route.switch_note(),
            ))
        }
        "show" => {
            // Defaults to the caller's own chain: the common need is "where did
            // this work start", and a relayed session knows its own id but not
            // its chain id.
            let target = arg(args, "session")
                .or_else(|| sid.map(str::to_string))
                .ok_or(
                    "no session id (neither FLEET_SESSION_ID nor CLAUDE_CODE_SESSION_ID set) — \
                     pass `session` to show another session's chain",
                )?;
            match handoff::chain_containing(&target) {
                // Notes in full: this action *is* the "read the whole chain"
                // entry point, so clipping here would leave no way to reach the
                // predecessors' briefings.
                Some(c) => Ok(handoff::render_chain_for_show(&c, Some(&target))),
                None => Err(format!(
                    "session {target} is not on any relay chain (it was not handed off to, and \
                     has not handed off yet)"
                )),
            }
        }
        "cancel" => {
            let sid = sid
                .ok_or("no session id (neither FLEET_SESSION_ID nor CLAUDE_CODE_SESSION_ID set)")?;
            handoff::cancel_pending(sid);
            Ok("ok: pending handoff cancelled (if any)".to_string())
        }
        // Index only. Dumping every chain's notes here used to serialise to
        // megabytes; `show` is the way to read one chain in full.
        "list" => Ok(handoff::render_chain_list(&handoff::list_chain_summaries())),
        other => Err(format!("unknown handoff action: {other}")),
    }
}

// ── watch ────────────────────────────────────────────────────────────────────

fn handle_watch(args: &Value, sid: Option<&str>) -> Result<String, String> {
    use crate::watch;
    let action = action_of(args)?;
    match action.as_str() {
        "create" => {
            let sessions = session_list(args);
            let until = arg(args, "until");
            match (&until, sessions.is_empty()) {
                (Some(_), false) => {
                    return Err("`until` 和 `sessions` 只能二选一：等 shell 条件用 until，等其他会话结束用 sessions".to_string())
                }
                (None, true) => return Err("`until` or `sessions` is required for create".to_string()),
                _ => {}
            }
            let sid = sid.ok_or(
                "cannot resolve this session's id (FLEET_SESSION_ID / CLAUDE_CODE_SESSION_ID \
                 unset). `fleet watch` reanimates the calling session.",
            )?;
            // Subagent transcripts (`agent-*`) can't be independently resumed.
            if sid.starts_with("agent-") {
                return Err(format!(
                    "this looks like a subagent session ({sid}); subagents are awaited by their \
                     parent and cannot be resumed. Register the watch from the top-level session."
                ));
            }
            let poll_secs = match arg(args, "poll") {
                Some(s) => watch::parse_poll(&s).map_err(|e| format!("poll: {e}"))?,
                None => watch::DEFAULT_POLL_SECS,
            };
            let timeout_secs = match arg(args, "timeout") {
                Some(s) => watch::parse_timeout(&s).map_err(|e| format!("timeout: {e}"))?,
                None => watch::DEFAULT_TIMEOUT_SECS,
            };
            let expect_by = match arg(args, "expect_by") {
                Some(s) => Some(
                    watch::parse_expect_by(&s, now_ms())
                        .map_err(|e| format!("expect_by: {e}"))?,
                ),
                None => None,
            };
            let ctx = crate::session::inherit_launch_context(Some(sid));
            let Some(until) = until else {
                let mode = watch::WaitMode::parse(arg(args, "mode").as_deref().unwrap_or(""))?;
                let (rec, warn) = watch::create_for_sessions(
                    sid,
                    &ctx.workspace,
                    &sessions,
                    mode,
                    arg(args, "capture").as_deref(),
                    arg(args, "note").as_deref(),
                    poll_secs,
                    timeout_secs,
                    ctx.model.as_deref(),
                    ctx.effort.as_deref(),
                    ctx.source.as_deref(),
                    expect_by,
                )?;
                let armed = arm_note(&rec);
                return Ok(format!(
                    "ok: watch {} created — waiting on {} session(s) ({}), resumes session {}. {armed}。{warn}\n{}\n\
                     {}现在可以正常结束这个 turn。增删目标用 action=add/remove id={}，停止用 action=stop。",
                    rec.id,
                    rec.targets.len(),
                    if mode == watch::WaitMode::Any { "any" } else { "all" },
                    rec.session_id,
                    watch::targets_table(&rec),
                    watch::expect_by_note(&rec),
                    rec.id
                ));
            };
            let (rec, probe) = watch::create(
                sid,
                &ctx.workspace,
                &until,
                arg(args, "capture").as_deref(),
                arg(args, "note").as_deref(),
                poll_secs,
                timeout_secs,
                ctx.model.as_deref(),
                ctx.effort.as_deref(),
                ctx.source.as_deref(),
                expect_by,
                arg(args, "progress").as_deref(),
            )?;
            let armed = arm_note(&rec);
            Ok(format!(
                "ok: watch {} created — polling, resumes session {}. {armed}。\
                 {}{}{}\
                 现在可以正常结束这个 turn。停止用 action=stop id={}。",
                rec.id,
                rec.session_id,
                watch::preflight_note(&probe),
                watch::expect_by_note(&rec),
                watch::progress_note(&rec),
                rec.id
            ))
        }
        "add" | "remove" => {
            let id = req(args, "id")?;
            let sessions = session_list(args);
            if sessions.is_empty() {
                return Err(format!("`sessions` is required for {action}"));
            }
            let rec = if action == "add" {
                watch::add_targets(&id, &sessions)?
            } else {
                watch::remove_targets(&id, &sessions)?
            };
            Ok(format!(
                "ok: watch {} now waits on {} session(s); the timer picks this up on its next poll.\n{}",
                rec.id,
                rec.targets.len(),
                watch::targets_table(&rec)
            ))
        }
        "stop" => {
            let id = req(args, "id")?;
            if watch::stop(&id) {
                Ok(format!(
                    "ok: watch {id} stopped (its timer exits on next poll)"
                ))
            } else {
                Err(format!("no watch with id {id}"))
            }
        }
        "list" => {
            let watches = watch::list();
            if watches.is_empty() {
                return Ok("no watches registered".to_string());
            }
            serde_json::to_string_pretty(&watches).map_err(|e| e.to_string())
        }
        other => Err(format!("unknown watch action: {other}")),
    }
}

/// `sessions` as a JSON array, or a comma/space separated string (some MCP
/// clients flatten arrays).
fn session_list(args: &Value) -> Vec<String> {
    match args.get("sessions") {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Some(Value::String(s)) => s
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn arm_note(rec: &crate::watch::WatchRecord) -> String {
    match crate::watch::arm_timer(rec) {
        Ok(pid) => format!("计时器已启动 (pid {pid})"),
        Err(e) => format!("但计时器启动失败: {e}(Fleet 桌面端或 fleet serve 运行时会在 30 秒内补上)"),
    }
}

// ── loop ─────────────────────────────────────────────────────────────────────

fn handle_loop(args: &Value, sid: Option<&str>) -> Result<String, String> {
    use crate::agent_loop;
    let action = action_of(args)?;
    match action.as_str() {
        "create" => {
            let prompt = req(args, "prompt")?;
            let interval_secs =
                agent_loop::parse_interval(&req(args, "interval")?).map_err(|e| e.to_string())?;
            let max = args.get("max").and_then(Value::as_u64).map(|v| v as u32);
            let until = arg(args, "until").filter(|c| !c.trim().is_empty());
            let ctx = crate::session::inherit_launch_context(sid);
            // A model naming another harness re-points every iteration at that
            // harness (see `agent_source::route_launch`).
            let route = crate::agent_source::route_launch(
                &ctx,
                arg(args, "model").as_deref(),
                arg(args, "effort").as_deref(),
            )?;
            let workspace = crate::session_launch::resolve_workspace_override(
                workspace_arg(args)?.as_deref(),
                &ctx.workspace,
            )?;
            let rec = agent_loop::create(
                &workspace,
                &prompt,
                arg(args, "title").as_deref(),
                interval_secs,
                max,
                route.model.as_deref(),
                route.effort.as_deref(),
                Some(route.agent_source.as_str()),
                sid,
                until.as_deref(),
            )?;
            let armed = match agent_loop::arm_timer(&rec) {
                Ok(pid) => format!("计时器已启动 (pid {pid})"),
                Err(e) => format!("但计时器启动失败: {e}(Fleet 桌面端或 fleet serve 运行时会在 30 秒内补上)"),
            };
            Ok(format!(
                "ok: loop {} created — in {}, model={}{}. {armed}。停止用 action=stop id={}。",
                rec.id,
                crate::wiki::workspace_name_of(&rec.workspace_path),
                rec.model.as_deref().unwrap_or("<CLI 默认>"),
                route.switch_note(),
                rec.id
            ))
        }
        "stop" => {
            let id = req(args, "id")?;
            if agent_loop::stop(&id) {
                Ok(format!(
                    "ok: loop {id} stopped (its timer exits on next wake)"
                ))
            } else {
                Err(format!("no loop with id {id}"))
            }
        }
        "update" => {
            let id = req(args, "id")?;
            let interval_secs = match arg(args, "interval") {
                Some(i) => Some(agent_loop::parse_interval(&i).map_err(|e| e.to_string())?),
                None => None,
            };
            let max = args.get("max").and_then(Value::as_u64).map(|v| v as u32);
            let rec = agent_loop::update(
                &id,
                interval_secs,
                arg(args, "prompt").as_deref(),
                arg(args, "title").as_deref(),
                max,
                // Raw strings, not `arg()`: an empty string is the documented
                // "clear back to the default" signal and must reach the core.
                args.get("model").and_then(Value::as_str),
                args.get("effort").and_then(Value::as_str),
            )?;
            let _ = agent_loop::arm_timer(&rec);
            Ok(format!(
                "ok: loop {} updated — model={}, effort={}, source={}。计时器已重挂。",
                rec.id,
                rec.model.as_deref().unwrap_or("<CLI 默认>"),
                rec.effort.as_deref().unwrap_or("<默认>"),
                rec.agent_source.as_deref().unwrap_or("claude-code"),
            ))
        }
        "get" => {
            let id = req(args, "id")?;
            match agent_loop::get(&id) {
                Some(rec) => serde_json::to_string_pretty(&rec).map_err(|e| e.to_string()),
                None => Err(format!("no loop with id {id}")),
            }
        }
        "run" => {
            let id = req(args, "id")?;
            match agent_loop::run_now(&id)? {
                Some(s) => Ok(format!("ok: loop {id} run now -> session {s}")),
                None => Ok(format!("ok: loop {id} run now")),
            }
        }
        "list" => {
            let loops = agent_loop::list();
            if loops.is_empty() {
                return Ok("no loops registered".to_string());
            }
            serde_json::to_string_pretty(&loops).map_err(|e| e.to_string())
        }
        other => Err(format!("unknown loop action: {other}")),
    }
}

// ── schedule ─────────────────────────────────────────────────────────────────

/// Parse the at/in pair into an absolute fire time. `require` controls whether
/// missing both is an error (create) or means "no change" (update).
fn resolve_fire_at(args: &Value, require: bool) -> Result<Option<u64>, String> {
    use crate::schedule;
    let now = now_ms();
    match (arg(args, "at"), arg(args, "in")) {
        (Some(_), Some(_)) => Err("pass at most one of `at` or `in`, not both.".to_string()),
        (Some(a), None) => schedule::parse_at(&a, now).map(Some),
        (None, Some(i)) => schedule::parse_in(&i, now).map(Some),
        (None, None) => {
            if require {
                Err("pass `at` (\"2026-07-25 09:00\") or `in` (5d).".to_string())
            } else {
                Ok(None)
            }
        }
    }
}

/// Build the optional `--until` gate from the `until` / `poll` / `timeout`
/// args, reusing [`crate::watch`]'s duration grammar/floors so the schedule gate
/// and `fleet watch` accept identical values. `poll` / `timeout` without
/// `until` is an error. Returns `Ok(None)` when there's no gate.
fn build_schedule_gate(args: &Value) -> Result<Option<crate::schedule::ScheduleGate>, String> {
    let until = arg(args, "until").filter(|c| !c.trim().is_empty());
    let poll = arg(args, "poll");
    let timeout = arg(args, "timeout");
    let Some(until_cmd) = until else {
        if poll.is_some() || timeout.is_some() {
            return Err("`poll` / `timeout` require `until`.".to_string());
        }
        return Ok(None);
    };
    let poll_secs = match poll.as_deref() {
        Some(s) => crate::watch::parse_poll(s).map_err(|e| format!("poll: {e}"))?,
        None => crate::schedule::DEFAULT_GATE_POLL_SECS,
    };
    let timeout_secs = match timeout.as_deref() {
        Some(s) => crate::watch::parse_timeout(s).map_err(|e| format!("timeout: {e}"))?,
        None => crate::schedule::DEFAULT_GATE_TIMEOUT_SECS,
    };
    Ok(Some(crate::schedule::ScheduleGate {
        until_cmd,
        poll_secs,
        timeout_secs,
    }))
}

fn handle_schedule(args: &Value, sid: Option<&str>) -> Result<String, String> {
    use crate::schedule;
    let action = action_of(args)?;
    match action.as_str() {
        "create" => {
            let prompt = req(args, "prompt")?;
            let fire_at = resolve_fire_at(args, true)?.expect("create requires at/in");
            let ctx = crate::session::inherit_launch_context(sid);
            // A model naming another harness re-points the fired session at that
            // harness (see `agent_source::route_launch`).
            let route = crate::agent_source::route_launch(
                &ctx,
                arg(args, "model").as_deref(),
                arg(args, "effort").as_deref(),
            )?;
            let gate = build_schedule_gate(args)?;
            let workspace = crate::session_launch::resolve_workspace_override(
                workspace_arg(args)?.as_deref(),
                &ctx.workspace,
            )?;
            let rec = schedule::create(
                &workspace,
                &prompt,
                arg(args, "title").as_deref(),
                fire_at,
                route.model.as_deref(),
                route.effort.as_deref(),
                Some(route.agent_source.as_str()),
                sid,
                gate,
            )?;
            let armed = match schedule::arm_timer(&rec) {
                Ok(pid) => format!("计时器已启动 (pid {pid})"),
                Err(e) => format!("但计时器启动失败: {e}(Fleet 桌面端或 fleet serve 运行时会在 30 秒内补上)"),
            };
            Ok(format!(
                "ok: schedule {} created — fires at epoch-ms {} in {}, model={}{}. {armed}。取消用 action=cancel id={}。",
                rec.id,
                rec.fire_at,
                crate::wiki::workspace_name_of(&rec.workspace_path),
                rec.model.as_deref().unwrap_or("<CLI 默认>"),
                route.switch_note(),
                rec.id
            ))
        }
        "cancel" => {
            let id = req(args, "id")?;
            if schedule::cancel(&id) {
                Ok(format!(
                    "ok: schedule {id} cancelled (its timer exits on next wake)"
                ))
            } else {
                Err(format!("no schedule with id {id}"))
            }
        }
        "update" => {
            let id = req(args, "id")?;
            let fire_at = resolve_fire_at(args, false)?;
            let prompt = arg(args, "prompt");
            let title = arg(args, "title");
            let model = arg(args, "model");
            let effort = arg(args, "effort");
            if fire_at.is_none()
                && prompt.is_none()
                && title.is_none()
                && model.is_none()
                && effort.is_none()
            {
                return Err(
                    "nothing to update — pass at/in, prompt, title, model and/or effort."
                        .to_string(),
                );
            }
            let rec = schedule::update(&schedule::ScheduleUpdate {
                id: id.clone(),
                fire_at,
                prompt,
                title,
                model,
                effort,
                ..Default::default()
            })?;
            let _ = schedule::arm_timer(&rec);
            Ok(format!(
                "ok: schedule {} updated — fires at epoch-ms {}。计时器已重挂。",
                rec.id, rec.fire_at
            ))
        }
        "get" => {
            let id = req(args, "id")?;
            match schedule::get(&id) {
                Some(rec) => serde_json::to_string_pretty(&rec).map_err(|e| e.to_string()),
                None => Err(format!("no schedule with id {id}")),
            }
        }
        "run" => {
            let id = req(args, "id")?;
            match schedule::run_now(&id)? {
                Some(s) => Ok(format!("ok: schedule {id} run now -> session {s}")),
                None => Ok(format!("ok: schedule {id} run now")),
            }
        }
        "list" => {
            let items = schedule::list();
            if items.is_empty() {
                return Ok("no schedules registered".to_string());
            }
            serde_json::to_string_pretty(&items).map_err(|e| e.to_string())
        }
        other => Err(format!("unknown schedule action: {other}")),
    }
}

// ── wiki ─────────────────────────────────────────────────────────────────────

/// `fleet__artifact` — the artifact store ("产出" / deliverables page).
///
/// Deliberately the only ingest path: the desktop offers no "add" button, so if
/// an agent does not call this, the page stays empty. That is why the tool
/// description leans on *when* to call it rather than just how.
fn handle_artifact(args: &Value, session_id: Option<&str>, cwd: &Path) -> Result<String, String> {
    use crate::artifacts;
    let action = action_of(args)?;
    match action.as_str() {
        "add" => {
            let path = req(args, "path")?;
            let filing = crate::library_filing::FilingArgs::from_json(args);
            let (a, filed) = crate::library_filing::add_artifact(
                Path::new(&path),
                arg(args, "title").as_deref(),
                arg(args, "note").as_deref(),
                cwd,
                &filing,
                session_id,
            )?;
            Ok(format!(
                "Stored artifact {} — {} ({}, {} bytes){}. It is now on the 产出 page.\n{}",
                a.id,
                a.title,
                a.kind,
                a.size_bytes,
                if a.hardlinked {
                    ", hard-linked"
                } else {
                    ", copied"
                },
                filed.describe(filing.reason.as_deref())
            ))
        }
        "folders" => crate::library_filing::folders_text(cwd),
        "list" => {
            let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
            let here = crate::wiki::resolve_workspace_path(cwd);
            let items: Vec<_> = artifacts::list()
                .into_iter()
                .filter(|a| all || crate::wiki::workspace_contains(&a.workspace_path, &here))
                .collect();
            if items.is_empty() {
                return Ok(if all {
                    "No artifacts stored yet.".to_string()
                } else {
                    "No artifacts from this workspace yet (pass all:true to see every workspace)."
                        .to_string()
                });
            }
            let mut out = String::new();
            for a in &items {
                out.push_str(&format!(
                    "{}  {}  [{}]  {} bytes  {}{}\n",
                    a.id,
                    a.title,
                    a.kind,
                    a.size_bytes,
                    a.workspace_name,
                    if a.drifted {
                        "  (source rewritten since)"
                    } else {
                        ""
                    }
                ));
            }
            Ok(out)
        }
        "get" => {
            let id = req(args, "id")?;
            let a = artifacts::get(&id)?;
            Ok(format!(
                "{}  —  {}\n  file: {}   kind: {}   mime: {}\n  size: {} bytes\n  workspace: {}\n  added: {}\n  from: {}\n  note: {}{}{}",
                a.id,
                a.title,
                a.name,
                a.kind,
                a.mime,
                a.size_bytes,
                a.workspace_path,
                fmt_ms(a.created_ms),
                a.source_path,
                if a.note.is_empty() { "(none)" } else { &a.note },
                if a.summary.is_empty() {
                    String::new()
                } else {
                    format!("\n  summary: {}\n  tags: {}", a.summary, a.tags.join(", "))
                },
                if a.drifted {
                    "\n  WARNING: hard-linked, and the source has been rewritten in place since — \
                     the stored bytes are no longer what was archived."
                } else {
                    ""
                }
            ))
        }
        "search" => {
            let query = req(args, "query")?;
            let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
            library_search_text(&query, all, Some(crate::library::ITEM_ARTIFACT), cwd)
        }
        "delete" => {
            let id = req(args, "id")?;
            artifacts::delete(&id)?;
            Ok(format!("Deleted artifact {id}."))
        }
        "share" => {
            let mut ids: Vec<String> = args
                .get("ids")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            // A lone `id` is the natural spelling for one file.
            if ids.is_empty() {
                ids.extend(arg(args, "id"));
            }
            if ids.is_empty() {
                return Err("share needs ids (artifact ids from add/list)".to_string());
            }
            let expiry = arg(args, "expiry").ok_or(
                "share needs expiry: one of 1d, 7d, 30d, never — there is no default; pick the shortest that fits",
            )?;
            let expiry = crate::artifact_share::ShareExpiry::parse(&expiry)?;
            let link = crate::artifact_share::create(
                &ids,
                arg(args, "title").as_deref(),
                expiry,
                crate::artifact_share::ShareCreator::agent(session_id),
            )?;
            Ok(crate::artifact_share::describe_for_agent(&link))
        }
        other => Err(format!("unknown artifact action: {other}")),
    }
}

/// Library search rendered for an agent: one line per hit, docs and artifacts
/// ranked together (or one store with `kind`).
fn library_search_text(
    query: &str,
    all: bool,
    kind: Option<&str>,
    cwd: &Path,
) -> Result<String, String> {
    use crate::library_index::{search, SearchOpts};
    let opts = SearchOpts {
        workspace: (!all).then(|| crate::wiki::resolve_workspace_path(cwd)),
        kind: kind.map(str::to_string),
        limit: 30,
    };
    let hits = search(query, &opts)?;
    if hits.is_empty() {
        let what = match kind {
            Some(crate::library::ITEM_ARTIFACT) => "artifact",
            _ => "doc or artifact",
        };
        return Ok(if all {
            format!("No {what} matches '{query}'.")
        } else {
            format!("No {what} in this workspace matches '{query}'. Pass all:true to search every workspace.")
        });
    }
    let mut out = String::new();
    for h in &hits {
        let label = if h.kind == crate::library::ITEM_DOC { "doc" } else { "artifact" };
        let matched = if h.snippet.is_empty() {
            h.title.clone()
        } else {
            format!(
                "{} — {}",
                h.title,
                h.snippet.replace("<mark>", "").replace("</mark>", "").replace('\n', " ")
            )
        };
        let folder = if h.folder.is_empty() { String::new() } else { format!("  ({})", h.folder) };
        out.push_str(&format!("{label} {}  [{}]{folder}  {matched}\n", h.id, h.field));
    }
    Ok(out.trim_end().to_string())
}

fn handle_wiki(args: &Value, session_id: Option<&str>, cwd: &Path) -> Result<String, String> {
    use crate::wiki;
    let action = action_of(args)?;
    match action.as_str() {
        "publish" => {
            let path = req(args, "path")?;
            let filing = crate::library_filing::FilingArgs::from_json(args);
            let (doc, filed) = crate::library_filing::publish_wiki(
                Path::new(&path),
                arg(args, "slug").as_deref(),
                arg(args, "title").as_deref(),
                cwd,
                &filing,
                session_id,
            )?;
            Ok(format!(
                "Published {} (version {}, {} total). title: {}\n{}",
                doc.slug,
                doc.current_version,
                doc.versions.len(),
                doc.title,
                filed.describe(filing.reason.as_deref())
            ))
        }
        "folders" => crate::library_filing::folders_text(cwd),
        "show" => {
            let slug = req(args, "slug")?;
            let doc = wiki::get_doc(&slug)?;
            let mut out = format!(
                "{}  —  {}\n  kind: {}   entry: {}\n  workspace: {}\n  created: {}   updated: {}\n  versions:\n",
                doc.slug,
                doc.title,
                doc.kind,
                doc.entry,
                doc.workspace_path,
                fmt_ms(doc.created_ms),
                fmt_ms(doc.updated_ms),
            );
            for v in &doc.versions {
                let marker = if v.id == doc.current_version {
                    "*"
                } else {
                    " "
                };
                out.push_str(&format!(
                    "   {marker} {}  {} file(s)  {} bytes  {}\n",
                    v.id,
                    v.file_count,
                    v.size_bytes,
                    fmt_ms(v.published_ms)
                ));
            }
            Ok(out)
        }
        "cat" => {
            let slug = req(args, "slug")?;
            let doc = wiki::get_doc(&slug)?;
            let version = arg(args, "version").unwrap_or_else(|| doc.current_version.clone());
            let relpath = arg(args, "file").unwrap_or_else(|| doc.entry.clone());
            let f = wiki::get_file(&slug, &version, &relpath)?;
            Ok(String::from_utf8_lossy(&f.bytes).into_owned())
        }
        "mv" => {
            let from = req(args, "slug")?;
            let to = arg(args, "to");
            let filing = crate::library_filing::FilingArgs::from_json(args);
            let (doc, filed) = crate::library_filing::move_wiki(&from, to.as_deref(), &filing, session_id)?;
            Ok(format!(
                "Moved {from} → {} ({} version(s) moved with it; the old slug still resolves). {}",
                doc.slug,
                doc.versions.len(),
                filed.describe(filing.reason.as_deref())
            ))
        }
        "list" => {
            let all = flag(args, "all");
            let scope = wiki::resolve_workspace_path(cwd);
            let docs: Vec<_> = wiki::list_docs()
                .into_iter()
                .filter(|d| all || wiki::workspace_contains(&d.workspace_path, &scope))
                .collect();
            if docs.is_empty() {
                return Ok(if all {
                    "No wiki docs published yet.".to_string()
                } else {
                    format!(
                        "No wiki docs published from {scope}. Pass all:true to list every workspace."
                    )
                });
            }
            let mut out = String::new();
            for d in &docs {
                out.push_str(&format!(
                    "{}  [{}]  v{}  {}\n",
                    d.slug,
                    d.kind,
                    d.versions.len(),
                    d.title
                ));
            }
            Ok(out.trim_end().to_string())
        }
        "search" => {
            let query = req(args, "query")?;
            // Scoped to this workspace's project unless `all`, as the guidance
            // documents. Artifacts are searched too — by content as well as
            // title — so a deliverable is findable from the same query.
            library_search_text(&query, flag(args, "all"), None, cwd)
        }
        other => Err(format!("unknown wiki action: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_search_finds_an_artifact_by_its_body_text() {
        let guard = crate::paths::fleet_home_guard_with(|| {
            let tmp = std::env::temp_dir().join(format!(
                "fleet-mcp-artifact-search-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            let _ = std::fs::create_dir_all(&tmp);
            tmp
        });
        let home = guard.home().to_path_buf();
        let ws = home.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let src = ws.join("notes.txt");
        std::fs::write(&src, "the quokka migration runbook").unwrap();
        let a = crate::artifacts::add(&src, Some("Runbook"), None, &ws, None).unwrap();

        let out = handle_artifact(&json!({"action": "search", "query": "quokka"}), None, &ws).unwrap();
        assert!(out.contains(&a.id) && out.contains("quokka"), "{out}");
        let none = handle_artifact(&json!({"action": "search", "query": "wombat"}), None, &ws).unwrap();
        assert!(none.starts_with("No artifact"), "{none}");
        drop(guard);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn job_schema_declares_the_resource_args_job_run_options_reads() {
        let def = job_tool_def();
        let props = &def["inputSchema"]["properties"];
        assert_eq!(props["need"]["type"], "array");
        assert_eq!(props["priority"]["enum"], json!(["high", "normal", "low"]));
        assert_eq!(props["max_wait"]["type"], "string");
        let desc = def["description"].as_str().unwrap();
        assert!(desc.contains("ALL of it in one `need` list"), "{desc}");

        let opts = job_run_options(&json!({"need": ["test-db", "gpu:2"], "priority": "high", "max_wait": "30m"})).unwrap();
        assert_eq!(crate::resource_queue::format_needs(&opts.needs), "gpu:2, test-db");
        assert_eq!(opts.max_wait, Some(std::time::Duration::from_secs(1800)));
    }

    #[test]
    fn job_wait_footer_tells_queued_from_running() {
        use crate::proc_runner::{ProcRecord, ProcStatus};
        let mut rec = ProcRecord {
            id: "pq1".into(),
            workspace_path: "/ws".into(),
            command: "make test".into(),
            status: ProcStatus::Queued,
            child_pid: None,
            host_pid: None,
            host_start_time: None,
            exit_code: None,
            started_ms: 0,
            finished_ms: None,
            cols: 80,
            rows: 24,
            queue: None,
        };
        let queued = job_wait_footer(&rec);
        assert!(queued.starts_with("still queued for its resources"), "{queued}");
        assert!(queued.contains("id=pq1"), "{queued}");
        rec.status = ProcStatus::Running;
        assert!(job_wait_footer(&rec).starts_with("still running"));
        rec.status = ProcStatus::Exited;
        assert_eq!(job_wait_footer(&rec), "");
    }

    #[test]
    fn job_wake_note_prefers_agent_note_and_shortens_command() {
        assert_eq!(job_wake_note(Some("  整局 bot 长跑  "), "python3 run.py"), "整局 bot 长跑");
        assert_eq!(job_wake_note(Some("   "), "make test"), "job: make test");
        assert_eq!(job_wake_note(None, "make test"), "job: make test");
        let long = format!("python3 {}", "x".repeat(200));
        let note = job_wake_note(None, &long);
        assert!(note.ends_with('…'), "{note}");
        assert_eq!(note.chars().count(), "job: ".len() + JOB_WAKE_COMMAND_PREVIEW_CHARS + 1);
        assert_eq!(job_wake_note(None, "cd a\nmake"), "job: cd a…");
        // Multi-byte text must be cut on a char boundary, not a byte one.
        assert!(job_wake_note(None, &"贴".repeat(100)).ends_with('…'));
    }

    #[test]
    fn task_set_returns_the_confirm_line_only() {
        use crate::task_profile::{TaskProfile, TaskType};
        let p = TaskProfile {
            task_id: "t1".to_string(),
            task_type: TaskType::Research,
            goal: Some("answer X".to_string()),
            ..Default::default()
        };
        assert_eq!(render_task_set(&p), "ok: task t1 saved (type=research, goal=answer X)");
    }

    /// Agents no longer label a task: a non-general `type` on `set` or `split`
    /// is refused with a pointer at `kickoff`, without writing anything.
    #[test]
    fn set_and_split_refuse_an_agent_written_type() {
        for t in ["research", "dev", "ops"] {
            let err = refuse_agent_type(&json!({ "type": t })).unwrap_err();
            assert!(err.contains("action=kickoff"), "{err}");
        }
        refuse_agent_type(&json!({ "type": "general" })).unwrap();
        refuse_agent_type(&json!({ "goal": "g" })).unwrap();

        let home = tempfile::tempdir().unwrap();
        let _home = crate::paths::fleet_home_guard(home.path());
        let err = handle_task(&json!({ "action": "set", "type": "research", "goal": "g" }), Some("s1"))
            .unwrap_err();
        assert!(err.contains("kickoff"), "{err}");
        assert!(crate::task_profile::read("s1").is_none(), "nothing written");
        let ok = handle_task(&json!({ "action": "set", "goal": "g" }), Some("s1")).unwrap();
        assert!(ok.contains("type=general, goal=g"), "{ok}");
        let err = handle_task(&json!({ "action": "kickoff" }), Some("s1")).unwrap_err();
        assert!(err.contains("MCP tool"), "{err}");
    }

    #[test]
    fn control_tool_defs_are_the_six_named_groups() {
        let defs = control_tool_defs();
        let names: Vec<&str> = defs.iter().filter_map(|d| d["name"].as_str()).collect();
        assert_eq!(names, CONTROL_TOOL_NAMES);
        // Each carries an object inputSchema whose first required field is
        // `action` — except the single-action tools, where an `action` enum of
        // one value would be pure noise for the caller to fill in.
        const SINGLE_ACTION: [(&str, &str); 1] = [("fleet__spawn", "prompt")];
        for d in &defs {
            assert_eq!(d["inputSchema"]["type"], "object");
            let name = d["name"].as_str().unwrap();
            let want = SINGLE_ACTION
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, f)| *f)
                .unwrap_or("action");
            assert_eq!(d["inputSchema"]["required"][0], want, "{name}");
        }
    }

    #[test]
    fn is_control_tool_matches_only_the_six() {
        assert!(is_control_tool("fleet__plan"));
        assert!(is_control_tool("fleet__wiki"));
        assert!(is_control_tool("fleet__notes"));
        assert!(is_control_tool("fleet__history"));
        assert!(!is_control_tool("fleet__ask"));
        assert!(!is_control_tool("fleet__set_session_title"));
    }

    /// The notes tool must refuse without a session id (its storage is keyed on
    /// it) and must reject a malformed integer before touching disk, so an agent
    /// gets a schema-level error rather than a half-applied write.
    #[test]
    fn notes_and_history_refuse_without_session_and_validate_ints() {
        let no_sid = handle(
            "fleet__notes",
            &json!({"action":"list"}),
            None,
            Path::new("."),
        );
        assert!(no_sid.unwrap_err().contains("no session id"));
        let no_sid = handle(
            "fleet__history",
            &json!({"action":"search","query":"x"}),
            None,
            Path::new("."),
        );
        assert!(no_sid.unwrap_err().contains("no session id"));

        let bad = handle(
            "fleet__notes",
            &json!({"action":"read","path":"a.md","start_line":"two"}),
            Some("11111111-1111-4111-8111-111111111111"),
            Path::new("."),
        );
        assert!(bad.unwrap_err().contains("`start_line` must be an integer"));
        let bad = handle(
            "fleet__history",
            &json!({"action":"read"}),
            Some("11111111-1111-4111-8111-111111111111"),
            Path::new("."),
        );
        assert!(bad.unwrap_err().contains("`line_no` is required"));
    }

    /// `root_reason` must survive the MCP arg mapping and be declared in the
    /// schema. A remote-workspace session can reach *only* this path, so either
    /// gap means the tree-position rules are unusable there — and because the
    /// schema sets `additionalProperties: false`, an undeclared property is
    /// rejected before the handler ever runs.
    ///
    /// The probe is the `--parent` + `root_reason` contradiction: it is the one
    /// branch whose outcome depends on `root_reason` alone, with no dependence on
    /// the session's focus record (which lives in the process-global `~/.fleet`
    /// and would make this test non-hermetic). The focus-driven default itself is
    /// covered by `plan_ops`'s `create_in` tests.
    #[test]
    fn plan_create_via_mcp_forwards_the_root_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        handle(
            "fleet__plan",
            &json!({"action": "create", "plan_id": "host", "title": "Host", "root": true}),
            None,
            cwd,
        )
        .unwrap();

        let err = handle(
            "fleet__plan",
            &json!({
                "action": "create",
                "plan_id": "kid",
                "title": "Kid",
                "parent": "host",
                "root_reason": "这条理由不该出现在子 plan 上"
            }),
            None,
            cwd,
        )
        .unwrap_err();
        assert!(
            err.contains("--root-reason"),
            "root_reason must reach plan_ops, not be dropped by the mapping: {err}"
        );
        assert!(
            !std::fs::read_to_string(cwd.join("TASKS.md"))
                .unwrap()
                .contains("id=\"kid\""),
            "a refused create must not write"
        );

        let schema = plan_tool_def();
        assert!(
            schema["inputSchema"]["properties"]
                .get("root_reason")
                .is_some(),
            "root_reason must be a declared property (additionalProperties is false): {schema}"
        );
    }

    #[test]
    fn plan_workspace_arg_writes_the_other_workspaces_tasks_md() {
        let here = tempfile::tempdir().unwrap();
        let there = tempfile::tempdir().unwrap();
        handle(
            "fleet__plan",
            &json!({
                "action": "create", "plan_id": "elsewhere", "title": "Over there",
                "root": true, "workspace": there.path().to_string_lossy(),
            }),
            None,
            here.path(),
        )
        .unwrap();
        assert!(
            there.path().join("TASKS.md").exists(),
            "the plan must land in the named workspace"
        );
        assert!(
            !here.path().join("TASKS.md").exists(),
            "the caller's own workspace must be left alone"
        );
    }

    #[test]
    fn workspace_arg_rejects_a_path_that_does_not_exist() {
        let here = tempfile::tempdir().unwrap();
        let err = handle(
            "fleet__plan",
            &json!({"action": "list", "workspace": "/definitely/not/here"}),
            None,
            here.path(),
        )
        .unwrap_err();
        assert!(err.contains("not a directory"), "{err}");
    }

    #[test]
    fn plan_check_maps_args_and_mutates_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        // create → add → check, all via the MCP arg surface.
        handle(
            "fleet__plan",
            &json!({"action": "create", "plan_id": "demo", "title": "Demo", "root": true}),
            None,
            cwd,
        )
        .unwrap();
        handle(
            "fleet__plan",
            &json!({"action": "add", "plan_id": "demo", "task": "P1", "text": "first"}),
            None,
            cwd,
        )
        .unwrap();
        let out = handle(
            "fleet__plan",
            &json!({"action": "check", "plan_id": "demo", "task": "P1"}),
            None,
            cwd,
        )
        .unwrap();
        assert!(out.contains("ok"));
        let body = std::fs::read_to_string(cwd.join("TASKS.md")).unwrap();
        assert!(body.contains("[x] **P1**"));
    }

    #[test]
    fn plan_missing_required_arg_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let err = handle("fleet__plan", &json!({"action": "check"}), None, tmp.path()).unwrap_err();
        assert!(err.contains("plan_id"));
    }

    #[test]
    fn handoff_register_without_note_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let err = handle(
            "fleet__handoff",
            &json!({"action": "register"}),
            Some("sess-1"),
            tmp.path(),
        )
        .unwrap_err();
        assert!(err.contains("note"));
    }

    #[test]
    fn handoff_register_without_session_id_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let err = handle(
            "fleet__handoff",
            &json!({"action": "register", "note": "hi"}),
            None,
            tmp.path(),
        )
        .unwrap_err();
        assert!(err.contains("no session id"));
    }

    #[test]
    fn handoff_show_without_session_id_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let err = handle(
            "fleet__handoff",
            &json!({"action": "show"}),
            None,
            tmp.path(),
        )
        .unwrap_err();
        assert!(err.contains("no session id"), "{err}");
    }

    /// A session that was never relayed must be told so plainly, not handed an
    /// empty render it could mistake for "the chain starts at me".
    #[test]
    fn handoff_show_off_chain_session_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let err = handle(
            "fleet__handoff",
            &json!({"action": "show", "session": "sess-never-relayed-9d1c"}),
            None,
            tmp.path(),
        )
        .unwrap_err();
        assert!(err.contains("not on any relay chain"), "{err}");
    }

    /// MCP clients send booleans as either JSON `true` or the string "true";
    /// reading only one form would silently ignore `all` from half of them.
    #[test]
    fn flag_accepts_json_bool_and_string_forms() {
        assert!(flag(&json!({"all": true}), "all"));
        assert!(flag(&json!({"all": "true"}), "all"));
        assert!(flag(&json!({"all": "yes"}), "all"));
        assert!(!flag(&json!({"all": false}), "all"));
        assert!(!flag(&json!({"all": "no"}), "all"));
        assert!(!flag(&json!({}), "all"));
    }

    #[test]
    fn wiki_show_requires_slug_and_reports_a_miss() {
        let tmp = tempfile::tempdir().unwrap();
        let err = handle("fleet__wiki", &json!({"action": "show"}), None, tmp.path()).unwrap_err();
        assert!(err.contains("slug"), "{err}");
        let err = handle(
            "fleet__wiki",
            &json!({"action": "show", "slug": "no-such-doc-9d1c"}),
            None,
            tmp.path(),
        )
        .unwrap_err();
        assert!(!err.is_empty(), "a missing slug must report an error");
    }

    /// `mv` needs the doc to move; the destination may be a folder instead
    /// of a `to` slug (see `library_filing::move_wiki_in`).
    #[test]
    fn wiki_mv_requires_the_slug() {
        let tmp = tempfile::tempdir().unwrap();
        let err = handle(
            "fleet__wiki",
            &json!({"action": "mv", "to": "b"}),
            None,
            tmp.path(),
        )
        .unwrap_err();
        assert!(err.contains("`slug`"), "{err}");
    }

    /// An empty workspace-scoped result must point at the `all` escape hatch —
    /// otherwise an agent reads "nothing published" and stops looking.
    #[test]
    fn wiki_scoped_empty_results_mention_the_all_flag() {
        // A search opens and syncs the library index under FLEET_HOME: point it
        // at a scratch home, not at the developer's own ~/.fleet.
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::paths::fleet_home_guard(home.path());
        let tmp = tempfile::tempdir().unwrap();
        let out = handle("fleet__wiki", &json!({"action": "list"}), None, tmp.path()).unwrap();
        assert!(out.contains("all:true"), "{out}");
        let out = handle(
            "fleet__wiki",
            &json!({"action": "search", "query": "zzz-no-such-term-9d1c"}),
            None,
            tmp.path(),
        )
        .unwrap();
        assert!(out.contains("all:true"), "{out}");
    }

    #[test]
    fn watch_create_without_until_errors() {
        let err = handle(
            "fleet__watch",
            &json!({"action": "create"}),
            Some("sess-1"),
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert!(err.contains("until") && err.contains("sessions"), "{err}");
    }

    #[test]
    fn watch_create_with_both_until_and_sessions_errors() {
        let err = handle(
            "fleet__watch",
            &json!({"action": "create", "until": "true", "sessions": ["abcdef12"]}),
            Some("sess-1"),
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert!(err.contains("二选一"), "{err}");
    }

    #[test]
    fn watch_add_and_remove_need_sessions() {
        for action in ["add", "remove"] {
            let err = handle(
                "fleet__watch",
                &json!({"action": action, "id": "w1"}),
                Some("sess-1"),
                Path::new("/tmp"),
            )
            .unwrap_err();
            assert!(err.contains("sessions"), "{action}: {err}");
        }
    }

    #[test]
    fn session_list_accepts_arrays_and_flattened_strings() {
        assert_eq!(session_list(&json!({"sessions": ["a1", " b2 ", ""]})), vec!["a1", "b2"]);
        assert_eq!(session_list(&json!({"sessions": "a1, b2 c3"})), vec!["a1", "b2", "c3"]);
        assert!(session_list(&json!({})).is_empty());
    }

    #[test]
    fn watch_create_from_subagent_is_refused() {
        let err = handle(
            "fleet__watch",
            &json!({"action": "create", "until": "true"}),
            Some("agent-abc"),
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert!(err.contains("subagent"));
    }

    #[test]
    fn schedule_create_without_time_errors() {
        let err = handle(
            "fleet__schedule",
            &json!({"action": "create", "prompt": "do it"}),
            Some("sess-1"),
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert!(err.contains("at") && err.contains("in"));
    }

    #[test]
    fn loop_create_coerces_numeric_interval() {
        // `interval` given as a JSON number must be accepted (coerced to string).
        let err = handle(
            "fleet__loop",
            &json!({"action": "create", "prompt": "x", "interval": "notaduration"}),
            None,
            Path::new("/tmp"),
        )
        .unwrap_err();
        // Reaches parse_interval (proves arg extraction worked), which rejects it.
        assert!(!err.contains("required"));
    }

    #[test]
    fn unknown_action_errors() {
        let err = handle(
            "fleet__plan",
            &json!({"action": "frobnicate"}),
            None,
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert!(err.contains("unknown plan action"));
    }

    #[test]
    fn build_schedule_gate_absent_is_none() {
        assert_eq!(
            build_schedule_gate(&json!({"action": "create"})).unwrap(),
            None
        );
        // blank until ⇒ no gate
        assert_eq!(build_schedule_gate(&json!({"until": "   "})).unwrap(), None);
    }

    #[test]
    fn build_schedule_gate_defaults_and_parses() {
        // until alone ⇒ defaults for poll/timeout
        let g = build_schedule_gate(&json!({"until": "test -f /tmp/x"}))
            .unwrap()
            .unwrap();
        assert_eq!(g.until_cmd, "test -f /tmp/x");
        assert_eq!(g.poll_secs, crate::schedule::DEFAULT_GATE_POLL_SECS);
        assert_eq!(g.timeout_secs, crate::schedule::DEFAULT_GATE_TIMEOUT_SECS);
        // explicit poll/timeout parsed via the watch grammar
        let g = build_schedule_gate(&json!({"until": "true", "poll": "10s", "timeout": "45m"}))
            .unwrap()
            .unwrap();
        assert_eq!(g.poll_secs, 10);
        assert_eq!(g.timeout_secs, 45 * 60);
    }

    #[test]
    fn build_schedule_gate_poll_without_until_errors() {
        let err = build_schedule_gate(&json!({"poll": "10s"})).unwrap_err();
        assert!(err.contains("require"));
        let err = build_schedule_gate(&json!({"timeout": "1h"})).unwrap_err();
        assert!(err.contains("require"));
    }

    /// Every control tool must be explicitly classified as parent-scoped (it
    /// writes against the caller's session id, so a subagent's call would land
    /// on the parent) or as one of the tools that are safe from a sidechain.
    /// A new tool added to CONTROL_TOOL_NAMES fails here until someone decides.
    #[test]
    fn parent_scoped_control_tools_are_classified() {
        const SESSION_AGNOSTIC: [&str; 10] = [
            // `fleet__spawn` reads the caller's id only to inherit model /
            // effort / workspace; it writes nothing against that session, so a
            // subagent calling it starts a *new* session rather than disturbing
            // its parent.
            "fleet__spawn",
            "fleet__wiki",
            "fleet__artifact",
            "fleet__inspect",
            "fleet__control",
            "fleet__notes",
            "fleet__history",
            // Runs commands; only its `wake` flag writes against the session,
            // and that one flag is refused for subagents in mcp_server.
            "fleet__job",
            // Reads the caller's task; only `set` writes it, and that one
            // action is refused for subagents in mcp_server.
            "fleet__task",
            // A lease taken by a subagent is held under the parent's session
            // on purpose: the subagent works the parent's turn, and the lease
            // must outlive the subagent until the parent releases it.
            "fleet__resource",
        ];
        for name in CONTROL_TOOL_NAMES {
            let parent_scoped = parent_scoped_effect(name).is_some();
            let agnostic = SESSION_AGNOSTIC.contains(&name);
            assert!(
                parent_scoped != agnostic,
                "{name} must be in exactly one of PARENT_SCOPED_CONTROL_TOOLS / SESSION_AGNOSTIC"
            );
        }
        assert_eq!(
            parent_scoped_effect("fleet__handoff"),
            Some(PARENT_SCOPED_CONTROL_TOOLS[1].1),
            "handoff must stay parent-scoped: a subagent's handoff replaces the PARENT session"
        );
    }
}
