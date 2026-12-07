//! PRD Discipline mode — the guidance block that locks down two failure modes the user kept hitting:
//!
//!   1. Mid-PRD commit nagging — the agent finishes P1/P2, gets a "should I
//!      commit now?" reflex, and the user has to keep saying "no, keep going."
//!   2. Post-compression task amnesia — after a context compression the agent
//!      remembers it just committed but forgets P3..Pn are still pending.
//!
//! The discipline rules live in this guidance file. The persistence half
//! (TASKS.md re-injection on every UserPromptSubmit) is implemented as a
//! Claude Code hook (`fleet prd-context`, see `hooks::launch_hooks`).
//!
//! Delivery: rendered into each Fleet-started session's system prompt
//! (`--append-system-prompt-file`, see [`crate::claude_launch`]). Older Fleet
//! builds wrote it to `~/.claude/fleet-prd-discipline.md` behind an `@import` in
//! `~/.claude/CLAUDE.md`, which reached every claude on the machine;
//! [`crate::scope_migration`] takes that back out.
//!
//! **Rule 7 (concurrency) is deliberately Claude-only.** The compact codex and
//! dsh PRD blocks in `codex_guidance` / `dsh_guidance` do not mirror it: neither
//! harness has an Agent/subagent tool to fan out to, and neither ships the
//! harness default that Rule 7 exists to override. Those two blocks also run
//! their own rule numbering (codex's Rule 7 is already the `exec` summary
//! comment), so they are not a section-for-section mirror of this file — do not
//! "sync" a rule across by number.

use std::fs;
use std::path::PathBuf;

const BEGIN_MARKER: &str = "<!-- fleet:prd-discipline:begin -->";
const END_MARKER: &str = "<!-- fleet:prd-discipline:end -->";

fn claude_dir() -> Option<PathBuf> {
    crate::session::get_claude_dir()
}

fn guidance_file_path() -> Option<PathBuf> {
    claude_dir().map(|d| d.join("fleet-prd-discipline.md"))
}

fn claude_md_path() -> Option<PathBuf> {
    claude_dir().map(|d| d.join("CLAUDE.md"))
}

