//! Background-task guard — stops a headless session from ending its turn while
//! it still has background work running.
//!
//! Claude Code's `Stop` hook payload carries a `background_tasks` array (schema
//! v2.1.145+) describing every background shell / monitor / subagent the session
//! started but never collected. In an interactive session that is harmless: the
//! CLI process stays alive across turns, so a finishing task can re-invoke the
//! agent. In a headless `claude -p` run — which is how Fleet spawns every
//! session — it is a dead end. The official headless docs are explicit:
//!
//! > If Claude starts a background Bash task during a `claude -p` run ... that
//! > shell is terminated about five seconds after Claude has returned its final
//! > result and stdin has closed.
//!
//! So an agent that signs off with something like "I have monitors watching —
//! wait for my next report" is promising a report that can never arrive: the
//! shells die seconds later and nothing is left to wake the model. (Observed: a
//! scene-items relay session ended exactly that way, leaving a 0-byte task output
//! file.)
//!
//! The kill-on-exit applies to background **shells and monitors only**. Background
//! subagents and workflows are exempt: "their result is part of the final output,
//! so `claude -p` waits for them to complete" (headless docs), capped by
//! `CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS` (default 10 min; Fleet spawns with `0` =
//! unlimited, see `session_launch`). Isolation experiment 2026-07-13 (CC 2.1.206):
//! a `-p` process stayed alive ~100s past its final text waiting for a 90s
//! background subagent and re-invoked the model with its result, while a running
//! Monitor and a background shell were both killed ~5s after the final result.
//! The guard therefore blocks only on doomed task types.
//!
//! The fix is to refuse the stop. A `Stop` hook that exits 2 with a reason on
//! stderr keeps the turn alive and feeds the reason back to the agent as a new
//! instruction, so the process — and with it the background tasks — stays up
//! until the agent collects the results in the foreground.

use serde::{Deserialize, Serialize};

/// A background task still tracked by the session when the turn ended.
///
/// Mirrors the `background_tasks[]` entries of the `Stop` hook payload. Only
/// `id` is guaranteed; the rest vary by `task_type` (`command` is shell-only,
/// and monitors/MCP tasks carry `server`/`tool` fields we don't need), so every
/// other field tolerates absence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct BackgroundTask {
    pub id: String,
    /// `shell` | `monitor` | `subagent` | `workflow` | `teammate` | ...
    #[serde(rename = "type", default)]
    pub task_type: String,
    /// `running` when the task is still live. Anything else is terminal.
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub description: String,
    /// Shell tasks only — the command line as the agent wrote it.
    #[serde(default)]
    pub command: Option<String>,
}

impl BackgroundTask {
    /// Still live when the turn ended.
    pub fn is_running(&self) -> bool {
        self.status == "running"
    }

    /// Would the headless exit path kill this task ~5s after the final result?
    ///
    /// Subagents and workflows are exempt — `claude -p` waits for them because
    /// their result is part of the final output, and the completion notification
    /// re-invokes the model (docs + isolation experiment, see module docs).
    /// Every other type — `shell`, `monitor`, and anything future/unknown — is
    /// treated as doomed, keeping the guard conservative where unverified.
    pub fn doomed_on_headless_exit(&self) -> bool {
        !matches!(self.task_type.as_str(), "subagent" | "workflow")
    }

    /// One line for the block reason: enough for the agent to recognise which
    /// of its own tasks this is.
    fn summarize(&self) -> String {
        let label = if self.description.is_empty() {
            self.command.as_deref().unwrap_or("(无描述)")
        } else {
            &self.description
        };
        format!("  - [{}] {} (id: {})", self.task_type, label, self.id)
    }
}

/// A cron the session registered (`session_crons[]` of the same payload) — the
/// array Claude Code fills from `CronCreate`, `ScheduleWakeup` and `/loop`.
///
/// These are **session-scoped in-process timers**, not durable jobs: Claude
/// Code's own field description calls them "cron tasks ... that will wake *this
/// session* later", `CronCreate` answers with "Session-only (not written to
/// disk, dies when Claude exits)", its `durable` parameter is documented as
/// "Has no effect — durable persistence is not available", and the tool's docs
/// note jobs "only fire while the REPL is idle".
///
/// A headless `claude -p` run has no REPL and exits the moment the turn ends, so
/// every one of these fires into a dead process. The agent is told the job is
/// scheduled and it silently never runs — which is why the guard blocks on them
/// (see [`block_reason`]) rather than merely displaying them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionCron {
    pub id: String,
    #[serde(default)]
    pub schedule: String,
    #[serde(default)]
    pub recurring: bool,
    #[serde(default)]
    pub prompt: String,
}

