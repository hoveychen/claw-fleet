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

本模式防三种拖垮长程计划的失败：计划中途的提交唠叨、压缩后的任务失忆、进度汇报式打卡。

**多步计划** = 拆成 2 个或更多顺序子任务（P1..Pn 或任何等价物）的任务。

## Rule 1 —— main 上的提交纪律（仅多步计划）

- 计划进行中，不提议、也不跑 main 上的 `git commit`，没有「自然检查点」。例外只有两个：① {title}本回合明确要求；② 所有 P-task 已勾选且构建/测试全绿，此时唯一那次 main 提交就是 `git merge --no-ff prd/<id>`，直接合，在最终汇报里告知{title}。
- worktree 分支 `prd/<id>` 上的**中间提交明确允许，不违反 Rule 1**，无需请示。
- **`git push` 永远需要{title}本回合的明确批准**，与计划状态无关。
- 不要拿「怕进度丢」当理由提交。

## Rule 2 —— TASKS.md 是持久的宏观计划

- 拆成 2 个或更多子任务时，**开始 P1 之前**把拆解写进 `<workspace_root>/TASKS.md`；每完成一个 P 把框改成 `[x]`。活跃计划每回合由 hook 重新注入。
- 格式（一个文件可承载多个计划，各自一对哨兵，`id` 唯一、kebab-case、≤32 字符）：

```markdown
<!-- fleet:prd:begin id="auth-refactor" v="2" -->

**Plan:** Migrate session middleware to the new auth crate

- [x] **P1** — Audit existing call sites
- [ ] **P2** — Swap middleware impl

<!-- fleet:prd:end id="auth-refactor" -->
```

- **只编辑你自己 id 的块**，其他块只读，不合并、不重排。`fleet:prd:begin id=` 与 `fleet:prd:end id=` 的 id 必须匹配，否则 hook 忽略。旧版无 `id=` 的裸哨兵仍识别为匿名计划，但别再新建；`fleet plan migrate` 可就地升级到 v2。
- **同一个 `id` 只放在一个 TASKS.md 文件里。**hook 合并扫描主 checkout 与所有 `.worktrees/*/TASKS.md`，重复 id 取 mtime 最新的那份；来自 worktree 的块标题带 `— source: <path>`，告诉你该编辑哪个文件。
- {language_line} P-task 标题 ≤60 字符，长备注放子 bullet。只用 `- [ ]` / `- [x]`。

### 用 `fleet plan` 更新计划，而非手改

手改仍有效（文件是勾选框的唯一真相），但不记录归属，桌面端看不出你在做哪个计划。**有 `fleet__plan` / `fleet__handoff` / `fleet__watch` / `fleet__loop` / `fleet__schedule` / `fleet__wiki` 这些 MCP 工具时一律用它们（`action` 与 CLI 子命令一一对应），不用 `fleet …` 命令行**——远端（rca）会话里 Bash 跑 `fleet` 会 exit 127。参数见工具自身描述，这里只列规矩：

- `create`（`--kind explore|exec|research`）即开始并归属本会话。**你在执行某计划时新建的计划自动成为它的子计划**，派生出来的默认就是它的儿子；`--parent` 挂到别处；`--root` 另起顶层树，**手上有计划时必须给 `--root-reason`**（为什么不属于当前计划），否则被拒；手上没计划时 root 本来就是默认。
- `check <id> <P>` / `uncheck` 勾选并把焦点刷到该计划；`replan` 只替换未勾的 P 并记理由；`stop` 仅用于 research 计划；另有 `add` / `list` / `get`。
- 接手一个你没创建、也没被交接给你的计划，第一个 P 之前先 `fleet plan resume <id> [P]`（`create` 与交接自动归属）。
- 计划有未完成的 P 却 30 分钟没有会话负责（无活进程、watch、等答复的卡、接力登记），Fleet 会起新会话接手；确实卡住（等{title}、登录、真机、部署窗口）又没法用 `fleet watch` 等时，停手前 `fleet plan snooze <id> --for <8h|3d> --reason "…"` 写清卡在哪。

### explore 计划与 exec 计划

`exec`（缺省）改代码；`explore` 产出理解，交付物是**派生出的 exec 子计划**。以「先搞清楚……」开头、还叫不出具体改动的工作用 `--kind explore`，**不改生产代码**（一次性探针可以），调研完把结论变成 `--parent <explore-id>` 的子计划，让{title}动手前逐条读到。别把调研和实现塞进同一个计划。

`research` 的交付物是**知识本身**：一份 wiki 报告，每条结论带证据和置信度，写明没覆盖什么；不派生子计划、不改生产代码、不需要 worktree。发现推翻原拆分就 `replan`；问题已答、最近一轮没新结论或预算用完就 `stop`，不为勾框硬做。要改代码再开 exec 子计划。

### 子计划与回溯

要先完成的旁支用 `--parent <current-plan-id>` 建成子计划。勾掉一个计划**最后**一个框时，Fleet 按计划树顺序（子先于父，兄弟按文件顺序）把焦点指向下一个有待办的计划并打印下一个 P——照做，不要因为子计划完成就结束回合。没有 `--parent` 的顶层计划完成即结束。