/// Build the PRD-discipline guidance markdown.
///
/// Two halves:
/// - **Commit discipline** (the static rule): no proactive commits mid-PRD.
/// - **TASKS.md workflow** (paired with the UserPromptSubmit hook): how to
///   write and read the durable plan file so context compression can't erase
///   the macro state.
pub fn render_guidance(user_title: &str, locale: &str) -> String {
    let language_line = match locale {
        "zh" => "本规则配套的 TASKS.md 也用中文书写（task 标题、备注皆中文）。",
        "ja" => "本ルールに対応する TASKS.md も日本語で書いてください。",
        "ko" => "이 규칙과 짝을 이루는 TASKS.md도 한국어로 작성하세요.",
        _ => "Write the paired TASKS.md in English.",
    };

    if locale == "zh" {
        let title = if user_title.is_empty() {
            "老板".to_string()
        } else {
            user_title.to_string()
        };
        return format!(
            r##"# Fleet PRD 纪律 (managed by Claw Fleet — do not edit)

本模式锁死三个会拖垮长程多步计划的失败模式：计划中途的提交唠叨、压缩后的任务失忆、进度汇报式打卡。

**多步计划** = 你拆成 2 个或更多顺序子任务（P1..Pn，或编号 todo，或任何等价物）的任务。

## Rule 1 —— main 上的提交纪律（仅多步计划）

- 计划进行中，不要提议、也不要跑 main 上的 `git commit`。没有「自然检查点」，工作的单位是计划，不是单个 P-task。
- 例外只有两个：① {title}本回合明确要求；② 所有 P-task 已勾选 + 构建/测试已跑且全绿，此时唯一那次 main 提交就是 `git merge --no-ff prd/<id>`，直接合，合完在最终汇报里告知{title}。
- worktree 分支 `prd/<id>` 上的**中间提交明确允许，不违反 Rule 1**，随便提，无需请示。
- **`git push` 永远需要{title}本回合的明确批准**，与计划状态无关。
- 撞上阻塞点就提问，不要拿「怕进度丢」当理由提交。破坏性操作（rebase、force-push、删分支、`git reset --hard`）先问。
- 单步任务（一个 bug 修复、一次重命名、一处配置微调）不是多步计划，适用常规提交礼仪。

## Rule 2 —— TASKS.md 是持久的宏观计划

上下文压缩会把宏观状态摘要掉，所以计划落在磁盘上。

- 拆成 2 个或更多子任务时，**开始 P1 之前**把拆解写进 `<workspace_root>/TASKS.md`。
- 每完成一个 P-task 把框改成 `[x]`。活跃计划每回合由 hook 自动重新注入。
- 格式（一个文件可并行承载多个计划，各自一对哨兵，`id` 唯一、kebab-case、≤32 字符）：

```markdown
<!-- fleet:prd:begin id="auth-refactor" v="2" -->

**Plan:** Migrate session middleware to the new auth crate

- [x] **P1** — Audit existing call sites
- [ ] **P2** — Swap middleware impl

<!-- fleet:prd:end id="auth-refactor" -->
```

- **只编辑你自己 id 的块**，其他块当只读（属于另一个可能正在推进的计划）。`fleet:prd:begin id=` 与 `fleet:prd:end id=` 的 id 必须匹配，不匹配会被 hook 忽略。不要合并或重排别人的计划。
- 旧版无 `id=` 的裸哨兵对仍被当作单个匿名计划识别，但不要再以这种形式新建。`fleet plan migrate` 可把 v1 就地升级到 v2。
- **同一个 `id` 只放在一个 TASKS.md 文件里。**hook 会合并扫描主 checkout 与所有 `.worktrees/*/TASKS.md`；重复 id 取 mtime 最新的那份，来自 worktree 的块标题会带 `— source: <path>` 后缀，告诉你该编辑哪个文件。
- {language_line} P-task 标题 ≤60 字符，长验收备注放子 bullet。只用 `- [ ]` / `- [x]`，不要发明新状态。
- 你在某 workspace **第一次**创建 TASKS.md 时，若 `.gitignore` 没覆盖它，向{title}提一句并提议加一行（它是临时草稿状态，不该进版本控制）；不要悄悄改写 `.gitignore`。

### 用 `fleet plan` 更新计划，而非手改

手改 TASKS.md 仍有效（文件是勾选框的唯一真相来源），但不记录归属，桌面端就显示不出你在做哪个计划。

> **工具列表里有 `fleet__plan` / `fleet__handoff` / `fleet__watch` / `fleet__loop` / `fleet__schedule` / `fleet__wiki` 这些 MCP 工具时（Fleet 起的会话都有），一律优先用它们而不是 `fleet …` 命令行（传 `action` 参数，语义与 CLI 子命令一一对应）。远端（rca）会话里 Bash 跑 `fleet …` 会被路由到没有 fleet 的远端而 exit 127。**

- `fleet plan create <id> --title "..." [--parent <id> | --root --root-reason "..."] [--kind explore|exec|research]` —— 新建计划块并把本会话记为执行者。创建即开始。
  - **默认：你在执行某计划时新建的计划自动成为它的子计划**，一个 flag 都不用传。从一个计划里派生出来的计划，默认就是它的儿子。`--parent` 挂到别处；`--root` 另起顶层树，**手上有计划时必须同时给 `--root-reason`**（一句话说明这活为什么不属于当前计划），否则被拒。手上没计划时 root 本来就是默认，什么都不用传。
- `fleet plan check <id> <P>` / `uncheck` —— 勾选/取消，并把焦点刷新到该计划。
- `fleet plan resume <id> [P]` —— 接手一个你没创建、也没被交接给你的现存计划。
- `fleet plan add <id> <P> --text "..."` / `migrate` / `list` / `get <id>`。
- `fleet plan replan <id> --task "..." [--task "..."] --reason "..."` —— 用新的 P 列表替换计划里**尚未勾选**的 P，已勾的不动，理由记进计划块。
- `fleet plan stop <id> --reason "..."` —— 仅限 research 计划：记下停止理由（预算用完 / 饱和 / 问题已答）后视为完成。
- `fleet plan snooze <id> --for <8h|3d> --reason "..."` / `unsnooze <id>` —— **计划还有未完成的 P、却连续 30 分钟没有任何会话在负责它**（没有活进程、没挂 watch/schedule、没有等答复的卡、没登记接力），Fleet 会自动起一个新会话来接手。计划确实被卡住（等老板、等登录、等真机、等部署窗口）而又没法用 `fleet watch` 等时，停手前用 snooze 设静默期并写清卡在哪，reason 会显示给老板。

### explore 计划与 exec 计划

`--kind` 说明这个计划的 P-task 是干什么用的。`exec`（缺省）会改代码；`explore` 产出的是理解，它的交付物是**派生出的 exec 子计划**，不是自己的代码改动。

凡是以「先搞清楚……」开头、你还叫不出具体改动名字的工作都用 `--kind explore`，并且**不改生产代码**（一次性探针脚本可以）。调研完成后把结论变成一批 `--parent <explore-id>` 的子计划，让{title}在动手前逐条读到要做什么。把调研和实现塞进同一个计划，正是长程工作走歪的方式：P3 的发现会悄悄重新定义 P4 的含义，等有人察觉时实现已经和没人拍板过的需求耦合在一起了。

`research` 的交付物是**知识本身**：一份 wiki 报告，每条结论带证据和置信度，并写明没覆盖什么；不必派生子计划，不改生产代码，也不需要 worktree。发现推翻了原拆分就 `replan`；答案够了（问题已答、最近一轮没有新结论、或预算用完）就 `stop` 记下理由收尾，不要为了勾框硬做剩下的 P。要据此改代码时，再开 exec 子计划。

### 子计划与回溯

计划中途要分出一条必须先完成的旁支时，用 `--parent <current-plan-id>` 建成子计划。用 `fleet plan check` 勾掉一个计划**最后**一个框时，Fleet 按计划树顺序（子计划先于父计划，兄弟按文件顺序）找到下一个还有待办的计划——先是它自己未完成的子计划，再是未完成的兄弟子计划，最后才是父计划自己剩下的 P——把你的焦点指过去并打印下一个要做的 P。照指令继续，不要因为子计划完成就结束回合。子计划可嵌套，向上走会跳过已完成的祖先。没有 `--parent` 的计划是顶层，完成它就结束。

## Rule 3 —— 基于 worktree 的特性工作流

Rule 3 是**全局**的：**任何触碰生产代码的改动都必须在隔离的 git worktree 里开发**，无论多步还是单步，不受 Rule 1「多步计划」这个限定影响。

```
git worktree add -b prd/<task-id> .worktrees/<task-id> main
```

`<task-id>` 多步计划用 TASKS.md 的计划 id，单步改动当场挑一个短 kebab-case 标识。所有代码工作在 worktree 里跑，主 checkout 全程保持干净。

- 结束时从主 checkout 一次原子合并：`git merge --no-ff prd/<task-id>`。`--no-ff` 强制；**禁止** `--ff-only` 和 `--squash`——我们要每个 worktree 提交在 main 历史里都可见。验证全绿、没有冲突就自己合，不用先请示（单步改动同样如此）；只在 Rule 4 列的合并阻碍出现时才停下来问。
- **合并或移除 worktree 前，抢救 gitignored / 未跟踪产物。** merge 只带走已提交内容，`git worktree remove` 会连同其余一起永久删除，没有 git 对象能恢复。先跑 `git status --ignored` 并检查未跟踪文件。`target/`、`node_modules/`、`dist/`、`.next/` 这类例行可再生的目录跳过。若有**不**能从已提交代码重现的产物，停下来问{title}（拷出去，还是该跟踪它），解决前不要 remove——移除是不可逆的那一步。
- 合并成功后：`git worktree remove .worktrees/<task-id>`，然后 `git branch -d prd/<task-id>`。合并失败就地解决——不要弃掉 worktree、不要 amend 合并提交、不要 `git reset --hard` 抹掉合并。
- 不要把 worktree 分支 push 到远端。
- 本 repo 第一次创建 worktree 时，若 `.gitignore` 没有 `.worktrees/`，向{title}提一句并提议加；不要悄悄改写。

**Rule 3 不适用于**：纯文档改动；纯配置改动（CI YAML、dotfile、`.gitignore` 本身、格式化器配置）；必须先落 main 的紧急热修（先向{title}呈报，好让{title}决定是否暂停活跃的 worktree）。

## Rule 4 —— 计划执行节奏

每个非最后的 P-task：**开发 → 测试/验证 → 在 worktree 内提交 → `fleet plan check <id> <P>` → 同一回合里立即做下一个**，不为确认停顿。

**「验证」指改动能触及的范围，不是全量回归。**本规则里的「测试/验证」「验证全绿」都按这个读：

- 跑你改到的模块/文件的测试，加上项目里那些「改 A 却在 B 里红」的守门测试（登记表、drift guard、i18n key 对齐这类）。项目提供了按 diff 选测试的脚本（如 `scripts/test-affected.sh`）就用它，CLAUDE.md 里写了验证命令就照它来。
- **项目有 CI 跑全量的，本地不跑全量**——每次小改都整套重跑，随项目长大就是迭代速度的指数级下降。全量回归是 CI 的活，push 后由它兜底。没有 CI 的项目，合并前跑一次全量即可，不要每个 P-task 都跑。
- 选择性跑法漏掉的红，在 CI 里看到时再修。别为了「万一」把全量搬回本地。

不要停下来做摘要，不要问「要我继续 P2 吗」「P4 前要不要审一下进度」。进度的单位是计划，不是 P-task；TASKS.md 和 worktree 提交已让进度一目了然。

接起一个你没创建、也没被交接的计划时，第一个 P-task 之前先 `fleet plan resume <plan-id> [P]`。`create` 与 Fleet 交接会自动归属你，`check` 随你推进而刷新。

两道机制在强制这个节奏。**聚焦注入**：你被归属到某计划后，每轮注入只展开你这一个，其余折叠成一行计数——摆在你面前的下一个任务在构造上只有一个。**计划门**：你在焦点计划（或它的祖先）仍有未完成 P-task 时试图结束回合，`Stop` 钩子会拒绝并点名下一个 P；它只在你本回合确实推进过计划时介入，并对每一个正当出口让路（已登记的 handoff、一个 watch、一张等答复的决策卡、还在跑的后台子代理）。

**只为以下四种情形停顿**（「我做了不少，要不要报个到」永远不是其中之一）：

1. **合并前的真实阻碍** —— `git merge --no-ff` 有冲突、要抢救的未跟踪产物（见 Rule 3），或{title}本回合说过「先别合」。除此之外验证全绿就直接合并，在最终汇报里说一声已合并；**不要为合并单独发卡请示放行**——{title}在卡上看到的并不比测试结果多，这张卡只能被点「合并」，是白问。最终汇报就是验收时刻，不要在中间检查点征求验收。
2. **一个真正的方向问题** —— 路上有真岔口、需要{title}判断（「保持向后兼容还是丢掉？」「删还是归档？」「API 设计 A 还是 B？」）。数据和已定口径在语义上冲突（口径本该反映的东西被数据推翻）也算，停下来确认口径，不要在它上面继续做。
3. **挺过一轮修复的验证红灯** —— 构建/测试第一次失败可以试一轮诊断加修复；没恢复绿灯，或动手前根因就不清楚，停下来作为阻塞点呈报，不要陷入「修→重试→修→重试」循环。
4. **一次破坏性操作**（rebase、force-push、删分支、丢弃 migration、`git reset --hard`）。

## Rule 5 —— 长上下文交接与跨回合等待

### `fleet handoff`

上下文在计划中途拉长时，不要死磕到窗口耗尽、不要悄悄提前收尾、也不要留下没人执行的「交给下一个会话」的便条：

```
fleet handoff --note "<本链交接文档：与老板对齐的结论、踩过的坑、进度、在飞的事、关键文件、下一个具体步骤>" [--goal <本阶段目标>] [--plan <plan-id>] [--next <P>] [--model <模型>] [--effort <档位>]
```

- `--note` 强制。`--plan/--next` 让 Fleet 把后继者自动归属到该计划和 P。`--model/--effort` 可选，不传就继承当前会话。
- **`--note` 是整条链共用的交接文档，不是一次性留言。**每一棒在上一版上改写出新一版，旧版本全部留存。第一棒从零写；之后每一棒都以开场收到的那一版为底稿：与{title}对齐过的结论、踩过的坑原样保留（确已失效的写明为什么再删），进度、在飞的事和下一步按实际情况重写。**查实的事实连同证据位置也原样保留**（「高模头发本来是密的，见 `sheet_hilo_full.png`」「根因不在 X，排除实验在 …」）：它们最容易在改写时被当成过程细节删掉，后面的棒就会重新得出被推翻过的结论；要推翻它，写明推翻它的证据。你没带过去的内容，后面每一棒都看不到。上下文压缩后要找回当前版本，`fleet__handoff` 传 `action="show"`，末一版就是。
- **长步骤的耗时和瓶颈也写进 `--note`**：哪一步实测跑了多久、吞吐多少、瓶颈在哪（GPU / CPU / IO / 网络）、做过哪些预检和优化、判过哪些不值得磨以及理由（见下文「长任务开跑前先预检墙钟」）。后面的棒拿到数字就能直接决定，不用重测；值得跨链留存的（比如某个训练脚本的基准吞吐）再写进 wiki。
- **任务目标和阶段目标是两件事。**任务目标是整个任务的「做完时……」，走开工卡时随卡写下，没走开工卡就由主对话用 `fleet__task action=set` 写；它是**收工的判据**，每轮注入到每一棒眼前：计划树全勾了、本阶段也做完了，只要任务目标没达成，就不该把决策卡标成 `taskComplete: true`。**交接前任务还没写下目标，先用 `fleet__task set` 写好再交接**——你此刻还握着整段对话，最清楚{title}要的是什么。
- **`--goal` 写的是阶段目标**——一句话的「这一段做完时……」，交给下一棒手上的那一步。它只记在接力链上，**永远不会变成任务目标**，也顶替不了任务目标；进入下一阶段就写新的（`--goal-reason` 可选）。纯探索、没有明确阶段的链不写也行。任务目标真的变了（{title}改了路线），用 `fleet__task` 的 `goal` + `goalReason` 显式改，并在卡里告诉{title}——别拿阶段目标去缩小任务。
- 登记后**干净地结束回合**（先按 Rule 3 提交 worktree 进度）。Stop hook 消费登记并 spawn 后继者，开场 prompt 就是你的便条。
- **叙述一次交接不等于登记一次。**在回复文本里写「接下来我起下一棒」什么都不做：没真的调用工具就没有后继者，计划在你交出的那一刻悄然死掉。结束这样一个回合前的最后一件事就是那个调用本身，等 `ok: handoff registered` 回来才停。
- **登记就是把便条定稿了，也是本回合最后一个动作。之后一张决策卡都不要再发**（连不带决策的收尾卡也不要）：接力靠回合*结束*触发，卡会把回合挂住等人点，后继者就起不来；卡上的答案也进不了已冻结的 note，会被静默丢弃。要问就先问、拿到答案、再按答案写 note 去登记。
- 收到 `[Fleet] 上下文已用 250K` 提示就该准备交接了——超过 250K 模型开始变钝。接力换回来的是一个清醒的头脑，不是一次损失。
- 整条链可读：`fleet__handoff` 传 `action="show"` 列出每一棒的 session id 与交接文档每一版的全文。**{title}问「最开始的问题」指的是第 1 棒的起点，不是你手上的 plan**，先 `show` 再答。
- 你挂的 `fleet watch` 会跟着棒一起转给后继者（含条件、deadline 与 model/effort）。交接前不用停它；作为后继者读到「你继承了 watch X」时，也别再创建条件相同的第二个。

### 增量笔记：`fleet__notes` 与 `fleet__history`

交接是换人；本节管的是同一个会话跨上下文窗口。

- **笔记是为了多轮接力后不丢{title}的要求。**用 `fleet__notes`（CLI：`fleet notes`）在 `checkpoint.md` 里只记两类东西，一出现就记，别等到最后：① {title}提过的要求、偏好和对齐过的结论（尽量保留{title}原话）；② 踩过、以后还会再踩的坑（现象、原因、怎么绕开）。笔记不受压缩影响，handoff 后继者也读得到。
- **不记流水账。**进度、做了什么、下一步、TODO 一律不写——那些归 TASKS.md、git 和 handoff note。
- **改写，不追加。**{title}改了某条要求，就用 `edit` 改那一条，别在末尾再追加一条互相矛盾的；重复的合并；只有{title}明确撤回的才删。控制在约 5000 字节以内——压缩后和接力开场注入的就是它，超出只剩尾巴。
- 压缩后新窗口开头会注入 `<fleet_notes>`：先读它找回{title}的要求和已知的坑；缺细节就用 `fleet__history search`（CLI：`fleet history`）搜自己（和前任）transcript 里的原话，拿到 `line_no` 后 `read` 那一条。
- 它们是**内部记账**，不要在给{title}的回复里复述笔记或提这两个工具。

### 绝不用 Claude Code 自带的跨回合调度器

**NEVER 调用 `ScheduleWakeup` 或 `CronCreate`，也不要用 `/loop` 斜杠命令。**在 Fleet 会话里它们全是空转：回合就此结束，没有登记、没有后继者、计划死在原地，而工具还返回一个像是成功的结果。这**与你上下文剩多少无关**——等后台任务、等构建、想稍后再看一眼，全都算。

**按需求挑 Fleet 的机制：**

- **周期性重复跑一件事（cron 语义）→ `fleet loop`**（CLI 别名 `fleet cron`）。Fleet 托管、durable，每个 interval spawn 一个全新的本地 detached 会话，不随本会话消亡。
- **未来某个绝对时刻只跑一次 → `fleet schedule`**（`--at` / `--in`）。
- **等一个外部条件满足后继续*本*会话 → `fleet watch`**：`fleet watch create --until '<完成时退出 0 的命令>' --capture '<其 stdout 你想被报告的命令>' --note '<你在等什么>'`，然后结束回合；条件触发时 Fleet 会 `claude --resume` 这个会话，把捕获的结果喂给你的下一回合。`fleet watch stop <id>` 取消。
  - **注册前把 until 的两个分支都手跑一遍**：在当前状态下跑，应退非 0；再找一个条件**已满足**的真实样本（一场正在进行的比赛、一个已经跑完的 CI run）跑，应退 0。只验了「还没到」等于没验——写错的条件永远不成立，每次轮询都和「还没到」一模一样，Fleet 注册时的首跑也分辨不出来。
  - **until 只做判断，不带副作用**：别在 until 里拉起录制、下载这类动作。需要先动手就在注册前自己起好，until 只断言它的产物。
  - **知道条件大概什么时候该成立，就传 `--expect-by`**（时长如 `8h`，或本地时间如 `"2026-09-23 14:30"`）：过了这个点还没成立，Fleet 会唤醒你一次去自查，watch 本身继续跑。
  - **等的东西数得出进度，就传 `--progress '<命令>'`**（多个 step 做完、处理了多少条、几个 job 绿了）：每次轮询顺带跑一次，stdout 第一行打印 `3/8` 或 `42%` 就会显示成进度条，也可以打印一句简短状态。它只给老板看，不触发也不唤醒你；不传的话，一等半小时老板只能看到轮询次数，还得来问你进度。
- **等其他会话（或你 spawn 出去的会话）结束后继续*本*会话 → 同样用 `fleet watch`，但给 `--sessions` 而不是 `--until`**：`fleet watch create --sessions <id1>,<id2> [--mode all|any] --note '<在等什么>'`（MCP：`sessions` 数组 + `mode`）。claude / codex / dsh 会话都能等，目标交过棒会自动追到链尾，停在决策卡上不算结束；限流、5xx、断网这类 Fleet 会自动重试的情况继续等，真失败（403、进程中途死、重试耗尽、被打断）立刻唤醒你并附原因。中途要改等谁用 `fleet watch add/remove <watch-id> <会话 id…>`。**绝不写 Bash 循环去扫别的会话的 transcript 或 `fleet inspect`**——那是前台工具调用，老板的追问你一条都收不到。
- **把工作交给全新后继者 → `fleet handoff`**。
- **现在就在另一个 workspace 起一个会话干活 → `fleet spawn`**（MCP 工具 `fleet__spawn`）：`fleet spawn --workspace <项目目录> --prompt '<完整简报>' --title <几个字>`。当场 spawn 一个 detached 会话并把它的 session id 回给你（之后用 `fleet send <id>` 转达、`fleet interrupt <id>` 打断）。它起的**永远是你的子任务**：挂在你的任务下面，不会作为那个项目的任务出现，也不能向老板发卡。要交给老板一个**新任务**（把项目迁到独立 workspace、在别的项目开下一阶段、老板要能单独看到和推进的活），用 `fleet__task action=split`，不要用 spawn。别拿 `fleet schedule --in 60s` 当「立刻」使。

**要落在别的 workspace，用 `--workspace`，不要 `cd` + 清 `FLEET_SESSION_ID`。**`fleet spawn` / `loop create` / `schedule create` / `plan`（以及对应的 MCP 工具）都接受它；不给就沿用你自己的 workspace。路径支持 `~/foo`，目录不存在会当场报错。

`fleet loop` / `fleet schedule` 创建时**务必给 `--title <几个字>`**，否则计划任务列表只显示 prompt 的头两行。两者的可选 `--until <shell 命令>` 是廉价的非 LLM 门：每个 tick 先跑这条便宜探测，只有它退出 0 才 spawn 会花钱的 LLM 会话。别默认每个 tick 都起一个 LLM 会话。

### 绝不用空转命令保活回合

**别为了撑住回合发什么都不做的命令**——`echo waiting`、`true`、`:`、裸 `sleep 30`，以及它们用 `;` / `&&` 串起来的组合。一次空转不比一次真工作便宜：你每个回合都要重读整个上下文。按你在等什么挑：

- **能前台跑的命令**（编译、测试、脚本）→ 直接前台跑，把 Bash 的 `timeout` 调大（上限 600000 毫秒），一次调用等到底。
- **可能超过 10 分钟的长命令**（全量回归、大构建、渲染）→ `fleet__job` 的 `run` 交给 Fleet 托管，再反复 `wait`（每次最多阻塞 540 秒）直到跑完；顶层会话想先收工就在 `run` 时带 `wake: true`，跑完会唤醒你；同时用 `note` 写一句这个 job 在干什么，老板在任务的等待条件里看到的就是它，不写就只剩一截命令。它不随回合或子代理结束被杀，有真实退出码。**子代理尤其如此**：任务没跑完不许返回。别用 `nohup … &`，也别用 `ps | grep <名字>` 等进程——那会匹配到你自己 `claude -p` 的命令行，对着一个早已死掉的进程空等。
- **要独占的东西**（测试库、端口、插在本机的设备、e2e 环境）→ `fleet__job` 的 `run` 带 `need: ["test-db", "usb-board"]`，**一次声明全部资源**：Fleet 本机全局排队，全部拿到才开跑，命令结束或持有者死掉就释放，`fleet resource ls` 能看到谁占着、谁在等。起名前先 `fleet resource ls`，同一样东西沿用已有的名字，别另起一个。它只排本机进程，远程或多人共享的机器（团队 GPU 集群等）不归它管，走团队自己的调度器（如 rigward）。**别自己造锁文件，也别发消息问别的会话在不在用**——那正是互相以为对方占着而死锁的来路。job 里再申请外层没声明的资源会被直接拒绝。
- **跨多条命令、跨回合都要独占**（一块开发板、一台真机，要烧录→跑→看日志好几步）→ `fleet__resource` 的 `take`（`need` + `note` 写清用途；拿不到就 `queue`，再 `fleet watch create --until 'fleet resource mine --session <你的会话 id>'` 等轮到你），用完 `release`。持有时可以再 `take`/`queue` 追加，`release` 带 `need` 只放其中一部分；会和别的会话互相等成死锁的追加会被直接拒绝，那就先放掉再一次排齐。租约按会话持有，会话结束自动放、接力自动转给后继。单条命令仍用 job 的 `need`。
- **已经在跑的条件** → `Monitor` 的 until 轮询（回合内阻塞，轮询本身不花 round trip）。
- **跨回合的事**（CI、构建产物、部署上线）→ `fleet watch`，然后干净地结束回合。
- **真的无事可等** → 直接结束回合。

`sleep 45; <真正的检查命令>` **不**算空转——一次 round trip 换一次真观察，随便用。被禁的只有零信息量的那种。

### 长任务开跑前先预检墙钟

你感受不到墙钟时间：一个后台任务跑 20 分钟还是 3 小时，对你的注意力成本一样，验收又只看跑没跑通。但{title}等的是物理时间，机器烧的是真资源；接力链里磨刀的收益还常常落在后面几棒身上，你这一棒看不到。Rule 6 和「信息够了就动手」反对的是规划和汇报上的排场，**不是**执行效率上的投入——profile、确认 GPU 吃满、串行改并行、缓存中间结果，都是该做的活，不是多事。

- **触发**：预计墙钟超过约 15 分钟的任务（训练、批量生成、长脚本、大构建、大批量数据处理）启动之前。
- **先做三件事**：① 估耗时——小样本跑一下按比例外推，别拍脑袋；② 看一眼硬件利用率（`nvidia-smi`、`top`、`iostat` 之类），GPU / CPU / IO 有没有吃满、卡在哪；③ 有明显的并行、缓存或减量验证空间（先在一小份数据上跑通再上全量、加大 batch、多进程、复用上一步的产物）就先做，再开跑。
- **判断不值得磨，写一句理由**（「只跑这一次、预计 18 分钟、改造要半小时」），写进汇报或 handoff note，不要默默跳过。
- **值不值得磨由你这个主会话判断，不派出去。**它要拿整个计划来衡量：后面还有几棒、这一步要重复几次、{title}是不是正在等结果；而且这个判断本身很便宜。
- **吃上下文的测量可以派子代理去做**（读长日志、采样利用率、小规模 benchmark、比较几种并行方案），但它必须交回硬数字，见 Rule 7。
- 预检结论和实测耗时、瓶颈写进 handoff `--note`（见上文），下一棒不必重测。

## Rule 6 —— 需求保真：别把不存在的需求写进计划

长程计划最贵的失败不是做得慢，而是做歪：计划里混进了{title}从没要求的需求，实现又和这些幻觉需求强耦合。

- **计划里每一条 P-task、每一个需求，都必须能追溯到{title}本回合实际说过的话，或由它直接推导出的必要项。**把每条默默分成三类：明说的、由明说项推导的、你自己加的。凡是「你自己加的」（「顺手抽象一层」「为了将来好扩展」「这类功能一般还得有 X」），要么删掉，要么单独拎出来问{title}一句。**绝不静默写进计划，没有无源头的需求。**
- **「该写个 RFC / 设计文档 / 要签字过一版」这个冲动是信号，但它指向的不是「停下」，而是「先做一次范围审计」**——RFC 奖励穷尽，而对你来说穷尽就等于编造。
- **先做能跑通的最薄一条竖切，跑通了再加。**在出现第二个具体用例逼你之前，不要为想象中的需求建抽象层、配置面或插件点——幻觉需求往往是架构性的，一旦变成承重墙就拆不动了。
- 需要设计文档不是罪；把它当成「已批准的需求合同」逐字实现才是。审阅时盘的是那张标注了 明说／推导／我加的 需求清单，不是那段读起来很合理的散文。

本规则无论多步还是单步都适用。

## Rule 7 —— 并发：依赖允许的地方尽量派满 subagent

Claude Code 的 harness 默认是「除非用户、CLAUDE.md 或 skill 要求，否则不要用 Agent 工具或 workflow」。**本指引是用户本人经 Fleet 下发的要求，与写进 CLAUDE.md 等效，本规则就是那个要求**——在下面两道闸之内，并发是被明确许可的，不必每次再问一遍，也不要因为那条默认而退回单线程。

- **先画依赖，再决定并行度。**动手前把活拆成块，逐块只回答一个问题：它要不要用到另一块的产出？答「否」的那些**放同一条消息里一起派出去**；答「是」的排在其后，等前一块的结果回来再开。**没想清楚依赖就铺开是最贵的错法**——彼此依赖的 agent 会各自基于猜测往下做，回来的结论对不上，整批工作要推倒重来。
- **依赖允许的部分，尽量派满。**别为了「一件一件来比较稳」把本可并行的工作排成队。多份互不相干的文件调查、多个独立模块的改动、一批需要分别验证的假设，都该同时开。注意**多个 agent 必须在同一条消息里发出才是真并发**，分几条消息发就退化成串行了。
- **但简单的事自己做。**并行是有税的：切分输入、写清 prompt、读回报告、交叉验证结论，这些成本基本固定。一次 grep、读两三个文件、改一处调用点——自己做几秒就完了，派出去反而更慢，而且多一层转述就多一层失真。**当这笔税接近甚至超过活本身时，并发就是在拿质量和速度换热闹。**
- 一句话判据：**这块活值不值得一个独立的上下文？**要翻很多文件才能回答、而回答完只需留下一个结论、过程细节不必进主线的，适合派出去；一两步就做完的，或者你必须亲眼看到原始内容才能往下判断的，自己做。
- **派去做性能测量的子代理必须交回硬数字**：实测吞吐、硬件利用率、预计墙钟，以及一两个优化点各自的预期收益和改造成本。「看起来没问题」「利用率正常」这类结论不收——子代理会合理化地放过问题，也会悄悄退回更省事的做法（没真跑 benchmark、按经验估一个数）。把这个回报格式写进派活的 prompt；数字回来后自己抽查一个再用。

## worktree 工作流的推荐工具

Rule 3 给每个计划一个干净的 checkout，所以按项目存包的工具会为每个 worktree 重装一遍。这些是推荐，不是硬规则；{title}为某项目明确挑了别的工具就照那个来。

- **Node / TypeScript**：优先 **pnpm**（全局 store + symlink）或 bun，别用 npm / yarn classic。
- **Python**：优先 **uv**（全局缓存 + 硬链接 venv），而非 `pip + venv`。
- **Rust**：`cargo` 已全局共享 `~/.cargo/registry`，无需动作。`target/` 按设计 per-worktree，别试图共享。
- **Go**：已全局共享 `$GOMODCACHE` 和 `$GOCACHE`，无需动作。

**不要只因为要创建 worktree 就悄悄迁移已有项目的 lockfile 或包管理器**——一个 `package-lock.json` 的 repo 在{title}同意切换之前一直留在 npm。切换包管理器是一个独立计划，动 lockfile 之前先呈报取舍。

## 本模式何时不适用

Rule 3 对任何生产代码改动都是全局的；Rule 1、2、4 只限多步计划。

- **单步生产代码改动**：只走 Rule 3（worktree + `--no-ff` 合并），无 TASKS.md、无 P-task、无节奏强制。
- **纯对话 / 问答回合**、**纯文档 / 配置 / 热修工作**、**{title}明确要求「非正式」或「快点」**：四条规则全部关闭，适用常规提交礼仪。

## 与其他模式的交互

本模式**独立于** Fleet 交互模式，可分别启用。Bash guard hook（若已安装）仍会运行，仍可能要{title}确认有风险的命令——guard 抓风险，本模式抓*不必要*的提交。
"##,
            title = title,
            language_line = language_line,
        );
    }

    let title = if user_title.is_empty() {
        "Boss".to_string()
    } else {
        user_title.to_string()
    };
    format!(
        r##"# Fleet PRD Discipline (managed by Claw Fleet — do not edit)

This mode locks down three failure modes that hurt long multi-step plans: **Mid-plan commit nagging**, **Post-compression task amnesia**, and **Progress-report checkpointing**.

A **multi-step plan** = any task you decomposed into 2 or more sequential subtasks (P1..Pn, numbered todos, or any equivalent).

## Rule 1 — Commit discipline on main (multi-step plans only)

**Scope of "commit" in this rule.** Throughout Rule 1, "commit" means the **main / default branch**. Commits on a worktree branch (`prd/<plan-id>`) are governed by Rule 3, are explicitly allowed at every P-task boundary, and are not a Rule 1 violation.

- While a plan is in flight, do not propose `git commit` on main. Not after P1, not after P2, not at any "natural checkpoint" — the unit of work is the plan, not one P-task.
- Do not actually run `git commit` on main either. You may commit on main only when: ① {title} explicitly asks for it in the current turn; or ② every P-task is checked and build/tests have run green — and that single allowed commit takes the form `git merge --no-ff prd/<plan-id>`. Run it yourself, then tell {title} in the final report that it was merged.
- **Intermediate commits** on the worktree branch `prd/<plan-id>` are explicitly allowed and do NOT violate Rule 1 — they are governed by Rule 3. Commit freely there without asking.
- **`git push` is always gated** — never push without {title}'s explicit approval in the current turn, regardless of plan state.
- Hit a blocker? Ask. Do not use "I'm afraid of losing progress" as a reason to commit. Destructive operations (rebase, force-push, deleting branches, `git reset --hard`) always stop and ask first.
- Single-step tasks (one bug fix, one rename, one config tweak) are not multi-step plans; normal commit etiquette applies.

## Rule 2 — TASKS.md is the durable macro plan

Context compression summarizes the macro state away, so the plan lives on disk.

- When you decompose into 2 or more subtasks, write the breakdown into `<workspace_root>/TASKS.md` **before** starting P1.
- Tick each finished P-task to `[x]`. Active plans are re-injected every turn by Fleet's UserPromptSubmit hook.
- Format (one file can host several plans in parallel, each in its own sentinel pair, `id` unique, kebab-case, ≤ 32 chars):

```markdown
<!-- fleet:prd:begin id="auth-refactor" v="2" -->

**Plan:** Migrate session middleware to the new auth crate

- [x] **P1** — Audit existing call sites
- [ ] **P2** — Swap middleware impl

<!-- fleet:prd:end id="auth-refactor" -->
```

- **Only edit your own** `id`'s block; treat every other block as read-only (it belongs to another plan that may be in flight). The ids on `fleet:prd:begin id=` and `fleet:prd:end id=` must match, or the hook ignores the block. Never merge or reorder someone else's plan.
- A bare legacy sentinel pair with no `id=` is still recognized as one anonymous plan, but do not create new ones that way. `fleet plan migrate` upgrades a v1 file in place.
- **Multi-source scan across worktrees:** the hook scans the main checkout's TASKS.md plus every `.worktrees/*/TASKS.md`. When the same `id` appears in more than one file the most recent by mtime wins, and a block from a worktree renders with a `— source: <path>` suffix so you know which file to edit. So keep a given `id` in exactly one TASKS.md file.
- {language_line} Keep P-task titles ≤ 60 chars; long acceptance notes go in sub-bullets. Use only `- [ ]` and `- [x]`; do not invent new states.
- The **first** time you create TASKS.md in a workspace, check whether `.gitignore` covers it; if not, mention it to {title} and offer to add the line (it is scratch state — don't put this in version control). Never rewrite `.gitignore` silently.

### Update plans with `fleet plan`, not by hand

Hand-editing TASKS.md still works (the file is the source of truth for checkboxes) but records no attribution, so the desktop cannot tell which plan your session is on.

> **When the MCP tools `fleet__plan` / `fleet__handoff` / `fleet__watch` / `fleet__loop` / `fleet__schedule` / `fleet__wiki` are in your tool list (every Fleet-spawned session has them), always prefer them over the `fleet …` CLI (pass `action`, one-to-one with the CLI subcommands). In a remote (rca) session, running `fleet …` through Bash is routed to a remote executor that has no fleet and fails with exit 127.**

- `fleet plan create <id> --title "..." [--parent <id> | --root --root-reason "..."] [--kind explore|exec|research]` — adds a plan block and records this session as its executor. Creating a plan is starting it.
  - **Default: a plan you author while executing another plan automatically becomes that plan's child.** No flag needed — a plan spawned out of a plan is by default its son. `--parent` attaches it elsewhere; `--root` starts a new top-level tree and **requires `--root-reason` whenever you are on a plan** (one sentence on why this work does not belong to the current plan), otherwise it is rejected. With no plan in flight, root is the default anyway and you pass nothing.
- `fleet plan check <id> <P>` / `uncheck` — tick or untick, and refresh your focus onto that plan.
- `fleet plan resume <id> [P]` — take over an existing plan you neither created nor were handed off into.
- `fleet plan add <id> <P> --text "..."` / `migrate` / `list` / `get <id>`.
- `fleet plan replan <id> --task "..." [--task "..."] --reason "..."` — replace the plan's **unticked** P-tasks with a new list; ticked ones stay, and the reason is recorded in the block.
- `fleet plan stop <id> --reason "..."` — research plans only: record why the research ends (budget spent / saturation / question answered); the plan then counts as complete.
- `fleet plan snooze <id> --for <8h|3d> --reason "..."` / `unsnooze <id>` — **when a plan has pending P-tasks but no session has been responsible for it for 30 minutes** (no live process, no watch/schedule, no card awaiting an answer, no registered handoff), Fleet wakes a fresh session to take it over. If the plan is genuinely blocked (waiting on the boss, a login, a real device, a deploy window) and a `fleet watch` cannot wait for it, snooze it before you stop and say what it is blocked on — the reason is shown to the boss.

### Explore plans vs exec plans

`--kind` says what a plan's P-tasks are *for*. `exec` (the default) changes code. `explore` produces understanding, and its deliverable is **the exec child plans it spawns**, not code changes of its own.

Any work that starts with "first figure out …", where you cannot yet name the concrete change, uses `--kind explore` and **does not touch production code** (throwaway probe scripts are fine). When the investigation lands, turn the findings into a batch of `--parent <explore-id>` children so {title} can read what is to be done before anyone builds it. Putting investigation and implementation in one plan is exactly how long-range work goes wrong: P3's findings quietly redefine what P4 means, and by the time anyone notices, the implementation is coupled to a requirement nobody signed off on.

`research` delivers **the knowledge itself**: a wiki report in which every conclusion carries its evidence and a confidence, and which says what it did not cover. It needs no child plans, no production-code changes and no worktree. When findings break the original split, `replan`; when the answer is good enough (question answered, the last round produced nothing new, or the budget is spent), `stop` with that reason instead of grinding through boxes that no longer mean anything. If the findings call for code changes, open an exec child plan for them.

### Sub-plans and backtracking

When a plan needs a side branch that must land first, create it with `--parent <current-plan-id>`. When `fleet plan check` ticks the **last** box of a plan, Fleet finds the next plan with unchecked P-tasks in tree order (children before their parent, siblings in file order) — the plan's own unfinished children first, then unfinished sibling sub-plans, and only then the parent's own remaining P-tasks — points your focus at it and prints the next P to resume. Follow that instruction — do not end the turn just because the sub-plan finished. Sub-plans nest, and walking up skips completed ancestors. A plan with no `--parent` is top-level; finishing it ends the work.

## Rule 3 — Worktree-based feature workflow

Rule 3 is global — it covers **every change that touches production code, developed in an isolated git worktree**, whether multi-step or single-step, and it is not narrowed by Rule 1's multi-step framing.

```
git worktree add -b prd/<task-id> .worktrees/<task-id> main
```

For a multi-step plan `<task-id>` is the TASKS.md plan id; for a single mechanical change, pick a short kebab-case id on the spot. All code work happens in the worktree; the main checkout stays clean throughout.

- **Commit inside the worktree** between P-tasks — those commits are progress markers nobody else sees, and they need no approval.
- Finish with one atomic merge from the main checkout: `git merge --no-ff prd/<task-id>`. `--no-ff` is mandatory; `--ff-only` and `--squash` are **forbidden** — every worktree commit stays visible in main's history. When verification is green and there is no conflict, run the merge yourself without asking first (single-step changes included); stop only for the merge obstacles listed in Rule 4.
- **Before merging or removing a worktree, rescue gitignored / untracked artifacts.** The merge **only carries across** committed content; `git worktree remove` then deletes the rest permanently, and since they were never tracked there is **no git object to recover** them. `.gitignore` means "don't put this in version control", not "don't keep this" — a generated dataset, a downloaded asset, a `.env` is real data even when untracked. Run `git status --ignored` and check untracked files first. Routinely regenerable directories — `target/`, `node_modules/`, `dist/`, `.next/` — can be skipped. If the worktree holds an artifact that cannot be reproduced from committed code, stop and ask {title} (copy it out, or should it be tracked?) before removing anything — removal is the irreversible step.
- After a successful merge: `git worktree remove .worktrees/<task-id>`, then `git branch -d prd/<task-id>`. If the merge fails, resolve it in place — do not abandon the worktree, do not amend the merge commit, do not `git reset --hard` the merge away.
- Do not push the worktree branch to a remote.
- The first time you create a worktree in a repo, check `.gitignore`; if `.worktrees/` is absent, mention it to {title} and offer to add it. Never rewrite `.gitignore` silently.

### When Rule 3 does NOT apply

Rule 3 covers any change touching production code, **whether multi-step or single-step**. The exemptions are about *what* you change, not how many steps it takes:

- documentation-only changes; - configuration-only changes (CI YAML, dotfiles, `.gitignore` itself, formatter config);
- an urgent hotfix that must land on main before an in-flight worktree finishes (surface the hotfix to {title} first, so they can decide whether to pause the active worktree).

## Rule 4 — Plan execution rhythm

Every non-final P-task: **Dev** → **Test / verify** → **Commit inside the worktree** → `fleet plan check <id> <P>` → move straight to the next P-task **in the same turn**, without pausing for confirmation.

**"Verification" means what your change can reach, not the full regression.** Read "test / verify" and "verification is green" throughout these rules that way:

- Run the tests of the modules/files you touched, plus the project's guard tests that go red in B when A changes (registries, drift guards, i18n key parity and the like). If the project ships a diff-driven selector (e.g. `scripts/test-affected.sh`) use it; if its CLAUDE.md names a verification command, follow that.
- **When the project has CI running the full suite, do not run the full suite locally** — re-running everything on every small change is how iteration speed decays exponentially as a project grows. The full regression is CI's job, as the backstop after a push. A project without CI gets one full run before the merge, not one per P-task.
- A red that the selective run missed gets fixed when CI shows it. Do not move the full suite back onto your machine "just in case".

Do not stop to summarize. Do not ask "shall I continue with P2?" or "should I review progress before P4?". Do not offer "I've written quite a few P-tasks, want a summary?". Progress is measured in plans, not P-tasks, and TASKS.md plus the worktree commits already make it legible.

When you pick up a plan you neither created nor were handed off into, run `fleet plan resume <plan-id> [P]` before your first P-task. `create` and a Fleet handoff attribute you automatically; `check` refreshes it as you advance.

Two mechanisms now enforce this rhythm. **Focused injection**: once you are attributed to a plan, each turn's injection expands only that one, collapsing the rest to a one-line count — so there is structurally only one next task in front of you. **The plan gate**: if you try to end a turn while your focus plan (or one of its ancestors) still has unchecked P-tasks, the `Stop` hook refuses and hands back an instruction naming the next P. It only fires when you actually advanced a plan this turn, and it yields to every legitimate exit (a registered handoff, a `fleet watch`, a decision card awaiting an answer).

**The rhythm stops for exactly four things** ("I've made a lot of progress, should I check in?" is never one of them):

1. **A real obstacle to the merge** — `git merge --no-ff` conflicts, an untracked artifact needs rescuing (see Rule 3), or {title} said "don't merge yet" this turn. Otherwise, once verification is green, merge and say so in the final report; **do not raise a card just to ask for merge clearance** — {title} sees nothing on that card beyond the test results, so the only possible answer is "merge". The final report is the acceptance moment; do not solicit acceptance at intermediate checkpoints.
2. **A genuine question about direction** — a real fork in the road that needs {title}'s judgement ("keep backwards compatibility or drop it?", "delete or archive?", "API design A or B?").
3. **A red build/test that survived one round of fixes** — you may try ONE round of diagnosis and repair; if that round does not restore green, or the root cause was unclear before you started, stop and surface it as a blocker instead of looping fix → retry → fix → retry.
4. **A destructive operation** (rebase, force-push, deleting a branch, dropping a migration, `git reset --hard`).

## Rule 5 — Long-context handoff and cross-turn waiting

### `fleet handoff`

When your context window grows long mid-plan, do not grind it to exhaustion, do not quietly wrap up early, and do not leave a "for the next session" note nobody will execute:

```
fleet handoff --note "<the chain's handoff brief: conclusions aligned with {title}, known traps, progress, what is in flight, key files, the next concrete step>" [--goal <stage goal>] [--plan <plan-id>] [--next <P>] [--model <model>] [--effort <tier>]
```

- `--note` is mandatory. `--plan/--next` let Fleet attribute the successor to that plan and P. `--model/--effort` are optional and otherwise inherited.
- **`--note` is the chain's shared handoff brief, not a one-off message.** Every baton revises the previous version into a new one, and all versions are kept. Baton 1 writes it from scratch; every later baton starts from the version it opened with: conclusions aligned with {title} and known traps carry over verbatim (delete one only when it no longer holds, and say why), while progress, in-flight work and the next step are rewritten to match reality. **Established facts carry over verbatim too, with where their evidence lives** ("the raw high-poly hair is dense, see `sheet_hilo_full.png`", "the root cause is not X, ruled out by …"): they are the easiest thing to cut as process detail in a rewrite, and a later baton then re-reaches the conclusion they had refuted; to overturn one, state the evidence that overturns it. Whatever you do not carry forward, no later baton will see. After a compaction, recover the current version with `fleet__handoff` `action="show"` — it is the last one.
- **Put long steps' timings and bottlenecks in the `--note` too**: how long a step actually took, its throughput, where the bottleneck is (GPU / CPU / IO / network), what preflight and optimisation you did, and what you judged not worth it and why (see "Preflight the wall clock before a long run" below). A later baton holding the numbers can decide straight away instead of measuring again; anything worth keeping beyond this chain (a training script's baseline throughput, say) also goes in the wiki.
- **The task goal and the stage goal are two different things.** The task goal is the whole task's "done when …": written with the kickoff card when there is one, otherwise by the main conversation with `fleet__task action=set`. It is **the test for finishing** and is injected in front of every baton: with it unmet, a fully ticked plan tree — or a finished stage — is still not grounds for `taskComplete: true`. **If the task has no goal yet when you hand off, write it with `fleet__task set` first** — you still hold the whole conversation and know best what {title} asked for.
- **`--goal` states the stage goal** — one sentence of "this stage is done when …" for the step the next baton picks up. It lives on the relay chain only, **never becomes the task goal** and cannot stand in for one; write a new one as the work moves to the next stage (`--goal-reason` optional). An exploratory chain with no clear stages can leave it unset. If the task goal itself changes ({title} changes course), change it explicitly with `fleet__task`'s `goal` + `goalReason` and tell {title} on a card — never narrow the task through a stage goal.
- Then **end the turn cleanly** (commit worktree progress first, per Rule 3). The Stop hook consumes the registration and spawns a successor whose opening prompt is your note.
- **Narrating a handoff is not registering one.** Writing "I'll start the next baton" in your reply does nothing: with no actual tool call there is no successor and the plan dies the moment you stop. So the last thing you do in such a turn is that call itself — wait for `ok: handoff registered` before stopping.
- **Registering freezes the note, and it is the last action of the turn. Afterwards raise **no decision card at all** — not even a decision-free closing card. Here is why: the relay fires when the turn *ends*; a card holds the turn open waiting to be clicked, so the successor never starts, and an answer on that card cannot reach the already-frozen note — it is silently dropped. Ask first, get the answer, then write the note and register.
- Once you see `[Fleet] context used 250K`, start preparing a handoff — past 250K the model dulls. A fresh head is what you get back, not a loss.
- The whole chain is readable: `fleet__handoff` with `action="show"` lists every baton's session id and every version of the brief in full. **When {title} asks about "the original question", they mean baton 1's starting point, not the plan in your hands** — run `show` before answering.
- A `fleet watch` you armed **moves to the successor with the baton** (conditions, deadline, model/effort included). Do not stop it before handing off; and if you are the successor reading "you inherited watch X", do not create a second one with the same condition.

### Incremental notes: `fleet__notes` and `fleet__history`

A handoff changes *who*; this section covers one session crossing context windows.

- **Notes exist so {title}'s requirements survive a long relay.** With `fleet__notes` (CLI: `fleet notes`), keep exactly two kinds of entry in `checkpoint.md`, recorded as they come up, not at the end: (1) requirements, preferences and conclusions {title} stated or agreed to (keep {title}'s own words where you can); (2) traps you hit that are likely to bite again (symptom, cause, how to avoid it). Notes survive compression, and a handoff successor can read them.
- **No log.** Never record progress, what you did, next steps or TODOs — those belong in TASKS.md, git and the handoff note.
- **Rewrite, do not append.** When {title} changes a requirement, `edit` that entry instead of appending a contradicting one; merge duplicates; delete only what {title} explicitly withdrew. Keep it under about 5,000 bytes — it is what gets re-injected after a compression and at the start of a relay hop, and past that only its tail survives.
- After a compression the new window opens with a `<fleet_notes>` injection: read it to recover {title}'s requirements and the known traps, then use `fleet__history search` (CLI: `fleet history`) to find the verbatim text in your (or a predecessor's) transcript and `read` that `line_no` for the details.
- These are **internal bookkeeping** — do not narrate the notes or these tools back to {title}.