impl SessionCron {
    /// One line for the block reason: the schedule plus the prompt, so the agent
    /// recognises which of its own `/loop`s is about to evaporate.
    fn summarize(&self) -> String {
        let kind = if self.recurring {
            "循环"
        } else {
            "一次性"
        };
        format!(
            "  - [{kind} {}] {} (id: {})",
            self.schedule, self.prompt, self.id
        )
    }
}

/// The subset of the `Stop` hook payload the guard needs.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct StopPayload {
    #[serde(default)]
    pub session_id: String,
    /// True when this Stop is *already* the continuation of a blocked stop —
    /// Claude Code sets it so hooks can avoid blocking forever. We honour it:
    /// having told the agent once, we let it decide.
    #[serde(default)]
    pub stop_hook_active: bool,
    #[serde(default)]
    pub background_tasks: Vec<BackgroundTask>,
    #[serde(default)]
    pub session_crons: Vec<SessionCron>,
    /// Session cwd as Claude Code reports it for this firing — authoritative
    /// over the hook process's own cwd. Consumed by [`crate::plan_gate`] to
    /// locate the workspace's TASKS.md. Empty when absent from the payload.
    #[serde(default)]
    pub cwd: String,
}

/// Parse the JSON the Stop hook receives on stdin. Returns `None` for anything
/// unparseable — a hook must never fail the session over a payload it can't read.
pub fn parse_stop_payload(stdin_json: &str) -> Option<StopPayload> {
    serde_json::from_str(stdin_json).ok()
}

/// The tasks that would be killed if this turn were allowed to end.
pub fn running_tasks(payload: &StopPayload) -> Vec<&BackgroundTask> {
    payload
        .background_tasks
        .iter()
        .filter(|t| t.is_running())
        .collect()
}

/// Is a background subagent/workflow still running — one whose completion
/// will re-invoke the model? Ending the turn is then the correct way to wait
/// for it: Claude Code has no tool that blocks on a background subagent, and
/// `claude -p` stays alive until it finishes (see module docs). The plan gate
/// treats this as a legitimate exit.
pub fn awaits_waited_task(payload: &StopPayload) -> bool {
    running_tasks(payload)
        .iter()
        .any(|t| !t.doomed_on_headless_exit())
}