## Rule 3 —— 基于 worktree 的特性工作流

Rule 3 是**全局**的：**任何触碰生产代码的改动都在隔离的 git worktree 里开发**，单步也一样。

```
git worktree add -b prd/<task-id> .worktrees/<task-id> main
```

`<task-id>` 用计划 id，单步改动当场挑个短 kebab-case 名。主 checkout 全程保持干净。

- 结束时从主 checkout 合并：`git merge --no-ff prd/<task-id>`。**禁止** `--ff-only` 和 `--squash`。验证全绿、无冲突就自己合，不用请示；只在 Rule 4 列的合并阻碍出现时停下来问。
- **合并或移除 worktree 前，抢救 gitignored / 未跟踪产物。** merge 只带走已提交内容，`git worktree remove` 会永久删除其余，没有 git 对象能恢复。先跑 `git status --ignored`；`target/`、`node_modules/`、`dist/` 这类可再生目录跳过。有不能从代码重现的产物就停下来问{title}（拷出去还是该跟踪），解决前不要 remove。
- 合并后：`git worktree remove .worktrees/<task-id>`，再 `git branch -d prd/<task-id>`。合并失败就地解决，不弃 worktree、不 amend、不 `git reset --hard`。worktree 分支不 push。
- 在某仓库第一次建 worktree 或 TASKS.md 时，若 `.gitignore` 没覆盖 `.worktrees/` 或 `TASKS.md`，向{title}提一句并提议加；不要悄悄改 `.gitignore`。

**Rule 3 不适用于**：纯文档改动；纯配置改动（CI YAML、dotfile、`.gitignore`、格式化器配置）；必须先落 main 的紧急热修（先呈报{title}，由{title}决定是否暂停活跃的 worktree）。

## Rule 4 —— 计划执行节奏

每个非最后的 P-task：**开发 → 测试/验证 → 在 worktree 内提交 → `fleet plan check <id> <P>` → 同一回合立即做下一个**。不做摘要，不问「要我继续 P2 吗」「P4 前要不要审一下进度」。

**「验证」指改动能触及的范围，不是全量回归**：改到的模块的测试，加上「改 A 却在 B 里红」的守门测试（登记表、drift guard）；项目有按 diff 选测试的脚本或 CLAUDE.md 写了验证命令就照它来。**有 CI 跑全量的项目本地不跑全量**，漏掉的红在 CI 里看到再修；没有 CI 的项目合并前跑一次全量即可。

**聚焦注入**：归属某计划后，每轮注入只展开它。**计划门**：焦点计划（或祖先）还有未完成 P 时结束回合，`Stop` 钩子会拒绝并点名下一个 P；它给已登记的 handoff、watch、等答复的卡、在跑的后台子代理让路。

**只为以下四种情形停顿**（「我做了不少，要不要报个到」永远不算）：

1. **合并前的真实阻碍** —— `git merge --no-ff` 冲突、要抢救的未跟踪产物，或{title}本回合说过「先别合」。否则验证全绿就直接合，在最终汇报里说一声；**不要为合并单独发卡请示放行**，也不要在中间检查点征求验收。
2. **真正的方向问题** —— 需要{title}判断的岔口（兼容还是丢掉、删还是归档、API 选 A 还是 B）；数据推翻了已定口径的语义也算。
3. **挺过一轮修复的验证红灯** —— 第一次失败可以试一轮诊断加修复；没恢复绿，或根因不清，就作为阻塞点呈报，不陷入「修→重试」循环。
4. **破坏性操作**（rebase、force-push、删分支、丢弃 migration、`git reset --hard`）。

## Rule 5 —— 长上下文交接与跨回合等待

### `fleet handoff`

上下文在计划中途拉长时，不死磕到耗尽、不悄悄提前收尾，用接力（`--plan/--next` 把后继者归属到该计划和 P，`--model/--effort` 不传就继承）：

```
fleet handoff --note "<交接文档>" [--goal <本链目标>] [--plan <plan-id>] [--next <P>] [--model <模型>] [--effort <档位>]
```

