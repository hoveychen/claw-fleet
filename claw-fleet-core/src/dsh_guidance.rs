//! dsh guidance injection — composes Fleet's per-concept guidance blocks into
//! the user-global `$DSH_HOME/AGENTS.md` (default `~/.dsh/AGENTS.md`) so
//! Fleet-driven dsh sessions see the same discipline Claude and Codex sessions
//! get.
//!
//! # Why this file exists (and why it is not a parameter on [`crate::codex_guidance`])
//!
//! Two of the four concepts need *different content* on dsh, not a different
//! label:
//!
//! * **Interaction mode.** dsh has no Fleet MCP server wired in, so there is no
//!   `fleet__ask` — the codex block's ~30 lines about deferred MCP tools and
//!   exec-cell `wait` are actively wrong here. dsh instead ships a native
//!   `ask_user_question` tool (`@deepseek-ai/dsh-tool-ask-user`, present in the
//!   `standard` preset Fleet creates sessions under), whose
//!   `question/requested` frames [`crate::dsh_decisions`] already bridges to
//!   Fleet's elicitation cards.
//! * **Model cheat-sheet.** dsh addresses a model as `provider/model` from
//!   whatever the user configured, so the codex gpt-5.6 price table has no dsh
//!   analogue; what a dsh session actually needs is how to name a model when it
//!   spawns Fleet work.
//!
//! Parameterising one renderer would just stuff two incompatible prose bodies
//! into one `format!`. So this mirrors codex_guidance's *structure* (sentinels /
//! `wrap` / `compose` / `strip_all_fleet_blocks` / `reconcile_*` / `is_*`) and
//! rewrites the prose, exactly as codex_guidance itself did rather than reusing
//! the Claude renderers.
//!
//! # The injection point (verified live)
//!
//! `@deepseek-ai/dsh-agent-instructions` loads `$DSH_HOME/AGENTS.md` as the
//! user-global instruction file (its README: "The user-global file is always
//! `$DSH_HOME/AGENTS.md` with no local overlay"; `$DSH_HOME` defaults to
//! `~/.dsh`). Measured against a real `dsh web` with `DSH_HOME` pointed at a
//! temp dir: a sentinel written to that file came back in `session.history` as
//! a durable `user/message` carrying
//! `source = {kind: "agent-instructions", form: "instructions", baseline: true,
//! …, changes: [{action: "set", scope: "user-global\0AGENTS.md", …}]}`, framed
//! in `<system-reminder>`, ordered immediately after the claimed prompt — i.e.
//! it enters step 1 with the prompt and reaches the first request.
//!
//! Two consequences shape what we write here:
//!
//! * **No `@import`.** dsh does not interpret `@path` (README Known
//!   Limitations), so every concept lives inline in one file, like codex.
//! * **The user-global file is dropped FIRST under budget pressure.** The
//!   plugin "preserves the most specific instruction files first … drops whole
//!   broader files before truncating the most-specific file". `standard`
//!   configures `maxBytes: 65536`, double codex's ceiling, but the budget is
//!   shared with every project `AGENTS.md`/`CLAUDE.md` on the path — so being
//!   compact is not about fitting, it is about not being the first thing
//!   evicted in a repo with large project instructions.

use std::fs;
use std::path::PathBuf;

// Per-concept sentinels. Distinct from the codex ones so a machine running both
// harnesses keeps two independent files.
const PRD_BEGIN: &str = "<!-- fleet:dsh-prd:begin -->";
const PRD_END: &str = "<!-- fleet:dsh-prd:end -->";
const INTERACTION_BEGIN: &str = "<!-- fleet:dsh-interaction:begin -->";
const INTERACTION_END: &str = "<!-- fleet:dsh-interaction:end -->";
const WIKI_BEGIN: &str = "<!-- fleet:dsh-wiki:begin -->";
const WIKI_END: &str = "<!-- fleet:dsh-wiki:end -->";
const MODEL_BEGIN: &str = "<!-- fleet:dsh-model:begin -->";
const MODEL_END: &str = "<!-- fleet:dsh-model:end -->";
const LESSONS_BEGIN: &str = "<!-- fleet:dsh-lessons:begin -->";
const LESSONS_END: &str = "<!-- fleet:dsh-lessons:end -->";

/// All Fleet-managed marker pairs, used to strip the file down to user content
/// before recomposing. Extend this when adding a new per-concept block.
const FLEET_MARKERS: &[(&str, &str)] = &[
    (PRD_BEGIN, PRD_END),
    (INTERACTION_BEGIN, INTERACTION_END),
    (WIKI_BEGIN, WIKI_END),
    (MODEL_BEGIN, MODEL_END),
    (LESSONS_BEGIN, LESSONS_END),
];

/// Resolve dsh's home dir (`$DSH_HOME` or `~/.dsh`).
///
/// Delegates to the canonical resolver so this module, [`crate::skills`], and
/// anything else touching dsh's home cannot drift apart — the plugin resolves
/// the same pair, and writing anywhere else would silently inject nothing.
fn dsh_home() -> Option<PathBuf> {
    crate::session::get_dsh_dir()
}

fn agents_md_path() -> Option<PathBuf> {
    dsh_home().map(|d| d.join("AGENTS.md"))
}

/// Localized "write the paired artifacts in language X" lines, split per concept
/// so each standalone block carries only the sentence relevant to it.
fn language_lines(locale: &str) -> (&'static str, &'static str) {
    match locale {
        "zh" => (
            "本规则配套的 TASKS.md 用中文书写。",
            "决策卡的 question 与 option 文案、以及回合中途的进度叙述，都用中文书写。",
        ),
        "ja" => (
            "本ルールに対応する TASKS.md は日本語で書いてください。",
            "意思決定カードの question と option、そしてターン途中の進捗の語りも日本語で書いてください。",
        ),
        "ko" => (
            "이 규칙과 짝을 이루는 TASKS.md는 한국어로 작성하세요.",
            "결정 카드의 question과 option은 물론, 턴 중간의 진행 서술도 한국어로 작성하세요.",
        ),
        _ => (
            "Write the paired TASKS.md in English.",
            "Write decision-card question and option text — and your mid-turn progress narration — in English.",
        ),
    }
}

fn title_or_default(user_title: &str, locale: &str) -> String {
    if user_title.is_empty() {
        if locale == "zh" {
            "老板".to_string()
        } else {
            "Boss".to_string()
        }
    } else {
        user_title.to_string()
    }
}