/// Should this Stop be refused, and what should the agent be told?
///
/// `is_headless` gates the whole guard: only a `claude -p` process kills its
/// background shells on exit. An interactive session (VS Code, terminal REPL)
/// keeps them running across turns and *does* get re-invoked when they finish,
/// so blocking there would be a pointless interruption.
///
/// Returns `None` when the turn may end normally.
pub fn block_reason(payload: &StopPayload, is_headless: bool) -> Option<String> {
    if !is_headless {
        return None;
    }
    // Already blocked once — the agent has been told. Blocking again would fight
    // the agent's own judgement (and Claude Code force-stops after 8 rounds).
    if payload.stop_hook_active {
        return None;
    }

    // Only the doomed types block: a running subagent/workflow is waited on by
    // the `-p` exit path and will re-invoke the model when it completes, so the
    // promised "I'll report later" actually happens — interrupting there is a false alarm.
    //
    // A running subagent/workflow also keeps every shell alive: `-p` cannot exit
    // while it waits, and the completion re-invokes the model, whose next Stop is
    // judged afresh. That matters because shells a *subagent* starts appear in
    // the parent's `background_tasks` with no owner field — on 2026-10-01 session
    // 704c0f82 was blocked over two shells its PARITY subagent had started, and
    // the "wait in the foreground" advice sent it into a `sleep 10` polling loop.
    let any_waited = awaits_waited_task(payload);
    let running: Vec<&BackgroundTask> = if any_waited {
        Vec::new()
    } else {
        running_tasks(payload)
            .into_iter()
            .filter(|t| t.doomed_on_headless_exit())
            .collect()
    };
    let crons = &payload.session_crons;
    if running.is_empty() && crons.is_empty() {
        return None;
    }

    let mut out = String::from(
        "⚠️ Fleet 后台任务守卫：本会话是 headless (`claude -p`) 进程——\
         turn 结束后进程会**一直挂着等后台任务跑完**（Fleet 取消了等待上限），\
         这期间会话一直显示运行中、占着这个会话；任务永不结束，会话就永远挂起。\n\n",
    );

    if !running.is_empty() {
        let listing = running
            .iter()
            .map(|t| t.summarize())
            .collect::<Vec<_>>()
            .join("\n");
        out.push_str(&format!(
            "你还有 {n} 个后台任务在运行：\n\n{listing}\n\n\
             别把「等它们」留给回合之外：要么当场拿到结果，要么交给 Fleet 的等待机制。\n\n\
             请四选一：\n\
             1. **前台等待**：直接用不带 `run_in_background` 的 Bash 跑等待循环（或 BashOutput 轮询到任务结束），\
             把结果拿到手再收尾——进程活着，任务才活着。\n\
             2. **条件观察（推荐用于等外部事件完成）**：如果这个后台任务只是在等某件事完成\
             （CI 跑完、build 出产物、deploy 上线、文件出现），别自己前台死等——用 \
             `fleet watch create --until '<shell 命令，完成时 exit 0>' --capture '<产出要汇报的文本>' --note '在等什么'`。\
             注册后可以**正常结束这个 turn**：Fleet 在后台轮询到条件满足时，会自动 `claude --resume` 拉起本会话，\
             把结果喂给你的下一个 turn。`fleet watch stop <id>` 取消。这正是 `Monitor` 在 headless 会话里做不到的事。\n\
             3. **交棒**：如果不是等某个可判定的条件、而是要继续做一长段活，用 `fleet handoff --note \"...\"` 注册接力，让后继会话接手。\n\
             4. **放弃**：如果这些任务已经不重要，用 KillShell 显式终止它们，然后正常结束。\n\n",
            n = running.len(),
            listing = listing,
        ));
    }

    if !crons.is_empty() {
        let listing = crons
            .iter()
            .map(|c| c.summarize())
            .collect::<Vec<_>>()
            .join("\n");
        out.push_str(&format!(
            "你注册了 {n} 个 cron / wakeup（CronCreate、ScheduleWakeup 或 `/loop`）：\n\n{listing}\n\n\
             **这些在 headless 会话里根本不会触发。** Claude Code 的 cron 是进程内定时器：\
             `CronCreate` 自己就写着「Session-only (not written to disk, dies when Claude exits)」，\
             `durable` 参数「Has no effect」，而且任务「only fire while the REPL is idle」——\
             headless 没有 REPL。工具骗你说排上了，实际上你一收尾它就随进程一起消失，不会有任何报错。\n\n\
             要真正的跨 turn 定时/循环，用 Fleet 的机制：\n\
             - **循环**：`fleet loop create --interval <5m|1h> --prompt \"...\" --title \"<几个字说清这是干什么的>\"`——\
             Fleet 会在到点时拉起一个新会话执行该 prompt，进程退出也不影响。`fleet loop stop <id>` 停止。\n\
             - **条件观察**（如果你注册 wakeup 只是想「过一会回来看 X 好没好」）：\
             `fleet watch create --until '<完成时 exit 0 的命令>' --capture '<要汇报的文本>'`——\
             Fleet 轮询到条件满足就 `claude --resume` 拉起本会话，比定时轮询更省。`fleet watch stop <id>` 停止。\n\
             - **一次性接力**：`fleet handoff --note \"...\"`，在本轮结束时立刻交棒给后继会话。\n\n\
             请先用 `CronDelete` 删掉上面这些无效的 cron，再改用上述机制；如果这个循环其实不需要，删掉即可正常结束。\n",
            n = crons.len(),
            listing = listing,
        ));
    }

    Some(out.trim_end().to_string())
}

// ── UserPromptSubmit: real prompt vs. harness-injected notification ──────────
//
// The same background tasks this guard exists for come back through the *other*
// end of the turn as well: when a background shell, a Monitor or a subagent
// finishes, Claude Code queues a `<task-notification>` envelope and injects it
// as a prompt — which fires the `UserPromptSubmit` hook exactly as a typed
// prompt does. `fleet session resume` reads that firing as "the boss took the
// session back over" and cancels a registered handoff, so a session that
// registered a relay while holding a background task silently loses its
// successor. Observed 2026-09-14 on session 55254694 (chain 6293e559, hop 75):
// registered at 10:48:10, two notifications absorbed mid-turn at 11:08:31 (the
// turn-start stamp this hook writes proves the firing), Stop at 11:08:35 with
// `handoff_fired: false`, and hop 76 never spawned.