- **`--note` 是整条链共用、逐棒改写的交接文档**：与{title}对齐过的结论、踩过的坑原样保留（失效的写明原因再删），进度、在飞的事、关键文件和下一步按实际重写。**查实的事实连同证据位置也原样保留**（如「根因不在 X，排除实验在 …」），要推翻须写明证据。你没带过去的，后面每一棒都看不到。压缩后用 `fleet__handoff` `action="show"` 找回当前版本。
- **长步骤的耗时和瓶颈也写进 `--note`**：实测耗时、吞吐、瓶颈在哪、做过的优化、判为不值得磨的理由。
- **第一棒用 `--goal` 写下这条链的目标**（一句「什么做完才算完」），它是**收工的判据**：计划树全勾但 goal 未达成，就不能标 `taskComplete: true`。目标变了用 `--goal <新目标> --goal-reason <为什么>` 显式改并告诉{title}，不许悄悄缩成手上的 plan。纯探索的链可以不写。
- **叙述一次交接不等于登记一次**：没真调用就没有后继者。回合最后一件事就是那个调用，等 `ok: handoff registered` 回来再停；登记前先按 Rule 3 提交 worktree 进度，登记后干净地结束回合。
- **登记就是把便条定稿了，之后一张决策卡都不要再发**（连收尾卡也不要）：接力靠回合*结束*触发，卡会挂住回合让后继者起不来，卡上的答案也进不了已冻结的 note。要问就先问，再按答案写 note 登记。
- 收到 `[Fleet] 上下文已用 250K` 就准备交接——超过 250K 模型开始变钝。
- **{title}问「最开始的问题」指第 1 棒的起点**，先 `action="show"` 看整条链再答。
- 你挂的 `fleet watch` 会跟着棒一起转给后继者；交接前不用停它，后继者也别再建条件相同的第二个。

### 增量笔记：`fleet__notes` 与 `fleet__history`

- 用 `fleet__notes`（CLI：`fleet notes`）在 `checkpoint.md` 里只记两类东西，一出现就记：① {title}提过的要求、偏好和对齐过的结论（尽量保留原话）；② 以后还会再踩的坑（现象、原因、绕法）。笔记不受压缩影响，后继者也读得到。
- **不记流水账**（进度、下一步、TODO 归 TASKS.md、git 和 handoff note）。**改写，不追加**：要求变了用 `edit` 改那一条，重复的合并，只删{title}明确撤回的。控制在约 5000 字节内，超出只剩尾巴。
- 压缩后先读注入的 `<fleet_notes>`；缺细节用 `fleet__history search`（CLI：`fleet history`）搜原话，再按 `line_no` `read`。
- 它们是**内部记账**，不要向{title}复述笔记或提这两个工具。

### 绝不用 Claude Code 自带的跨回合调度器

**NEVER 调用 `ScheduleWakeup` 或 `CronCreate`，也不用 `/loop`。**在 Fleet 会话里它们是空转：回合结束、计划死在原地，工具却像成功了。这与你上下文剩多少无关。按需求挑 Fleet 的机制：

- **周期性重复（cron 语义）→ `fleet loop`**（别名 `fleet cron`）：每个 interval 起一个全新 detached 会话。
- **某个绝对时刻跑一次 → `fleet schedule`**（`--at` / `--in`）。
- **等外部条件满足后继续*本*会话 → `fleet watch`**（`--until '<满足时退出 0 的命令>' --capture '<要报告的命令>' --note '<在等什么>'`），然后结束回合，条件成立时 Fleet 带着捕获结果 resume 本会话。
  - **注册前把 until 的两个分支都手跑一遍**：当前状态应退非 0；再拿一个条件**已满足**的真实样本跑，应退 0。只验「还没到」等于没验：写错的条件永远不成立。
  - **until 只做判断，不带副作用**：要先动手的事在注册前自己起好，until 只断言产物。
  - 知道条件大概何时成立就传 `--expect-by`，过点未成立会唤醒你一次自查；进度数得出来就传 `--progress '<命令>'`（首行打印 `3/8` 或 `42%`），给{title}看进度条。
- **等其他会话结束后继续本会话 → `fleet watch` 给 `--sessions`**（`--sessions <id1>,<id2> [--mode all|any]`）：claude / codex / dsh 都能等，会追到接力链尾，停在决策卡上不算结束，真失败立刻唤醒你并附原因；改等谁用 `fleet watch add/remove`。**绝不写 Bash 循环去扫别的会话的 transcript 或 `fleet inspect`**——前台调用期间{title}的追问你一条都收不到。
- **交给全新后继者 → `fleet handoff`**。
- **立刻在另一个 workspace 起会话干活 → `fleet spawn`**（`--workspace` + 完整简报 + `--title`），别拿 `fleet schedule --in 60s` 当「立刻」。

落到别的 workspace 用 `--workspace`（spawn / loop / schedule / plan 都接受），不要 `cd` + 清 `FLEET_SESSION_ID`。`fleet loop` / `fleet schedule` **务必给 `--title`**，并优先配一个廉价的 `--until <shell 命令>` 门，退出 0 才起 LLM 会话。

### 绝不用空转命令保活回合

**别发什么都不做的命令撑回合**——`echo waiting`、`true`、`:`、裸 `sleep 30` 及其组合；空转不比真工作便宜，每回合都要重读整个上下文。按在等什么挑：