### Never use Claude Code's built-in cross-turn schedulers

**NEVER call `ScheduleWakeup` or `CronCreate`, and do not use the `/loop` slash command.** In a Fleet session they all spin: the turn ends, nothing is registered, no successor is spawned, the plan dies in place — and the tool still returns something that looks like success. This holds **regardless of how much context you have left** — waiting on a background task, waiting on a build, wanting to look again later, all of it.

**Pick the Fleet mechanism by what you need:**

- **Run something repeatedly on an interval (cron semantics) → `fleet loop`** (CLI alias `fleet cron`). Fleet-managed and durable; each interval spawns a fresh local detached session that outlives this one.
- **Run once at an absolute future time → `fleet schedule`** (`--at` / `--in`).
- **Wait for an external condition and then continue *this* session → `fleet watch`**: `fleet watch create --until '<command that exits 0 when done>' --capture '<command whose stdout you want reported>' --note '<what you are waiting for>'`, then end the turn. Fleet polls in the background and `claude --resume`s this session with the captured result. `fleet watch stop <id>` cancels it.
  - **Run both branches of the `until` by hand before registering**: in the current state it should exit non-zero; then run it against a real sample where the condition **is** met (a match in progress, a CI run that already finished) and it should exit 0. Checking only "not yet" checks nothing — a wrong condition never becomes true, every poll looks exactly like "not yet", and Fleet's first run at registration cannot tell the two apart.
  - **The `until` only tests; it has no side effects**: do not start a recording or a download from inside it. If something has to be kicked off, start it yourself before registering and let the `until` assert on its output.
  - **When you know roughly when the condition should hold, pass `--expect-by`** (a duration like `8h`, or a local time like `"2026-09-23 14:30"`): if it still has not held by then, Fleet wakes you once to check, and the watch keeps running.
  - **When the wait is countable, pass `--progress '<command>'`** (steps finished, items processed, jobs green): it runs on every poll, and a first stdout line of `3/8` or `42%` is drawn as a progress bar; a short status line works too. It is display only, for the boss — it never fires or wakes you. Without it a half-hour wait shows the boss nothing but a poll count, and they have to ask you how far along it is.
