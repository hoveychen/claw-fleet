//! Codex guidance injection — composes Fleet's per-concept guidance blocks for
//! the codex threads Fleet launches, so they see the same discipline Claude
//! sessions get, while codex sessions the user starts by hand see none of it.
//!
//! The blocks used to live in the global `~/.codex/AGENTS.md` (or
//! `$CODEX_HOME/AGENTS.md`), which every codex on the machine reads. They are
//! now rendered into the Fleet-owned `~/.fleet/codex-guidance.md` and handed to
//! each new thread as `developer_instructions` by [`crate::codex_launch`];
//! AGENTS.md only has Fleet's old blocks stripped from it.
//!
//! # Per-concept blocks (unified reconcile)
//!
//! Claude receives each guidance *concept* through its own independently
//! toggled file (`fleet-interaction-mode.md`, `fleet-prd-discipline.md`,
//! `fleet-wiki-guidance.md`, `fleet-model-guidance.md`) `@import`ed into
//! `~/.claude/CLAUDE.md`.  Codex has no `@import` mechanism — it reads AGENTS.md
//! directly — so the concepts live **inline** as separate sentinel-wrapped
//! blocks in one file:
//!   - `fleet:codex-prd`         — PRD discipline (commit / worktree / rhythm /
//!                                 handoff / watch), analogue of
//!                                 [`crate::prd_discipline`].
//!   - `fleet:codex-interaction` — `fleet__ask` decision cards, analogue of
//!                                 [`crate::interaction_mode`].
//!   - `fleet:codex-wiki`        — `fleet wiki` knowledge base, analogue of
//!                                 [`crate::wiki_guidance`]  (added in P2).
//!   - `fleet:codex-model`       — model-selection cheat-sheet, analogue of
//!                                 [`crate::model_guidance`] (added in P2).
//!
//! [`reconcile_codex_agents_md`] is the single writer: given which concepts are
//! enabled it composes exactly those blocks (in a stable order) into the launch
//! guidance, and strips every Fleet-managed block — the **legacy** monolithic
//! `fleet:codex-guidance` one included — from AGENTS.md, preserving any
//! user-authored content outside the markers verbatim.  It is idempotent and
//! order-independent, so the desktop can call it on toggle-change, on startup,
//! and before every spawn without accumulating content.
//!
//! Why purpose-built compact renderers instead of reusing the Claude ones?
//! AGENTS.md has a 32 KiB limit (`project_doc_max_bytes`).  The Claude
//! PRD-discipline text alone renders to ~29 KB and the interaction-mode text to
//! ~20 KB; concatenated they blow past 32 KiB.  Each `render_codex_*_block`
//! renders a compact codex-tuned variant that drops the Claude-only mechanics
//! (AskUserQuestion/ToolSearch deferral, `@import` sentinels, hook internals)
//! while keeping every rule a codex session can actually act on.

use std::fs;
use std::path::PathBuf;

// Per-concept sentinels. Each block is independently composable by
// [`reconcile_codex_agents_md`].
const PRD_BEGIN: &str = "<!-- fleet:codex-prd:begin -->";
const PRD_END: &str = "<!-- fleet:codex-prd:end -->";
const INTERACTION_BEGIN: &str = "<!-- fleet:codex-interaction:begin -->";
const INTERACTION_END: &str = "<!-- fleet:codex-interaction:end -->";
const WIKI_BEGIN: &str = "<!-- fleet:codex-wiki:begin -->";
const WIKI_END: &str = "<!-- fleet:codex-wiki:end -->";
const MODEL_BEGIN: &str = "<!-- fleet:codex-model:begin -->";
const MODEL_END: &str = "<!-- fleet:codex-model:end -->";
// Daily-report lessons the user added to global guidance. Unlike the concept
// blocks above (static text gated by a toggle) this block's body is the current
// contents of the managed `~/.claude/fleet-lessons.md`, budget-capped for the
// 32 KiB AGENTS.md ceiling. Codex has no `@import`, so lessons are inlined here.
const LESSONS_BEGIN: &str = "<!-- fleet:codex-lessons:begin -->";
const LESSONS_END: &str = "<!-- fleet:codex-lessons:end -->";

// Legacy monolithic block (PRD + interaction packed together). Pre-dates the
// per-concept split; [`reconcile_codex_agents_md`] strips it on first run so old
// installs migrate to the new structure automatically.
const LEGACY_BEGIN: &str = "<!-- fleet:codex-guidance:begin -->";
const LEGACY_END: &str = "<!-- fleet:codex-guidance:end -->";

/// All Fleet-managed marker pairs, used to strip the file down to user content
/// before recomposing. Extend this when adding a new per-concept block.
const FLEET_MARKERS: &[(&str, &str)] = &[
    (PRD_BEGIN, PRD_END),
    (INTERACTION_BEGIN, INTERACTION_END),
    (WIKI_BEGIN, WIKI_END),
    (MODEL_BEGIN, MODEL_END),
    (LESSONS_BEGIN, LESSONS_END),
    (LEGACY_BEGIN, LEGACY_END),
];

/// Resolve the codex home dir (`$CODEX_HOME` or `~/.codex`), mirroring
/// [`crate::codex_source`] and [`crate::codex_launch`].
fn codex_home() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("CODEX_HOME") {
        return Some(PathBuf::from(home));
    }
    crate::session::real_home_dir().map(|h| h.join(".codex"))
}