/// Compact dsh **PRD discipline** block body (no sentinel markers).
///
/// Same rules as [`crate::codex_guidance::render_codex_prd_block`], with two dsh
/// substitutions: the `fleet__*` MCP paragraph becomes the `fleet` CLI (dsh has
/// no Fleet MCP), and Rule 2 states the attribution caveat that follows from dsh
/// running every session inside one shared server process.
pub fn render_dsh_prd_block(user_title: &str, locale: &str) -> String {
    let title = title_or_default(user_title, locale);
    let (prd_lang, _) = language_lines(locale);

    format!(
        "# Fleet PRD Discipline for dsh (managed by Claw Fleet — do not edit this block)\n\
\n\
These rules govern how dsh sessions that Claw Fleet launched run multi-step \
plans and touch production code — the same discipline Fleet gives its Claude \
and Codex sessions. {prd_lang} Address the user as \"{title}\" throughout.\n\
\n\
A **multi-step plan** = any task you split into 2+ sequential subtasks \
(P1, P2, ..., Pn). The rules below hold from the moment you start such a plan \
until it is fully done. Rule 3 (worktree) is **global** — it applies to any \
change touching production code, even a single-step one.\n\
\n\
## Rule 1 — Commit discipline\n\
\n\
\"Commit\" here means commits on the **main / default branch**. Commits on a \
worktree feature branch (`prd/<task-id>`) are governed by Rule 3 and are \
always allowed — they are NOT Rule 1 violations.\n\
\n\
- **Do NOT proactively propose or run `git commit` on main** mid-plan — not \
after P1, not at any \"natural checkpoint\". The plan is the unit of work.\n\
- **You MAY commit on main only when:** (1) {title} explicitly asks this \
turn, OR (2) you just finished the **last** P-task (all TASKS.md boxes \
checked) AND surfaced completion to {title}. Under Rule 3 that final commit \
takes the form of `git merge --no-ff` from the worktree branch.\n\
- **`git push` is always gated** — never push without {title}'s explicit \
approval in the current turn.\n\
- **Why:** {title} got tired of \"shall I commit?\" interruptions every few \
minutes during long plans, and the green hash makes agents forget remaining \
work. Treat the whole plan as one unit.\n\
\n\
## Rule 2 — TASKS.md as the durable macro plan\n\
\n\
Context compaction flattens conversation history; the macro plan (\"P3..P10 \
still pending\") must live on disk so it survives. Fleet prepends the \
workspace's active TASKS.md plans to the prompt of **every** turn it drives, \
so you always see the current plan state — but you must keep that file up to \
date.\n\
\n\
- When you decompose a task into 2+ subtasks, write it to \
`<workspace_root>/TASKS.md` BEFORE starting P1.\n\
- Update plans with the **`fleet plan`** subcommands from your shell, not by \
hand-editing markdown. **dsh has no Fleet MCP tools** — there is no \
`fleet__plan` here, so the CLI is the only path (unlike Claude and Codex \
sessions, whose guidance points at MCP first):\n\
  - `fleet plan create <id> --title \"...\" [--parent <id> | --root \
--root-reason \"...\"]` — add a new plan block. **A plan you author while \
executing another plan defaults to being that plan's child** — no flag \
required, and Fleet walks you on through the tree when the child completes. Both \
flags only override that default: `--parent <id>` attaches it elsewhere; \
`--root` starts a separate top-level tree and, while you are on a plan, **is \
refused without** `--root-reason \"<why this work does not belong under the \
current plan>\"`. With no plan in flight, a root is the default anyway and \
neither flag is needed.\n\
  - `fleet plan check <id> <P>` / `uncheck <id> <P>` — tick / untick a task.\n\
  - `fleet plan resume <id> [P]` — take over an existing plan you did not \
create and were not handed.\n\
  - `fleet plan add <id> <P> --text \"...\"` — append a pending task.\n\
  - `fleet plan snooze <id> --for <8h|3d> --reason \"...\"` / `unsnooze <id>` — \
Fleet wakes a fresh session for a plan with pending tasks that nobody has been \
responsible for in 30 minutes. If the plan is genuinely blocked and a watch \
cannot wait for it, snooze it before you stop and say what it is blocked on.\n\
  - `fleet plan list` / `get <id>` — read.\n\
- **Pass `--session <your session id>` to every `fleet` command that acts on \
\"this session\"** — `plan`, `watch`, `handoff`, `loop`, `schedule`, `notes`. \
Every dsh session shares one `dsh web` process, so Fleet cannot stamp a \
per-session `FLEET_SESSION_ID` in your shell the way it does for Claude and \
Codex; without the flag `fleet plan` records no attribution (your plan/P shows \
blank on the desktop card) and `fleet watch` / `fleet handoff` refuse outright. \
Your id is injected each turn in the \"Your Fleet session id\" section. Never \
hand-edit TASKS.md to work around a missing-session-id warning.\n\
- Each plan lives inside a sentinel pair with a unique kebab-case `id`:\n\
\n\
```markdown\n\
<!-- fleet:prd:begin id=\"auth-refactor\" v=\"2\" -->\n\
\n\
**Plan:** Migrate session middleware to the new auth crate\n\
\n\
- [ ] **P1** — Audit call sites\n\
- [x] **P2** — Swap middleware impl\n\
\n\
<!-- fleet:prd:end id=\"auth-refactor\" -->\n\
```\n\
\n\
- Use `- [ ]` pending / `- [x]` done. **Only edit your own block**; treat \
every other plan's block as another session's in-flight work.\n\
- **Child plans backtrack automatically:** when you `fleet plan check` the \
last box of a plan, Fleet re-points focus to the next \
unfinished plan in tree order (children before parent, siblings in file order) \
and prints the next P — follow it, do NOT stop \
just because the child finished.\n\
\n\
## Rule 3 — Worktree-based workflow (GLOBAL)\n\
\n\
**Any change that touches production code MUST be developed inside an \
isolated git worktree** — whether it's a multi-step plan or a one-line fix. \
The main checkout stays clean throughout.\n\
\n\
```bash\n\
# 1. Open a worktree off current main (task-id = plan id, or a short slug)\n\
git worktree add -b prd/<task-id> .worktrees/<task-id> main\n\
\n\
# 2. Do all the work inside it; commit freely on the branch\n\
cd .worktrees/<task-id>\n\
#   ... edit, test ...\n\
git add -A && git commit -m \"...\"\n\
\n\
# 3. Merge back with --no-ff (this IS the single Rule-1-allowed main commit)\n\
cd <repo-root>\n\
git merge --no-ff prd/<task-id>\n\
\n\
# 4. Clean up — mandatory\n\
git worktree remove .worktrees/<task-id>\n\
git branch -d prd/<task-id>\n\
```\n\
\n\
- Intermediate commits inside the worktree are **encouraged** and do NOT \
violate Rule 1 — they're private progress markers.\n\
- `--no-ff` is mandatory; `--ff-only` and `--squash` are forbidden (main \
must keep per-commit history under one merge commit).\n\
- **Before removing the worktree, rescue untracked / gitignored artifacts.** \
`git merge` only carries committed content; `git worktree remove` then \
deletes the working dir and any never-tracked file is gone for good \
(`.gitignore` means \"not version-controlled\", NOT \"safe to delete\"). Run \
`git status --ignored`; if the worktree holds a generated artifact not \
trivially reproducible from committed code, STOP and ask {title} before \
removing.\n\
- If the merge conflicts or a post-merge test regresses, resolve **in \
place** — do NOT `git reset --hard`, do NOT abandon the worktree, do NOT \
amend the merge commit. Surface it to {title}.\n\
- Do NOT push the branch to a remote. Add `.worktrees/` to `.gitignore` (ask \
{title} first the first time).\n\
- **Exemptions** (Rule 3 off): pure documentation, configuration-only \
changes (CI YAML, dotfiles, `.gitignore`), and urgent hotfixes {title} \
approved landing directly on main.\n\
\n\
## Rule 4 — Execution rhythm\n\
\n\
Carry out a multi-step plan in **one continuous rhythm**. Each non-final \
P-task: (1) dev, (2) test/verify, (3) commit inside the worktree, then \
`fleet plan check <id> <P>` and **immediately continue to the next P-task in \
the same turn**.\n\
\n\
- Do NOT pause to ask \"should I continue with P2?\" or \"want to review \
progress before P4?\" or \"I've done a lot, want me to summarise?\". Those \
proactive progress-report checkpoints are exactly what this rule kills — \
{title} can already see progress via TASKS.md checkboxes and worktree \
commits.\n\
- **The rhythm pauses ONLY for:** (1) a real obstacle to `git merge --no-ff` \
(a conflict, an untracked artifact to rescue, or {title} said \"don't merge \
yet\") — otherwise merge once green and say so in the final report; never \
raise a card just to ask for merge clearance; (2) a genuine direction-of-work fork where {title}'s \
judgement is needed (API A vs B, keep/drop compatibility); (3) a test/verify \
red light that survives ONE repair attempt — then stop, do NOT loop \
fix→retry→fix→retry; (4) a destructive operation (rebase, force-push, branch \
deletion, `git reset --hard`).\n\
\n\
## Rule 5 — Long-context handoff\n\
\n\
When your context is running long mid-plan, do NOT grind until it dies and do \
NOT silently wrap up early. Register a relay from your shell:\n\
\n\
```\n\
fleet handoff --note \"<shift-change briefing>\" [--plan <plan-id>] [--next <P>] --session <your session id>\n\
```\n\
\n\
- `--note` is mandatory: what's done, what's in flight, key files, gotchas, \
the next concrete step. Pass `--plan`/`--next` for a TASKS.md plan so the \
successor is attributed automatically.\n\
- The note is the chain's shared brief, not a one-off message: every baton \
revises the version it opened with into the next one. Keep conclusions aligned \
with the user and known gotchas (drop one only when it no longer holds, and say \
why); rewrite progress and the next step. What you do not carry forward, no \
later baton sees.\n\
- Put long steps' measured timings and bottleneck in the note too (see Rule \
6), so later batons need not re-measure.\n\
- Commit worktree progress first, run the `fleet handoff` command, wait for \
`ok: handoff registered`, then end the turn. **Narrating a handoff in prose \
does nothing** — only the actual command spawns a successor.\n\
\n\
**You need not judge \"running long\" by feel:** Fleet injects `[Fleet] \
上下文已用 …K` at 250K / 500K / 750K prompt tokens. **Treat the first as the \
cue to prepare a handoff** — past ~250K a model blurs (forgets its own \
constraints, redoes work). A relay buys back a clear head; it is not a loss.\n\
\n\
## Rule 6 — Waiting on an external condition (`fleet watch`)\n\
\n\
Handoff continues *work*; `fleet watch` waits for an *event* — a CI run \
finishing, a build producing an artifact, a deploy going live. Do NOT poll for \
it in the foreground or a background job — a Fleet turn ends and the wait is \
lost. Register a watch and end the turn:\n\
\n\
```\n\
fleet watch create --until \"<shell cmd that exits 0 when done>\" --capture \"<shell cmd whose stdout to report>\" --note \"<what you await>\" --session <your session id>\n\
```\n\
\n\
- A detached timer polls the condition; the moment it succeeds Fleet resumes \
THIS session and hands the captured output to your next turn. `fleet watch \
stop <id>` cancels. `--session` is what makes the resume land on dsh: the id \
tells Fleet which harness owns the session, so it inherits this session's \
model / effort / source instead of being resumed as claude.\n\
- Before registering, run the `until` by hand on BOTH branches: in the \
current state it must exit non-zero, and against a real sample where the \
condition already holds (a match in progress, a finished CI run) it must exit \
0. A wrong condition never becomes true and looks exactly like \"not yet\" on \
every poll. Keep the `until` side-effect free — start any recording or \
download yourself before registering and let the `until` assert on its output. \
If you know roughly when it should hold, pass `--expect-by <8h | \"2026-09-23 \
14:30\">`: past that point Fleet wakes you once to check while the watch keeps \
running. A countable wait takes `--progress '<command>'`: its first stdout \
line (`3/8`, `42%`) is shown to the boss as live progress (display only).\n\
- **Waiting on other sessions to finish** (ones you spawned, a sibling, a \
handoff chain) is a watch too: `fleet watch create --sessions <id1>,<id2> \
[--mode all|any] --note \"<what you await>\" --session <your session id>` \
instead of `--until` (`--sessions` = whom you wait on, `--session` = you). Any \
engine; handoff chains are followed, a target parked on a card is not done, \
retried rate limits / 5xx keep it waiting, and a real failure wakes you at once \
with the reason. `fleet watch add/remove <watch-id> <ids…>` changes the set. \
Never poll another session's transcript or `fleet inspect` from a shell loop — \
the boss's follow-ups cannot reach you meanwhile.\n\
- **Something needing exclusive use** (test DB, port, device, e2e env) → \
`fleet job run --need test-db --need board -- <cmd>` (foreground: `fleet \
resource run --need …`), **declaring every resource at once**: Fleet queues it \
machine-wide, starts it when all are granted, releases them when it ends or \
its holder dies; `fleet resource ls` shows holders and waiters. **Never \
hand-roll lock files or ask other sessions by message** — that is how sessions \
deadlock. A nested request for an undeclared resource is refused.\n\
- **Across commands/turns** (dev board, device) → `fleet resource take --need \
board --note … --session <id>` (busy: `queue`, it prints the watch to wait \
with), then `release --session <id>`; take/queue more to add, `--need X` on \
release frees part (a deadlocking add is refused); freed when the session \
ends, kept across handoff.\n\
- Pick the scheduling relay by *need*: **repeat periodically (cron) → \
`fleet loop`** (alias `fleet cron`; durable, a fresh session each interval); \
**fire once later → `fleet schedule`** (`--at`/`--in`); **wait for an event \
then continue → `fleet watch`** (above).\n\
- Both take `--title <a few words>` (always pass one, else the task list shows \
only the prompt's first lines) and an optional `--until <shell cmd>`: a \
**cheap non-LLM gate** run each tick (or once due) that spawns the paid LLM \
session only when it exits 0. Do NOT default to an LLM session every tick.\n\
\n\
### Before a long run: preflight the wall clock\n\
\n\
You do not feel wall-clock time; the boss does. Before anything expected to \
take more than about 15 minutes (training, batch generation, a long script, a \
big build): estimate the duration from a small sample, check utilisation \
(`nvidia-smi`, `top`, `iostat`), and take any obvious parallelism, caching or \
reduced-run win first. If it is not worth it, write one sentence of why in your \
report or handoff note. Weigh it against the whole plan: batons left, repeats, \
whether the boss is waiting.",
        title = title,
        prd_lang = prd_lang,
    )
}