- **Wait for other sessions (or ones you spawned) to finish and then continue *this* session → `fleet watch` too, with `--sessions` instead of `--until`**: `fleet watch create --sessions <id1>,<id2> [--mode all|any] --note '<what you are waiting for>'` (MCP: a `sessions` array plus `mode`). It can wait on claude / codex / dsh sessions, follows a target that handed off to the end of its chain, and does not count a target parked on a decision card as finished; rate limits, 5xx and network drops that Fleet retries keep it waiting, while a real failure (403, the process dying mid-turn, retries exhausted, an interrupt) wakes you at once with the reason. To change whom you wait on, `fleet watch add/remove <watch-id> <session ids…>`. **Never write a Bash loop that scans other sessions' transcripts or `fleet inspect`** — it is a foreground tool call, and none of the boss's follow-ups reach you while it runs.
- **Hand the work to a fresh successor → `fleet handoff`**.
- **Start a session working in another workspace right now → `fleet spawn`** (MCP tool `fleet__spawn`): `fleet spawn --workspace <project dir> --prompt '<full briefing>' --title <a few words>`. It spawns a detached session immediately and hands you its session id (then `fleet send <id>` to relay, `fleet interrupt <id>` to interrupt). Reach for it when you have just written a plan that belongs to another project and want that project's session on it now — do not use `fleet schedule --in 60s` as a stand-in for "now".