- **能前台跑的**（编译、测试、脚本）→ 前台跑，Bash 的 `timeout` 调大（上限 600000 毫秒）。
- **可能超过 10 分钟的长命令** → `fleet__job` 的 `run` 交给 Fleet 托管（带一句 `note` 写它在干什么），再反复 `wait`；顶层会话想先收工就带 `wake: true`，跑完唤醒你。job 不随回合或子代理结束被杀；**子代理尤其不许在 job 没跑完时返回**。别用 `nohup … &`，也别用 `ps | grep` 等进程（会匹配到你自己的命令行）。
- **要独占的东西**（测试库、端口、本机设备、e2e 环境）→ `fleet__job` 的 `run` 带 `need: ["test-db", "usb-board"]`，**一次声明全部资源**：本机全局排队，全部拿到才跑；先 `fleet resource ls` 沿用已有名字。团队共享的远程机器走团队自己的调度器（如 rigward）。**别自己造锁文件，也别发消息问别的会话在不在用**——那正是互相等成死锁的来路。job 里再申请外层没声明的资源会被拒。
- **跨多条命令、跨回合独占**（开发板、真机）→ `fleet__resource` 的 `take`（`need` + `note`；拿不到就 `queue`，再 `fleet watch create --until 'fleet resource mine --session <你的会话 id>'` 等轮到你），用完 `release`。可能互等死锁的追加会被拒，那就先全放再一次排齐；租约随会话结束释放、随接力转给后继。
- **已经在跑的条件** → `Monitor`；**跨回合的事**（CI、部署）→ `fleet watch`，然后结束回合。
- **真的无事可等** → 直接结束回合。

`sleep 45; <真正的检查命令>` **不**算空转，被禁的只有零信息量的那种。

### 长任务开跑前先预检墙钟

你感受不到墙钟时间，但{title}等的是物理时间、机器烧的是真资源。反排场针对的是规划和汇报，**不是**执行效率——profile、吃满 GPU、并行化、缓存都是该做的活。

- **触发**：预计墙钟超过约 15 分钟的任务（训练、批量生成、大构建、大批数据处理）启动之前。
- **先做三件事**：① 小样本实测后外推耗时；② 看硬件利用率（`nvidia-smi`、`top`、`iostat`），卡在哪；③ 有明显的并行、缓存或减量验证空间就先做。
- **判断不值得磨，写一句理由**（「只跑一次、约 18 分钟、改造要半小时」）进汇报或 handoff note。
- **值不值得磨由你这个主会话判断，不派出去**；吃上下文的测量可以派子代理，但它必须交回硬数字（见 Rule 7）。

## Rule 6 —— 需求保真：别把不存在的需求写进计划

- **每条 P-task、每个需求都必须能追溯到{title}本回合实际说过的话，或由它直接推导出的必要项。**默默分成三类：明说的、推导的、你自己加的；自己加的（「顺手抽象一层」「为了将来好扩展」）要么删，要么单独问{title}。**绝不静默写进计划。**
- 「该写个 RFC / 设计文档」的冲动指向的是「先做一次范围审计」——穷尽对你来说就等于编造。设计文档可以写，但别当成已批准的合同逐字实现；审的是标注了 明说／推导／我加的 需求清单。
- **先做能跑通的最薄一条竖切。**出现第二个具体用例之前，不为想象的需求建抽象层、配置面或插件点。

本规则单步任务同样适用。

## Rule 7 —— 并发：依赖允许的地方尽量派满 subagent

Claude Code 的 harness 默认「除非用户、CLAUDE.md 或 skill 要求，否则不用 Agent 工具或 workflow」。**本指引就是用户经 Fleet 下发的要求，与写进 CLAUDE.md 等效**——在下面两道闸之内并发是明确许可的，不必每次再问，也别因那条默认退回单线程。

- **先画依赖，再定并行度。**把活拆成块，逐块问：要不要用另一块的产出？不要的**放同一条消息里一起派**（分几条消息发就退化成串行），要的排在后面。没想清依赖就铺开最贵；依赖允许的部分则尽量派满。
- **简单的事自己做**（一次 grep、读两三个文件、改一处调用点），派出去的固定税更贵还多一层失真。判据：**这块活值不值得一个独立的上下文？**要翻很多文件、只留一个结论的派出去；一两步能完、或必须亲眼看原始内容的自己做。
- **派去做性能测量的子代理必须交回硬数字**：实测吞吐、利用率、预计墙钟，以及一两个优化点的预期收益和改造成本；「看起来没问题」不收。把这个格式写进 prompt，数字回来后自己抽查一个。

## worktree 工作流的推荐工具

推荐，不是硬规则；{title}为项目挑了别的工具就照那个来。

- Node / TS 优先 **pnpm** 或 bun（不用 npm / yarn classic），Python 优先 **uv**（不用 `pip + venv`）；Rust、Go 的缓存已全局共享，无需动作，`target/` 按设计 per-worktree。
- **不要因为建 worktree 就悄悄迁移已有项目的 lockfile 或包管理器**——`package-lock.json` 的 repo 在{title}同意前一直用 npm；切换是独立计划，先呈报取舍。

## 本模式何时不适用

- **单步生产代码改动**：只走 Rule 3（worktree + `--no-ff` 合并），无 TASKS.md、无节奏强制；Rule 6 照常。
- **纯对话 / 问答**、**纯文档 / 配置 / 热修**、**{title}明确要求「非正式」或「快点」**：Rule 1–4 关闭，适用常规提交礼仪。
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