/// Compact dsh **interaction mode** block body (no sentinel markers).
///
/// Targets dsh's native `ask_user_question` tool, which [`crate::dsh_decisions`]
/// bridges onto Fleet's elicitation cards. This is NOT the codex text with a
/// renamed tool: dsh has no Fleet MCP server, so everything the codex block says
/// about deferred MCP tools, `mcp__fleet__fleet__ask`, exec-cell `wait`, and
/// `fleet__set_session_title` is absent here, and the card's field vocabulary is
/// the narrower one `ask_user_question` actually accepts.
pub fn render_dsh_interaction_block(user_title: &str, locale: &str) -> String {
    let title = title_or_default(user_title, locale);
    let (_, ix_lang) = language_lines(locale);

    format!(
        "# Fleet Interaction Mode for dsh (managed by Claw Fleet — do not edit this block)\n\
\n\
{title} wants every wait-for-input moment delivered as a **decision card**, \
not plain text. When you would otherwise end a turn by yielding control back \
to {title} with a plain-text message, call **`ask_user_question`** instead. \
Mid-turn status lines (a one-sentence note before a tool call) stay as text; \
it's the **final surface** of a turn that must be a card. {ix_lang}\n\
\n\
`ask_user_question` is your own built-in tool, always in your tool list — \
there is nothing to discover and no MCP server involved. When Fleet is driving \
this session it intercepts the question and renders it as a Decision Card in \
the desktop app (and on {title}'s phone), then feeds the answer back to you as \
the tool result. When dsh runs outside Fleet the same call falls back to dsh's \
own UI, so the tool is always safe to reach for.\n\
\n\
## Shape\n\
\n\
`ask_user_question` takes a non-empty `questions` array. Per question: a \
stable `id` (echoed back in the answer), the `question` text, an optional \
short `header`, optional `options` (each `{{label, description}}`), and \
`multi_select`. Keep it to 1–4 questions with 2–4 options each — that is what \
the card renders cleanly.\n\
\n\
- **Do NOT add your own \"Other\" / \"let me type\" option.** The card always \
offers a free-text box; whatever {title} types arrives as `custom` on that \
question's answer (`{{id, selected, custom?}}`), overriding `selected` for a \
single-select question.\n\
- Keep `header` short (≤12 characters) — it is a chip label, and Fleet \
truncates a long one.\n\
- Put supporting detail in `description`, not in the option `label`.\n\
\n\
## Tone\n\
\n\
- Address the user as \"{title}\" (never third person). Voice: concise and \
plain-spoken — lead with the point, cut filler, and write so a non-technical \
reader can follow; explain jargon instead of dropping it raw.\n\
- Question text, option labels, and descriptions all in {title}'s language.\n\
\n\
## Speech Summary Divider (required in every `question` field)\n\
\n\
Fleet reads the card aloud. Every `question` value MUST contain exactly one \
line that is only `---`:\n\
- **Before the divider:** ONE crisp plain-prose sentence saying what the card \
reports / asks (≤40 Chinese chars, no markdown). This is spoken first.\n\
- **After the divider:** the full report body (markdown / tables / lists OK) \
followed by the concrete question. The last sentence ending in `？`/`?` is \
spoken second.\n\
\n\
Example `question` value:\n\
```\n\
已定位到超时的根因。\n\
\n\
---\n\
\n\
根因是管道 stdin 让进程阻塞等 EOF，加 `</dev/null` 即秒回。\n\
\n\
接下来要不要我把这个修复接进 spawn 逻辑？\n\
```\n\
\n\
## Mapping your output into a card\n\
\n\
- **Case A — pure report / status (no pending decision):** one question, the \
report as the `question` field. Options = 2–3 guesses at {title}'s likely \
next ask (concrete next actions). Do NOT add a \"任务结束\" / \"done\" option \
yourself — see \"Task terminal state\" below.\n\
- **Case B — report + pending decisions:** pack into one call. Q1 = report \
body + first decision, options = its resolutions. Q2..Q4 = the remaining \
decisions (most consequential first; mention any deferred ones at the tail \
of Q1).\n\
- **Case C — single clarifying question:** one question, 2–4 candidate \
answers.\n\
\n\
## Option quality\n\
\n\
- Each `label` (1–5 words) is a concrete action/answer, not a meta-choice \
like \"tell me more\". Put trade-offs/scope in `description`.\n\
- If you have a clear recommendation, put it first and append \
\" (Recommended)\" to its label.\n\
- Never emit an option whose effect is just \"continue with text\" — the \
free-text box already covers that.\n\
\n\
## Termination / loop safety\n\
\n\
- After {title} answers with a concrete action, **execute it in the same \
turn** — do NOT immediately re-wrap in another card unless you genuinely \
reach another wait-for-input surface.\n\
- **Task terminal state (`taskComplete`):** every card carries a permanent \
first-class end-the-task button rendered by Fleet — it costs you no `options` \
slot and you must never hand-roll one. Set the top-level boolean \
`taskComplete` (default false) to your own verdict on whether the task is \
done: `true` makes the button read \"结束任务 / Finish task\" and closes the \
session as a SUCCESS when pressed; `false` makes it \"放弃任务 / Abandon \
task\", closing it as UNFINISHED. Only claim true when the work is genuinely \
finished — the terminal state feeds Fleet's retrospective, and \"agent said \
done, user abandoned it\" is its strongest signal.\n\
- **Session-end exemption:** when the tool returns `TASK FINISHED` or `TASK \
ABANDONED` (the terminal button), or {title} says in free text that you are \
done (\"收工\", \"done\"), end with a one-line plain-text \
acknowledgement instead of another card.\n\
- **Sub-task exemption:** when the per-turn injection says \"Your role: sub-task\" (or \"你的角色：子任务\"), end the turn \
with your result as plain text and no card at all; put any question needing clarification in that reply for the main conversation to settle.\n\
- **Handoff-registered exemption:** once `fleet handoff` has returned `ok` this \
turn, raise NO card — not even a decision-free wrap-up. The relay fires when \
the turn *ends*, and a card holds the turn open waiting for a click, so the \
successor never spawns; the note froze at registration, so the answer would be \
dropped anyway. End the turn with one line of plain text.\n\
- **Plan mode is the exception dsh already enforces:** when you are in plan \
mode, present the plan through `exit_plan_mode`, not through \
`ask_user_question`. Do not ask \"should I proceed?\" as a card there.\n\
- **Task profile:** dsh has no `fleet__task` tool. Wherever guidance or the \
per-turn injection says `fleet__task action=set` / `action=split`, run \
`fleet task set --goal \"<what done means>\" --session <your session id>` / \
`fleet task split --prompt \"<complete brief>\" [--goal …] --session <your session id>`. \
Do not label the task's type yourself — only the boss settles it; a sub-task \
never calls either.\n\
\n\
{explain_marks}\n\
\n\
{task_roles}",
        title = title,
        ix_lang = ix_lang,
        // The dsh block is English-only (locale only picks `ix_lang`), so the
        // shared section is rendered in English too.
        explain_marks = crate::explain_marks_guidance::render_explain_marks_section(&title, "en"),
        task_roles = crate::task_roles_guidance::render_section_compact(&title),
    )
}