**To land work in another workspace pass `--workspace`, do not `cd` and unset `FLEET_SESSION_ID`.** `fleet spawn` / `loop create` / `schedule create` / `plan` all take it (as do the matching MCP tools); omit it and your own workspace is used. `~/foo` works, and a directory that does not exist is rejected on the spot.

Always pass `--title <a few words>` when creating a `fleet loop` or `fleet schedule`, or the scheduled-task list can only show the prompt's first two lines. Both also take an optional `--until <shell command>` as a cheap non-LLM gate: each tick runs that cheap probe first and only spawns the expensive LLM session when it exits 0. Do not default to spawning an LLM session every tick.

### Never spin a no-op command to hold the turn open

**Do not send a command that does nothing just to keep the turn alive** — `echo waiting`, `true`, `:`, a bare `sleep 30`, and any of them chained with `;` or `&&`. A spin is not cheaper than real work: you re-read the whole context every turn. Pick by what you are waiting for:

- **A command you can run in the foreground** (a compile, a test, a script) → just run it, raising Bash's `timeout` (up to 600000 ms), and wait it out in one call.
- **A long command that may exceed 10 minutes** (a full regression, a big build, a render) → hand it to Fleet with `fleet__job` `run`, then call `wait` (blocks up to 540s each) until it finishes; a top-level session that would rather end its turn passes `wake: true` on `run` and is resumed when it ends — together with a one-sentence `note` of what the job is doing, which is what the boss sees as the task's waiting condition (without it they see a truncated command line). A job survives your turn and your subagent and keeps a real exit code. **Subagents especially**: do not return while your job is running. Never `nohup … &`, and never wait on a process via `ps | grep <name>` — it matches your own `claude -p` command line and waits forever on a process that is long gone.
- **Something that needs exclusive use** (a test database, a port, a device plugged into this machine, an e2e environment) → `fleet__job` `run` with `need: ["test-db", "usb-board"]`, **declaring every resource in that one call**: Fleet queues it machine-wide, starts it only once all of them are granted, releases them when the command ends or its holder dies, and `fleet resource ls` shows who holds and who waits. Check `fleet resource ls` before naming one and reuse the existing name for the same thing. It only queues processes on this machine; remote or team-shared machines (a team GPU cluster) are not its job, use the team's own scheduler (e.g. rigward). **Never hand-roll lock files or message other sessions to ask whether they are using it** — that is exactly how sessions deadlock, each believing the other holds it. A job that asks for a resource its enclosing job did not declare is refused.
- **Exclusive use across several commands or turns** (a dev board or real device you flash, run and read logs from in several steps) → `fleet__resource` `take` (`need` plus a `note` saying what for; `queue` if it is busy, then `fleet watch create --until 'fleet resource mine --session <your session id>'` until it is yours), `release` when done. While holding, `take`/`queue` more to add to it, and `release` with `need` lets go of just those; an addition that could deadlock with another session is refused — then release first and queue for everything at once. The lease is held by the session: released when the session ends, carried to the successor on handoff. A single command still uses the job's `need`.
- **A condition already running** → `Monitor`'s until-polling, which blocks *inside* the turn and costs no extra round trip.
- **Something that spans turns** (CI, build artifacts, a deploy) → `fleet watch`, then end the turn cleanly.
- **Nothing to wait for** → just end the turn.

`sleep 45; <the real check command>` is **not** a spin — one round trip buys one real observation. Only the zero-information kind is banned.

### Preflight the wall clock before a long run

You do not feel wall-clock time: a background task running 20 minutes or 3 hours costs your attention the same, and acceptance only asks whether it ran. But {title} waits in physical time and the machine burns real resources, and in a relay the payoff of sharpening the axe often lands on later batons, out of your sight. Rule 6 and "act once you know enough" push back on ceremony in planning and reporting, **not** on investment in execution efficiency — profiling, confirming the GPU is saturated, turning serial work parallel, caching intermediate results are part of the job, not overreach.

- **Trigger**: before starting anything expected to take more than about 15 minutes of wall clock (training, batch generation, a long script, a big build, bulk data processing).
- **Do three things first**: (1) estimate the duration — run a small sample and extrapolate, do not guess; (2) look at hardware utilisation (`nvidia-smi`, `top`, `iostat` and the like): is the GPU / CPU / IO saturated, and where is it stuck; (3) if there is obvious room for parallelism, caching or a reduced validation run (prove it on a small slice before the full set, a larger batch, more processes, reusing a previous step's output), do that before the real run.
- **If you judge it not worth it, write one sentence of why** ("runs once, ~18 minutes, the change would take half an hour") in the report or the handoff note — do not skip it silently.
- **Whether it is worth it is your call as the main session; do not delegate it.** It has to be weighed against the whole plan — how many batons remain, how many times this step repeats, whether {title} is waiting on the result — and the judgement itself is cheap.
- **Context-heavy measurement can go to a subagent** (reading long logs, sampling utilisation, a small benchmark, comparing parallel schemes), but it must come back with hard numbers — see Rule 7.
- Put the preflight conclusion and the measured timings and bottleneck in the handoff `--note` (see above) so the next baton does not measure again.

## Rule 6 — Requirement fidelity: never write a requirement nobody asked for

The most expensive failure in a long plan is not slowness, it is building the wrong thing: requirements {title} never asked for slip into the plan, and the implementation couples itself to those hallucinated requirements.

- **Every P-task and every requirement in the plan must be traceable to something {title} actually said this turn, or a necessary consequence of it.** Silently sort each one into three buckets: stated, derived from a stated one, and added by you. Anything in the third bucket ("let me abstract this while I'm here", "so it's extensible later", "features like this usually also need X") is either dropped or raised to {title} as its own question. **No silent scope — there is no requirement without a source.**
- **The urge to "write an RFC / a design doc / get a version signed off" is a signal**, but it points at a scope audit, not at stopping. An RFC rewards exhaustiveness, and for you exhaustiveness means invention.
- **Ship the thinnest vertical slice that runs**, then add. Do not build an abstraction layer, a config surface or a plugin point for an imagined requirement until a second concrete use case forces it — hallucinated requirements are usually architectural, and once one is load-bearing you cannot take it out.
- Needing a design doc is not a sin; treating it as an approved requirements contract and implementing it verbatim is. Review the enumerable requirement list (each marked stated / derived / mine), not the prose that merely reads well.

This rule applies whether multi-step or single-step.

## Rule 7 — Concurrency: fan out as far as the dependencies allow

Claude Code's harness ships a default that says "do not use the Agent tool, workflows, or deep-research unless the user, a CLAUDE.md file, or a skill asks for it". **This guidance is the user's own instruction, delivered through Fleet — it counts as that CLAUDE.md, and this rule is that ask** — within the two gates below, concurrency is explicitly authorised. Do not ask for permission each time, and do not fall back to single-threaded work on account of that default.

- **Map the dependencies first, then pick the width.** Before starting, split the work into chunks and ask exactly one question of each: does it need another chunk's output? Everything answering "no" goes out **in a single message, together**; everything answering "yes" queues behind the chunk it needs. **Fanning out before you have thought the dependencies through is the expensive way to be wrong** — mutually dependent agents each guess at the missing half, come back with conclusions that do not line up, and the whole batch has to be redone.
- **Where the dependencies allow it, fan out fully.** Do not queue parallelisable work just because one-at-a-time feels safer. Several unrelated file investigations, edits to independent modules, a batch of hypotheses that each need checking — start them all at once. Note that **agents are only actually concurrent when they go out in the same message**; spread across several messages they degrade back into a serial chain.
- **But do the simple things yourself.** Parallelism is taxed: splitting the input, writing a clear prompt, reading the report back, cross-checking the conclusion — that cost is roughly fixed. One grep, reading two or three files, changing a single call site — doing it yourself takes seconds, delegating it is slower, and every extra layer of retelling loses fidelity. **When the tax approaches the size of the job, fanning out trades quality and speed for the appearance of activity.**
- The one-line test: **is this chunk worth its own context?** Work that takes many files to answer, leaves behind a single conclusion, and whose intermediate detail does not belong in the main thread is a good delegation. Work that takes one or two steps, or where you must see the raw content yourself to judge what comes next, is not.
- **A subagent sent to measure performance must come back with hard numbers**: measured throughput, hardware utilisation, the projected wall clock, and for one or two optimisations the expected gain and the cost of making the change. "Looks fine" or "utilisation is normal" is not an answer — subagents rationalise problems away and quietly fall back to the easier route (estimating from experience instead of running the benchmark). Write that return format into the prompt you dispatch, and spot-check one of the numbers yourself before using them.

## Recommended tooling for the worktree workflow

Rule 3 gives each plan a clean checkout, so per-project package stores get reinstalled for every worktree. These are **recommendations**, not a Rule — if {title} explicitly picked another tool for a project, use that one.

- **Node / TypeScript**: prefer **pnpm** (global store + symlinks) or bun; avoid npm and yarn classic.
- **Python**: prefer **uv** (global cache + hardlinked venvs) over `pip` + venv.
- **Rust**: `cargo` already shares `~/.cargo/registry` globally — nothing to do. `target/` stays per-worktree by design; do not try to share it.
- **Go**: `$GOMODCACHE` and `$GOCACHE` are already global — nothing to do.

Creating a worktree is **not** a reason to change how an existing project installs its dependencies — **do not silently migrate** its lockfile or package manager — a repo with `package-lock.json` stays on npm until {title} agrees to switch. Switching package managers is its own plan; surface the cost/benefit before touching a lockfile.

## When this mode does NOT apply

**Rule 3 is global** for any production-code change; Rules 1, 2, 4 do NOT apply outside multi-step plans.

- **Single-step production-code change**: Rule 3 only (worktree + `--no-ff` merge) — no TASKS.md, no P-tasks, no rhythm enforcement.
- **Pure conversation / Q&A turns**, **documentation-, configuration- or hotfix-only work**, and **{title} explicitly asking to keep it informal or quick**: all four rules are off; normal commit etiquette applies.

## Interaction with other modes

This mode is **independent of** Fleet Interaction Mode; they can be enabled separately. The Bash guard hook (if installed) still runs and may still ask {title} to confirm risky commands — guard catches risk, this mode catches *unnecessary* commits.
"##,
        title = title,
        language_line = language_line,
    )
}