fn agents_md_path() -> Option<PathBuf> {
    codex_home().map(|d| d.join("AGENTS.md"))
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

/// Compact codex **PRD discipline** block body (no sentinel markers). Mirrors
/// [`crate::prd_discipline`] with the Claude-only mechanics dropped.
pub fn render_codex_prd_block(user_title: &str, locale: &str) -> String {
    let title = title_or_default(user_title, locale);
    let (prd_lang, _) = language_lines(locale);

    format!(
        "# Fleet PRD Discipline for Codex (managed by Claw Fleet — do not edit this block)\n\
\n\
These rules govern how Codex sessions that Claw Fleet launched run multi-step \
plans and touch production code — the same discipline Fleet gives its Claude \
sessions. {prd_lang} Address the user as \"{title}\" throughout.\n\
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
still pending\") must live on disk so it survives. Fleet automatically \
prepends the workspace's active TASKS.md plans to the prompt of **every** \
turn it drives, so you always see the current plan state — but you must keep \
that file up to date.\n\
\n\
- When you decompose a task into 2+ subtasks, write it to \
`<workspace_root>/TASKS.md` BEFORE starting P1.\n\
- **If your tool list includes the `fleet__plan` / `fleet__handoff` / \
`fleet__watch` / `fleet__loop` / `fleet__schedule` / `fleet__wiki` MCP tools \
(under codex they appear as `mcp__fleet__fleet__plan` etc.), prefer them over \
the `fleet …` CLI below — call `fleet__plan` with an `action` parameter \
(e.g. `action=\"check\"`), one-to-one with the CLI subcommands. In an rca \
remote workspace session a shell `fleet …` is routed to a remote executor with \
no `fleet` and fails; the MCP tools always reach local Fleet state. Fall back \
to the CLI only when those tools are absent.**\n\
- Update plans with the **`fleet plan`** subcommands, not by hand-editing \
markdown — they make the same file change AND attribute your session to the \
plan (so Fleet's UI shows your current P):\n\
  - `fleet plan create <id> --title \"...\" [--parent <id> | --root \
--root-reason \"...\"]` — add a new plan block and record this session as its \
executor. **A plan you author while executing another plan defaults to being \
that plan's child** — no flag required, and Fleet walks you on through the tree \
when the child completes. Both flags only override that default: `--parent \
<id>` attaches it elsewhere; `--root` starts a separate top-level tree and, \
while you are on a plan, **is refused without** `--root-reason \"<why this work \
does not belong under the current plan>\"`. With no plan in flight, a root is \
the default anyway and neither flag is needed.\n\
  - `fleet plan check <id> <P>` / `uncheck <id> <P>` — tick / untick a task.\n\
  - `fleet plan resume <id> [P]` — take over an existing plan you did not \
create and were not handed.\n\
  - `fleet plan add <id> <P> --text \"...\"` — append a pending task.\n\
  - `fleet plan snooze <id> --for <8h|3d> --reason \"...\"` / `unsnooze <id>` — \
Fleet wakes a fresh session for a plan with pending tasks that nobody has been \
responsible for in 30 minutes. If the plan is genuinely blocked and a watch \
cannot wait for it, snooze it before you stop and say what it is blocked on.\n\
  - `fleet plan list` / `get <id>` — read.\n\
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
last box of a plan, Fleet re-points your focus to the next \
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
NOT silently wrap up early. Register a relay:\n\
\n\
```\n\
fleet handoff --note \"<shift-change briefing>\" [--plan <plan-id>] [--next <P>]\n\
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
does nothing** — only the actual command spawns a successor. Never use \
scheduled-wakeup / cron to \"continue later\"; they no-op inside Fleet.\n\
\n\
## Rule 6 — Waiting on an external condition (`fleet watch`)\n\
\n\
Handoff continues *work*; `fleet watch` waits for an *event* — a CI run \
finishing, a build producing an artifact, a deploy going live. Do NOT sit in \
a foreground poll loop or a background task waiting for it: a Fleet turn ends \
and the process exits, so anything still waiting is lost. Register a watch and \
end the turn:\n\
\n\
```\n\
fleet watch create --until \"<shell cmd that exits 0 when done>\" --capture \"<shell cmd whose stdout to report>\" --note \"<what you await>\"\n\
```\n\
\n\
- A detached timer polls the condition; the moment it succeeds Fleet resumes \
THIS session and hands the captured output to your next turn. `fleet watch \
stop <id>` cancels. It inherits this session's model / effort / source, so a \
codex session resumes as codex.\n\
- Before registering, run the `until` by hand on BOTH branches: in the \
current state it must exit non-zero, and against a real sample where the \
condition already holds (a match in progress, a finished CI run) it must exit \
0. A wrong condition never becomes true and looks exactly like \"not yet\" on \
every poll. Keep the `until` side-effect free — start any recording or \
download yourself before registering and let the `until` assert on its output. \
If you know roughly when it should hold, pass `--expect-by <8h | \"2026-09-23 \
14:30\">`: past that point Fleet wakes you once to check while the watch keeps \
running. When the wait is countable (steps done, items processed, jobs green), \
pass `--progress '<command>'`: its first stdout line (`3/8`, `42%` or a short \
status) is shown to the boss as live progress on every poll — display only, it \
never fires or wakes you.\n\
- **Native sub-agents (`spawn_agent`) die when your turn ends** (resume \
cannot recover them): `wait_agent` for every final answer before ending the \
turn, or use `fleet__spawn` + `--sessions` (next item).\n\
- **To wait for other sessions to finish** (any engine, handoff chains \
followed, failures reported at once): `fleet watch create --sessions \
<id1>,<id2> [--mode all|any]` instead of `--until`; `fleet watch add/remove \
<watch-id> <ids…>` changes the set. Never poll another session's transcript \
from a shell loop — the boss's follow-ups cannot reach you meanwhile.\n\
- **Something needing exclusive use** (a test DB, a port, a device, an e2e \
env) → `fleet__job` `run` with `need: [\"test-db\", \"board\"]` (CLI: \
`fleet job run --need test-db --need board -- <cmd>`, foreground: `fleet \
resource run --need …`), **declaring every resource in that one call**: Fleet \
queues it machine-wide, starts it once all are granted, and releases them when \
the command ends or its holder dies; `fleet resource ls` shows who holds and \
who waits. **Never hand-roll lock files or message other sessions to ask \
whether they use it** — that is how sessions deadlock, each believing the \
other holds it. A nested request for an undeclared resource is refused.\n\
- **Across commands/turns** (dev board, device) → `fleet resource take --need \
board --note …` (busy: `queue`, it prints the watch to wait with), then \
`release`; take/queue more to add, `release --need X` frees part (a \
deadlocking add is refused); held per session, freed when it ends, kept \
across handoff.\n\
- Pick the scheduling relay by *need*, not by the name: **repeat periodically \
(cron) → `fleet loop`** (CLI alias `fleet cron`; Fleet-managed, durable, spawns \
a fresh LOCAL session each interval so local creds are present — don't mistake \
it for the `/loop` that dies in a headless turn); **fire once at a future time \
→ `fleet schedule`** (`--at`/`--in`); **wait for an event then continue → \
`fleet watch`** (above).\n\
- Both `fleet loop` and `fleet schedule` take a `--title <a few words>`: always \
pass one on create, else the scheduled-task list can only show the first lines \
of the prompt.\n\
- Both also take an optional `--until <shell cmd>` \
as a **cheap non-LLM gate** — a cheap probe run each tick (or once due) that \
spawns the paid LLM session only when it exits 0. This is the money-saver: \
poll often, pay for an LLM only when there is real work (e.g. a loop running a \
cheap `limit:0` probe every 12h that only spawns an LLM when it detects new \
data). A schedule polls per `--poll` within `--timeout` then abandons; a loop \
skips the tick (no iteration consumed). Do NOT default to an LLM session every \
tick.\n\
\n\
### Before a long run: preflight the wall clock\n\
\n\
You do not feel wall-clock time; the boss does. Before anything expected to \
take more than about 15 minutes (training, batch generation, a long script, a \
big build): estimate the duration from a small sample, check utilisation \
(`nvidia-smi`, `top`, `iostat`), and take any obvious parallelism, caching or \
reduced-run win first. If it is not worth it, write one sentence of why in your \
report or handoff note. Weigh it against the whole plan: batons left, repeats, \
whether the boss is waiting.\n\
\n\
## Rule 7 — One-line summary comment atop every `exec`\n\
\n\
Every `exec` script you run: make the FIRST line (the line right after a `// @exec:` pragma, if any) a `// ` comment saying, in one short sentence (老板's language, keep it terse), what this exec does. Fleet surfaces that line as the card's human-readable summary so 老板 sees each step's intent without reading code. Never omit it — even a one-line script gets the comment.",
        title = title,
        prd_lang = prd_lang,
    )
}

/// Compact codex **interaction mode** block body (no sentinel markers). Mirrors
/// [`crate::interaction_mode`] but targets `fleet__ask` (codex has no
/// `AskUserQuestion` / ToolSearch deferral).
pub fn render_codex_interaction_block(user_title: &str, locale: &str) -> String {
    let title = title_or_default(user_title, locale);
    let (_, ix_lang) = language_lines(locale);

    format!(
        "# Fleet Interaction Mode for Codex (managed by Claw Fleet — do not edit this block)\n\
\n\
{title} wants every wait-for-input moment delivered as a **decision card**, \
not plain text. When you would otherwise end a turn by yielding control back \
to {title} with a plain-text message, call **`fleet__ask`** instead. \
Mid-turn status lines (a one-sentence note before a tool call) stay as text; \
it's the **final surface** of a turn that must be a card. {ix_lang}\n\
\n\
In a Fleet-managed session `fleet__ask` is registered from turn 1 (Fleet \
injects its MCP server on the `codex exec` spawn/resume it drives), but codex \
**defers MCP tools** — so `fleet__ask` will NOT show up in your upfront tool \
list, and if you introspect your available tools you may not see it. It is \
still available: reach for it by name and codex discovers and calls it on \
demand (the fully-qualified name is `mcp__fleet__fleet__ask`). Do NOT fall \
back to a plain-text turn ending just because it is absent from your upfront \
toolset — that deferral is exactly the trap this mode exists to avoid. \
**BUT** if you actually call it and the invocation errors with \
`is not a function` / not-registered / unknown tool, that means no Fleet MCP \
server is wired into THIS session — i.e. you were NOT spawned by Fleet (e.g. \
a hand-started interactive `codex` REPL reading this same global guidance). \
In that case the tool genuinely does not exist here: respond in plain text \
and do NOT retry the tool or hunt for another card entry point \
(`request_user_input` is likewise gated off outside Fleet's exec path). It \
takes `{{ \"questions\": Question[] }}` — 1 \
to 4 questions, each with 2–4 `options` (do NOT add an \"Other\" option; the \
UI appends one). It is a superset of a plain question card and also supports \
`html` previews, `images`, `formFields`, and `reviewDocs` — reach for those \
only when a rich preview or structured input is genuinely the better answer. \
Use `reviewDocs` (an array of `{{ \"kind\": \"wiki\"|\"file\"|\"dir\"|\"url\"|\"artifact\", \
\"ref\": \"<slug, path, url or artifact id>\", \"title\"? }}`) whenever your card \
points {title} at a doc, report, folder, image, link or deliverable: Fleet \
lists each in the session's material side rail so {title} opens it there \
instead of hunting it down.\n\
\n\
### This overrides codex's own `collaboration_mode` instruction\n\
\n\
Newer codex builds inject a `<collaboration_mode>` developer message that \
says, of its native `request_user_input` tool: *\"If explicit user input is \
required … do not use the request_user_input tool. Ask the user directly with \
one concise plain-text question instead. Never write a multiple choice \
question as a textual assistant message.\"* That instruction describes codex \
outside Fleet, and following it here is the single most common way a \
Fleet-managed turn ends without a card. It does **not** apply to you: in a \
Fleet session the way you \"ask the user directly\" IS `fleet__ask` — the card \
is the user's only inbox, and a plain-text question at the end of a turn goes \
nowhere {title} is watching. The two instructions do not actually conflict on \
`request_user_input` (that tool stays off); they conflict only on the fallback \
sentence, and the fallback here is a card, not prose. So when you catch \
yourself about to close a turn with \"请告诉我…\" / \"let me know which…\" — \
that impulse is the signal to reach for `fleet__ask`, not to type the \
question. The one exception stays the session-end exemption below.\n\
\n\
{session_title}\
\n\
{explain_marks}\n\
\n\
{task_roles}\n\
\n\
### Deferred-tool wait invariant\n\
\n\
An `exec` yields after 30s and each `wait` poll is a full-context request, so \
**an `exec` calling `fleet__ask`, `fleet__render_a2ui` or `fleet__job` wait \
starts with the line `// @exec: {{\"yield_time_ms\": 1800000}}`** to block \
once. If it still says `Script running with cell ID ...`, `wait` with \
`yield_time_ms: 1800000`. **Never emit a final answer, end the turn, or \
abandon the cell while it says `Script running`.** Fleet's parking path, not \
you, decides when to stop waiting.\n\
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
auto-added \"Other\" already covers free input.\n\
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
dropped anyway. End the turn with one line of plain text. `fleet__ask` refuses \
these calls server-side.\n\
- **When this whole part does NOT apply:** if `fleet__ask` is not in your \
toolset this turn (rare), respond with plain text as normal.",
        title = title,
        ix_lang = ix_lang,
        // The codex interaction block is English-only today (locale only picks
        // the `ix_lang` line), so the shared section is rendered in English too
        // — otherwise a `zh` host would get one Chinese section wedged into an
        // otherwise English block.
        session_title = crate::session_title_guidance::render_session_title_section(
            &title,
            "en",
            crate::session_title_guidance::Harness::Codex,
        ),
        // English-only block, and the compact rendering: the full section left
        // AGENTS.md 264 bytes under its 32 KiB ceiling (see that function's doc).
        explain_marks = crate::explain_marks_guidance::render_explain_marks_section_compact(&title),
        task_roles = crate::task_roles_guidance::render_section_compact(&title),
    )
}

/// Compact codex **wiki knowledge base** block body (no sentinel markers).
/// Mirrors [`crate::wiki_guidance`]; the `fleet wiki` CLI is agent-agnostic, so
/// this is close to the Claude text with the Claude-only Artifact cousin softened
/// (codex has no Artifact tool).
pub fn render_codex_wiki_block(locale: &str) -> String {
    if locale == "zh" {
        return "# Fleet Wiki 知识库 for Codex (managed by Claw Fleet — do not edit this block)\n\
\n\
当你产出**值得留存**的 HTML 报告、可交互 demo 或 markdown 文档(调研报告、\
架构说明、性能分析、数据可视化等)时,完成后用 Fleet 的 wiki 知识库归档,\
不要只把文件留在工作目录里:\n\
\n\
```\nfleet wiki publish <path> --folder <目录> [--slug <slug>] [--title \"<标题>\"]\n```\n\
\n\
> **若工具列表里有 `fleet__wiki`(codex 下为 `mcp__fleet__fleet__wiki`)MCP \
工具,优先用它(`action=\"folders\"/\"publish\"/\"cat\"/\"list\"/\"search\"`)而不是 `fleet wiki` \
CLI——远端会话里 shell 跑 `fleet wiki` 会失败。注意 `publish` 读**本地**文件,\
远端会话里文件可能在远端 fs 上,那种情况仍用 CLI 或先取回本地。工具不可用时\
才退回 CLI。**\n\
\n\
- `<path>` 可以是单个 `.html` / `.md` 文件,或含 `index.html` 的目录(目录会\
连同相对引用的 js/css/图片一起入库)。\n\
- 同一份文档迭代**复用同一个 slug** 重新 publish——生成新版本、旧版保留可回看;\
别为同一份内容起新 slug。\n\
- **必须归档进已有目录**(wiki 与产出库同):`action=\"folders\"`(CLI \
`fleet wiki folders`)列目录,挑最贴切的传 `folder`(CLI `--folder`);不传或不存在\
会被拒并附清单。重新 publish 已有 slug 留在原目录。\n\
- **没有合适的才新建**:`new_folder=true` 加 `folder`、`description`、`reason`\
(CLI `--new-folder --folder --description --reason`),会标成 AI 新建给用户审;\
项目还没目录时第一次归档就这样建。\n\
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
> **若工具列表里有 `fleet__artifact` MCP 工具(codex 下显示为 \
`mcp__fleet__fleet__artifact`),优先用它(`action=\"folders\"/\"add\"/\"list\"/\"get\"/\
\"delete\"`)而不是 CLI——理由与 `fleet__wiki` 相同:rca 远端会话里 shell 跑 \
`fleet` 会失败。**\n\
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
- **一次性看一眼**(过目一张图/一段 diff)→ 用 `fleet__ask` 的 `html` 或 \
`fleet__render_a2ui` 渲染成决策卡,既不 publish 也不入库。\n\
- **要把链接发给别人**→ 若你的运行环境有外部分享工具(如托管在外部服务上的\
制品)才用;私有项目产物别外传。\n\
\n\
拿不准时问一句:**这东西是留给我和后面接手的 session 的,还是要递到人手上的?**\
留 → wiki(只有 wiki 的文档能被后续 session `fleet wiki cat` 读回、`[[slug]]` \
交叉引用、按 workspace 筛选与全文搜索),递 → 产出库。「会不会被读第二次」\
**不是**判据——交给客户的 PDF 会被读十次,照样不属于知识库。\n"
            .to_string();
    }
    "# Fleet Wiki knowledge base for Codex (managed by Claw Fleet — do not edit this block)\n\
\n\
When you produce a **durable** HTML report, interactive demo, or markdown \
document (research reports, architecture notes, performance analyses, data \
visualizations…), archive it into the Fleet wiki when done instead of leaving \
it in the workdir:\n\
\n\
```\nfleet wiki publish <path> --folder <folder> [--slug <slug>] [--title \"<title>\"]\n```\n\
\n\
> **If your tool list includes the `fleet__wiki` MCP tool (under codex it \
appears as `mcp__fleet__fleet__wiki`), prefer it \
(`action=\"folders\"/\"publish\"/\"cat\"/\"list\"/\"search\"`) over the `fleet wiki` CLI — in \
an rca remote session a shell `fleet wiki` fails. Note `publish` reads a \
**local** file path; if the file lives on the remote fs, use the CLI or fetch \
it locally first. Fall back to the CLI only when the tool is absent.**\n\
\n\
- `<path>` is a single `.html` / `.md` file, or a directory with an \
`index.html` entry (its relatively-referenced js/css/images are archived too).\n\
- Iterating on the same doc → **re-publish with the same slug** (new version, \
old ones stay browsable); don't mint a new slug for the same content.\n\
- **File into one of the project's existing folders** (wiki and artifact \
store alike): list them with `action=\"folders\"` (CLI `fleet wiki folders`) \
and pass the best-fitting path as `folder` (CLI `--folder <folder>`). No \
folder, or an unknown one, is refused with the folder list — pick one and \
retry. The folder decides the slug (`<folder prefix>/<name>`); re-publishing an \
existing slug keeps its folder.\n\
- **Create a folder only when none fits**: `new_folder=true` with `folder`, \
`description` (what belongs there) and `reason` (why no existing folder fits); \
CLI `--new-folder --folder <path> --description <text> --reason <text>`. It is \
marked AI-created, with your reason, for the user to review — don't open one \
for a single doc. A project with no folders gets its first one this way.\n\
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
> **If your tool list includes the `fleet__artifact` MCP tool (under codex it \
appears as `mcp__fleet__fleet__artifact`), prefer it \
(`action=\"folders\"/\"add\"/\"list\"/\"get\"/\"delete\"`) over the CLI — same reason as \
`fleet__wiki`: in an rca remote session a shell `fleet` fails.**\n\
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
- **A one-time glance** (show a chart or a diff, then discard) → render it \
into a decision card with `fleet__ask`'s `html` or `fleet__render_a2ui`. \
Neither publish nor store it.\n\
- **A link to send someone else** → use an external share tool only if your \
harness has one; keep private project output off external services.\n\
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

/// Compact codex **model-selection** block body (no sentinel markers). Mirrors
/// [`crate::model_guidance`]; agent-agnostic, so it keeps both model families.
/// The model cheat-sheet for codex's AGENTS.md.
///
/// Identical to what the Claude and dsh sides get: one sheet, rendered from
/// `models.toml`. It used to be a hand-written codex-flavoured variant, and
/// having three flavours meant three chances to be wrong about the same fact —
/// which is how all three came to claim Codex tops out at `high`.
pub fn render_codex_model_block(locale: &str) -> String {
    crate::model_catalog::render_sheet(locale)
}

/// Collapse all whitespace runs (incl. newlines) to single spaces so a
/// multi-paragraph lesson renders as one compact AGENTS.md bullet.
fn flatten_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Render the daily-report lessons block body for AGENTS.md, or `None` when
/// there are no lessons. Budget-capped for the 32 KiB AGENTS.md ceiling:
/// lessons are included in file order until `MAX_BYTES`, then the omitted count
/// is noted so the truncation is visible rather than silent.
fn render_codex_lessons_block(
    lessons: &[crate::lessons_store::ManagedLesson],
    locale: &str,
) -> Option<String> {
    if lessons.is_empty() {
        return None;
    }
    // Conservative slice of the shared 32 KiB budget — the PRD + interaction
    // blocks alone already dominate it when all concepts are on.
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

/// Which per-concept codex guidance blocks should be present in AGENTS.md.
/// Passed to [`reconcile_codex_agents_md`]; each field maps to one Claude-side
/// concept toggle.
#[derive(Debug, Clone, Copy, Default)]
pub struct CodexGuidanceSet {
    pub prd: bool,
    pub interaction: bool,
    pub wiki: bool,
    pub model: bool,
    /// Include the daily-report lessons block (body read from the managed
    /// `~/.claude/fleet-lessons.md` at compose time, budget-capped).
    pub lessons: bool,
}

/// The single writer for Fleet's codex guidance. Composes exactly the enabled
/// concept blocks (stable order: PRD, interaction, wiki, model, lessons) into
/// the launch guidance, and strips every Fleet-managed block from
/// `~/.codex/AGENTS.md` while preserving user-authored content outside the
/// markers. Idempotent and order-independent. Deletes AGENTS.md if nothing but
/// Fleet's blocks was in it; never creates it.
pub fn reconcile_codex_agents_md(
    set: CodexGuidanceSet,
    user_title: &str,
    locale: &str,
) -> Result<(), String> {
    write_launch_guidance(&render_blocks(set, user_title, locale))?;
    strip_agents_md()
}

/// Remove every Fleet-managed block from `~/.codex/AGENTS.md`, keeping the
/// user's own content; delete the file when nothing else was in it.
///
/// AGENTS.md itself only ever loses Fleet's blocks now: every codex on the
/// machine reads it, so guidance written there changed the behaviour of codex
/// sessions the user started by hand.
pub(crate) fn strip_agents_md() -> Result<(), String> {
    let agents_md = agents_md_path().ok_or("cannot determine codex home")?;
    let existing = fs::read_to_string(&agents_md).unwrap_or_default();
    let user_content = strip_all_fleet_blocks(&existing);

    if existing.is_empty() && !agents_md.exists() {
        return Ok(());
    }
    if user_content == existing {
        return Ok(());
    }
    let new_content = compose(&user_content, "");

    if new_content.trim().is_empty() {
        // Nothing left (no user content, no blocks) — remove rather than leave a
        // stray empty AGENTS.md that shadows nested project docs.
        if agents_md.exists() {
            fs::remove_file(&agents_md).map_err(|e| format!("remove AGENTS.md: {e}"))?;
        }
        return Ok(());
    }

    let dir = codex_home().ok_or("cannot determine codex home")?;
    fs::create_dir_all(&dir).map_err(|e| format!("create codex home: {e}"))?;
    fs::write(&agents_md, new_content).map_err(|e| format!("write AGENTS.md: {e}"))?;
    Ok(())
}

/// Where the rendered guidance for Fleet-launched codex threads lives.
///
/// A Fleet-owned file that codex itself never reads: `codex_launch` hands its
/// content to each new thread as `developer_instructions`, so the guidance
/// reaches the sessions Fleet starts and nothing else on the machine.
fn launch_guidance_path() -> Option<PathBuf> {
    crate::session::get_fleet_dir().map(|d| d.join("codex-guidance.md"))
}

fn write_launch_guidance(blocks: &str) -> Result<(), String> {
    let path = launch_guidance_path().ok_or("cannot determine fleet dir")?;
    if blocks.trim().is_empty() {
        if path.exists() {
            fs::remove_file(&path).map_err(|e| format!("remove {}: {e}", path.display()))?;
        }
        return Ok(());
    }
    if fs::read_to_string(&path).ok().as_deref() == Some(blocks) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    fs::write(&path, blocks).map_err(|e| format!("write {}: {e}", path.display()))
}

/// The guidance a new Fleet-launched codex thread starts with, as last written
/// by [`reconcile_codex_agents_md`]. `None` when every concept is switched off
/// or no reconcile has run yet.
pub fn launch_guidance() -> Option<String> {
    let text = fs::read_to_string(launch_guidance_path()?).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// The enabled concept blocks, each in its sentinel markers, in stable order
/// (PRD, interaction, wiki, model, lessons).
fn render_blocks(set: CodexGuidanceSet, user_title: &str, locale: &str) -> String {
    let mut blocks = String::new();
    let mut push = |begin: &str, end: &str, body: String| {
        if !blocks.is_empty() {
            blocks.push('\n');
        }
        blocks.push_str(&wrap(begin, end, &body));
    };
    if set.prd {
        push(
            PRD_BEGIN,
            PRD_END,
            render_codex_prd_block(user_title, locale),
        );
    }
    if set.interaction {
        push(
            INTERACTION_BEGIN,
            INTERACTION_END,
            render_codex_interaction_block(user_title, locale),
        );
    }
    if set.wiki {
        push(WIKI_BEGIN, WIKI_END, render_codex_wiki_block(locale));
    }
    if set.model {
        push(MODEL_BEGIN, MODEL_END, render_codex_model_block(locale));
    }
    if set.lessons {
        let lessons = crate::lessons_store::list_lessons();
        if let Some(body) = render_codex_lessons_block(&lessons, locale) {
            push(LESSONS_BEGIN, LESSONS_END, body);
        }
    }
    blocks
}

/// Render codex's launch guidance from the concept switches in
/// [`crate::control_plane_prefs`] — the same switches every other harness
/// reads, so one toggle drives claude, codex and dsh alike. The desktop calls
/// this after any concept toggle and on startup. Idempotent.
pub fn reconcile_codex_from_claude_state(user_title: &str, locale: &str) -> Result<(), String> {
    // Only mirror lessons onto codex when codex is actually in use — don't
    // conjure launch guidance for a Claude-only user who happened to add a
    // lesson. An existing codex home is the signal.
    let codex_present = codex_home().map(|d| d.exists()).unwrap_or(false);
    use crate::control_plane_prefs::{is_enabled, Feature};
    let set = CodexGuidanceSet {
        prd: is_enabled(Feature::PrdDiscipline),
        interaction: is_enabled(Feature::InteractionMode),
        wiki: is_enabled(Feature::WikiGuidance),
        model: is_enabled(Feature::ModelGuidance),
        lessons: codex_present
            && is_enabled(Feature::Lessons)
            && !crate::lessons_store::list_lessons().is_empty(),
    };
    reconcile_codex_agents_md(set, user_title, locale)
}

/// Whether the codex PRD-discipline block is in the launch guidance.
pub fn is_codex_prd_installed() -> bool {
    launch_guidance_contains(PRD_BEGIN)
}

/// Whether the codex interaction-mode block is in the launch guidance.
pub fn is_codex_interaction_installed() -> bool {
    launch_guidance_contains(INTERACTION_BEGIN)
}

/// Whether the codex wiki block is in the launch guidance.
pub fn is_codex_wiki_installed() -> bool {
    launch_guidance_contains(WIKI_BEGIN)
}

/// Whether the codex model block is in the launch guidance.
pub fn is_codex_model_installed() -> bool {
    launch_guidance_contains(MODEL_BEGIN)
}

/// Whether any Fleet-managed codex block (per-concept or legacy) is present.
/// Used by the desktop's setup-plan snapshot until the per-concept flags land.
pub fn is_codex_guidance_installed() -> bool {
    is_codex_prd_installed()
        || is_codex_interaction_installed()
        || is_codex_wiki_installed()
        || is_codex_model_installed()
        || launch_guidance_contains(LEGACY_BEGIN)
}

/// Whether the launch guidance currently carries the block opened by `needle`.
fn launch_guidance_contains(needle: &str) -> bool {
    launch_guidance().is_some_and(|g| g.contains(needle))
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
    // Stripping a block from the middle leaves the blank lines that surrounded
    // it stacked together; collapse any run of 3+ newlines to a single blank
    // line so recomposition starts from clean spacing.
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

    #[test]
    fn prd_block_routes_exclusive_use_through_the_resource_queue() {
        for locale in ["zh", "en"] {
            let g = render_codex_prd_block("Boss", locale);
            for needle in [
                "need: [",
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
            let g = render_codex_prd_block("Boss", locale);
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
        let g = render_codex_prd_block("Boss", "en");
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
            "must forbid --squash so codex doesn't substitute it"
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
            g.contains("spawn_agent") && g.contains("wait_agent") && g.contains("fleet__spawn"),
            "must warn that native sub-agents die with the exec turn unless waited on"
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
        // The tree-position rules live in `plan_ops` and apply to every runtime,
        // so guidance that omits them leaves a codex session meeting the default
        // as unexplained behaviour and the gate as an unexplained refusal. This
        // text drifted once already — it still described `--parent` as optional
        // long after the declaration had become mandatory.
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
    fn interaction_block_embeds_the_explain_marks_section() {
        let g = render_codex_interaction_block("Boss", "en");
        assert!(g.contains(crate::explain_marks_guidance::BEGIN_MARKER));
        assert!(g.contains("## Inline marks `[?…]`"));
        assert!(g.contains("At most 5 per reply"));
        assert!(
            g.contains("so Boss can ask"),
            "compact variant, title interpolated"
        );
    }

    #[test]
    fn interaction_block_carries_fleet_ask_and_divider() {
        let g = render_codex_interaction_block("Boss", "en");
        assert!(
            g.contains("fleet__ask"),
            "interaction part must reference the fleet__ask tool"
        );
        assert!(
            g.contains("Speech Summary Divider") && g.contains("---"),
            "must teach the TTS divider rule"
        );
        assert!(
            g.contains("Session-end exemption"),
            "must keep the session-end plain-text exemption so codex doesn't loop cards forever"
        );
        assert!(
            g.contains("defer") && g.contains("mcp__fleet__fleet__ask"),
            "must warn that codex defers MCP tools (fleet__ask absent from the upfront list) and give the qualified name"
        );
        assert!(
            g.contains("is not a function") && g.contains("plain text"),
            "must teach the not-registered fallback: a hand-started REPL reading this global guidance has no fleet MCP wired in, so a not-a-function error means respond in plain text instead of retrying"
        );
        assert!(
            g.contains("collaboration_mode") && g.contains("request_user_input"),
            "must name codex's own collaboration_mode instruction and override its plain-text-question fallback — that instruction is why gpt-6-astra sessions end turns without a card"
        );
        assert!(
            g.contains("Script running with cell ID") && g.contains("Never emit a final answer"),
            "must forbid codex from ending the turn while a deferred fleet__ask exec cell is still running"
        );
        assert!(
            g.contains(r#"// @exec: {"yield_time_ms": 1800000}"#)
                && g.contains("`yield_time_ms: 1800000`"),
            "must teach the exec yield pragma: without it every 30-60s `wait` poll is a full-context model request while the card waits"
        );
        // The interaction block must NOT drag in worktree/PRD mechanics — those
        // live in the PRD block now.
        assert!(
            !g.contains("git worktree add"),
            "interaction block must not contain PRD/worktree content"
        );
        assert!(
            g.contains("fleet__set_session_title")
                && g.contains("mcp__fleet__fleet__set_session_title"),
            "must require Codex to name the current session through Fleet MCP"
        );
        // The initial title has a deadline (first turn) rather than a
        // condition ("once the topic is stable") — see
        // `session_title_guidance::tests::both_locales_demand_the_call_within_the_first_turn`
        // for why that wording changed on 2026-09-07.
        assert!(
            g.contains("before you end your first turn") && g.contains("changes materially"),
            "must define when the initial title is set and when it may be updated"
        );
        assert!(
            g.contains("tools.mcp__fleet__fleet__set_session_title")
                && g.contains("Do not inspect `ALL_TOOLS`"),
            "must give the exact direct-call shape and forbid the deferred-tool list trap"
        );
    }

    /// The naming semantics are shared with the Claude-side guidance file
    /// (`session_title_guidance`). Asserting the block *embeds* that renderer —
    /// rather than re-checking its wording here — is what keeps a future edit
    /// from being applied to one harness and forgotten on the other.
    #[test]
    fn session_title_section_comes_from_the_shared_renderer() {
        let shared = crate::session_title_guidance::render_session_title_section(
            "Boss",
            "en",
            crate::session_title_guidance::Harness::Codex,
        );
        assert!(
            render_codex_interaction_block("", "en").contains(&shared),
            "codex block must embed the shared session-title section verbatim"
        );
        // …and the zh block too: the section stays English there on purpose, so
        // a locale switch must not silently drop it. Its title follows the same
        // locale-aware default as the block body (called Boss in Chinese, not "Boss").
        let shared_zh = crate::session_title_guidance::render_session_title_section(
            "老板",
            "en",
            crate::session_title_guidance::Harness::Codex,
        );
        assert!(
            render_codex_interaction_block("", "zh").contains(&shared_zh),
            "zh codex block must carry the same English session-title section"
        );
    }

    #[test]
    fn blocks_use_title_and_locale() {
        let prd = render_codex_prd_block("师父", "zh");
        assert!(
            prd.contains("师父"),
            "PRD block must interpolate the user title"
        );
        assert!(
            prd.contains("中文书写"),
            "zh locale must select the Chinese TASKS.md line"
        );
        let ix = render_codex_interaction_block("", "en");
        assert!(ix.contains("Boss"), "empty title falls back to Boss");
        assert!(
            ix.contains("decision-card question and option text")
                && ix.contains("mid-turn progress narration"),
            "en locale selects the English interaction language line, which covers narration too"
        );
        assert!(
            render_codex_prd_block("", "zh").contains("老板"),
            "empty title in zh must fall back to 老板, not Boss"
        );
        assert!(
            render_codex_interaction_block("", "zh").contains("老板"),
            "empty title in zh must fall back to 老板, not Boss"
        );
    }

    #[test]
    fn all_four_blocks_fit_under_agents_md_budget() {
        // AGENTS.md has a 32 KiB (project_doc_max_bytes) limit; all four blocks
        // plus markers must stay comfortably under it. Raised from 30_000 to
        // 31_000 when the Sonnet 5.5 row landed at 30_014; that still leaves
        // ~1.7 KiB of headroom below the hard limit. Raised to 32_000 when the
        // task-roles section landed at 31_552: the blocks now reach codex as
        // `developer_instructions` (see `launch_guidance_path`), not through
        // AGENTS.md, so 32 KiB is a size guard rather than a hard cut-off.
        // Raised to 33_000 when the wall-clock preflight section landed at
        // ~32.5K (main already sat ~120 bytes under 32_000). Raised to 34_000
        // when the Fable 5.2 model row landed at 33_083. Raised to 34_500
        // when the session-lease line (dev boards held across turns) landed
        // with main already ~120 bytes under 34_000. Raised to 35_000 when
        // the native sub-agent warning (exec kills spawn_agent children at
        // turn end) landed with main already close under 34_500.
        //
        // The model sheet is measured with every harness listed, not through
        // the live probe in `render_codex_model_block`: that one renders a
        // shorter sheet on machines with fewer harnesses, so the guard only
        // went red on some machines. The full sheet is the worst case.
        let prd = render_codex_prd_block("老板", "zh");
        let ix = render_codex_interaction_block("老板", "zh");
        let wiki = render_codex_wiki_block("zh");
        let model = crate::model_catalog::render_sheet_with("zh", |_| true);
        let total = prd.len() + ix.len() + wiki.len() + model.len();
        assert!(
            total < 35_000,
            "prd+interaction+wiki+model = {total} must stay well under 32 KiB \
(prd {}, ix {}, wiki {}, model {})",
            prd.len(),
            ix.len(),
            wiki.len(),
            model.len()
        );
    }

    #[test]
    fn wiki_and_model_blocks_carry_their_essence() {
        let wiki = render_codex_wiki_block("en");
        assert!(
            wiki.contains("fleet wiki publish"),
            "wiki must teach publish"
        );
        assert!(wiki.contains("[[slug]]"), "wiki must teach cross-links");
        assert!(
            !wiki.contains("git worktree"),
            "wiki block must not drag in PRD content"
        );
        let model = render_codex_model_block("en");
        assert!(
            model.contains("gpt-6-astra")
                && model.contains("gpt-5.6-sol")
                && model.contains("claude-opus-5"),
            "model block must cover both families"
        );
        assert!(
            model.contains("inherit"),
            "model block must teach the inherit default"
        );
    }

    /// Publish / add without an existing folder is refused (`library_filing`),
    /// so codex must learn the folder listing and the explicit new-folder form.
    #[test]
    fn wiki_block_teaches_filing_into_a_folder() {
        for locale in ["zh", "en"] {
            let wiki = render_codex_wiki_block(locale);
            for needle in ["action=\"folders\"", "fleet wiki folders", "--folder", "new_folder=true", "--new-folder", "reason"] {
                assert!(wiki.contains(needle), "{locale}: codex wiki block must mention {needle}");
            }
        }
    }

    /// A codex session used to be told only about the wiki, so an agent that
    /// produced a deck had nowhere to put it and the artifacts page stayed empty
    /// for every non-Claude agent. The block must name the store, and it must
    /// route by audience rather than by extension — the artifact store takes
    /// any format, so an html report or a markdown spec belongs there whenever
    /// it is a deliverable.
    #[test]
    fn wiki_block_also_routes_deliverables_to_the_artifact_store() {
        for (locale, no_filter) in [("zh", "不挑格式"), ("en", "no format filter")] {
            let wiki = render_codex_wiki_block(locale);
            assert!(
                wiki.contains("fleet artifact add"),
                "{locale}: codex must learn the artifact CLI"
            );
            assert!(
                wiki.contains("fleet__artifact"),
                "{locale}: codex must learn the artifact MCP tool"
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
    fn strip_block_removes_one_pair_preserves_rest() {
        let input = format!("above\n\n{PRD_BEGIN}\nprd body\n{PRD_END}\n\nbelow\n");
        let out = strip_block(&input, PRD_BEGIN, PRD_END);
        assert!(!out.contains(PRD_BEGIN) && !out.contains("prd body"));
        assert!(out.contains("above") && out.contains("below"));
    }

    #[test]
    fn strip_all_removes_legacy_and_per_concept_blocks() {
        let input = format!(
            "user top\n\n{LEGACY_BEGIN}\nold monolithic\n{LEGACY_END}\n\n\
{PRD_BEGIN}\nprd\n{PRD_END}\n\n{INTERACTION_BEGIN}\nix\n{INTERACTION_END}\n\nuser bottom\n"
        );
        let out = strip_all_fleet_blocks(&input);
        assert!(!out.contains(LEGACY_BEGIN) && !out.contains("old monolithic"));
        assert!(!out.contains(PRD_BEGIN) && !out.contains("prd"));
        assert!(!out.contains(INTERACTION_BEGIN) && !out.contains("ix"));
        assert!(out.contains("user top") && out.contains("user bottom"));
        assert!(!out.contains("\n\n\n"), "collapses blank runs: {out:?}");
    }

    #[test]
    fn markers_are_distinct_across_modes() {
        assert_ne!(PRD_BEGIN, INTERACTION_BEGIN);
        assert_ne!(PRD_BEGIN, LEGACY_BEGIN);
        assert_ne!(INTERACTION_BEGIN, LEGACY_BEGIN);
        assert_ne!(PRD_BEGIN, "<!-- fleet:prd-discipline:begin -->");
        assert_ne!(INTERACTION_BEGIN, "<!-- fleet:interaction-mode:begin -->");
    }

    // --- reconcile_codex_agents_md: exercised against a temp CODEX_HOME ---
    //
    // These tests set $CODEX_HOME to an isolated temp dir. They serialize on the
    // shared process-wide home lock (the SAME lock codex_launch's notify-config
    // tests hold) so no other test ever reads CODEX_HOME while we've repointed
    // it — a private mutex here would not prevent that cross-module race.

    fn with_temp_codex_home<T>(f: impl FnOnce(&PathBuf) -> T) -> T {
        let _guard = crate::session::fleet_home_lock();
        let base =
            std::env::temp_dir().join(format!("fleet-codex-guidance-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let prev = std::env::var_os("CODEX_HOME");
        std::env::set_var("CODEX_HOME", &base);
        // Reconcile also writes the launch guidance under the Fleet dir, which
        // must not be the developer's real `~/.fleet`.
        let prev_fleet = std::env::var_os("FLEET_HOME");
        std::env::set_var("FLEET_HOME", base.join("fleet-home"));
        let out = f(&base);
        match prev {
            Some(v) => std::env::set_var("CODEX_HOME", v),
            None => std::env::remove_var("CODEX_HOME"),
        }
        match prev_fleet {
            Some(v) => std::env::set_var("FLEET_HOME", v),
            None => std::env::remove_var("FLEET_HOME"),
        }
        let _ = fs::remove_dir_all(&base);
        out
    }

    fn set(prd: bool, interaction: bool, wiki: bool, model: bool) -> CodexGuidanceSet {
        CodexGuidanceSet {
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
        assert!(render_codex_lessons_block(&[], "en").is_none());
    }

    #[test]
    fn lessons_block_renders_each_and_flattens() {
        let lessons = vec![
            ml("Line one.\n\nLine two.", "Because reasons."),
            ml("Second lesson.", ""),
        ];
        let body = render_codex_lessons_block(&lessons, "en").unwrap();
        // Multi-paragraph content collapsed to one bullet.
        assert!(body.contains("- Line one. Line two. (why: Because reasons.)"));
        // Reason-less lesson has no trailing "(why:...)".
        assert!(body.contains("- Second lesson."));
        assert!(!body.contains("Second lesson. (why:"));
        assert!(body.contains("managed by Claw Fleet"));
    }

    #[test]
    fn lessons_block_budget_caps_and_notes_omissions() {
        // Each lesson ~2 KB of content; with a 6 KiB cap only a few fit and the
        // rest are reported as omitted (never silently dropped).
        let big = "x".repeat(2000);
        let lessons: Vec<_> = (0..10).map(|_| ml(&big, "")).collect();
        let body = render_codex_lessons_block(&lessons, "en").unwrap();
        assert!(body.len() <= 6 * 1024 + 200, "block honors the byte cap");
        assert!(body.contains("more omitted"), "omitted count is surfaced");
    }

    #[test]
    fn lessons_block_zh_locale() {
        let body = render_codex_lessons_block(&[ml("内容", "原因文本")], "zh").unwrap();
        assert!(body.contains("用户经验"));
        assert!(body.contains("- 内容（原因：原因文本）"));
    }

    #[test]
    fn reconcile_composes_only_enabled_blocks() {
        with_temp_codex_home(|base| {
            let agents = base.join("AGENTS.md");
            let guidance = || launch_guidance().unwrap_or_default();

            // interaction only
            reconcile_codex_agents_md(set(false, true, false, false), "Boss", "en").unwrap();
            let c = guidance();
            assert!(c.contains(INTERACTION_BEGIN) && !c.contains(PRD_BEGIN));

            // all four
            reconcile_codex_agents_md(set(true, true, true, true), "Boss", "en").unwrap();
            let c = guidance();
            assert!(
                c.contains(PRD_BEGIN)
                    && c.contains(INTERACTION_BEGIN)
                    && c.contains(WIKI_BEGIN)
                    && c.contains(MODEL_BEGIN)
            );

            // prd + model only — interaction and wiki blocks must be gone
            reconcile_codex_agents_md(set(true, false, false, true), "Boss", "en").unwrap();
            let c = guidance();
            assert!(c.contains(PRD_BEGIN) && c.contains(MODEL_BEGIN));
            assert!(!c.contains(INTERACTION_BEGIN) && !c.contains(WIKI_BEGIN));

            assert!(
                !agents.exists(),
                "reconcile must never create the AGENTS.md every codex reads"
            );
        });
    }

    /// The launch guidance mirrors exactly the blocks reconcile composed, and
    /// goes away with them.
    #[test]
    fn reconcile_writes_the_launch_guidance_for_fleet_threads() {
        with_temp_codex_home(|_| {
            reconcile_codex_agents_md(set(true, false, false, true), "Boss", "en").unwrap();
            let g = launch_guidance().expect("guidance for enabled concepts");
            assert!(g.contains(PRD_BEGIN) && g.contains(MODEL_BEGIN));
            assert!(!g.contains(INTERACTION_BEGIN));

            reconcile_codex_agents_md(set(false, false, false, false), "Boss", "en").unwrap();
            assert_eq!(launch_guidance(), None, "all concepts off → no guidance");
        });
    }

    #[test]
    fn reconcile_is_idempotent() {
        with_temp_codex_home(|_| {
            reconcile_codex_agents_md(set(true, true, true, true), "Boss", "en").unwrap();
            let once = launch_guidance().unwrap();
            reconcile_codex_agents_md(set(true, true, true, true), "Boss", "en").unwrap();
            let twice = launch_guidance().unwrap();
            assert_eq!(once, twice, "composing twice must not accumulate content");
            assert!(!once.contains("\n\n\n"), "no triple newline");
        });
    }

    /// An install from before the move still has Fleet's blocks in AGENTS.md:
    /// they come out (current and legacy alike), the user's text stays, and
    /// nothing is written back even with every concept enabled.
    #[test]
    fn reconcile_strips_fleet_blocks_from_agents_md_and_keeps_user_content() {
        with_temp_codex_home(|base| {
            let agents = base.join("AGENTS.md");
            let seed = format!(
                "# My project AGENTS\n\nkeep me.\n\n{LEGACY_BEGIN}\nold packed guidance\n{LEGACY_END}\n\n\
{PRD_BEGIN}\nold prd\n{PRD_END}\n"
            );
            fs::write(&agents, seed).unwrap();

            reconcile_codex_agents_md(set(true, true, false, false), "Boss", "en").unwrap();
            let c = fs::read_to_string(&agents).unwrap();
            assert_eq!(c, "# My project AGENTS\n\nkeep me.\n");
            assert!(launch_guidance().unwrap().contains(PRD_BEGIN));
        });
    }

    #[test]
    fn reconcile_deletes_an_agents_md_that_held_only_fleet_blocks() {
        with_temp_codex_home(|base| {
            let agents = base.join("AGENTS.md");
            fs::write(&agents, format!("{PRD_BEGIN}\nold prd\n{PRD_END}\n")).unwrap();
            reconcile_codex_agents_md(set(true, false, false, false), "Boss", "en").unwrap();
            assert!(!agents.exists());
        });
    }

    #[test]
    fn is_installed_flags_track_disk() {
        with_temp_codex_home(|_base| {
            assert!(!is_codex_prd_installed() && !is_codex_interaction_installed());
            assert!(!is_codex_wiki_installed() && !is_codex_model_installed());
            reconcile_codex_agents_md(set(true, false, false, true), "Boss", "en").unwrap();
            assert!(is_codex_prd_installed() && is_codex_model_installed());
            assert!(!is_codex_interaction_installed() && !is_codex_wiki_installed());
            assert!(is_codex_guidance_installed());
            reconcile_codex_agents_md(set(false, false, false, false), "Boss", "en").unwrap();
            assert!(!is_codex_guidance_installed());
        });
    }
}

#[cfg(test)]
mod render_dump {
    /// Eyeball helper, not an assertion. `-- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn dump_codex_zh() {
        println!("{}", super::render_codex_model_block("zh"));
    }
    #[test]
    #[ignore]
    fn dump_codex_en() {
        println!("{}", super::render_codex_model_block("en"));
    }
}