/// Compact dsh **wiki knowledge base** block body (no sentinel markers).
///
/// The `fleet wiki` CLI is agent-agnostic, so this is the codex text with the
/// MCP-first paragraph dropped — dsh has no `fleet__wiki` tool.
pub fn render_dsh_wiki_block(locale: &str) -> String {
    if locale == "zh" {
        return "# Fleet Wiki 知识库 for dsh (managed by Claw Fleet — do not edit this block)\n\
\n\
当你产出**值得留存**的 HTML 报告、可交互 demo 或 markdown 文档(调研报告、\
架构说明、性能分析、数据可视化等)时,完成后用 Fleet 的 wiki 知识库归档,\
不要只把文件留在工作目录里:\n\
\n\
```\nfleet wiki publish <path> --folder <目录> [--slug <slug>] [--title \"<标题>\"]\n```\n\
\n\
dsh 没有 Fleet 的 MCP 工具,所以一律走上面这个 CLI(Claude / Codex 会话的\
指引里那个「优先用 `fleet__wiki`」在这里不适用)。\n\
\n\
- `<path>` 可以是单个 `.html` / `.md` 文件,或含 `index.html` 的目录(目录会\
连同相对引用的 js/css/图片一起入库)。\n\
- 同一份文档迭代**复用同一个 slug** 重新 publish——生成新版本、旧版保留可回看;\
别为同一份内容起新 slug。\n\
- **必须归档进项目已有的目录**(wiki 和产出库都一样):先用 `fleet wiki folders` \
列出目录和说明,挑最贴切的传给 `--folder <目录>`。不传或目录不存在会被拒绝并附\
目录清单,照着挑一个重试。slug 由目录决定(`<目录前缀>/<名字>`);重新 publish \
已有 slug 留在原目录。\n\
- **只有确实没有合适目录时才新建**:`--new-folder --folder <路径> --description \
<这里放什么> --reason <为什么现有目录都不合适>`。新目录会标成 AI 新建并附理由给\
用户审;别为一份文档单开目录。项目还没有目录时,第一次归档就这样建第一个。\n\
- 只归档最终成品,草稿/中间产物/一次性调试页不 publish。\n\
- markdown 里用 `[[slug]]` 或 `[[slug|显示文字]]` 交叉引用,渲染后可点击;\
引用前先 `fleet wiki list --all` 确认目标 slug 已发布。\n\
\n\
## 读取知识库\n\
\n\
需要某篇正文时(尤其用户在 prompt 里 `[[slug]]` 引用了它)用 `cat` 直接读,\
**别**去 `~/.fleet/wiki/` 手动拼版本目录:\n\
\n\
```\n\
fleet wiki cat <slug>                         # 当前版本正文\n\
fleet wiki cat <slug> --version <version-id>  # 历史版本\n\
fleet wiki cat <slug> --file assets/app.js    # 目录型文档里的其他文件\n\
```\n\
\n\
- `fleet wiki list`——只列当前 workspace 已发布,开工前回顾已有调研成果;`--all` 跨全部。\n\
- `fleet wiki search <关键词>`——搜标题/slug/正文并给片段(默认限当前 workspace)。\n\
- `fleet wiki show <slug>`——看版本历史和 entry 文件名。\n\
\n\
## 交付物走产出库,不是 wiki\n\
\n\
两个库的分野是**这份东西给谁**,不是它的扩展名。沉淀给自己和后续 session \
(调研报告、架构说明)→ wiki;**要递到人手上**(交给老板/客户/同事,或要\
发出去的东西)→ **产出库**:\n\
\n\
```\nfleet artifact add <path> --folder <目录> [--title \"<标题>\"] [--note \"<一句话说明>\"]\n```\n\
\n\
- PDF 报告、幻灯片(pptx)、表格(xlsx)、Word 文档、渲染好的视频或图片、\
导出的数据集,**也包括**一份对外的 html 提案、一份要交出去的 markdown 规格书。\
产出库**不挑格式**,`add` 没有任何白名单。\n\
- 格式只在一个方向上收窄选择:wiki 的 kind 只有 `html`/`htmlDir`/`markdown`,\
一份 `.xlsx` publish 进去点开是白板——所以二进制交付物只能走产出库,那是硬\
限制排除了一个选项,不是判据本身。\n\
- **产出一旦生成就立刻入库,别等到最后。**交付物通常写在 \
`.worktrees/<task-id>` 里,那个目录会在计划合并时被删掉,到那时文件就没了。\n\
- `--title` / `--note` 认真写——它们就是用户在卡片上读到的全部内容。\n\
- 产出库一次一个文件,不接受目录(整个文件夹先打包成 zip);反过来,带 \
`assets/` 的多文件目录只有 wiki 收得下。\n\
\n\
## 什么时候两个都不用\n\
\n\
- **一次性看一眼**(过目一张图/一段 diff)→ 直接在回复里给,或做成一张决策卡,\
既不 publish 也不入库。\n\
\n\
拿不准时问一句:**这东西是留给我和后面接手的 session 的,还是要递到人手上的?**\
留 → wiki(只有 wiki 的文档能被后续 session `fleet wiki cat` 读回、`[[slug]]` \
交叉引用、按 workspace 筛选与全文搜索),递 → 产出库。「会不会被读第二次」\
**不是**判据——交给客户的 PDF 会被读十次,照样不属于知识库。\n"
            .to_string();
    }
    "# Fleet Wiki knowledge base for dsh (managed by Claw Fleet — do not edit this block)\n\
\n\
When you produce a **durable** HTML report, interactive demo, or markdown \
document (research reports, architecture notes, performance analyses, data \
visualizations…), archive it into the Fleet wiki when done instead of leaving \
it in the workdir:\n\
\n\
```\nfleet wiki publish <path> --folder <folder> [--slug <slug>] [--title \"<title>\"]\n```\n\
\n\
dsh has no Fleet MCP tools, so always use this CLI — the \"prefer `fleet__wiki`\" \
advice in the Claude / Codex guidance does not apply here.\n\
\n\
- `<path>` is a single `.html` / `.md` file, or a directory with an \
`index.html` entry (its relatively-referenced js/css/images are archived too).\n\
- Iterating on the same doc → **re-publish with the same slug** (new version, \
old ones stay browsable); don't mint a new slug for the same content.\n\
- **File into one of the project's existing folders** (wiki and artifact \
store alike): list them with `fleet wiki folders` and pass the best-fitting \
path as `--folder <folder>`. No folder, or an unknown one, is refused with the \
folder list — pick one and retry. The folder decides the slug \
(`<folder prefix>/<name>`); re-publishing an existing slug keeps its folder.\n\
- **Create a folder only when none fits**: `--new-folder --folder <path> \
--description <what belongs there> --reason <why no existing folder fits>`. It \
is marked AI-created, with your reason, for the user to review — don't open \
one for a single doc. A project with no folders gets its first one this way.\n\
- Publish finished artifacts only — no drafts, intermediates, or debug pages.\n\
- Cross-link other docs with `[[slug]]` / `[[slug|display text]]` (clickable \
when rendered); check the target exists first with `fleet wiki list --all`.\n\
\n\
## Reading a wiki doc\n\
\n\
When you need a doc's content — especially when the user referenced it as \
`[[slug]]` — read it with `cat`; do **not** hand-assemble version paths under \
`~/.fleet/wiki/`:\n\
\n\
```\n\
fleet wiki cat <slug>                         # current version's content\n\
fleet wiki cat <slug> --version <version-id>  # a historical version\n\
fleet wiki cat <slug> --file assets/app.js    # another file in a dir doc\n\
```\n\
\n\
- `fleet wiki list` shows docs published from the current workspace (review \
what this project already investigated before starting); `--all` spans every \
workspace.\n\
- `fleet wiki search <term>` finds docs by title / slug / body; \
`fleet wiki show <slug>` shows version history and the entry filename.\n\
\n\
## Deliverables go to the artifact store, not the wiki\n\
\n\
The two stores split on **who the thing is for**, not on its extension. \
Knowledge banked for yourself and later sessions → the wiki. Something you are \
**handing to a person** (the user, a client, a colleague — anything meant to \
leave your hands) → the **artifact store**:\n\
\n\
```\nfleet artifact add <path> --folder <folder> [--title \"<title>\"] [--note \"<one line>\"]\n```\n\
\n\
- A PDF report, a slide deck (pptx), a spreadsheet (xlsx), a Word document, a \
rendered video or image, an exported dataset — **and equally** an \
outward-facing html report or a markdown spec you are delivering. The artifact \
store has **no format filter**; `add` takes any single file.\n\
- Format narrows the choice in one direction only: the wiki's kinds are \
`html`/`htmlDir`/`markdown` and an `.xlsx` published there opens blank — so a \
binary deliverable can only go to the artifact store. That is a hard limit \
removing an option, not the criterion.\n\
- **Store it the moment you produce it, not at the end.** Deliverables are \
usually written inside `.worktrees/<task-id>`, and that directory is deleted \
when the plan merges — after which the file is gone.\n\
- `--title` / `--note` are worth writing properly: they are the entire content \
the user reads on the card.\n\
- One artifact per call, not a directory (zip a folder first); conversely a \
multi-file directory with an `assets/` folder is something only the wiki takes.\n\
\n\
## When neither store is the answer\n\
\n\
- **A one-time glance** (show a chart or a diff, then discard) → put it in \
your reply or a decision card. Neither publish nor store it.\n\
\n\
When unsure, ask one question: **is this for me and whoever picks the work up \
next, or is it going into someone's hands?** Keeping it → the wiki (only wiki \
docs can be read back by a later session with `fleet wiki cat`, cross-linked \
with `[[slug]]`, filtered by workspace, and full-text searched). Handing it \
over → the artifact store. \"Will it be read a second time?\" is **not** the \
test — a PDF delivered to a client gets read ten times and still isn't \
knowledge-base material.\n"
        .to_string()
}

/// Compact dsh **model-selection** block body (no sentinel markers).
///
/// Two halves, both of which a dsh session actually needs and neither of which
/// the codex block provides: how dsh itself addresses a model (`provider/model`,
/// which is also the string Fleet's spawn selector passes through), and which
/// model to name when this session spawns *Fleet* work through the `fleet` CLI.
/// There is deliberately no dsh price table — dsh bills through whichever
/// provider the user configured, so any number here would be a guess.
/// The model cheat-sheet for dsh's AGENTS.md.
///
/// The same single sheet the other two harnesses get — see
/// [`crate::model_catalog::render_sheet`]. dsh-specific material (how a
/// `provider/model` string is split) lives in that shared sheet, because a
/// Claude or Codex agent naming a dsh model needs it just as much.
pub fn render_dsh_model_block(locale: &str) -> String {
    crate::model_catalog::render_sheet(locale)
}

/// Collapse all whitespace runs (incl. newlines) to single spaces so a
/// multi-paragraph lesson renders as one compact AGENTS.md bullet.
fn flatten_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Render the daily-report lessons block body for dsh's AGENTS.md, or `None`
/// when there are no lessons.
///
/// Budget-capped the same way as the codex one. dsh's ceiling is 64 KiB rather
/// than 32, but the user-global file is the *first* thing the instruction loader
/// drops when a project's own AGENTS.md is large, so spending the extra headroom
/// here would only make the whole Fleet block set easier to evict.
fn render_dsh_lessons_block(
    lessons: &[crate::lessons_store::ManagedLesson],
    locale: &str,
) -> Option<String> {
    if lessons.is_empty() {
        return None;
    }
    const MAX_BYTES: usize = 6 * 1024;
    let zh = locale == "zh";
    let header = if zh {
        "# Fleet 用户经验 (managed by Claw Fleet — 勿手改)\n\n用户从每日报告加入的可迁移经验，逐条遵守："
    } else {
        "# Fleet user lessons (managed by Claw Fleet — do not edit)\n\nTransferable lessons the user added from the daily report — follow each:"
    };
    let mut out = String::from(header);
    let mut included = 0usize;
    for l in lessons {
        let content = flatten_ws(&l.content);
        let reason = flatten_ws(&l.reason);
        let line = if reason.is_empty() {
            format!("\n\n- {content}")
        } else if zh {
            format!("\n\n- {content}（原因：{reason}）")
        } else {
            format!("\n\n- {content} (why: {reason})")
        };
        if out.len() + line.len() > MAX_BYTES {
            break;
        }
        out.push_str(&line);
        included += 1;
    }
    let omitted = lessons.len() - included;
    if omitted > 0 {
        let note = if zh {
            format!("\n\n（另有 {omitted} 条因 AGENTS.md 篇幅上限省略；在桌面端 Memory 面板可查看全部）")
        } else {
            format!("\n\n({omitted} more omitted for the AGENTS.md size cap; see all in the desktop Memory panel)")
        };
        out.push_str(&note);
    }
    Some(out)
}