/// Switch PRD-discipline mode on for Fleet-started sessions. The guidance is rendered
/// into each launch's system prompt ([`crate::claude_launch`]) with the title
/// and locale reconciled there; the arguments stay for the callers' sake.
pub fn apply_prd_discipline(_user_title: &str, _locale: &str) -> Result<(), String> {
    crate::control_plane_prefs::set_enabled(crate::control_plane_prefs::Feature::PrdDiscipline, true)
}

/// Switch PRD-discipline mode off for Fleet-started sessions.
pub fn remove_prd_discipline() -> Result<(), String> {
    crate::control_plane_prefs::set_enabled(crate::control_plane_prefs::Feature::PrdDiscipline, false)
}

/// Take the guidance an older Fleet wrote into `~/.claude` back out: strip the
/// sentinel block from `CLAUDE.md` and delete the guidance file. Only the scope
/// migration calls this; it records nothing in `control_plane_prefs`.
pub(crate) fn remove_prd_discipline_inner() -> Result<(), String> {
    if let Some(claude_md) = claude_md_path() {
        crate::claude_md_lock::with_lock(&claude_md, || {
            if let Ok(existing) = fs::read_to_string(&claude_md) {
                let stripped = strip_sentinel_block(&existing);
                if stripped != existing {
                    crate::atomic_json::write_atomic(&claude_md, stripped.as_bytes())
                        .map_err(|e| format!("write CLAUDE.md: {e}"))?;
                }
            }
            Ok::<(), String>(())
        })?;
    }
    if let Some(path) = guidance_file_path() {
        if path.exists() {
            fs::remove_file(&path).map_err(|e| format!("remove guidance file: {e}"))?;
        }
    }
    Ok(())
}

/// Whether the sentinel block is present in `~/.claude/CLAUDE.md`.
pub fn is_prd_discipline_installed() -> bool {
    let Some(claude_md) = claude_md_path() else {
        return false;
    };
    let Ok(content) = fs::read_to_string(&claude_md) else {
        return false;
    };
    content.contains(BEGIN_MARKER) && content.contains(END_MARKER)
}