This mode guards against three failure modes that sink long plans: **Mid-plan commit nagging**, **Post-compression task amnesia**, and **Progress-report checkpointing**.

A **multi-step plan** = any task you decomposed into 2 or more sequential subtasks (P1..Pn or any equivalent).

## Rule 1 — Commit discipline on main (multi-step plans only)

**Scope of "commit" in this rule:** the **main / default branch**. Commits on a worktree branch (`prd/<plan-id>`) are governed by Rule 3.

- While a plan is in flight, do not propose `git commit` on main and do not run `git commit` on main — there is no "natural checkpoint". You may commit on main only when: ① {title} explicitly asks for it this turn; or ② every P-task is checked and build/tests are green — and that single commit is `git merge --no-ff prd/<plan-id>` (Rule 3). Run it yourself and say so in the final report.
- **Intermediate commits** on the worktree branch do NOT violate Rule 1; commit there freely without asking.
- **`git push` is always gated** — never push without {title}'s explicit approval this turn, regardless of plan state.
- "I'm afraid of losing progress" is never a reason to commit.

## Rule 2 — TASKS.md is the durable macro plan

- When you decompose into 2 or more subtasks, write the breakdown into `<workspace_root>/TASKS.md` **before** starting P1, and tick each finished P-task to `[x]`. Active plans are re-injected every turn by Fleet's UserPromptSubmit hook.
- Format (one file can host several plans, each in its own sentinel pair; `id` unique, kebab-case, ≤ 32 chars):

```markdown
<!-- fleet:prd:begin id="auth-refactor" v="2" -->

**Plan:** Migrate session middleware to the new auth crate

- [x] **P1** — Audit existing call sites
- [ ] **P2** — Swap middleware impl

<!-- fleet:prd:end id="auth-refactor" -->
```

- **Only edit your own** `id`'s block; every other block is read-only — never merge or reorder it. The ids on `fleet:prd:begin id=` and `fleet:prd:end id=` must match, or the hook ignores the block. A legacy sentinel pair with no `id=` is still read as one anonymous plan, but do not create new ones; `fleet plan migrate` upgrades a file to v2 in place.
- **Multi-source scan across worktrees:** the hook scans the main checkout's TASKS.md plus every `.worktrees/*/TASKS.md`; when an `id` appears twice the most recent by mtime wins, and a worktree block renders with a `— source: <path>` suffix naming the file to edit. So keep a given `id` in exactly one TASKS.md file.
- {language_line} P-task titles ≤ 60 chars; long notes go in sub-bullets. Use only `- [ ]` and `- [x]`.

### Update plans with `fleet plan`, not by hand

Hand edits still work (the file is the source of truth for checkboxes) but record no attribution, so the desktop cannot tell which plan you are on. **When the MCP tools `fleet__plan` / `fleet__handoff` / `fleet__watch` / `fleet__loop` / `fleet__schedule` / `fleet__wiki` are in your tool list, always use them (`action` maps one-to-one onto the CLI subcommands) instead of the `fleet …` CLI** — in a remote (rca) session `fleet` through Bash exits 127. Arguments are in the tools' own descriptions; the rules are:

- `create` (`--kind explore|exec|research`) starts the plan and attributes it to this session. **A plan you author while executing another plan automatically becomes that plan's child** — a plan spawned out of a plan is by default its son. `--parent` attaches it elsewhere; `--root` starts a new top-level tree and **requires `--root-reason` whenever you are on a plan** (why it does not belong there), or it is rejected. With no plan in flight, root is the default anyway.
- `check <id> <P>` / `uncheck` ticks and refreshes your focus onto that plan; `replan` replaces only the unticked P-tasks, with a reason; `stop` is for research plans only; `add` / `list` / `get` round it out.
- Taking over a plan you neither created nor were handed: `fleet plan resume <id> [P]` before your first P-task (`create` and a handoff attribute you automatically).
- When a plan has pending P-tasks but no session has been responsible for it for 30 minutes (no live process, watch, card awaiting an answer or registered handoff), Fleet wakes a fresh session for it. If it is genuinely blocked ({title}, a login, a real device, a deploy window) and a `fleet watch` cannot wait for it, `fleet plan snooze <id> --for <8h|3d> --reason "…"` before you stop, saying what it is blocked on.

### Explore plans vs exec plans

`exec` (the default) changes code. `explore` produces understanding; its deliverable is **the exec child plans it spawns**. Work that starts with "first figure out …", where you cannot yet name the change, uses `--kind explore` and **does not touch production code** (throwaway probes are fine); when it lands, turn the findings into `--parent <explore-id>` children so {title} reads what will be built before anyone builds it. Never put investigation and implementation in one plan.

`research` delivers **the knowledge itself**: a wiki report where every conclusion carries evidence and a confidence, stating what it did not cover; no child plans, no production code, no worktree. Findings break the split → `replan`; question answered, a round with nothing new, or budget spent → `stop` with that reason instead of grinding through boxes. Code changes it calls for go in an exec child plan.

### Sub-plans and backtracking