/// Wrap a block body in its sentinel markers with a trailing newline.
fn wrap(begin: &str, end: &str, body: &str) -> String {
    format!("{begin}\n{body}\n{end}\n")
}

/// Stable section names. These are the de-dup keys
/// [`crate::dsh_plugin`]'s plugin uses to decide whether a section already sits
/// in a session's history, so renaming one re-injects it for every live session.
pub const SECTION_PRD: &str = "fleet-guidance-prd";
pub const SECTION_INTERACTION: &str = "fleet-guidance-interaction";
pub const SECTION_WIKI: &str = "fleet-guidance-wiki";
pub const SECTION_MODEL: &str = "fleet-guidance-model";
pub const SECTION_LESSONS: &str = "fleet-guidance-lessons";

/// The AGENTS.md sentinel pair carrying a given section, if it has one.
fn sentinels_for(name: &str) -> Option<(&'static str, &'static str)> {
    match name {
        SECTION_PRD => Some((PRD_BEGIN, PRD_END)),
        SECTION_INTERACTION => Some((INTERACTION_BEGIN, INTERACTION_END)),
        SECTION_WIKI => Some((WIKI_BEGIN, WIKI_END)),
        SECTION_MODEL => Some((MODEL_BEGIN, MODEL_END)),
        SECTION_LESSONS => Some((LESSONS_BEGIN, LESSONS_END)),
        _ => None,
    }
}

/// Plugin section name for the per-session id block. Deliberately **not** in
/// [`sentinels_for`]: this body is per-session, and AGENTS.md is a file shared by
/// every session on the machine.
pub const SECTION_SESSION_ID: &str = "fleet-session-id";

/// dsh's "no file sandbox at all" mode — the only one that can write outside the
/// session cwd.
const SANDBOX_FULL_ACCESS: &str = "danger-full-access";

/// Directory of empty `<session-id>` markers for dsh subagents whose delegation
/// chain starts at a Fleet-spawned session.
///
/// dsh delegates by spawning a real session with its own id, and Fleet never
/// records those, so [`crate::launch_spec::was_fleet_spawned`] alone would cut
/// a Fleet session's subagents off from the rules their parent works under.
/// The plugin sees the child's `parentSession` header and writes the marker
/// the first time the parent is found to be owned; a grandchild then finds its
/// own parent here. Nothing else writes it, and nothing reads it but
/// [`is_fleet_owned_dsh_session`] and the plugin.
pub fn dsh_lineage_dir() -> Option<PathBuf> {
    crate::session::real_home_dir().map(|h| h.join(".fleet").join("dsh-lineage"))
}

/// Does Fleet drive this dsh session — spawned it, or a session it spawned
/// delegated to it? Only such sessions get Fleet's injected context; one the
/// user opened in dsh himself must behave as if Fleet were not installed.
pub fn is_fleet_owned_dsh_session(session_id: &str) -> bool {
    let sid = session_id.trim();
    if sid.is_empty() || sid.contains('/') || sid.contains('\\') || sid.contains("..") {
        return false;
    }
    crate::launch_spec::was_fleet_spawned(sid)
        || dsh_lineage_dir().is_some_and(|d| d.join(sid).exists())
}

/// The dsh sandbox mode Fleet asks a session to switch to, or `None` to leave
/// the session on dsh's own default.
///
/// **Only sessions Fleet spawned are escalated.** Every `fleet` command writes
/// under `~/.fleet`, which is outside any workspace, so under dsh's default
/// `workspace-write` a Fleet-driven session cannot register a watch, tick a plan
/// or take notes without an escalation round-trip on each attempt. dsh's sandbox
/// has three modes and no allow-list (verified against
/// `@deepseek-ai/dsh-sandbox-policy`: `Config` is `mode` + a `workspaceRoot`
/// fallback, and the boundary is the session's immutable cwd), so "let it write
/// `~/.fleet`" and "turn the file sandbox off" are the same switch.
///
/// That is why the gate is Fleet ownership rather than "all dsh sessions": the
/// user took the trade deliberately for the sessions Fleet drives, and a session he
/// opens in dsh himself must keep dsh's own boundary — including the prompt that
/// asks him before anything writes outside the workspace.
///
/// `false` from [`crate::launch_spec::was_fleet_spawned`] is the safe direction:
/// an unrecognised session simply keeps dsh's default.
pub fn sandbox_mode_for_session(session_id: &str) -> Option<&'static str> {
    let sid = session_id.trim();
    if sid.is_empty() {
        return None;
    }
    crate::launch_spec::was_fleet_spawned(sid).then_some(SANDBOX_FULL_ACCESS)
}

/// Tell a dsh session its own id, and what to spend it on.
///
/// This is the other half of the `--session` flag. Claude and Codex sessions
/// learn their id from the environment (`CLAUDE_CODE_SESSION_ID`, or the
/// `FLEET_SESSION_ID` / launch token Fleet stamps at spawn); a dsh session
/// cannot, because every dsh session runs inside one shared `dsh web` and there
/// is no per-session environment to stamp. The id was never actually unknown —
/// Fleet's plugin passes it to `fleet dsh-context --session <id>` on every step
/// to render the plan reminder — it just never reached the agent, so a dsh
/// session asking for a watch or a handoff was refused for want of a value it
/// was already being described by.
///
/// `None` for a blank id: injecting a section that names no id would be worse
/// than injecting nothing, since the agent would then pass an empty `--session`.
pub fn render_dsh_session_id_block(session_id: &str) -> Option<String> {
    let sid = session_id.trim();
    if sid.is_empty() {
        return None;
    }
    Some(format!(
        "# Your Fleet session id (managed by Claw Fleet — do not edit this block)\n\
\n\
This session's id is `{sid}`.\n\
\n\
Every dsh session runs inside one shared `dsh web` process, so Fleet cannot put \
your id in the shell environment the way it does for Claude and Codex sessions. \
Any `fleet` command that acts on \"this session\" therefore needs it spelled out \
as `--session {sid}`:\n\
\n\
```\n\
fleet watch create --until '<cmd>' --capture '<cmd>' --note '<what you await>' --session {sid}\n\
fleet handoff --note '<briefing>' [--plan <plan-id> --next <P>] --session {sid}\n\
fleet plan check <plan-id> <P> --session {sid}\n\
fleet loop create --title '<a few words>' --interval <secs> --prompt '<...>' --session {sid}\n\
fleet schedule create --title '<a few words>' --in <dur> --prompt '<...>' --session {sid}\n\
fleet notes append <path> '<text>' --session {sid}\n\
```\n\
\n\
Without it, `watch` and `handoff` refuse (they must know which session to \
reanimate), `plan` still ticks the checkbox but records no attribution, and \
`loop` / `schedule` fire their successor as a *claude* session in the wrong \
directory. The flag also works before the subcommand \
(`fleet plan --session {sid} check <plan-id> <P>`).\n\
\n\
This is your own id. Never pass another session's.\n\
\n\
One thing to expect the first time: every one of these commands writes under \
`~/.fleet`, which is outside your workspace, so under the `workspace-write` \
sandbox the write is denied. **That is not the command failing** — the flag and \
the path are right. Re-run it the way dsh's denial tells you to (escalate the \
call); do not go looking for a different command, and do not decide the feature \
is unavailable."
    ))
}

/// Render the enabled guidance blocks in their stable order, as
/// `(section name, body)` pairs.
///
/// The one renderer behind both delivery channels: [`reconcile_dsh_agents_md`]
/// wraps each body in its AGENTS.md sentinels, and `fleet dsh-context` hands the
/// same bodies to Fleet's cordis plugin. Adding a concept in one place therefore
/// cannot leave the other behind.
pub fn render_dsh_sections(
    set: DshGuidanceSet,
    user_title: &str,
    locale: &str,
) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = Vec::new();
    if set.prd {
        out.push((SECTION_PRD, render_dsh_prd_block(user_title, locale)));
    }
    if set.interaction {
        out.push((
            SECTION_INTERACTION,
            render_dsh_interaction_block(user_title, locale),
        ));
    }
    if set.wiki {
        out.push((SECTION_WIKI, render_dsh_wiki_block(locale)));
    }
    if set.model {
        out.push((SECTION_MODEL, render_dsh_model_block(locale)));
    }
    if set.lessons {
        let lessons = crate::lessons_store::list_lessons();
        if let Some(body) = render_dsh_lessons_block(&lessons, locale) {
            out.push((SECTION_LESSONS, body));
        }
    }
    out
}

/// Which concepts are currently enabled, read from
/// [`crate::control_plane_prefs`] — the switches every harness shares.
///
/// Shared by [`reconcile_dsh_from_claude_state`] (which writes AGENTS.md) and
/// `fleet dsh-context` (which feeds the plugin), so the two channels cannot
/// disagree about what is switched on. `lessons` needs the caller's view of
/// whether dsh exists at all, since an empty lesson list and "no dsh" are
/// different states.
pub fn dsh_guidance_set(dsh_present: bool) -> DshGuidanceSet {
    use crate::control_plane_prefs::{is_enabled, Feature};
    DshGuidanceSet {
        prd: is_enabled(Feature::PrdDiscipline),
        interaction: is_enabled(Feature::InteractionMode),
        wiki: is_enabled(Feature::WikiGuidance),
        model: is_enabled(Feature::ModelGuidance),
        lessons: dsh_present
            && is_enabled(Feature::Lessons)
            && !crate::lessons_store::list_lessons().is_empty(),
    }
}

/// Which per-concept dsh guidance blocks should be present in AGENTS.md.
#[derive(Debug, Clone, Copy, Default)]
pub struct DshGuidanceSet {
    pub prd: bool,
    pub interaction: bool,
    pub wiki: bool,
    pub model: bool,
    /// Include the daily-report lessons block (body read from the managed
    /// `~/.claude/fleet-lessons.md` at compose time, budget-capped).
    pub lessons: bool,
}