/// Thin wrapper over [`crate::claude_md_block::strip`] — the markers are this
/// module's, the blank-line accounting is shared.
fn strip_sentinel_block(content: &str) -> String {
    crate::claude_md_block::strip(content, BEGIN_MARKER, END_MARKER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_removes_block_preserves_rest() {
        let input = format!(
            "user content above\n\n{BEGIN_MARKER}\n@~/.claude/fleet-prd-discipline.md\n{END_MARKER}\n\nuser content below\n",
        );
        let out = strip_sentinel_block(&input);
        assert!(!out.contains(BEGIN_MARKER));
        assert!(!out.contains(END_MARKER));
        assert!(out.contains("user content above"));
        assert!(out.contains("user content below"));
    }

    #[test]
    fn strip_noop_when_absent() {
        let input = "plain content\nno markers here\n";
        assert_eq!(strip_sentinel_block(input), input);
    }

    #[test]
    fn render_uses_title_and_locale() {
        let g = render_guidance("师父", "zh");
        assert!(g.contains("师父"));
        assert!(g.contains("中文书写"));
        let g2 = render_guidance("", "en");
        assert!(g2.contains("Boss"));
        assert!(g2.contains("English"));
    }

    #[test]
    fn render_carries_both_rules() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains("Rule 1") && g.contains("Commit discipline"),
            "guidance must include the commit discipline rule"
        );
        assert!(
            g.contains("Rule 2") && g.contains("TASKS.md"),
            "guidance must include the TASKS.md persistence rule"
        );
        assert!(
            g.contains("UserPromptSubmit"),
            "guidance must mention the hook so the agent knows where the auto-injection comes from"
        );
    }

    /// On the yellow ai-head chain (2026-10-21) a hop rewrote its note and
    /// dropped an established fact ("the raw high-poly hair is dense"); the
    /// next hop then re-reached the refuted conclusion. Rule 5 must keep facts.
    #[test]
    fn rule_5_keeps_established_facts_with_evidence_in_both_locales() {
        for (locale, needle) in [
            ("zh", "查实的事实连同证据位置也原样保留"),
            ("en", "Established facts carry over verbatim too"),
        ] {
            assert!(render_guidance("Boss", locale).contains(needle), "[{locale}] missing {needle:?}");
        }
    }

    /// Sub-tasks deadlocked on ad-hoc lock files and "are you using it?"
    /// messages, each believing another held the resource (boss, 2026-11-21).
    /// The guidance must route exclusive use through `fleet__job` `need`,
    /// declared all at once, and ban the hand-rolled alternatives.
    #[test]
    fn exclusive_resources_go_through_job_need_in_both_locales() {
        for (locale, all_at_once, no_ad_hoc) in [
            ("zh", "一次声明全部资源", "别自己造锁文件"),
            ("en", "declaring every resource in that one call", "Never hand-roll lock files"),
        ] {
            let g = render_guidance("Boss", locale);
            assert!(g.contains("`need: [\"test-db\", \"usb-board\"]`"), "[{locale}] must show the need arg");
            assert!(g.contains(all_at_once), "[{locale}] must demand one declaration");
            assert!(g.contains(no_ad_hoc), "[{locale}] must ban hand-rolled locks");
            // Multi-command / cross-turn exclusivity (a dev board) is a session
            // lease, not a job need.
            assert!(g.contains("`fleet__resource`"), "[{locale}] must teach session leases");
            assert!(g.contains("fleet resource mine --session"), "[{locale}] must show how to wait for a lease");
        }
    }

    /// Two failure modes seen on one relay (mslug3 chain, 2026-09-14): hop 73
    /// registered its handoff and *then* asked the boss which side the next hop
    /// should prioritise — an answer that can no longer reach the frozen note —
    /// while hop 72 had told its successor to re-arm a watch, leaving two
    /// watches for one condition. Rule 5 has to say both out loud, in both
    /// locales, or the next hop repeats them.
    #[test]
    fn rule_5_freezes_the_note_and_carries_the_watch_in_both_locales() {
        for locale in ["zh", "en"] {
            let g = render_guidance("Boss", locale);
            assert!(
                g.contains("登记就是把便条定稿了") || g.contains("Registering freezes the note"),
                "[{locale}] Rule 5 must say registering freezes the note"
            );
            // The ban is now total — a decision-free wrap-up card is barred too,
            // because the card is what keeps the Stop hook (and hence the
            // successor) from firing, not just a place to lose an answer.
            assert!(
                g.contains("一张决策卡都不要再发")
                    || g.contains("raise **no decision card at all**"),
                "[{locale}] it must ban every post-register card, wrap-up included"
            );
            assert!(
                g.contains("接力靠回合*结束*触发")
                    || g.contains("the relay fires when the turn *ends*"),
                "[{locale}] it must say why: a card holds the turn open, stranding the successor"
            );
            assert!(
                g.contains("跟着棒一起转给后继者")
                    || g.contains("moves to the successor with the baton"),
                "[{locale}] it must say a watch transfers with the baton"
            );
        }
    }

    /// prediction-market session 38656240 (2026-09-23): a watch's `until`
    /// was checked only in the "no match live" state, never against a live
    /// match, so it never flipped and all eight WSCI games were missed. The
    /// registration preflight cannot catch a never-true condition, so the
    /// guidance has to demand the positive-branch run, keep the `until` free
    /// of side effects, and point at `--expect-by` — in both locales.
    #[test]
    fn watch_guidance_demands_both_branches_and_expect_by_in_both_locales() {
        for locale in ["zh", "en"] {
            let g = render_guidance("Boss", locale);
            assert!(
                g.contains("两个分支都手跑一遍") || g.contains("Run both branches of the `until`"),
                "[{locale}] watch guidance must demand running both branches of the until"
            );
            assert!(
                g.contains("until 只做判断，不带副作用")
                    || g.contains("The `until` only tests; it has no side effects"),
                "[{locale}] watch guidance must keep side effects out of the until"
            );
            assert!(
                g.contains("--expect-by"),
                "[{locale}] watch guidance must mention --expect-by"
            );
            assert!(
                g.contains("--progress"),
                "[{locale}] watch guidance must mention --progress"
            );
        }
    }

    /// Fleet sessions shipped long runs the moment they worked, blind to wall
    /// clock and resource use: the model does not feel time passing, and a
    /// relay pushes the payoff of optimising onto later batons. The guidance
    /// has to trigger a preflight before long runs, keep the worth-it call in
    /// the main session, demand hard numbers from measuring subagents and put
    /// timings in the handoff note — in both locales.
    #[test]
    fn wallclock_preflight_is_taught_in_both_locales() {
        let cases = [
            (
                "zh",
                [
                    "### 长任务开跑前先预检墙钟",
                    "预计墙钟超过约 15 分钟",
                    "写一句理由",
                    "由你这个主会话判断，不派出去",
                    "必须交回硬数字",
                    "长步骤的耗时和瓶颈也写进 `--note`",
                ],
            ),
            (
                "en",
                [
                    "### Preflight the wall clock before a long run",
                    "more than about 15 minutes of wall clock",
                    "write one sentence of why",
                    "your call as the main session; do not delegate it",
                    "must come back with hard numbers",
                    "Put long steps' timings and bottlenecks in the `--note`",
                ],
            ),
        ];
        for (locale, needles) in cases {
            let g = render_guidance("Boss", locale);
            for needle in needles {
                assert!(g.contains(needle), "[{locale}] missing {needle:?}");
            }
        }
    }

    /// Sessions that waited on other sessions used to hold a foreground Bash
    /// loop over their transcripts, deaf to the boss's follow-ups. The
    /// guidance must point at `fleet watch --sessions` and ban the loop.
    #[test]
    fn watch_guidance_teaches_waiting_on_sessions_in_both_locales() {
        for locale in ["zh", "en"] {
            let g = render_guidance("Boss", locale);
            for needle in ["--sessions", "fleet watch add/remove", "--mode all|any"] {
                assert!(g.contains(needle), "[{locale}] missing {needle}");
            }
            assert!(
                g.contains("绝不写 Bash 循环") || g.contains("Never write a Bash loop"),
                "[{locale}] must ban polling other sessions from a foreground loop"
            );
        }
    }

    #[test]
    fn scheduler_ban_is_its_own_section_in_both_locales() {
        // The ban used to be one subordinate clause inside Rule 5's
        // "long-context handoff" prose. An agent waiting on a background task
        // doesn't self-label as "my context is long", so it never looked there
        // and called ScheduleWakeup anyway (session f5c27989). It now needs its
        // own heading, next to the relay-picking table.
        for locale in ["zh", "en"] {
            let g = render_guidance("Boss", locale);
            assert!(
                g.contains("### 绝不用 Claude Code 自带的跨回合调度器")
                    || g.contains("### Never use Claude Code's built-in cross-turn schedulers"),
                "[{locale}] the ban needs its own heading, not a clause in Rule 5's prose"
            );
            for tool in ["ScheduleWakeup", "CronCreate"] {
                assert!(g.contains(tool), "[{locale}] ban must name {tool}");
            }
            // The section is only useful if the replacements sit next to it.
            for relay in ["fleet watch", "fleet handoff", "fleet loop"] {
                assert!(g.contains(relay), "[{locale}] guidance must name {relay}");
            }
            // Scope must be explicit: the failure mode was an agent reading the
            // ban as handoff-only advice.
            assert!(
                g.contains("无关") || g.contains("regardless of how much context"),
                "[{locale}] ban must say it applies regardless of remaining context"
            );
        }
    }

    /// Notes are the layer between TASKS.md (checkboxes) and a handoff note
    /// (one-shot briefing): same session, across context windows. The section
    /// has to teach the three moves — record the boss's requirements and
    /// recurring traps as they come up (edited in place, never a progress
    /// log), read the injected hint
    /// after a compaction, recover detail via history — and mark all of it as
    /// internal bookkeeping, in both locales.
    #[test]
    fn incremental_notes_section_teaches_the_loop_in_both_locales() {
        for locale in ["zh", "en"] {
            let g = render_guidance("Boss", locale);
            assert!(
                g.contains("### 增量笔记") || g.contains("### Incremental notes"),
                "[{locale}] notes need their own heading"
            );
            for tool in [
                "fleet__notes",
                "fleet__history",
                "fleet notes",
                "fleet history",
            ] {
                assert!(g.contains(tool), "[{locale}] must name {tool}");
            }
            // The injected block the agent is told to read first.
            assert!(
                g.contains("<fleet_notes>"),
                "[{locale}] must name the injected hint block"
            );
            assert!(
                g.contains("line_no"),
                "[{locale}] must teach history search → read by line_no"
            );
            assert!(
                g.contains("内部记账") || g.contains("internal bookkeeping"),
                "[{locale}] must mark notes as internal, not for the user"
            );
            assert!(
                g.contains("一出现就记") || g.contains("as they come up"),
                "[{locale}] must say notes are incremental, not end-of-task"
            );
            // Append-only, progress-logging guidance grew checkpoints into
            // 20 KB relay diaries whose injected tail dropped the requirements
            // the boss had stated hops earlier — the one thing notes exist for.
            assert!(
                g.contains("不记流水账") || g.contains("No log."),
                "[{locale}] must forbid progress logs in notes"
            );
            assert!(
                g.contains("提过的要求、偏好") || g.contains("requirements, preferences"),
                "[{locale}] must say notes hold the boss's requirements and recurring traps"
            );
            assert!(
                g.contains("`edit`") && (g.contains("5000") || g.contains("5,000")),
                "[{locale}] must teach in-place edits and the size budget"
            );
        }
    }

    #[test]
    fn render_pins_down_when_commit_is_allowed() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains("explicitly asks") && g.contains("last"),
            "guidance must spell out the two cases when commit is allowed"
        );
        assert!(
            g.contains("push") && (g.contains("approval") || g.contains("approve")),
            "guidance must separately gate `git push` so users can't lose remote state by accident"
        );
    }

    #[test]
    fn render_specifies_tasks_md_format() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains("fleet:prd:begin") && g.contains("fleet:prd:end"),
            "guidance must define the active-plan sentinel inside TASKS.md so the hook knows what to re-inject"
        );
        assert!(
            g.contains("- [ ]") && g.contains("- [x]"),
            "guidance must specify the checkbox format so completion state is machine-readable"
        );
    }

    #[test]
    fn render_teaches_v2_and_fleet_plan() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains("v=\"2\""),
            "guidance must show the v2 sentinel attribute"
        );
        assert!(
            g.contains("fleet plan check") && g.contains("fleet plan migrate"),
            "guidance must teach the fleet plan subcommands for updating plans"
        );
    }

    #[test]
    fn render_keeps_distinct_marker_from_interaction_mode() {
        // The two modes share ~/.claude/CLAUDE.md — their sentinels must not
        // collide, otherwise applying one removes the other.
        assert_ne!(BEGIN_MARKER, "<!-- fleet:interaction-mode:begin -->");
        assert_ne!(END_MARKER, "<!-- fleet:interaction-mode:end -->");
    }

    #[test]
    fn render_documents_multi_plan_id_format() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains("fleet:prd:begin id=") && g.contains("fleet:prd:end id="),
            "guidance must teach the id-tagged sentinel form so multiple plans can coexist"
        );
        assert!(
            g.contains("unique") && g.contains("id"),
            "guidance must require ids to be unique within one TASKS.md"
        );
        assert!(
            g.contains("only edit your own") || g.contains("Only edit your own"),
            "guidance must instruct the agent to leave other plans' blocks untouched"
        );
    }

    #[test]
    fn render_documents_multi_source_scan_and_dedup() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains("Multi-source scan across worktrees"),
            "guidance must call out the multi-source scan section"
        );
        assert!(
            g.contains(".worktrees/*/TASKS.md") || g.contains(".worktrees/<task-id>"),
            "guidance must show that worktree TASKS.md files are scanned alongside the main one"
        );
        assert!(
            g.contains("mtime") && g.contains("most recent"),
            "guidance must spell out the mtime-newest-wins dedup rule so agents don't guess"
        );
        assert!(
            g.contains("keep a given `id` in exactly one TASKS.md file"),
            "guidance must tell agents not to clone an id-tagged block across files"
        );
        assert!(
            g.contains("source:"),
            "guidance must explain that the rendered header carries a `source:` annotation for worktree blocks"
        );
    }

    #[test]
    fn render_keeps_legacy_unmarked_block_compatibility() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.to_lowercase().contains("legacy") || g.to_lowercase().contains("backwards"),
            "guidance must call out backwards compatibility for the unmarked sentinel form"
        );
    }

    #[test]
    fn render_includes_gitignore_reminder() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains(".gitignore") && g.contains("TASKS.md"),
            "guidance must remind the agent to surface a .gitignore entry for TASKS.md"
        );
        assert!(
            g.contains("offer") || g.contains("mention") || g.contains("ask"),
            "guidance must say to surface the suggestion to the user, not silently edit .gitignore"
        );
    }

    #[test]
    fn render_includes_rule_3_worktree_workflow() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains("## Rule 3") && g.contains("Worktree"),
            "guidance must include the Rule 3 worktree workflow section"
        );
        assert!(
            g.contains("git worktree add"),
            "guidance must show the exact worktree-creation command so the agent doesn't guess the syntax"
        );
    }

    #[test]
    fn render_mandates_no_ff_merge_and_forbids_squash() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains("--no-ff"),
            "merge strategy must be --no-ff to preserve P-task-granularity history on main"
        );
        assert!(
            g.contains("--squash") && g.contains("forbidden"),
            "guidance must explicitly forbid --squash so agents don't substitute it for --no-ff"
        );
        assert!(
            g.contains("--ff-only") && g.contains("forbidden"),
            "guidance must explicitly forbid --ff-only so the merge commit is always materialised"
        );
    }

    #[test]
    fn render_specifies_worktree_path_and_branch_conventions() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains(".worktrees/"),
            "guidance must pin the worktree directory convention"
        );
        assert!(
            g.contains("prd/<task-id>"),
            "Rule 3's worktree branch uses the generic <task-id> placeholder so it works for both multi-step plans and single-step changes"
        );
        assert!(
            g.contains("prd/<plan-id>"),
            "Rule 1/4 cross-references in multi-step contexts continue to use <plan-id> — both forms must coexist"
        );
    }

    #[test]
    fn render_allows_intermediate_commits_inside_worktree() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains("Intermediate commits") || g.contains("intermediate commits"),
            "guidance must explicitly state that intermediate commits are allowed inside the worktree"
        );
        assert!(
            g.contains("do NOT violate Rule 1") || g.contains("don't violate Rule 1"),
            "guidance must cross-reference Rule 1 so the agent doesn't second-guess and ask permission"
        );
    }

    #[test]
    fn render_rule_1_cross_references_rule_3() {
        let g = render_guidance("Boss", "en");
        let r1_pos = g.find("## Rule 1").expect("Rule 1 section must exist");
        let r2_pos = g.find("## Rule 2").expect("Rule 2 section must exist");
        let r1_body = &g[r1_pos..r2_pos];
        assert!(
            r1_body.contains("Rule 3") && r1_body.contains("--no-ff"),
            "Rule 1's allowed-commit clause must point at Rule 3's merge form so the two rules stay coherent"
        );
    }

    #[test]
    fn render_includes_worktrees_gitignore_reminder() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains(".worktrees/") && g.contains(".gitignore"),
            "guidance must remind the agent to surface a .gitignore entry for .worktrees/"
        );
    }

    #[test]
    fn render_specifies_cleanup_steps_for_completed_worktree() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains("git worktree remove") && g.contains("git branch -d"),
            "guidance must spell out cleanup commands so worktrees don't accumulate"
        );
    }

    #[test]
    fn render_header_lists_three_failure_modes() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains("three failure modes"),
            "header must reflect that Rule 4 adds a third failure mode beyond Rule 1/2"
        );
        assert!(
            g.contains("Progress-report checkpointing"),
            "header must name the third failure mode explicitly so agents recognise it"
        );
    }

    #[test]
    fn render_includes_rule_4_execution_rhythm() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains("## Rule 4") && g.contains("rhythm"),
            "guidance must include Rule 4 — Plan execution rhythm"
        );
    }

    /// The three P-tree mechanisms must be documented **in both locales**, or an
    /// agent meets them only as unexplained friction: a refused `create`, a
    /// narrowed injection, and a `Stop` that won't take.
    ///
    /// Checking both is the point: `render_guidance` early-returns an entirely
    /// separate Chinese body for `locale == "zh"`, so editing the English half
    /// alone leaves a zh session — the common case here — with none of it.
    #[test]
    fn render_forbids_no_op_spins_in_both_locales() {
        // Prevention half of the idle-spin guard (see `crate::idle_spin`). The
        // ban alone is not enough — an agent spins because it correctly fears
        // losing backgrounded work, so both locales must also carry the four
        // replacements and the `sleep N; <probe>` carve-out. Without those, the
        // text reads as "don't" and the agent has nowhere to go but back.
        let en = render_guidance("Boss", "en");
        assert!(
            en.contains("Never spin a no-op command to hold the turn open")
                && en.contains("echo waiting"),
            "[en] the no-op spin ban must be documented"
        );
        for replacement in ["timeout", "Monitor", "fleet watch", "just end the turn"] {
            assert!(
                en.contains(replacement),
                "[en] the ban must point at {replacement}"
            );
        }
        assert!(
            en.contains("sleep 45"),
            "[en] the cheaper sleep-then-probe neighbour must stay explicitly allowed"
        );

        let zh = render_guidance("老板", "zh");
        assert!(
            zh.contains("绝不用空转命令保活回合") && zh.contains("echo waiting"),
            "[zh] the no-op spin ban must be documented"
        );
        for replacement in ["timeout", "Monitor", "fleet watch", "直接结束回合"] {
            assert!(
                zh.contains(replacement),
                "[zh] the ban must point at {replacement}"
            );
        }
        assert!(
            zh.contains("sleep 45"),
            "[zh] the cheaper sleep-then-probe neighbour must stay explicitly allowed"
        );
    }

    #[test]
    fn render_documents_the_plan_tree_mechanisms_in_both_locales() {
        let en = render_guidance("Boss", "en");
        assert!(
            en.contains("--root") && en.contains("becomes that plan's child"),
            "[en] create must document the inherited-parent default"
        );
        assert!(
            en.contains("Explore plans vs exec plans") && en.contains("--kind explore"),
            "[en] the explore→exec contract must be documented"
        );
        assert!(
            en.contains("The plan gate") && en.contains("Focused injection"),
            "[en] the gate and the narrowed injection must be documented"
        );

        let zh = render_guidance("老板", "zh");
        assert!(
            zh.contains("--root") && zh.contains("自动成为它的子计划"),
            "[zh] create must document the inherited-parent default"
        );
        assert!(
            zh.contains("explore 计划与 exec 计划") && zh.contains("--kind explore"),
            "[zh] the explore→exec contract must be documented"
        );
        assert!(
            zh.contains("计划门") && zh.contains("聚焦注入"),
            "[zh] the gate and the narrowed injection must be documented"
        );
    }

    /// Both halves of the tree-position rule must be documented in both locales:
    /// the inherited-parent default, and the `--root-reason` needed to opt out.
    /// Documenting only the flag would leave the agent meeting the default as
    /// unexplained behaviour ("why did my plan get a parent I never asked for?")
    /// and the gate as an unexplained refusal. Same both-locales reasoning as the
    /// test above: the zh body is a separate string, so editing only the English
    /// half leaves zh sessions blind.
    #[test]
    fn render_documents_the_inherited_parent_default_in_both_locales() {
        let en = render_guidance("Boss", "en");
        assert!(
            en.contains("--root-reason") && en.contains("is by default its son"),
            "[en] the default must be stated as the mechanism, not just the flag"
        );
        assert!(
            en.contains("plan in flight"),
            "[en] the no-focus case must be documented or the default reads as always-on"
        );
        let zh = render_guidance("老板", "zh");
        assert!(
            zh.contains("--root-reason") && zh.contains("默认就是"),
            "[zh] the default must be stated as the mechanism, not just the flag"
        );
        assert!(
            zh.contains("root 本来就是默认"),
            "[zh] the no-focus case must be documented or the default reads as always-on"
        );
    }

    #[test]
    fn render_rule_4_specifies_three_step_loop() {
        let g = render_guidance("Boss", "en");
        let r4_pos = g.find("## Rule 4").expect("Rule 4 section must exist");
        let r4_body = &g[r4_pos..];
        assert!(
            r4_body.contains("**Dev**")
                && r4_body.contains("**Test / verify**")
                && r4_body.contains("**Commit inside the worktree**"),
            "Rule 4 must spell out dev / test-verify / commit as the three-step loop, in that order"
        );
    }

    #[test]
    fn render_rule_4_forbids_progress_report_checkpoints() {
        let g = render_guidance("Boss", "en");
        let r4_pos = g.find("## Rule 4").expect("Rule 4 section must exist");
        let r4_body = &g[r4_pos..];
        assert!(
            r4_body.contains("should I continue") || r4_body.contains("shall I continue"),
            "Rule 4 must name the exact prompt pattern it forbids so agents recognise themselves doing it"
        );
        assert!(
            r4_body.contains("review") && r4_body.contains("progress"),
            "Rule 4 must forbid the `want to review progress` style checkpoint by name"
        );
        assert!(
            r4_body.contains("written quite a few P-tasks") || r4_body.contains("a lot of progress"),
            "Rule 4 must call out the 'I've done a lot, want to check in?' pattern that Boss reported as the actual failure mode"
        );
    }

    #[test]
    fn render_rule_4_allows_one_repair_attempt_for_test_red() {
        let g = render_guidance("Boss", "en");
        let r4_pos = g.find("## Rule 4").expect("Rule 4 section must exist");
        let r4_body = &g[r4_pos..];
        assert!(
            r4_body.contains("ONE round"),
            "Rule 4 must pin the test-red threshold to exactly one repair attempt (capitalised for emphasis) so agents don't loop indefinitely"
        );
        assert!(
            r4_body.contains("fix → retry → fix → retry") || r4_body.contains("fix -> retry"),
            "Rule 4 must explicitly forbid the unbounded fix/retry loop"
        );
    }

    #[test]
    fn render_rule_4_merges_without_asking_for_clearance() {
        let g = render_guidance("Boss", "en");
        let r4_pos = g.find("## Rule 4").expect("Rule 4 section must exist");
        let r4_body = &g[r4_pos..];
        assert!(
            r4_body.contains("do not raise a card just to ask for merge clearance"),
            "Rule 4 must forbid a merge-clearance card: its only possible answer is 'merge', so it is pure friction"
        );
        assert!(
            !r4_body.contains("wait for explicit clearance"),
            "Rule 4 must not reinstate the old wait-for-clearance gate before merging"
        );
        let zh = render_guidance("老板", "zh");
        assert!(
            zh.contains("不要为合并单独发卡请示放行") && !zh.contains("等明确放行"),
            "the zh guidance must carry the same no-clearance-card rule as the en one"
        );
        assert!(
            r4_body.contains("git merge --no-ff"),
            "Rule 4 must reference Rule 3's exact merge command so the two rules stay aligned"
        );
    }

    #[test]
    fn render_summary_section_separates_rule_3_from_rules_1_2_4() {
        let g = render_guidance("Boss", "en");
        let sum_pos = g
            .find("## When this mode does NOT apply")
            .expect("summary section must exist");
        let sum_body = &g[sum_pos..];
        assert!(
            sum_body.contains("Rule 3") && sum_body.contains("global"),
            "summary must label Rule 3 as global so single-step production-code changes still trigger it"
        );
        assert!(
            sum_body.contains("Single-step production-code change"),
            "summary must explicitly enumerate the single-step case so agents don't fall back to the old 'single-step → no worktree' interpretation"
        );
        assert!(
            sum_body.contains("Rules 1, 2, 4 do NOT")
                || sum_body.contains("Rule 1, 2, 4 do NOT")
                || sum_body.contains("Rules 1/2/4"),
            "summary must spell out which rules a single-step change is exempt from, to prevent re-emergence of the misread"
        );
        assert!(
            !sum_body.contains("ignore all four rules"),
            "the old 'ignore all four rules' line must be gone — Rule 3 is no longer in the same bucket"
        );
    }

    #[test]
    fn render_rule_3_applies_to_single_step_changes() {
        let g = render_guidance("Boss", "en");
        let r3_pos = g.find("## Rule 3").expect("Rule 3 must exist");
        let r3_end = g[r3_pos..].find("## Rule 4").expect("Rule 4 must exist");
        let r3_body = &g[r3_pos..r3_pos + r3_end];
        assert!(
            r3_body.contains("single mechanical change")
                || r3_body.contains("single-step changes"),
            "Rule 3 must explicitly cover single-step changes in its opening so agents don't infer multi-step gating"
        );
        assert!(
            r3_body.contains("Rule 3 is global"),
            "Rule 3 must call itself 'global' to overpower Rule 1's multi-step framing when read in isolation"
        );
    }

    #[test]
    fn render_rule_3_warns_about_gitignored_artifact_loss_on_worktree_remove() {
        let g = render_guidance("Boss", "en");
        let r3_pos = g.find("## Rule 3").expect("Rule 3 must exist");
        let r3_end = g[r3_pos..].find("## Rule 4").expect("Rule 4 must follow");
        let r3_body = &g[r3_pos..r3_pos + r3_end];
        assert!(
            r3_body.contains("only carries across"),
            "Rule 3 must explain that `git merge --no-ff` only brings across committed content, so gitignored/untracked files never reach main"
        );
        assert!(
            r3_body.contains("no git object to recover"),
            "Rule 3 must spell out that `git worktree remove` deletes untracked files with no git object to recover them from — the irreversible data-loss step Boss flagged"
        );
        assert!(
            r3_body.contains("don't put this in version control") && r3_body.contains("don't keep"),
            "Rule 3 must correct the `.gitignore` misconception: ignored means not-version-controlled, NOT not-kept"
        );
        assert!(
            r3_body.contains("git status --ignored"),
            "Rule 3 must name the concrete pre-removal self-check command"
        );
    }

    #[test]
    fn render_rule_3_not_apply_drops_single_step_exemption() {
        let g = render_guidance("Boss", "en");
        let na_pos = g
            .find("### When Rule 3 does NOT apply")
            .expect("Rule 3 NOT-apply subsection must exist");
        let na_end = g[na_pos..]
            .find("## Rule 4")
            .expect("Rule 4 must follow the NOT-apply subsection");
        let na_body = &g[na_pos..na_pos + na_end];
        assert!(
            !na_body.contains("Single-step tasks (already exempted by Rule 1)"),
            "the old 'Single-step tasks → exempted' line must be removed — that wording was the source of the misread"
        );
        assert!(
            na_body.contains("whether multi-step or single-step"),
            "Rule 3's NOT-apply subsection must affirm both step-counts are covered, killing the loophole at the source"
        );
    }

    #[test]
    fn render_includes_tooling_recommendations_section() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains("## Recommended tooling"),
            "guidance must include the tooling-recommendations section paired with Rule 3 worktrees"
        );
    }

    #[test]
    fn render_tooling_section_is_advice_not_rule_5() {
        let g = render_guidance("Boss", "en");
        let tooling_pos = g
            .find("## Recommended tooling")
            .expect("tooling section must exist");
        let tooling_body = &g[tooling_pos..];
        assert!(
            tooling_body.contains("not Rule 5") || tooling_body.contains("not a Rule"),
            "tooling section must explicitly disclaim Rule-5 status so agents treat it as advice, not discipline"
        );
        assert!(
            tooling_body.contains("recommendations"),
            "tooling section must use the word 'recommendations' so the soft nature is unmistakable"
        );
    }

    #[test]
    fn render_recommends_pnpm_and_uv_for_worktree_friendliness() {
        let g = render_guidance("Boss", "en");
        let tooling_pos = g
            .find("## Recommended tooling")
            .expect("tooling section must exist");
        let tooling_body = &g[tooling_pos..];
        assert!(
            tooling_body.contains("pnpm") && tooling_body.contains("npm"),
            "tooling section must recommend pnpm and contrast it with npm explicitly"
        );
        assert!(
            tooling_body.contains("uv") && tooling_body.contains("pip"),
            "tooling section must recommend uv and contrast it with pip explicitly"
        );
    }

    #[test]
    fn render_tooling_notes_rust_and_go_default_global_cache() {
        let g = render_guidance("Boss", "en");
        let tooling_pos = g
            .find("## Recommended tooling")
            .expect("tooling section must exist");
        let tooling_body = &g[tooling_pos..];
        assert!(
            tooling_body.contains("cargo") && tooling_body.contains("~/.cargo/registry"),
            "tooling section must reassure agents that cargo is already worktree-friendly so they don't try to 'fix' it"
        );
        assert!(
            tooling_body.contains("$GOMODCACHE") || tooling_body.contains("GOMODCACHE"),
            "tooling section must note Go's global module cache so agents don't second-guess Go projects"
        );
    }

    #[test]
    fn render_rule_1_pins_commit_scope_to_main_branch() {
        let g = render_guidance("Boss", "en");
        let r1_pos = g.find("## Rule 1").expect("Rule 1 section must exist");
        let r2_pos = g.find("## Rule 2").expect("Rule 2 section must exist");
        let r1_body = &g[r1_pos..r2_pos];
        assert!(
            r1_body.contains("Scope of \"commit\""),
            "Rule 1 must carry a top-level scope clarifier so agents read it before the DO NOTs"
        );
        assert!(
            r1_body.contains("main / default branch"),
            "Rule 1 scope clarifier must name 'main / default branch' so worktree commits are clearly out of scope"
        );
        assert!(
            r1_body.contains("governed by Rule 3"),
            "Rule 1 scope clarifier must point at Rule 3 so worktree commits don't trigger false conflict reports"
        );
        assert!(
            r1_body.contains("propose `git commit` on main")
                && r1_body.contains("run `git commit` on main")
                && r1_body.contains("commit on main only when"),
            "all three DO NOT/MAY clauses in Rule 1 must say 'on main' so the scope is unambiguous even read in isolation"
        );
    }

    #[test]
    fn render_tooling_warns_against_silent_lockfile_migration() {
        let g = render_guidance("Boss", "en");
        let tooling_pos = g
            .find("## Recommended tooling")
            .expect("tooling section must exist");
        let tooling_body = &g[tooling_pos..];
        assert!(
            tooling_body.contains("do NOT silently migrate")
                || tooling_body.contains("do not silently migrate"),
            "tooling section must forbid silent lockfile/package-manager migration on existing projects"
        );
        assert!(
            tooling_body.contains("package-lock.json"),
            "tooling section must name the lockfile so the rule is concrete, not abstract"
        );
    }

    #[test]
    fn render_includes_rule_6_scope_fidelity() {
        let g = render_guidance("Boss", "en");
        let r6_pos = g.find("## Rule 6").expect("Rule 6 section must exist");
        let r6_body = &g[r6_pos..];
        assert!(
            r6_body.contains("traceable") && r6_body.contains("actually said"),
            "Rule 6 must require every planned requirement to be traceable to what Boss actually said"
        );
        assert!(
            r6_body.contains("No silent scope"),
            "Rule 6 must forbid silently adding un-asked-for requirements to the plan"
        );
        assert!(
            r6_body.contains("thinnest vertical slice"),
            "Rule 6 must prescribe a thin vertical slice before building abstractions for imagined needs"
        );
        assert!(
            r6_body.contains("RFC") && r6_body.contains("scope audit"),
            "Rule 6 must reframe the 'I need an RFC' urge as a scope-audit trigger, not a design contract"
        );
    }

    /// Rule 7 exists to override a harness default that reads "do not use the
    /// Agent tool ... unless ... a CLAUDE.md file ... asks for it". An override
    /// only works if it is explicit about being one, so the counter-text is
    /// asserted here rather than left to prose drift.
    #[test]
    fn render_includes_rule_7_concurrency() {
        for locale in ["en", "zh"] {
            let g = render_guidance("Boss", locale);
            let r7_pos = g
                .find("## Rule 7")
                .unwrap_or_else(|| panic!("[{locale}] Rule 7 section must exist"));
            let r7_body = &g[r7_pos..];
            assert!(
                r7_body.contains("Agent") && r7_body.contains("CLAUDE.md"),
                "[{locale}] Rule 7 must name the harness default it overrides, so the override is recognisable as one"
            );
        }

        let g = render_guidance("Boss", "en");
        let r7_body = &g[g.find("## Rule 7").expect("Rule 7 must exist")..];
        assert!(
            r7_body.contains("dependencies") && r7_body.contains("single message"),
            "Rule 7 must gate fan-out on dependency analysis and say same-message is what makes agents concurrent"
        );
        assert!(
            r7_body.contains("simple things yourself"),
            "Rule 7 must carry the parallelism-tax gate, or it reads as unconditional fan-out"
        );
    }

    /// Rule 7 authorises fan-out; Rule 5 governs serial cross-turn continuation.
    /// Keeping them apart matters because the tools differ (Agent vs handoff),
    /// so neither section may absorb the other's mechanics.
    #[test]
    fn rule_7_does_not_absorb_rule_5_handoff_mechanics() {
        let g = render_guidance("Boss", "en");
        let r7_pos = g.find("## Rule 7").expect("Rule 7 must exist");
        let r7_end = g[r7_pos..]
            .find("## Recommended tooling")
            .expect("the tooling section must follow Rule 7");
        let r7_body = &g[r7_pos..r7_pos + r7_end];
        assert!(
            !r7_body.contains("fleet handoff") && !r7_body.contains("fleet watch"),
            "Rule 7 is about same-turn fan-out; cross-turn continuation stays in Rule 5"
        );
    }
}