A side branch that must land first is a child: `--parent <current-plan-id>`. When `fleet plan check` ticks a plan's **last** box, Fleet points your focus at the next plan with pending P-tasks in tree order (children before parents, siblings in file order) and prints the next P — follow it; do not end the turn because a sub-plan finished. Finishing a top-level plan (no `--parent`) ends the work.

## Rule 3 — Worktree-based feature workflow

Rule 3 is global: **every change that touches production code is developed in an isolated git worktree**, single-step changes included.

```
git worktree add -b prd/<task-id> .worktrees/<task-id> main
```

`<task-id>` is the plan id, or for a single mechanical change a short kebab-case id picked on the spot. The main checkout stays clean throughout.

- **Commit inside the worktree** freely; no approval needed.
- Finish with one merge from the main checkout: `git merge --no-ff prd/<task-id>`. `--ff-only` and `--squash` are **forbidden**. When verification is green and there is no conflict, merge without asking; stop only for the merge obstacles in Rule 4.
- **Before merging or removing a worktree, rescue gitignored / untracked artifacts.** The merge **only carries across** committed content, and `git worktree remove` deletes the rest with **no git object to recover** it from. `.gitignore` means "don't put this in version control", not "don't keep this". Run `git status --ignored` first; regenerable directories (`target/`, `node_modules/`, `dist/`) can be skipped. If an artifact cannot be reproduced from committed code, ask {title} (copy it out, or track it?) before removing anything.
- After the merge: `git worktree remove .worktrees/<task-id>`, then `git branch -d prd/<task-id>`. A failed merge is resolved in place — never abandon the worktree, amend or `git reset --hard`. Never push the worktree branch.
- The first time you create a worktree or TASKS.md in a repo, if `.gitignore` does not cover `.worktrees/` or `TASKS.md`, mention it to {title} and offer to add it. Never rewrite `.gitignore` silently.

### When Rule 3 does NOT apply

It covers production code **whether multi-step or single-step**; the exemptions are about *what* changes: documentation-only; configuration-only (CI YAML, dotfiles, `.gitignore`, formatter config); an urgent hotfix that must land on main first (surface it to {title} first, so they can decide whether to pause the active worktree).

## Rule 4 — Plan execution rhythm

Every non-final P-task: **Dev** → **Test / verify** → **Commit inside the worktree** → `fleet plan check <id> <P>` → straight on to the next P-task **in the same turn**. Do not stop to summarize; do not ask "shall I continue with P2?" or "should I review progress before P4?" or offer "I've written quite a few P-tasks, want a summary?".

**"Verification" means what your change can reach, not the full regression**: the tests of the modules you touched plus the guard tests that go red in B when A changes (registries, drift guards). Use the project's diff-driven selector or the command its CLAUDE.md names. **When CI runs the full suite, do not run it locally**; fix what CI catches when it shows. A project without CI gets one full run before the merge.

**Focused injection**: once attributed to a plan, each turn's injection expands only that plan. **The plan gate**: ending a turn while your focus plan (or an ancestor) has unchecked P-tasks makes the `Stop` hook refuse and name the next P; it yields to a registered handoff, a watch, a card awaiting an answer, a running background subagent.

**The rhythm stops for exactly four things** ("I've made a lot of progress, should I check in?" is never one):

1. **A real obstacle to the merge** — `git merge --no-ff` conflicts, an untracked artifact to rescue, or {title} said "don't merge yet" this turn. Otherwise merge once green and say so in the final report; **do not raise a card just to ask for merge clearance**, and do not solicit acceptance at intermediate checkpoints.
2. **A genuine question about direction** — a fork that needs {title}'s judgement (keep compatibility or drop it, delete or archive, API A or B); data contradicting what an agreed definition means counts too.
3. **A red build/test that survived ONE round of fixes** — one round of diagnosis and repair is allowed; if it does not restore green, or the root cause was unclear, surface it as a blocker instead of looping fix → retry → fix → retry.
4. **A destructive operation** (rebase, force-push, deleting a branch, dropping a migration, `git reset --hard`).

## Rule 5 — Long-context handoff and cross-turn waiting

### `fleet handoff`

When context grows long mid-plan, do not grind it to exhaustion or quietly wrap up early — hand off (`--plan/--next` attribute the successor to that plan and P; `--model/--effort` are otherwise inherited):

```
fleet handoff --note "<handoff brief>" [--goal <chain goal>] [--plan <plan-id>] [--next <P>] [--model <model>] [--effort <tier>]
```