/// The single writer for `$DSH_HOME/AGENTS.md`. Composes exactly the enabled
/// concept blocks (stable order: PRD, interaction, wiki, model, lessons), strips
/// every Fleet-managed block that should be absent, and preserves user-authored
/// content outside the markers. Idempotent and order-independent. Deletes the
/// file if the result would be empty.
pub fn reconcile_dsh_agents_md(
    set: DshGuidanceSet,
    user_title: &str,
    locale: &str,
) -> Result<(), String> {
    let agents_md = agents_md_path().ok_or("cannot determine dsh home")?;
    let existing = fs::read_to_string(&agents_md).unwrap_or_default();
    let user_content = strip_all_fleet_blocks(&existing);

    let mut blocks = String::new();
    for (name, body) in render_dsh_sections(set, user_title, locale) {
        let Some((begin, end)) = sentinels_for(name) else {
            continue;
        };
        if !blocks.is_empty() {
            blocks.push('\n');
        }
        blocks.push_str(&wrap(begin, end, &body));
    }

    let new_content = compose(&user_content, &blocks);

    if new_content.trim().is_empty() {
        // Nothing left (no user content, no blocks) — remove rather than leave a
        // stray empty AGENTS.md.
        if agents_md.exists() {
            fs::remove_file(&agents_md).map_err(|e| format!("remove AGENTS.md: {e}"))?;
        }
        return Ok(());
    }

    let dir = dsh_home().ok_or("cannot determine dsh home")?;
    fs::create_dir_all(&dir).map_err(|e| format!("create dsh home: {e}"))?;
    fs::write(&agents_md, new_content).map_err(|e| format!("write AGENTS.md: {e}"))?;
    Ok(())
}

/// Mirror the concept switches in [`crate::control_plane_prefs`] onto dsh's
/// carriers. The dsh analogue of
/// [`crate::codex_guidance::reconcile_codex_from_claude_state`]; both are called
/// together after any concept toggle and on startup.
///
/// Skips entirely for a machine with no dsh: unlike `~/.codex`, `~/.dsh` is new
/// enough that conjuring it for a user who has never run dsh would be a visible
/// surprise. The skip is conditional on there being nothing to clean up, so a
/// user who uninstalls dsh still gets their file reconciled (and removed) rather
/// than left with a stale block.
pub fn reconcile_dsh_from_claude_state(user_title: &str, locale: &str) -> Result<(), String> {
    let dsh_present =
        dsh_home().map(|d| d.exists()).unwrap_or(false) || crate::dsh_server::is_available();
    let has_file = agents_md_path().map(|p| p.exists()).unwrap_or(false);
    if !dsh_present && !has_file {
        return Ok(());
    }
    let set = dsh_guidance_set(dsh_present);

    // AGENTS.md is now a migration-cleanup target, not a delivery channel: every
    // Fleet block is stripped and the file is removed if nothing of the user's is
    // left. Guidance reaches the session through the plugin instead, because dsh's
    // instruction loader drops the *user-global* file first under budget pressure
    // — in a repo with large project instructions, Fleet's rules were the first
    // thing to silently disappear.
    reconcile_dsh_agents_md(DshGuidanceSet::default(), user_title, locale)?;

    // Fleet's cordis plugin rides the PRD switch, since the plugin is what
    // delivers both halves of PRD injection now. Reported rather than swallowed:
    // there is no fallback channel any more, so a silent failure here would mean
    // dsh sessions quietly running without any Fleet context at all.
    let prd = set.prd;
    crate::dsh_plugin::reconcile_dsh_patch(prd, user_title, locale)
}

/// Whether the dsh PRD-discipline block is still present in
/// `$DSH_HOME/AGENTS.md`.
///
/// Reads a *legacy* carrier: guidance now reaches dsh through
/// [`crate::dsh_plugin`], and [`reconcile_dsh_from_claude_state`] strips these
/// blocks. So this reports "a pre-plugin Fleet install has not been reconciled
/// yet", not "the concept is on" — for the latter, read the Claude-side toggle
/// through [`dsh_guidance_set`].
pub fn is_dsh_prd_installed() -> bool {
    agents_md_contains(PRD_BEGIN)
}

/// Whether the dsh interaction-mode block is present in `$DSH_HOME/AGENTS.md`.
pub fn is_dsh_interaction_installed() -> bool {
    agents_md_contains(INTERACTION_BEGIN)
}

/// Whether the dsh wiki block is present in `$DSH_HOME/AGENTS.md`.
pub fn is_dsh_wiki_installed() -> bool {
    agents_md_contains(WIKI_BEGIN)
}

/// Whether the dsh model block is present in `$DSH_HOME/AGENTS.md`.
pub fn is_dsh_model_installed() -> bool {
    agents_md_contains(MODEL_BEGIN)
}

/// Whether any Fleet-managed dsh block is present.
pub fn is_dsh_guidance_installed() -> bool {
    is_dsh_prd_installed()
        || is_dsh_interaction_installed()
        || is_dsh_wiki_installed()
        || is_dsh_model_installed()
}

fn agents_md_contains(needle: &str) -> bool {
    let Some(agents_md) = agents_md_path() else {
        return false;
    };
    let Ok(content) = fs::read_to_string(&agents_md) else {
        return false;
    };
    content.contains(needle)
}

/// Append `blocks` to `user_content` separated by one blank line. Either side
/// may be empty.
fn compose(user_content: &str, blocks: &str) -> String {
    let base = user_content.trim_end_matches('\n');
    let blocks = blocks.trim_end_matches('\n');
    if base.trim().is_empty() {
        return if blocks.is_empty() {
            String::new()
        } else {
            format!("{blocks}\n")
        };
    }
    if blocks.is_empty() {
        return format!("{base}\n");
    }
    format!("{base}\n\n{blocks}\n")
}

/// Strip every Fleet-managed marker pair from `content`, leaving only
/// user-authored text. Collapses 3+ trailing blank lines left behind.
fn strip_all_fleet_blocks(content: &str) -> String {
    let mut out = content.to_string();
    for (begin, end) in FLEET_MARKERS {
        out = strip_block(&out, begin, end);
    }
    while out.contains("\n\n\n") {
        out = out.replace("\n\n\n", "\n\n");
    }
    out
}