/// The subset of the `UserPromptSubmit` hook payload we need.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct UserPromptPayload {
    #[serde(default)]
    pub session_id: String,
    /// The prompt text as submitted — typed by the user, or injected by the
    /// harness (see [`is_harness_injected_prompt`]).
    #[serde(default)]
    pub prompt: String,
}

/// Parse the JSON the `UserPromptSubmit` hook receives on stdin. `None` for
/// anything unparseable — a hook must never fail the session over a payload it
/// cannot read.
pub fn parse_user_prompt_payload(stdin_json: &str) -> Option<UserPromptPayload> {
    serde_json::from_str(stdin_json).ok()
}

/// True when this prompt was injected by the harness rather than submitted by
/// the user: the `<task-notification>` envelope Claude Code queues when a
/// background shell / Monitor / subagent finishes, or a prompt made only of
/// Fleet's own agent frames ([`crate::live_inject::frame_as_agent`]) — a watch
/// firing, a schedule, another session's message. A watch that fires right
/// after the session registered a handoff is absorbed into the same turn and
/// fires this hook; treating it as the user taking over silently dropped the
/// relay (chain 69ea6ccd, twice on 2026-11-25).
///
/// Deliberately narrow. Anything this returns `false` for keeps the old
/// take-over semantics (a pending handoff is dropped), so a misread here can
/// only fail in the safe direction — an extra cancel, never a surprise relay.
/// A prompt that mixes frames with the user's own words is still the user's.
pub fn is_harness_injected_prompt(prompt: &str) -> bool {
    if prompt.trim_start().starts_with("<task-notification>") {
        return true;
    }
    matches!(
        crate::live_inject::strip_agent_frames(prompt.trim()),
        Some((_, true))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real payload Fleet recorded when the scene-items relay session ended
    /// its turn with two `until ... sleep` pollers still running. Trimmed to the
    /// fields the guard reads.
    const REAL_STOP_PAYLOAD: &str = r#"{
        "session_id": "8a5cdb1a-e47f-476d-98ea-201ca4c83d88",
        "hook_event_name": "Stop",
        "stop_hook_active": false,
        "background_tasks": [
            {"id":"bqkeuowy9","type":"shell","status":"running",
             "description":"Wait for prod to serve new GIT_SHA",
             "command":"TARGET=$(git rev-parse main); until muveectl ... ; do sleep 30; done"},
            {"id":"bls1nwdl2","type":"shell","status":"running",
             "description":"Wait for today's deploy event on muvee",
             "command":"until muveectl projects events ... ; do sleep 60; done"}
        ],
        "session_crons": []
    }"#;

    #[test]
    fn parses_the_real_stop_payload() {
        let p = parse_stop_payload(REAL_STOP_PAYLOAD).expect("should parse");
        assert_eq!(p.session_id, "8a5cdb1a-e47f-476d-98ea-201ca4c83d88");
        assert!(!p.stop_hook_active);
        assert_eq!(p.background_tasks.len(), 2);
        assert_eq!(p.background_tasks[0].task_type, "shell");
        assert_eq!(p.background_tasks[0].id, "bqkeuowy9");
        assert!(p.background_tasks[0].is_running());
        assert!(p.session_crons.is_empty());
    }

    #[test]
    fn blocks_a_headless_stop_with_running_tasks() {
        let p = parse_stop_payload(REAL_STOP_PAYLOAD).unwrap();
        let reason = block_reason(&p, true).expect("must block");
        // Names both tasks so the agent can tell which of its own work is at risk.
        assert!(reason.contains("Wait for prod to serve new GIT_SHA"));
        assert!(reason.contains("Wait for today's deploy event on muvee"));
        assert!(reason.contains("2 个后台任务"));
        // Offers the three ways out.
        assert!(reason.contains("前台等待"));
        assert!(reason.contains("fleet handoff"));
        assert!(reason.contains("KillShell"));
    }

    #[test]
    fn never_blocks_an_interactive_session() {
        // Interactive CLIs keep background shells alive across turns and *do*
        // get re-invoked when one finishes — blocking would be a false alarm.
        let p = parse_stop_payload(REAL_STOP_PAYLOAD).unwrap();
        assert_eq!(block_reason(&p, false), None);
    }

    #[test]
    fn never_blocks_twice_in_a_row() {
        let mut p = parse_stop_payload(REAL_STOP_PAYLOAD).unwrap();
        p.stop_hook_active = true;
        assert_eq!(block_reason(&p, true), None);
    }

    #[test]
    fn does_not_block_when_tasks_already_finished() {
        let json = r#"{
            "session_id": "s1",
            "background_tasks": [
                {"id":"a","type":"shell","status":"completed","description":"build"},
                {"id":"b","type":"monitor","status":"failed","description":"watch"}
            ]
        }"#;
        let p = parse_stop_payload(json).unwrap();
        assert!(running_tasks(&p).is_empty());
        assert_eq!(block_reason(&p, true), None);
    }

    #[test]
    fn does_not_block_a_clean_stop() {
        let p = parse_stop_payload(r#"{"session_id":"s1","background_tasks":[]}"#).unwrap();
        assert_eq!(block_reason(&p, true), None);
    }

    #[test]
    fn blocks_on_a_running_monitor_too() {
        // `Monitor` registers as type=monitor and has no `command` field — the
        // guard must still name it rather than panicking on the missing key.
        let json = r#"{
            "session_id": "s1",
            "background_tasks": [
                {"id":"m1","type":"monitor","status":"running","description":"GHA build result"}
            ]
        }"#;
        let p = parse_stop_payload(json).unwrap();
        let reason = block_reason(&p, true).expect("must block");
        assert!(reason.contains("GHA build result"));
        assert!(reason.contains("[monitor]"));
    }

    /// Verified by isolation experiment (2026-07-13, CC 2.1.206): a `claude -p`
    /// run that ended its turn with a 90s background subagent still running
    /// stayed alive ~100s past its final text, got re-invoked by the completion
    /// notification, and delivered the promised report. The headless docs agree:
    /// background subagents and workflows are exempt from the 5s grace — "their
    /// result is part of the final output, so `claude -p` waits for them to
    /// complete". Blocking on them is a false alarm.
    #[test]
    fn does_not_block_on_running_subagents_or_workflows() {
        let json = r#"{
            "session_id": "s1",
            "background_tasks": [
                {"id":"a1","type":"subagent","status":"running","description":"查移动端任务计数逻辑"},
                {"id":"w1","type":"workflow","status":"running","description":"review sweep"}
            ]
        }"#;
        let p = parse_stop_payload(json).unwrap();
        assert_eq!(block_reason(&p, true), None);
    }

    /// The plan gate's exit: only a *running* subagent/workflow counts. A lone
    /// shell does not (it dies with the turn), nor does a finished subagent.
    #[test]
    fn awaits_waited_task_only_for_running_subagents_or_workflows() {
        let with = |tasks: &str| {
            parse_stop_payload(&format!(
                r#"{{"session_id":"s1","background_tasks":[{tasks}]}}"#
            ))
            .unwrap()
        };
        assert!(awaits_waited_task(&with(
            r#"{"id":"a1","type":"subagent","status":"running"}"#
        )));
        assert!(awaits_waited_task(&with(
            r#"{"id":"w1","type":"workflow","status":"running"}"#
        )));
        assert!(!awaits_waited_task(&with(
            r#"{"id":"a1","type":"subagent","status":"completed"}"#
        )));
        assert!(!awaits_waited_task(&with(
            r#"{"id":"b1","type":"shell","status":"running"}"#
        )));
        assert!(!awaits_waited_task(&with("")));
    }

    /// Real payload (session 704c0f82, 2026-10-01, trimmed): both shells were
    /// started by the running PARITY subagent, yet they are listed flat in the
    /// parent's `background_tasks`. `-p` stays alive waiting on the subagent, so
    /// the shells are not doomed — blocking here pushed the parent into a
    /// foreground polling loop.
    #[test]
    fn running_subagent_keeps_shells_alive_so_no_block() {
        let json = r#"{
            "session_id": "704c0f82-2181-4c87-8444-652e7231901a",
            "stop_hook_active": false,
            "background_tasks": [
                {"id":"abfe39259398ebd97","type":"subagent","status":"running",
                 "description":"PARITY 三种出身平衡","agent_type":"general-purpose"},
                {"id":"bemih62fi","type":"shell","status":"running",
                 "description":"Run original-code baseline at scale",
                 "command":"./multi_orig.sh spec_orig.txt > orig_out.txt 2>&1; echo done"},
                {"id":"by10shx6e","type":"shell","status":"running",
                 "description":"Wait for original baseline and summarize",
                 "command":"until grep -q done bemih62fi.output; do sleep 10; done"}
            ],
            "session_crons": []
        }"#;
        let p = parse_stop_payload(json).unwrap();
        assert_eq!(block_reason(&p, true), None);
    }

    /// Once the subagent has finished, a still-running shell is doomed again.
    #[test]
    fn finished_subagent_does_not_shield_a_running_shell() {
        let json = r#"{
            "session_id": "s1",
            "background_tasks": [
                {"id":"sh1","type":"shell","status":"running","description":"tail deploy log"},
                {"id":"a1","type":"subagent","status":"completed","description":"audit desktop counters"}
            ]
        }"#;
        let p = parse_stop_payload(json).unwrap();
        let reason = block_reason(&p, true).expect("shell must still block");
        assert!(reason.contains("tail deploy log"), "{reason}");
        assert!(reason.contains("1 个后台任务"), "{reason}");
        assert!(!reason.contains("audit desktop counters"), "{reason}");
    }

    /// A running subagent does not rescue a session cron: crons only fire in an
    /// idle REPL, which headless never has.
    #[test]
    fn running_subagent_does_not_shield_a_cron() {
        let json = r#"{
            "session_id": "s1",
            "background_tasks": [
                {"id":"a1","type":"subagent","status":"running","description":"x"}
            ],
            "session_crons": [
                {"id":"c1","schedule":"*/5 * * * *","recurring":true,"prompt":"re-check"}
            ]
        }"#;
        let p = parse_stop_payload(json).unwrap();
        let reason = block_reason(&p, true).expect("cron must still block");
        assert!(reason.contains("re-check"), "{reason}");
    }

    #[test]
    fn tolerates_payloads_without_the_new_fields() {
        // Older CLIs (< v2.1.145) send no background_tasks at all. Must not block,
        // must not fail.
        let p = parse_stop_payload(r#"{"session_id":"s1","hook_event_name":"Stop"}"#).unwrap();
        assert!(p.background_tasks.is_empty());
        assert_eq!(block_reason(&p, true), None);
    }

    #[test]
    fn unparseable_stdin_yields_none() {
        assert!(parse_stop_payload("").is_none());
        assert!(parse_stop_payload("not json").is_none());
    }

    #[test]
    fn parses_session_crons_for_the_card() {
        let json = r#"{
            "session_id": "s1",
            "background_tasks": [],
            "session_crons": [
                {"id":"c1","schedule":"0 9 * * 1-5","recurring":true,"prompt":"daily report"}
            ]
        }"#;
        let p = parse_stop_payload(json).unwrap();
        assert_eq!(p.session_crons.len(), 1);
        assert_eq!(p.session_crons[0].schedule, "0 9 * * 1-5");
        assert!(p.session_crons[0].recurring);
    }

    /// A cron does NOT spawn a fresh session — it wakes *this* one, and a headless
    /// `-p` process is gone by the time it would fire. Claude Code's own text is
    /// unambiguous: CronCreate returns "Session-only (not written to disk, dies
    /// when Claude exits)", its `durable` param is documented as "Has no effect",
    /// and jobs "only fire while the REPL is idle" — headless has no REPL. So the
    /// agent gets told the job is scheduled and it silently never runs.
    ///
    /// Verified by isolation experiment: a `claude -p` run that called
    /// ScheduleWakeup(60s) reported "Next wakeup scheduled ... in 64s" and then
    /// exited after 19s; the wake-up never fired.
    #[test]
    fn blocks_a_headless_stop_with_a_pending_cron() {
        let json = r#"{
            "session_id": "s1",
            "background_tasks": [],
            "session_crons": [
                {"id":"c1","schedule":"*/5 * * * *","recurring":true,"prompt":"check the deploy"}
            ]
        }"#;
        let p = parse_stop_payload(json).unwrap();
        let reason = block_reason(&p, true).expect("must block: the cron can never fire");
        // Names the job so the agent recognises its own /loop.
        assert!(reason.contains("check the deploy"), "{reason}");
        assert!(reason.contains("*/5 * * * *"), "{reason}");
        // Points at the mechanism that actually survives a turn boundary.
        assert!(reason.contains("fleet loop"), "{reason}");
    }

    /// An interactive REPL *does* honour its crons — blocking there would be a
    /// false alarm, exactly as with background tasks.
    #[test]
    fn never_blocks_an_interactive_stop_with_a_pending_cron() {
        let json = r#"{
            "session_id": "s1",
            "session_crons": [
                {"id":"c1","schedule":"*/5 * * * *","recurring":true,"prompt":"poll"}
            ]
        }"#;
        let p = parse_stop_payload(json).unwrap();
        assert_eq!(block_reason(&p, false), None);
    }

    /// Both kinds of doomed work at once: the reason must name each, not just the
    /// first category it happens to check.
    #[test]
    fn blocks_and_reports_tasks_and_crons_together() {
        let json = r#"{
            "session_id": "s1",
            "background_tasks": [
                {"id":"m1","type":"monitor","status":"running","description":"watch CI"}
            ],
            "session_crons": [
                {"id":"c1","schedule":"*/5 * * * *","recurring":true,"prompt":"re-check"}
            ]
        }"#;
        let p = parse_stop_payload(json).unwrap();
        let reason = block_reason(&p, true).expect("must block");
        assert!(reason.contains("watch CI"), "{reason}");
        assert!(reason.contains("re-check"), "{reason}");
    }

    /// Verbatim envelope observed on 2026-09-14 (CC 2.1.263) when a background
    /// Bash finished mid-turn — the shape that must NOT read as a take-over.
    const REAL_TASK_NOTIFICATION: &str = "<task-notification>\n<task-id>b8jw97lkm</task-id>\n\
         <tool-use-id>toolu_017jDnvnNEdCBeXufrMUPn3A</tool-use-id>\n\
         <status>completed</status>\n\
         <summary>Background command \"起一个短后台任务以触发完成通知\" completed (exit code 0)</summary>\n\
         </task-notification>";

    #[test]
    fn task_notification_reads_as_harness_injected() {
        assert!(is_harness_injected_prompt(REAL_TASK_NOTIFICATION));
        // Monitor events ride the same envelope.
        assert!(is_harness_injected_prompt(
            "<task-notification>\n<summary>Monitor event: \"run 2 milestones\"</summary>\n</task-notification>"
        ));
        // Leading whitespace must not defeat it.
        assert!(is_harness_injected_prompt(
            "\n  <task-notification></task-notification>"
        ));
    }

    #[test]
    fn fleet_agent_frame_reads_as_harness_injected() {
        use crate::live_inject::frame_as_agent;
        let watch = frame_as_agent("你注册的 Fleet watch `c8df917a` 触发了——等待的 1 个会话都已完成。");
        assert!(is_harness_injected_prompt(&watch));
        // Several queued frames drained into one prompt are still all Fleet's.
        let two = format!("{watch}\n\n{}", frame_as_agent("schedule fired"));
        assert!(is_harness_injected_prompt(&two));
        // The user's own words next to a frame make it the user's turn.
        assert!(!is_harness_injected_prompt(&format!("先别交接\n\n{watch}")));
        // Only the head line, with no closing tail, is a typed prompt.
        assert!(!is_harness_injected_prompt(&format!(
            "{}hi",
            crate::live_inject::AGENT_FRAME_HEAD
        )));
    }

    #[test]
    fn a_typed_prompt_is_not_harness_injected() {
        assert!(!is_harness_injected_prompt("继续下一个 P-task"));
        assert!(!is_harness_injected_prompt(""));
        // Merely *mentioning* the envelope is a real prompt — the boss asking
        // about this very bug must still count as a take-over.
        assert!(!is_harness_injected_prompt(
            "为什么 <task-notification> 会取消接力？"
        ));
    }

    #[test]
    fn parses_the_prompt_out_of_a_user_prompt_payload() {
        let json = serde_json::json!({
            "session_id": "s1",
            "hook_event_name": "UserPromptSubmit",
            "prompt": REAL_TASK_NOTIFICATION,
        })
        .to_string();
        let p = parse_user_prompt_payload(&json).expect("parses");
        assert_eq!(p.session_id, "s1");
        assert!(is_harness_injected_prompt(&p.prompt));
        // Unparseable stdin must not panic or half-parse.
        assert!(parse_user_prompt_payload("not json").is_none());
        // A payload without `prompt` degrades to "typed", i.e. the old behaviour.
        let p = parse_user_prompt_payload(r#"{"session_id":"s1"}"#).expect("parses");
        assert!(!is_harness_injected_prompt(&p.prompt));
    }
}