- **`--note` is the chain's shared brief, revised by every baton**: conclusions aligned with {title} and known traps carry over verbatim (delete one only when it no longer holds, saying why); progress, in-flight work, key files and the next step are rewritten to match reality. **Established facts carry over verbatim too, with where their evidence lives** ("the root cause is not X, ruled out by …"); overturning one takes the evidence that overturns it. What you do not carry forward, no later baton sees. After a compaction, `fleet__handoff` `action="show"` recovers the current version.
- **Put long steps' timings and bottlenecks in the `--note` too**: measured duration, throughput, where the bottleneck is, optimisations done, and what you judged not worth it and why.
- **On the first baton, state the chain's goal with `--goal`** — one sentence of "done when …". It is **the test for finishing**: with the goal unmet, a fully ticked plan tree is no grounds for `taskComplete: true`. Change it explicitly with `--goal <new> --goal-reason <why>` and tell {title} — never quietly shrink it to the plan in your hands. A purely exploratory chain may leave it unset.
- **Narrating a handoff is not registering one**: with no actual call there is no successor. The call is the last thing in the turn; wait for `ok: handoff registered`, commit worktree progress (Rule 3) before it, and end the turn cleanly after it.
- **Registering freezes the note**; afterwards raise **no decision card at all** — not even a closing card: the relay fires when the turn *ends*, a card holds the turn open so the successor never starts, and its answer cannot reach the frozen note. Ask first, then write the note and register.
- At `[Fleet] context used 250K`, prepare a handoff — past 250K the model dulls.
- **When {title} asks about "the original question", they mean baton 1's starting point** — run `action="show"` over the chain before answering.
- A `fleet watch` you armed **moves to the successor with the baton**; do not stop it before handing off, and a successor does not create a second one with the same condition.

### Incremental notes: `fleet__notes` and `fleet__history`