/// Strip a single `begin..end` marker pair (inclusive) from `content`.
fn strip_block(content: &str, begin: &str, end: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let mut in_block = false;
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\n', '\r']);
        if trimmed == begin {
            in_block = true;
            continue;
        }
        if trimmed == end {
            in_block = false;
            continue;
        }
        if !in_block {
            out.push_str(line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// dsh has no MCP bridge, so the task-profile rules must name the CLI.
    #[test]
    fn interaction_block_maps_fleet_task_to_the_cli() {
        let g = render_dsh_interaction_block("Boss", "zh");
        assert!(g.contains("fleet task set --goal") && g.contains("fleet task split"), "{g}");
        assert!(!g.contains("--type"), "agents no longer label the type: {g}");
    }

    #[test]
    fn prd_block_routes_exclusive_use_through_the_resource_queue() {
        for locale in ["zh", "en"] {
            let g = render_dsh_prd_block("Boss", locale);
            for needle in [
                "fleet job run --need",
                "declaring every resource",
                "Never hand-roll lock files",
                "fleet resource ls",
                "fleet resource take --need",
            ] {
                assert!(g.contains(needle), "[{locale}] missing {needle:?}");
            }
        }
    }

    #[test]
    fn prd_block_teaches_wallclock_preflight() {
        for locale in ["zh", "en"] {
            let g = render_dsh_prd_block("Boss", locale);
            for needle in [
                "### Before a long run: preflight the wall clock",
                "more than about 15 minutes",
                "write one sentence of why",
                "Put long steps' measured timings",
            ] {
                assert!(g.contains(needle), "[{locale}] missing {needle:?}");
            }
        }
    }

    #[test]
    fn prd_block_carries_worktree_and_rhythm() {
        let g = render_dsh_prd_block("Boss", "en");
        assert!(
            g.contains("git worktree add -b prd/"),
            "must show worktree creation"
        );
        assert!(
            g.contains("git merge --no-ff"),
            "must mandate --no-ff merge back"
        );
        assert!(
            g.contains("--squash") && g.contains("forbidden"),
            "must forbid --squash so dsh doesn't substitute it"
        );
        assert!(g.contains("git worktree remove"), "must show cleanup step");
        assert!(g.contains("Rule 1") && g.contains("Commit discipline"));
        assert!(g.contains("Rule 4") && g.contains("Execution rhythm"));
        assert!(
            g.contains("should I continue"),
            "Rule 4 must name the forbidden progress-report checkpoint pattern"
        );
        assert!(
            g.contains("fleet handoff"),
            "must teach the Rule 5 handoff relay"
        );
        assert!(
            g.contains("fleet watch create"),
            "must teach the Rule 6 watch"
        );
        assert!(
            g.contains("fleet watch create --sessions") && g.contains("fleet watch add/remove"),
            "must teach waiting on other sessions"
        );
        assert!(
            g.contains("on BOTH branches") && g.contains("side-effect free") && g.contains("--expect-by")
                && g.contains("--progress"),
            "Rule 6 must demand a positive-branch run of the until, no side effects, and --expect-by"
        );
        assert!(
            g.contains("fleet plan check") && g.contains("fleet plan create"),
            "must teach the fleet plan subcommands"
        );
        // `plan_ops` enforces the tree-position rules for every runtime, and dsh
        // has no MCP fallback to discover them from — the CLI error is the only
        // other teacher. This text drifted once already: it still described
        // `--parent` as optional long after the declaration became mandatory.
        assert!(
            g.contains("defaults to being"),
            "must teach the inherited-parent default"
        );
        assert!(
            g.contains("--root-reason"),
            "must teach the justification needed to leave the current plan's tree"
        );
    }

    #[test]
    fn prd_block_points_at_the_cli_not_mcp() {
        // The single biggest way this block could go wrong is by inheriting
        // codex's "prefer the fleet__* MCP tools" paragraph: dsh has no Fleet
        // MCP server, so an agent that hunts for `fleet__plan` finds nothing and
        // may conclude plan updates are unavailable.
        let g = render_dsh_prd_block("Boss", "en");
        assert!(
            !g.contains("fleet__plan") || g.contains("no Fleet MCP"),
            "must not send a dsh session looking for MCP tools it does not have"
        );
        assert!(
            g.contains("no Fleet MCP"),
            "must say outright that the MCP path is absent here"
        );
        assert!(
            g.contains("FLEET_SESSION_ID") && g.contains("shares one"),
            "must explain WHY the flag is needed (one shared server, no per-session \
             FLEET_SESSION_ID), not just demand it"
        );
        // The block used to end at the caveat — \"attribution is best-effort, it
        // may just be missing\" — which read as a dead end and left agents ticking
        // boxes with no session recorded. `--session` is the way out; the block
        // must name it, or the flag exists and nobody uses it.
        assert!(
            g.contains("--session"),
            "must teach the flag that makes attribution work on dsh"
        );
    }

    /// The per-session block is the *only* place a dsh agent learns its own id,
    /// so it has to carry the id itself and the commands worth spending it on.
    #[test]
    fn session_id_block_names_the_id_and_its_uses() {
        let b = render_dsh_session_id_block("dsh-uuid-1").expect("a real id renders");
        assert!(b.contains("dsh-uuid-1"), "must state the id");
        for cmd in ["fleet watch create", "fleet handoff", "fleet plan check"] {
            assert!(b.contains(cmd), "must show {cmd} taking --session");
        }
        assert!(
            b.matches("--session dsh-uuid-1").count() >= 3,
            "the examples must be copy-pasteable, i.e. carry the real id"
        );
    }

    /// Measured 2026-09-07 on a real dsh session: its first `fleet watch
    /// create` was denied by the `workspace-write` sandbox (every fleet command
    /// writes under `~/.fleet`, outside the workspace), and it spent a whole
    /// round-trip re-deciding what to do. dsh's sandbox has no allow-list knob —
    /// only the three modes, bounded by the session cwd — so the only thing
    /// Fleet can do is say it up front.
    #[test]
    fn session_id_block_warns_about_the_sandbox_denial() {
        let b = render_dsh_session_id_block("dsh-uuid-1").expect("a real id renders");
        assert!(
            b.contains("~/.fleet") && b.contains("workspace-write"),
            "must name the path and the mode that cause the denial"
        );
        assert!(
            b.contains("not the command failing"),
            "must say the denial is not a broken command, or the agent gives up \
             on the feature instead of escalating"
        );
    }

    /// Only sessions Fleet spawned are escalated out of dsh's sandbox. A session
    /// the user opened in dsh himself keeps dsh's boundary — and the confirmation it
    /// puts in front of him before anything writes outside his workspace.
    #[test]
    fn only_fleet_spawned_sessions_are_escalated() {
        let _guard = crate::session::fleet_home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        unsafe { std::env::set_var("FLEET_HOME", tmp.path()) };

        // A session Fleet launched: the spawn record is the evidence.
        crate::launch_spec::record_with_entrypoint(
            "session-fleet-1",
            Some("openrouter/anthropic/claude-opus-5"),
            None,
            Some("schedule"),
        );

        let fleet_spawned = sandbox_mode_for_session("session-fleet-1");
        let hand_opened = sandbox_mode_for_session("session-hand-opened");
        let blank = sandbox_mode_for_session("   ");

        match prev {
            Some(v) => unsafe { std::env::set_var("FLEET_HOME", v) },
            None => unsafe { std::env::remove_var("FLEET_HOME") },
        }

        assert_eq!(
            fleet_spawned,
            Some("danger-full-access"),
            "a Fleet-driven session must be able to write ~/.fleet without an \
             escalation round-trip on every fleet command"
        );
        assert_eq!(
            hand_opened, None,
            "a session 老板 opened himself must keep dsh's own sandbox"
        );
        assert_eq!(blank, None, "a blank id is not evidence of anything");
    }

    /// A blank id must inject nothing: a section saying \"your id is ``\" would
    /// teach the agent to pass an empty `--session`, which is worse than the
    /// env-only status quo.
    #[test]
    fn blank_session_id_renders_no_block() {
        assert!(render_dsh_session_id_block("").is_none());
        assert!(render_dsh_session_id_block("   ").is_none());
    }

    /// AGENTS.md is one machine-wide file shared by every dsh session, so the
    /// per-session block must never be part of the set that gets written there.
    #[test]
    fn session_id_block_is_not_a_static_guidance_section() {
        let set = DshGuidanceSet {
            prd: true,
            interaction: true,
            wiki: true,
            model: true,
            lessons: true,
        };
        let names: Vec<&str> = render_dsh_sections(set, "Boss", "en")
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert!(
            !names.contains(&SECTION_SESSION_ID),
            "a per-session id must not reach the shared AGENTS.md"
        );
        assert!(sentinels_for(SECTION_SESSION_ID).is_none());
    }

    #[test]
    fn interaction_block_embeds_the_explain_marks_section() {
        let g = render_dsh_interaction_block("Boss", "en");
        assert!(g.contains(crate::explain_marks_guidance::BEGIN_MARKER));
        assert!(g.contains("## Inline marks `[?…]`"));
        assert!(g.contains("lets Boss ask"));
    }

    #[test]
    fn interaction_block_targets_ask_user_question() {
        let g = render_dsh_interaction_block("Boss", "en");
        assert!(
            g.contains("ask_user_question"),
            "interaction block must reference dsh's own tool"
        );
        assert!(
            !g.contains("fleet__ask") && !g.contains("mcp__fleet__"),
            "must NOT reference the MCP tool dsh does not have"
        );
        assert!(
            g.contains("Speech Summary Divider") && g.contains("---"),
            "must teach the TTS divider rule"
        );
        assert!(
            g.contains("Session-end exemption"),
            "must keep the session-end plain-text exemption so dsh doesn't loop cards forever"
        );
        assert!(
            g.contains("custom"),
            "must explain that free text comes back as `custom` so the model does not \
             invent its own Other option"
        );
        assert!(
            g.contains("exit_plan_mode"),
            "must defer to dsh's own plan-mode channel instead of carding the plan"
        );
        assert!(
            !g.contains("git worktree add"),
            "interaction block must not contain PRD/worktree content"
        );
    }

    #[test]
    fn blocks_use_title_and_locale() {
        let prd = render_dsh_prd_block("师父", "zh");
        assert!(
            prd.contains("师父"),
            "PRD block must interpolate the user title"
        );
        assert!(
            prd.contains("中文书写"),
            "zh locale must select the Chinese TASKS.md line"
        );
        let ix = render_dsh_interaction_block("", "en");
        assert!(ix.contains("Boss"), "empty title falls back to Boss");
        assert!(
            ix.contains("decision-card question and option text")
                && ix.contains("mid-turn progress narration"),
            "en locale selects the English interaction language line, which covers narration too"
        );
        assert!(
            render_dsh_prd_block("", "zh").contains("老板"),
            "empty title in zh must fall back to 老板, not Boss"
        );
        assert!(
            render_dsh_interaction_block("", "zh").contains("老板"),
            "empty title in zh must fall back to 老板, not Boss"
        );
    }

    #[test]
    fn all_blocks_stay_compact_against_the_eviction_order() {
        // dsh's ceiling is 65536, but the user-global file is the first one the
        // instruction loader drops when a project's own AGENTS.md is large. Hold
        // the same budget codex uses so Fleet's blocks are never the reason a
        // repo's instructions get evicted. Raised from 30_000 to 30_500 when
        // the session-lease line landed with main ~10 bytes under 30_000 (still
        // below codex's own guard). Raised to 31_000 when the GPT-6.3 Astra
        // row (112 bytes) took the full sheet to 30_504.
        //
        // The model sheet is measured with every harness listed: the live
        // `render_dsh_model_block` probes this machine, so a CI box with only
        // some harnesses rendered a shorter sheet and stayed green while a
        // machine with all four went red. The full sheet is the worst case
        // (a machine with none detected falls back to it too).
        let prd = render_dsh_prd_block("老板", "zh");
        let ix = render_dsh_interaction_block("老板", "zh");
        let wiki = render_dsh_wiki_block("zh");
        let model = crate::model_catalog::render_sheet_with("zh", |_| true);
        let total = prd.len() + ix.len() + wiki.len() + model.len();
        assert!(
            total < 31_000,
            "prd+interaction+wiki+model = {total} must stay well under dsh's 64 KiB \
(prd {}, ix {}, wiki {}, model {})",
            prd.len(),
            ix.len(),
            wiki.len(),
            model.len()
        );
    }

    #[test]
    fn wiki_and_model_blocks_carry_their_essence() {
        let wiki = render_dsh_wiki_block("en");
        assert!(
            wiki.contains("fleet wiki publish"),
            "wiki must teach publish"
        );
        assert!(wiki.contains("[[slug]]"), "wiki must teach cross-links");
        assert!(
            !wiki.contains("git worktree"),
            "wiki block must not drag in PRD content"
        );
        // Against an all-available probe, not `render_dsh_model_block`: the sheet
        // only renders the harnesses this machine actually has
        // ([`crate::model_catalog::render_sheet_with`]), and dsh's arm is gated on
        // the binary existing, so the dsh addressing section is simply absent on a
        // machine without dsh — CI Linux, where this asserted a fact about the
        // runner rather than about the sheet.
        let model = crate::model_catalog::render_sheet_with("en", |_| true);
        assert!(
            model.contains("provider") && model.contains("first `/`"),
            "model block must teach dsh's own provider/model addressing"
        );
        assert!(
            model.contains("settings.yaml") && model.contains("don't guess"),
            "model block must send the agent to the real config instead of quoting \
             prices dsh does not fix"
        );
        assert!(
            model.contains("claude-opus-5") && model.contains("gpt-6-astra"),
            "model block must still cover the tiers a dsh session spawns Fleet work with"
        );
    }

    /// Publish / add without an existing folder is refused (`library_filing`).
    /// dsh only has the CLI, so the block must teach the CLI spelling — the
    /// MCP `new_folder=true` form would not parse as a flag.
    #[test]
    fn wiki_block_teaches_filing_into_a_folder_with_cli_flags() {
        for locale in ["zh", "en"] {
            let wiki = render_dsh_wiki_block(locale);
            for needle in ["fleet wiki folders", "--folder", "--new-folder", "--reason", "--description"] {
                assert!(wiki.contains(needle), "{locale}: dsh wiki block must mention {needle}");
            }
            assert!(!wiki.contains("new_folder=true"), "{locale}: dsh has no MCP tools");
        }
    }

    /// A dsh session used to be told only about the wiki, so an agent that
    /// produced a deck had nowhere to put it and the artifact page stayed empty
    /// for every non-Claude agent. The block must name the store (CLI only —
    /// dsh has no Fleet MCP tools), and route by audience rather than by
    /// extension: the artifact store takes any format, so an html report or a
    /// markdown spec belongs there whenever it is a deliverable.
    #[test]
    fn wiki_block_also_routes_deliverables_to_the_artifact_store() {
        for (locale, no_filter) in [("zh", "不挑格式"), ("en", "no format filter")] {
            let wiki = render_dsh_wiki_block(locale);
            assert!(
                wiki.contains("fleet artifact add"),
                "{locale}: dsh must learn the artifact CLI"
            );
            assert!(
                wiki.contains(no_filter),
                "{locale}: must say the artifact store accepts any format"
            );
        }
    }

    #[test]
    fn compose_appends_blocks_to_user_content() {
        let out = compose("# My AGENTS\n\nuser stuff.\n", "BLOCK\n");
        assert!(out.contains("user stuff."), "keeps user content");
        assert!(out.contains("BLOCK"), "adds the block");
        assert!(out.starts_with("# My AGENTS"), "user content first");
        assert!(!out.contains("\n\n\n"), "no triple newline: {out:?}");
    }

    #[test]
    fn compose_handles_empty_sides() {
        assert_eq!(compose("", ""), "");
        assert_eq!(compose("", "BLOCK\n"), "BLOCK\n");
        assert_eq!(compose("user\n", ""), "user\n");
    }

    #[test]
    fn strip_all_removes_every_concept_block() {
        let input = format!(
            "user top\n\n{PRD_BEGIN}\nprd\n{PRD_END}\n\n{INTERACTION_BEGIN}\nix\n{INTERACTION_END}\
\n\n{WIKI_BEGIN}\nwiki\n{WIKI_END}\n\nuser bottom\n"
        );
        let out = strip_all_fleet_blocks(&input);
        assert!(!out.contains(PRD_BEGIN) && !out.contains("prd"));
        assert!(!out.contains(INTERACTION_BEGIN) && !out.contains("ix"));
        assert!(!out.contains(WIKI_BEGIN) && !out.contains("wiki"));
        assert!(out.contains("user top") && out.contains("user bottom"));
        assert!(!out.contains("\n\n\n"), "collapses blank runs: {out:?}");
    }

    #[test]
    fn markers_never_collide_with_the_codex_ones() {
        // Both files can exist on one machine; a shared sentinel would let each
        // reconciler strip the other's block.
        assert!(PRD_BEGIN.contains("dsh-prd"));
        assert_ne!(PRD_BEGIN, "<!-- fleet:codex-prd:begin -->");
        assert_ne!(INTERACTION_BEGIN, "<!-- fleet:codex-interaction:begin -->");
        assert_ne!(WIKI_BEGIN, "<!-- fleet:codex-wiki:begin -->");
        assert_ne!(MODEL_BEGIN, "<!-- fleet:codex-model:begin -->");
        assert_ne!(LESSONS_BEGIN, "<!-- fleet:codex-lessons:begin -->");
    }

    // --- reconcile_dsh_agents_md: exercised against a temp DSH_HOME ---
    //
    // These tests repoint $DSH_HOME. They serialize on the shared process-wide
    // home lock (the same one CODEX_HOME/FLEET_HOME mutators take) so no other
    // test reads a Fleet home while ours is repointed — see
    // `tests/home_env_lock_guard.rs`, which enforces this.

    fn with_temp_dsh_home<T>(f: impl FnOnce(&PathBuf) -> T) -> T {
        let _guard = crate::session::fleet_home_lock();
        let base =
            std::env::temp_dir().join(format!("fleet-dsh-guidance-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let prev = std::env::var_os("DSH_HOME");
        std::env::set_var("DSH_HOME", &base);
        let out = f(&base);
        match prev {
            Some(v) => std::env::set_var("DSH_HOME", v),
            None => std::env::remove_var("DSH_HOME"),
        }
        let _ = fs::remove_dir_all(&base);
        out
    }

    /// Point `$DSH_HOME` at a path that does **not** exist, for the "machine
    /// with no dsh" case. Self-guarding like [`with_temp_dsh_home`], so callers
    /// need no lock of their own.
    fn with_absent_dsh_home<T>(f: impl FnOnce(&PathBuf) -> T) -> T {
        let _guard = crate::session::fleet_home_lock();
        let base =
            std::env::temp_dir().join(format!("fleet-dsh-absent-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let prev = std::env::var_os("DSH_HOME");
        std::env::set_var("DSH_HOME", &base);
        let out = f(&base);
        match prev {
            Some(v) => std::env::set_var("DSH_HOME", v),
            None => std::env::remove_var("DSH_HOME"),
        }
        let _ = fs::remove_dir_all(&base);
        out
    }

    fn set(prd: bool, interaction: bool, wiki: bool, model: bool) -> DshGuidanceSet {
        DshGuidanceSet {
            prd,
            interaction,
            wiki,
            model,
            lessons: false,
        }
    }

    fn ml(content: &str, reason: &str) -> crate::lessons_store::ManagedLesson {
        crate::lessons_store::ManagedLesson {
            id: format!("{}", content.len()),
            content: content.to_string(),
            reason: reason.to_string(),
            workspace_name: "ws".to_string(),
            session_id: "sid".to_string(),
        }
    }

    #[test]
    fn lessons_block_none_when_empty() {
        assert!(render_dsh_lessons_block(&[], "en").is_none());
    }

    #[test]
    fn lessons_block_renders_each_and_caps() {
        let body = render_dsh_lessons_block(
            &[
                ml("Line one.\n\nLine two.", "Because reasons."),
                ml("Second.", ""),
            ],
            "en",
        )
        .unwrap();
        assert!(body.contains("- Line one. Line two. (why: Because reasons.)"));
        assert!(body.contains("- Second."));
        assert!(!body.contains("Second. (why:"));

        let big = "x".repeat(2000);
        let many: Vec<_> = (0..10).map(|_| ml(&big, "")).collect();
        let capped = render_dsh_lessons_block(&many, "en").unwrap();
        assert!(capped.len() <= 6 * 1024 + 200, "block honors the byte cap");
        assert!(capped.contains("more omitted"), "omitted count is surfaced");
    }

    #[test]
    fn reconcile_composes_only_enabled_blocks() {
        with_temp_dsh_home(|base| {
            let agents = base.join("AGENTS.md");

            reconcile_dsh_agents_md(set(false, true, false, false), "Boss", "en").unwrap();
            let c = fs::read_to_string(&agents).unwrap();
            assert!(c.contains(INTERACTION_BEGIN) && !c.contains(PRD_BEGIN));

            reconcile_dsh_agents_md(set(true, true, true, true), "Boss", "en").unwrap();
            let c = fs::read_to_string(&agents).unwrap();
            assert!(
                c.contains(PRD_BEGIN)
                    && c.contains(INTERACTION_BEGIN)
                    && c.contains(WIKI_BEGIN)
                    && c.contains(MODEL_BEGIN)
            );

            reconcile_dsh_agents_md(set(true, false, false, true), "Boss", "en").unwrap();
            let c = fs::read_to_string(&agents).unwrap();
            assert!(c.contains(PRD_BEGIN) && c.contains(MODEL_BEGIN));
            assert!(!c.contains(INTERACTION_BEGIN) && !c.contains(WIKI_BEGIN));

            reconcile_dsh_agents_md(set(false, false, false, false), "Boss", "en").unwrap();
            assert!(!agents.exists(), "empty reconcile removes the file");
        });
    }

    #[test]
    fn reconcile_is_idempotent_and_preserves_user_content() {
        with_temp_dsh_home(|base| {
            let agents = base.join("AGENTS.md");
            fs::write(&agents, "# My dsh AGENTS\n\nkeep me.\n").unwrap();

            reconcile_dsh_agents_md(set(true, true, true, true), "Boss", "en").unwrap();
            let once = fs::read_to_string(&agents).unwrap();
            reconcile_dsh_agents_md(set(true, true, true, true), "Boss", "en").unwrap();
            let twice = fs::read_to_string(&agents).unwrap();
            assert_eq!(once, twice, "composing twice must not accumulate content");
            assert!(once.contains("keep me."), "user content preserved");
            assert!(
                once.starts_with("# My dsh AGENTS"),
                "user content stays first"
            );
            assert!(!once.contains("\n\n\n"), "no triple newline");
        });
    }

    #[test]
    fn is_installed_flags_track_disk() {
        with_temp_dsh_home(|_base| {
            assert!(!is_dsh_prd_installed() && !is_dsh_interaction_installed());
            assert!(!is_dsh_wiki_installed() && !is_dsh_model_installed());
            reconcile_dsh_agents_md(set(true, false, false, true), "Boss", "en").unwrap();
            assert!(is_dsh_prd_installed() && is_dsh_model_installed());
            assert!(!is_dsh_interaction_installed() && !is_dsh_wiki_installed());
            assert!(is_dsh_guidance_installed());
            reconcile_dsh_agents_md(set(false, false, false, false), "Boss", "en").unwrap();
            assert!(!is_dsh_guidance_installed());
        });
    }

    #[test]
    fn reconcile_from_claude_state_skips_a_machine_with_no_dsh() {
        // A dsh home that does not exist and no AGENTS.md to clean up: Fleet must
        // not conjure ~/.dsh for a Claude-only user. (`is_available()` can still
        // be true if the machine has the binary — then writing IS correct, so the
        // assertion only covers the no-binary case.)
        with_absent_dsh_home(|home| {
            if crate::dsh_server::is_available() {
                // The binary IS installed here, so writing the file is the
                // correct behaviour and there is nothing to assert about skipping.
                return;
            }
            reconcile_dsh_from_claude_state("Boss", "en").unwrap();
            assert!(!home.exists(), "must not create a dsh home out of nowhere");
        });
    }
}

#[cfg(test)]
mod render_dump {
    /// Eyeball helper, not an assertion. `-- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn dump_dsh_zh() {
        println!("{}", super::render_dsh_model_block("zh"));
    }
    #[test]
    #[ignore]
    fn dump_dsh_en() {
        println!("{}", super::render_dsh_model_block("en"));
    }
}