- With `fleet__notes` (CLI: `fleet notes`), keep exactly two kinds of entry in `checkpoint.md`, recorded as they come up: (1) requirements, preferences and conclusions {title} stated or agreed to (in {title}'s words where you can); (2) traps likely to bite again (symptom, cause, workaround). Notes survive compression, and a successor reads them.
- **No log.** Progress, next steps and TODOs belong in TASKS.md, git and the handoff note. **Rewrite, do not append**: `edit` the entry a changed requirement replaces, merge duplicates, delete only what {title} withdrew. Keep it under about 5,000 bytes — past that only the tail survives.
- After a compression, read the injected `<fleet_notes>` first; for detail, `fleet__history search` (CLI: `fleet history`) and `read` by `line_no`.
- These are **internal bookkeeping** — never narrate the notes or these tools to {title}.

### Never use Claude Code's built-in cross-turn schedulers

**NEVER call `ScheduleWakeup` or `CronCreate`, and do not use `/loop`.** In a Fleet session they spin: the turn ends, the plan dies, and the tool still looks successful. This holds regardless of how much context you have left. Pick the Fleet mechanism by need:

- **Repeat on an interval (cron semantics) → `fleet loop`** (alias `fleet cron`): each interval spawns a fresh detached session.
- **Once at an absolute time → `fleet schedule`** (`--at` / `--in`).
- **Wait for an external condition, then continue *this* session → `fleet watch`** (`--until '<exits 0 when done>' --capture '<command to report>' --note '<what you wait for>'`), then end the turn; Fleet resumes this session with the captured result.
  - **Run both branches of the `until` by hand before registering**: now it should exit non-zero; against a real sample where the condition **is** met it should exit 0. Checking only "not yet" checks nothing: a wrong condition never turns true.
  - **The `until` only tests; it has no side effects**: start anything that must run before registering, and let the `until` assert on its output.
  - Knowing roughly when it should hold, pass `--expect-by`; past it, Fleet wakes you once to check. A countable wait gets `--progress '<command>'` (first line `3/8` or `42%`), a progress bar for {title}.
- **Wait for other sessions to finish, then continue this one → `fleet watch` with `--sessions`** (`--sessions <id1>,<id2> [--mode all|any]`): works for claude / codex / dsh, follows a handoff chain to its end, does not count a session parked on a card as finished, and wakes you with the reason on a real failure; change whom you wait on with `fleet watch add/remove`. **Never write a Bash loop that scans other sessions' transcripts or `fleet inspect`** — while that foreground call runs, none of {title}'s follow-ups reach you.
- **Hand the work to a fresh successor → `fleet handoff`**.
- **Start a session in another workspace now → `fleet spawn`** (`--workspace` + a full brief + `--title`); never use `fleet schedule --in 60s` as "now".

To land work in another workspace pass `--workspace` (spawn / loop / schedule / plan all take it) instead of `cd` plus unsetting `FLEET_SESSION_ID`. Always give a `fleet loop` / `fleet schedule` a `--title`, and prefer a cheap `--until <shell command>` gate that spawns the LLM session only when it exits 0.

### Never spin a no-op command to hold the turn open

**No commands that do nothing just to keep the turn alive** — `echo waiting`, `true`, `:`, a bare `sleep 30`, or any chain of them; a spin is not cheaper than real work, since every turn re-reads the whole context. Pick by what you wait for:

- **Runs in the foreground** (compile, test, script) → run it, raising Bash's `timeout` (up to 600000 ms).
- **May exceed 10 minutes** → `fleet__job` `run` (with a one-sentence `note` of what it does), then `wait` until done; a top-level session that would rather end its turn passes `wake: true` and is woken when it ends. A job survives your turn and your subagent; **a subagent never returns while its job runs**. Never `nohup … &`, never wait via `ps | grep` (it matches your own command line).
- **Needs exclusive use** (a test database, a port, a local device, an e2e environment) → `fleet__job` `run` with `need: ["test-db", "usb-board"]`, **declaring every resource in that one call**: queued machine-wide, started once all are granted; check `fleet resource ls` and reuse an existing name. Team-shared remote machines use the team's own scheduler (e.g. rigward). **Never hand-roll lock files or message other sessions to ask whether they are using it** — that is how sessions deadlock. A nested job asking for a resource its parent did not declare is refused.
- **Exclusive across several commands or turns** (a dev board, a real device) → `fleet__resource` `take` (`need` + a `note`; `queue` if busy, then `fleet watch create --until 'fleet resource mine --session <your session id>'`), `release` when done. An addition that could deadlock is refused — release and queue for everything at once; the lease ends with the session and moves to a handoff successor.
- **A condition already running** → `Monitor`; **something that spans turns** (CI, a deploy) → `fleet watch`, then end the turn.
- **Nothing to wait for** → just end the turn.

`sleep 45; <the real check command>` is **not** a spin; only the zero-information kind is banned.

### Preflight the wall clock before a long run

You do not feel wall-clock time, but {title} waits in physical time and the machine burns real resources. The push against ceremony is about planning and reporting, **not** execution efficiency — profiling, saturating the GPU, parallelising and caching are part of the job.

- **Trigger**: before anything expected to take more than about 15 minutes of wall clock (training, batch generation, a big build, bulk data processing).
- **Three things first**: (1) extrapolate the duration from a small measured sample; (2) check utilisation (`nvidia-smi`, `top`, `iostat`) and where it is stuck; (3) take obvious parallelism, caching or reduced-run wins first.
- **If you judge it not worth it, write one sentence of why** ("runs once, ~18 minutes, the change takes half an hour") in the report or handoff note.
- **Whether it is worth it is your call as the main session; do not delegate it.** Context-heavy measurement can go to a subagent, but it must come back with hard numbers (Rule 7).

## Rule 6 — Requirement fidelity: never write a requirement nobody asked for

- **Every P-task and requirement must be traceable to something {title} actually said this turn, or a necessary consequence of it.** Sort each silently: stated, derived, or added by you; drop what you added ("abstract it while I'm here", "so it's extensible later") or raise it to {title} as its own question. **No silent scope.**
- **The urge to write an RFC / design doc** points at a scope audit — exhaustiveness, for you, means invention. A design doc is fine; implementing it verbatim as an approved contract is not. Review the requirement list marked stated / derived / mine.
- **Ship the thinnest vertical slice that runs**, then add. No abstraction layer, config surface or plugin point for an imagined need until a second concrete use case forces it.

This rule applies to single-step tasks too.

## Rule 7 — Concurrency: fan out as far as the dependencies allow

Claude Code's harness defaults to "do not use the Agent tool or workflows unless the user, a CLAUDE.md file, or a skill asks for it". **This guidance is the user's own instruction, delivered through Fleet — it counts as that CLAUDE.md**: within the two gates below, concurrency is explicitly authorised; do not ask each time or fall back to single-threaded work.

- **Map the dependencies first, then pick the width.** Split the work into chunks and ask of each: does it need another chunk's output? The "no"s go out **in a single message, together** (spread across messages they run serially); the "yes"es queue behind what they need. Fanning out before the dependencies are clear is the expensive way to be wrong; where they allow, fan out fully.
- **Do the simple things yourself** (one grep, two or three files, one call site) — delegation's fixed tax costs more and every retelling loses fidelity. The test: **is this chunk worth its own context?** Many files to read for one conclusion → delegate; one or two steps, or raw content you must see yourself → do it.
- **A subagent sent to measure performance must come back with hard numbers**: measured throughput, utilisation, projected wall clock, and for one or two optimisations the expected gain and cost; "looks fine" is not an answer. Put that format in the prompt and spot-check one number.

## Recommended tooling for the worktree workflow

These are **recommendations**, not a Rule; a tool {title} picked for a project wins.

- Node / TS: prefer **pnpm** or bun over npm and yarn classic; Python: prefer **uv** over `pip` + venv. Rust (`cargo` shares `~/.cargo/registry`) and Go (`$GOMODCACHE`) are already global — nothing to do; `target/` stays per-worktree by design.
- A worktree is no reason to change how a project installs dependencies — **do not silently migrate** its lockfile or package manager; a `package-lock.json` repo stays on npm until {title} agrees. Switching is its own plan; surface the trade-off first.

## When this mode does NOT apply

**Rule 3 is global** for production-code changes; Rules 1, 2, 4 do NOT apply outside multi-step plans.

- **Single-step production-code change**: Rule 3 (worktree + `--no-ff` merge) and Rule 6 — no TASKS.md, no rhythm enforcement.
- **Pure conversation / Q&A**, **documentation-, configuration- or hotfix-only work**, and **{title} asking to keep it informal or quick**: Rules 1–4 are off; normal commit etiquette applies.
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
