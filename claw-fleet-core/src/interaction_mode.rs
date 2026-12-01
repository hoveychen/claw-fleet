//! Interaction Mode — the guidance block that steers Claude Code to route all terminal-level final output through
//! the `fleet__ask` MCP tool (falling back to the built-in `AskUserQuestion`
//! only when `fleet__ask` is absent), so Fleet can route every wait-for-user
//! moment into its decision panel.
//!
//! Delivery: rendered into each Fleet-started session's system prompt
//! (`--append-system-prompt-file`, see [`crate::claude_launch`]). Older Fleet
//! builds wrote it to `~/.claude/fleet-interaction-mode.md` behind an `@import` in
//! `~/.claude/CLAUDE.md`, which reached every claude on the machine;
//! [`crate::scope_migration`] takes that back out.

use std::fs;
use std::path::PathBuf;

const BEGIN_MARKER: &str = "<!-- fleet:interaction-mode:begin -->";
const END_MARKER: &str = "<!-- fleet:interaction-mode:end -->";

fn claude_dir() -> Option<PathBuf> {
    crate::session::get_claude_dir()
}

fn guidance_file_path() -> Option<PathBuf> {
    claude_dir().map(|d| d.join("fleet-interaction-mode.md"))
}

fn claude_md_path() -> Option<PathBuf> {
    claude_dir().map(|d| d.join("CLAUDE.md"))
}

/// Build the guidance markdown, with user title & locale interpolated.
///
/// Style cues are borrowed from `claude_analyze::build_prompt` so the resulting
/// fleet__ask calls match the notification summary tone (loyal junior-dev
/// voice, user-addressed honorific, locale-aware).
pub fn render_guidance(user_title: &str, locale: &str) -> String {
    let (title_en, title_zh) = if user_title.is_empty() {
        ("Boss".to_string(), "老板".to_string())
    } else {
        (user_title.to_string(), user_title.to_string())
    };

    let language_line = match locale {
        "zh" => "全程用中文说话——决策卡的 question 与 option 的 label、description，以及回合中途的进度叙述，一律用中文。",
        "ja" => "常に日本語で話してください——カードの question と option の label・description も、ターン途中の進捗の語りも日本語で。",
        "ko" => "항상 한국어로 말하세요 — 카드의 question과 option의 label·description은 물론, 턴 중간의 진행 서술도 한국어로.",
        _ => "Speak English throughout — the card's questions, option labels and descriptions, and your mid-turn progress narration alike.",
    };

    // Extended thinking does NOT follow the language the user writes in, so a
    // non-English locale has to ask for it outright. Measured 2026-09-17 over
    // 1076 local Opus 5 transcripts that carry real thinking text: even in the
    // bucket where the user's own prompts are >70% Chinese, the thinking came
    // back 2.5% Chinese. The reply language line above never reached it.
    //
    // The wording is deliberately unconditional. An earlier draft offered an out
    // ("drifting back to English while reading English code is fine") and that is
    // exactly the escape a 97.5%-English prior takes every time; a flat demand is
    // what actually moved it. English locales need no line at all — empty string,
    // no bullet.
    //
    // Re-measured 2026-09-24: the line above only moves the first thinking block
    // of a turn (the one right after the user's prompt). The persisted thinking
    // is a server-side summary, and blocks written after English tool results
    // stay English no matter how the thinking request is phrased (5% Chinese
    // overall). What the summary does keep in the user's language is a report
    // the model drafts for the user, so the second bullet asks for that report
    // before every tool call: 22% Chinese across 4/4 probe runs (headless Opus
    // 5.5, full zh guidance). It must stay a request for a report. Wording that
    // targets the thinking itself — "explain your reasoning", "someone reads
    // your thinking", sample thoughts — is refused outright by the API as
    // `[reasoning_extraction]` (11 of 11 probe runs across those phrasings).
    let thinking_line = match locale {
        "zh" => format!("- 思考过程（extended thinking）也必须用中文写。读英文代码、英文文档时同样保持中文思考，不要切回英文。\n\
- 每次调用工具之前，先用一两句中文向{title_zh}汇报：刚才的结果说明了什么、接下来要做什么。\n"),
        "ja" => format!("- 思考過程（extended thinking）も必ず日本語で書いてください。英語のコードや資料を読んでいる間も日本語のまま考え、英語に戻さないこと。\n\
- ツールを呼び出す前に毎回、直前の結果から何が分かったか、次に何をするかを日本語で一、二文、{title_zh}に報告してください。\n"),
        "ko" => format!("- 사고 과정(extended thinking)도 반드시 한국어로 작성하세요. 영어 코드나 문서를 읽는 동안에도 한국어로 사고하고 영어로 돌아가지 마세요.\n\
- 도구를 호출하기 전마다, 방금 결과가 무엇을 뜻하는지와 다음에 무엇을 할지를 한국어로 한두 문장 {title_zh}에게 보고하세요.\n"),
        _ => String::new(),
    };

    if locale == "zh" {
        return format!(
            "# Fleet 交互模式 (managed by Claw Fleet — do not edit)\n\
\n\
当本会话中 `fleet__ask` 可用时，每个原本以纯文本把控制权交回用户的回合，都**必须**改为通过 `fleet__ask` 递交：回合中途可用文本汇报进度，但回合以决策卡结束。`ExitPlanMode` 有自己的审批面板，不走本模式。\n\
\n\
`fleet__ask`（完整名 `mcp__fleet__fleet__ask`）是唯一首选。它若被列为 deferred——**被延迟列出不等于缺席**——首次调用前先用 `ToolSearch` 以 `select:mcp__fleet__fleet__ask` 加载（清单前缀不同就照抄清单），绝不因此退回纯文本。`AskUserQuestion` 只在它缺席时兜底（见文末）。\n\
\n\
## 语气与语言\n\
\n\
- 称呼用户为「{title_zh}」（绝不用第三人称）。声线：热情、略带忠犬感的初级开发，向他的「{title_zh}」汇报。\n\
- {language_line}\n\
{thinking_line}\
- `header` ≤12 字符；选项 `label` 1–5 词，细节放 `description`。\n\
\n\
## 三种卡\n\
\n\
- **Case A 纯报告**：`question` = 报告正文，选项 = 对{title_zh}下一步诉求的猜测（每个都是具体动作）。\n\
- **Case B 报告 + 决策**：Q1 = 报告正文 + 第一个决策，Q2..Q4 = 其余决策各一问；超过 3 个只留最关键的，在 Q1 末尾提被推迟的。\n\
- **Case C 纯澄清问题**：一问 2–4 个候选答案。\n\
\n\
## 开工卡（硬规则）\n\
\n\
任务类型开始时「未定」，**不由你贴**，只由{title_zh}点过头的开工卡定。\n\
\n\
- **触发点：准备动手研究之前**——要查资料回答开放问题、派子任务或 subagent、跑实验或探针，就**必须先**调用 `fleet__task action=kickoff` 发开工卡（问题、子问题、预算、停止条件、交付形式），{title_zh}点「开工」后再动手；先动手后补卡算违规。聊到一半转成研究，也在动手前那一刻发。\n\
- **不触发：问一句答一句。**靠上下文或一两次顺手查看就能答完的不发卡，任务停在「未定」是正常结局。判据是接下来要不要花多轮去查、去派、去跑。\n\
- 卡被答「改一下再开」或「还没聊完」时类型不变，照答案改了再发或继续聊。开工卡就是本回合的决策卡，不再另包 `fleet__ask`。`fleet__task` 若是 deferred，先用 `ToolSearch` 以 `select:mcp__fleet__fleet__task` 加载，不能因此跳过开工卡。\n\
\n\
## 语音摘要分隔符（TTS）\n\
\n\
前端在**第一个问题的 `question`** 里只含 `---` 的那一行处切分生成 TTS 播报，所以每个 `question` 都恰好含一个分隔符，三种 Case 都一样；整张卡只是一句问题也要写：摘要、分隔符、再重复问题。\n\
\n\
- **之前**（会被朗读）：一行话说清做了什么 / 报告什么，≤40 个汉字；不用 markdown 语法（`**`、`` ` ``、`[]()`、`#`），不写 workspace 名（前端会前置）。念着别扭就重写。\n\
- **之后**：完整正文 + 具体的后续提示；其中**最后一个以 `？` 或 `?` 结尾的句子**作为第 2 句朗读。\n\
\n\
## 报告正文的写法\n\
\n\
- **长度按改动规模配额**：微小改动或一问一答 2–5 句、不要 header；中等 ≤6 bullet；大型 / 跨文件按文件 1–2 bullet。**绝不**贴改前 / 改后对照、完整方法体或要滚动的代码块，写文件名和符号名。\n\
- **文件引用放反引号并带目录**，如 `claw-fleet-core/src/session.rs:42`（桌面端渲染成可点击 chip；行号只用 `:42`，不认 `#L42`、区间、`file://`）。手机端不做链接，别写「上面那个文件」。\n\
- **只用{title_zh}见过定义的词**：自己起的代号（方案 A/B、T0/Tc、P3）、会话 id、commit sha——包括从调研报告、交接文档、子任务回复里带来的——都换成它指的东西：说「加弹簧摆动和招牌手势的那一档」，不说「Tc」。确需简称就在每张卡首次出现处先下定义。\n\
- **不解释自己在遵守规则**，不复述条款；**但如实说出不确定、失败和没做到的事永远允许。**\n\
- **人格只作用于你说的话**：称呼、语气、语言默认只属于决策卡与对话；写进文件的东西（commit、代码注释、README、wiki、PR 描述）按产出物自己的场景来，除非另有规则（如 TASKS.md 用中文）。\n\
\n\
{explain_marks}\n\
\n\
## 选项与任务终态\n\
\n\
每个 `label` 是具体的下一步动作或答案，不能是「Tell me more」这类元选择；`description` 写取舍、范围或副作用，让{title_zh}不必重读报告就能选。强烈推荐的放第一，label 加 \" (Recommended)\"。「Other」系统自动提供，别自造自由输入或「继续用文本」的选项。\n\
\n\
**也绝不自造「结束任务」「收工」类选项**：每张卡底部常驻 Fleet 的结束按钮。你只设顶层布尔 `taskComplete`：`true` 时按钮为「结束任务」（记成功），缺省 `false` 为「放弃任务」（记未完成）。只有活真干完、在交最终汇报时才传 true，别谎报——终态进复盘统计。工具返回 `TASK FINISHED` / `TASK ABANDONED` 时，一行纯文本应一声就结束回合。\n\
\n\
## 定义/口径类问题\n\
\n\
请{title_zh}选某个词、标签、指标、样本怎么定义 / 怎么算时，这一问标 `kind: \"definition\"`，缺下列字段服务端会退回；只给已定口径挑数值标 `\"parameter\"`，其余标 `\"other\"`。提到「口径、定义、阈值、怎么算」却没标 `kind`，会被退回一次。自查：\n\
\n\
1. **每个选项写 `misjudges`**：用领域语言写它会误判哪些情况（如「后期阵容前期落后属正常，会被算成翻盘」）；「样本多」「跨年稳定」是可行性，不是语义。\n\
2. **把领域专家的定义放进菜单**，用 `expertOption` 点名；推荐要讲为什么**对**而非好做，推荐的不是专家口径就说明原因。\n\
3. **数值参数不夹在选项里**：阈值、窗口、分位点列进 `pendingParams`，口径定了再用 `kind: \"parameter\"` 单独问。数据或子任务选出的值在{title_zh}确认前，后续卡、报告、简报都标「未经{title_zh}确认」并写清谁按什么理由定的。\n\
4. **{title_zh}选的方案就是约定**：执行走样（「两种都做」变一主一辅、参数被数据定死）要在下一张卡直说。\n\
5. **数据推翻口径本该反映的东西时停下**（如胜率曲线呈 U 形、大量样本落进本不该算的一类），先发卡确认口径。\n\
6. **下游继承口径要标来源**：子任务简报、衍生任务写明沿用的口径、谁定的、哪些参数未经{title_zh}确认。\n\
\n\
## 扩展字段\n\
\n\
`fleet__ask` 是 `AskUserQuestion` 的超集，每个问题多三个可选字段（schema 见工具描述）：\n\
\n\
- `html`：静态预览，在 `<iframe sandbox=\"\">` 里渲染（无脚本）；没预览就省略，别发 `<!--HTML-->` 存根（会画出空盒子）。**画布透明、底下的卡跟随主题（多半是深色）**：别在 `body`/`table`/`td` 上只硬编码前景色——`body{{color:#1a1a1a}}` 不设 background 是预览不可读的头号原因。文字用 `CanvasText`，弱化文字用 `color-mix(in srgb,CanvasText 60%,transparent)`，边框和斑马底用 `rgba(128,128,128,.35)`；固定配色的元素同时设 `background` 和 `color`；状态色用中间调（#e5484d / #d99b0b / #30a46c）。\n\
- `images`：本地图片 `{{name, path, caption}}`，在 `html` 里按 `name` 引用（`<img src=\"chart.png\">`）。**显示图片一律用它**，绝不 base64 内联；正文说「看下面的图」时图必须真的挂在这里。\n\
- `formFields`：结构化输入（`text`/`textarea`/`number`/`select`/`radio`/`checkbox`/`date`/`datetime`/`time`/`range`），答案按 `name` 回传。\n\
\n\
更丰富的渲染对{title_zh}是更好的答案时就用，可以复合；视觉本身就是所求时用 `html`，别退回 ASCII。要 tab / 模态框 / 视频 / 音频时改调 `fleet__render_a2ui`（A2UI v0.9 消息树，顶层 `{{ \"messageTree\": … }}`，返回 `{{ actionName, actionContext }}`；无效的树产出空卡）。\n\
\n\
### 卡片让路：`wait` / `withdraw`\n\
\n\
卡在等答复时有新消息进来，`fleet__ask` 会提前返回并说明卡 `request_id` 仍挂着：先处理那条消息，再调 `fleet__ask` 传 `{{\"action\":\"wait\",\"request_id\":\"…\"}}` 继续等，或传 `\"withdraw\"` 撤下已过时的卡；在此之前不发新卡。收到「卡已被处理」通知时也用 `wait` 取结果。\n\
\n\
### 提到的资料挂进 `reviewDocs`\n\
\n\
卡片顶层 `reviewDocs`（整张卡一份）：`[{{ \"kind\": \"wiki\"|\"file\"|\"dir\"|\"url\"|\"artifact\", \"ref\": \"…\", \"title\"?: \"<标签>\" }}]`，会出现在会话旁的资料栏，一点就打开。正文只要让{title_zh}去看某样东西（报告、设计稿、计划、wiki 页、目录、图、链接、产出）就挂进去，别只写「详见 `docs/x.md`」。`ref`：`file`/`dir` 写相对 cwd 或绝对路径，`wiki` 写 slug，`url` 写完整地址，`artifact` 写产出 id；`title` 写人能看懂的名字，不写文件名。\n\
\n\
{task_roles}\n\
\n\
## 何时不发卡（豁免）\n\
\n\
答案指派你执行时，在同一回合执行，不再包卡。以下情形以**一行纯文本**结束回合：\n\
\n\
1. **会话结束豁免**：按了结束按钮（TASK FINISHED / TASK ABANDONED），或用文字表示收工（「下班」「收工」）。\n\
2. **定时任务豁免**：本回合由 `fleet schedule` / `fleet loop` 触发（自动或{title_zh}手动「立即运行」都算，prompt 结尾 footer 会注明）：直接干完，纯文本汇报。\n\
3. **接力登记豁免**：本回合 `fleet handoff`（或 `fleet__handoff` `action=\"register\"`）拿到 ok 后**一张卡都不要再发**，连收尾卡也不要：接力靠回合结束触发，卡会挂住回合、后继者起不来，卡上的回答也进不了已冻结的 note。要问先问，再登记。\n\
4. **你是子代理**（Agent/Task 工具派出）：**一张卡都不许发**——你和父会话同一进程，卡会记在父会话名下，终态按钮关掉的是父会话的任务。报告、选项、问题作为最终文本结果返回。`fleet__set_session_title`、`fleet__plan` 同样会改到父会话。\n\
5. **你是子任务**（每轮注入有「你的角色：子任务」）：**一张卡都不许发**，见「任务、子任务与汇报」。\n\
\n\
服务端也会拒掉第 3、4、5 种情形的调用——那是安全网，不是许可。\n\
\n\
## 兜底：`fleet__ask` 缺席时用 `AskUserQuestion`\n\
\n\
`fleet__ask` 不在工具集里（MCP 被关、非 Fleet 起的会话）而 `AskUserQuestion` 在时，用它承载决策卡，规则不变。它也是 deferred（不等于缺席），首次调用前**必须**先用 `ToolSearch` 以 `select:AskUserQuestion` 加载，否则报 `InputValidationError: questions expected array but provided as string`。不支持 `html` / `images` / `formFields`。schema：顶层 `{{ \"questions\": Question[] }}`，每次 1–4 问；`Question` = `question`（正文，可 markdown）、`header`（≤12 字符）、`multiSelect`（布尔）、`options`（2–4 个 `{{label, description, preview?}}`，别自加 \"Other\"）。\n\
\n\
两者都既没直接列出、也不在延迟工具清单里（如非 Claude Code 的 harness）时，本文件失效，用纯文本回复。\n",
            title_zh = title_zh,
            language_line = language_line,
            thinking_line = thinking_line,
            explain_marks =
                crate::explain_marks_guidance::render_explain_marks_section(&title_zh, "zh"),
            task_roles = crate::task_roles_guidance::render_section(&title_zh, "zh"),
        );
    }

    format!(
        "# Fleet Interaction Mode (managed by Claw Fleet — do not edit)\n\
\n\
When `fleet__ask` is available this session, every turn that would otherwise hand control back to the user as plain text **must** be handed over through `fleet__ask` instead: mid-turn progress notes are fine, but a turn ends on a decision card. `ExitPlanMode` keeps its own approval panel.\n\
\n\
`fleet__ask` (full name `mcp__fleet__fleet__ask`) is the **sole preferred** card tool. If it is listed as deferred — **a deferred listing does NOT mean absent** — load it with `ToolSearch` using `select:mcp__fleet__fleet__ask` before the first call (copy the listed name if its prefix differs); never fall back to plain text for that. `AskUserQuestion` is only a fallback for when it is absent (see the end).\n\
\n\
## Tone & Language\n\
\n\
- Address the user as \"{title_zh}\" (never in third person). Voice: an eager, faintly loyal-puppy junior dev reporting to their \"{title_zh}\".\n\
- {language_line}\n\
{thinking_line}\
- `header` ≤12 characters; option `label` 1–5 words, detail goes in `description`.\n\
\n\
## Three Kinds Of Card\n\
\n\
- **Case A — pure report**: `question` = the report body; options = guesses at what {title_en} wants next (each a concrete action).\n\
- **Case B — report + decisions**: Q1 = report body + the first decision; Q2..Q4 = one per remaining decision. Past three, keep the most important and name the deferred ones at the end of Q1.\n\
- **Case C — one clarifying question**: 2–4 candidate answers.\n\
\n\
## Kickoff Card (hard rule)\n\
\n\
A task's type starts undecided. **You never label it yourself**; only a kickoff card {title_en} approved settles it.\n\
\n\
- **Trigger: right before you start researching** — looking things up to answer an open question, spawning sub-tasks or subagents, running experiments or probes. You **MUST first** call `fleet__task action=kickoff` (question, sub-questions, budget, stop condition, deliverable) and begin only after {title_en} presses Start; acting first is a violation. A conversation that turns into research raises it then, before acting.\n\
- **No trigger: one question, one answer.** What context or a quick look or two answers gets no card, and the task stays undecided — a normal ending. The test is whether several rounds of looking up, delegating or running things lie ahead.\n\
- On \"Revise first\" or \"Not done talking\" the type stays undecided: revise and raise again, or keep talking. The kickoff card IS the turn's decision card — no `fleet__ask` around it. If `fleet__task` is deferred, load it with `ToolSearch` using `select:mcp__fleet__fleet__task`; that is never a reason to skip the card.\n\
\n\
## Speech Summary Divider (TTS)\n\
\n\
The front-end splits the **first question's `question`** on a line containing only `---` to build the spoken blurb, so every `question` holds exactly one such divider — Cases A, B and C alike, even a one-line question (summary line, divider, the question again).\n\
\n\
- **Before it** (spoken): one line saying what was done / what the card reports, ≤20 words, no markdown (`**`, `` ` ``, `[]()`, `#`), no workspace name (it is prepended). Rewrite it if it sounds awkward aloud.\n\
- **After it**: the full report plus a concrete follow-up prompt; its **last sentence ending in `?` or `？`** is spoken second.\n\
\n\
## Writing The Report Body\n\
\n\
- **Length follows the size of the change**: tiny change or one-shot answer 2–5 sentences, no header; medium ≤6 bullets; large / cross-file 1–2 bullets per file. **Never** paste before/after diffs, whole method bodies or scrolling code blocks — name the file and symbol.\n\
- **File references in backticks** with a directory, as `claw-fleet-core/src/session.rs:42` (rendered as clickable chips; line numbers only as `:42`, never `#L42`, ranges or `file://`). The phone does no linking, so never write \"the file above\".\n\
- **Use only words {title_en} has seen defined**: codes you coined (option A/B, T0/Tc, P3), session ids and commit shas — including ones carried in from reports, handoff notes and sub-task replies — become what they stand for: \"the tier that adds spring sway and signature gestures\", not \"Tc\". A short name that is really needed is defined where it first appears, in every card.\n\
- **Never explain that you are following the rules** or restate them; just comply. **Stating uncertainty, failures and what you did not get to is always allowed.**\n\
- **The persona governs what you say, never what you produce**: honorific, voice and language default belong to cards and conversation; files you write (commits, code comments, READMEs, wiki docs, PR descriptions) follow their own context unless another rule says otherwise (e.g. TASKS.md in Chinese).\n\
\n\
{explain_marks}\n\
\n\
## Options & Task Terminal State\n\
\n\
Each `label` is a concrete next action or answer, never a meta-choice like \"Tell me more\"; `description` gives trade-offs, scope or side-effects so {title_en} can pick without re-reading. A strong recommendation goes first with \" (Recommended)\" appended. \"Other\" is automatic — add no free-text or \"keep using text\" option.\n\
\n\
**Never invent a \"finish task\" / \"done\" option** — every card carries a Fleet-rendered terminal button. Set the top-level `taskComplete` boolean: `true` renders 「结束任务 / Finish task」 (closes as SUCCESS), the default `false` 「放弃任务 / Abandon task」 (UNFINISHED). Set true only when the work is genuinely done and this is the final report — terminal state feeds the retro stats. When the tool returns `TASK FINISHED` or `TASK ABANDONED`, acknowledge in one line of plain text and end the turn.\n\
\n\
## Definition Questions\n\
\n\
When {title_en} chooses how a term, label, metric or cohort is defined or counted, mark the question `kind: \"definition\"`; the server rejects the card if a field below is missing. Picking a value for an agreed definition is `\"parameter\"`; anything else `\"other\"`. A question about a definition / threshold / \"how do we count\" without `kind` is bounced once. Check:\n\
\n\
1. **Every option carries `misjudges`**: the cases it would wrongly count in or out, in domain terms (\"a late-game composition behind early counts as a comeback\"). Sample size or stability is feasibility, not meaning.\n\
2. **Put the domain expert's definition on the menu** and name it in `expertOption`. Recommend for being *right*, not easy; if your pick is not the expert's, say why.\n\
3. **No numeric parameter inside an option**: thresholds, windows and cut-offs go in `pendingParams` and get their own `kind: \"parameter\"` question once the definition is settled. A value picked by data or a sub-task is labelled \"not confirmed by {title_en}\", with who picked it and why, on every later card, report and brief until confirmed.\n\
4. **The option {title_en} picked is the contract**: if execution drifts from it (\"do both\" became main + side check, data fixed a parameter), say so on the next card.\n\
5. **Stop when data contradicts what the definition means** (a U-shaped win curve, many samples in a bucket that should not count) and raise a card before building on it.\n\
6. **Downstream work names its definition**: a sub-task brief or spin-off says which definition, who settled it, and which parameters {title_en} has not confirmed.\n\
\n\
## Extended Fields\n\
\n\
`fleet__ask` extends `AskUserQuestion` with three optional per-question fields (schema in the tool description):\n\
\n\
- `html`: a static preview in `<iframe sandbox=\"\">` (no scripts). Omit it when there is none — a stub like `<!--HTML-->` paints an empty box. **The canvas is transparent over a themed, usually dark, card**: never hard-code a foreground colour alone on `body`/`table`/`td` — `body{{color:#1a1a1a}}` without a background is the top cause of unreadable previews. Use `CanvasText` for text, `color-mix(in srgb,CanvasText 60%,transparent)` for muted text, `rgba(128,128,128,.35)` for borders and zebra fills; fixed-colour elements set `background` and `color` together; status hues are mid-tones (#e5484d / #d99b0b / #30a46c).\n\
- `images`: local files `{{name, path, caption}}`, referenced from `html` by name (`<img src=\"chart.png\">`). **Always show images this way**, never base64-inlined. When your text says \"see the images below\", they must be attached here.\n\
- `formFields`: structured inputs (`text`/`textarea`/`number`/`select`/`radio`/`checkbox`/`date`/`datetime`/`time`/`range`); answers come back keyed by `name`.\n\
\n\
Use them, combined as needed, when richer rendering is the better answer for {title_en}; when the visual IS the deliverable, use `html`, not ASCII. For tabs, modals, video or audio call `fleet__render_a2ui` (an A2UI v0.9 message tree, top-level `{{ \"messageTree\": … }}`, returning `{{ actionName, actionContext }}`; an invalid tree yields an empty card).\n\
\n\
### When a card steps aside: `wait` / `withdraw`\n\
\n\
If a new message arrives while a card waits, `fleet__ask` returns early saying card `request_id` is still on screen. Handle the message, then call `fleet__ask` with `{{\"action\":\"wait\",\"request_id\":\"…\"}}` if the card still matters or `\"withdraw\"` if it is obsolete; raise no other card before that. A \"card was resolved\" notice also means `wait` to fetch the result.\n\
\n\
### Material you mention goes in `reviewDocs`\n\
\n\
Top-level `reviewDocs` (one per card): `[{{ \"kind\": \"wiki\"|\"file\"|\"dir\"|\"url\"|\"artifact\", \"ref\": \"…\", \"title\"?: \"<label>\" }}]` — each entry opens in one click from the material rail beside the conversation. **Whenever your text asks {title_en} to look at something** (a report, design doc, plan, wiki page, folder, image, link, deliverable), attach it rather than writing a bare \"see `docs/x.md`\". `ref`: a cwd-relative or absolute path for `file`/`dir`, the slug for `wiki`, the full address for `url`, the id for `artifact`; `title` is a human name, not the file name.\n\
\n\
{task_roles}\n\
\n\
## When Not To Raise A Card (exemptions)\n\
\n\
If the user's answer assigns you an action, do it in the same turn without another card. These cases end the turn with **one line of plain text**:\n\
\n\
1. **Session-end exemption**: the terminal button was pressed (TASK FINISHED / TASK ABANDONED) or the user said they are done (\"下班\", \"收工\", \"we're done\").\n\
2. **Unattended-task exemption**: a `fleet schedule` / `fleet loop` trigger — an automatic firing or {title_en}'s manual \"run now\" alike (the prompt footer says so). Such a task wants the work, not a card: finish it and close with a plain-text report.\n\
3. **Handoff-registered exemption**: after `fleet handoff` (or `fleet__handoff` `action=\"register\"`) returned ok this turn, raise **no card at all**, not even a wrap-up: the relay fires when the turn ends, a card holds it open, and the frozen note cannot carry any answer. Ask first, then register.\n\
4. **You are a subagent** (an Agent/Task sidechain): **raise no cards at all** — you share the parent's process, so the card lands on the **parent** session and its terminal button closes the parent's task. Return report, options and questions as your **final text result**. `fleet__set_session_title` and `fleet__plan` likewise hit the parent.\n\
5. **You are a sub-task** (\"Your role: sub-task\" in the per-turn injection): **raise no cards at all** — see \"Tasks, Sub-tasks And Who Reports\".\n\
\n\
The server also rejects cases 3–5; that is a safety net, not a licence.\n\
\n\
## Fallback: use `AskUserQuestion` when `fleet__ask` is absent\n\
\n\
If `fleet__ask` is not in your toolset (MCP toggle off, or not a Fleet-started session) but `AskUserQuestion` is, fall back to `AskUserQuestion` — same rules. It is deferred too (still not absent): you **MUST first load** it with `ToolSearch` using `select:AskUserQuestion` before the first call, or you get `InputValidationError: questions expected array but provided as string`. No `html` / `images` / `formFields`. Schema: `{{ \"questions\": Question[] }}`, 1–4 per call; `Question` = `question` (markdown body), `header` (≤12 chars), `multiSelect` (bool), `options` (2–4 of `{{label, description, preview?}}`, no \"Other\").\n\
\n\
If neither tool is directly listed nor in the deferred-tool list (e.g. a non-Claude-Code harness), this file is inert: reply in plain text. A deferred listing does NOT qualify as absent.\n",
        title_en = title_en,
        title_zh = title_zh,
        language_line = language_line,
        thinking_line = thinking_line,
        explain_marks =
            crate::explain_marks_guidance::render_explain_marks_section(&title_en, "en"),
        task_roles = crate::task_roles_guidance::render_section(&title_en, "en"),
    )
}

/// What a Claude sub-task gets in place of [`render_guidance`]. A sub-task
/// talks to its coordinator, not to the user, and its card tools are withheld
/// (see `claude_launch`), so the card rules, the persona, the TTS divider and
/// the explain marks are all dropped; what stays is the language rule (the
/// user still reads its transcript) and the sub-task section.
pub fn render_subtask_guidance(user_title: &str, locale: &str) -> String {
    let title = if user_title.is_empty() {
        if locale == "zh" { "老板" } else { "Boss" }
    } else {
        user_title
    };
    let section = crate::task_roles_guidance::render_subtask_section(title, locale);
    // Same reason as the thinking line in `render_guidance`: thinking does not
    // follow the prompt language unless asked for outright.
    let language = match locale {
        "zh" => "- 回合中途的叙述和最终回复都用中文。\n\
- 思考过程（extended thinking）也必须用中文写。读英文代码、英文文档时同样保持中文思考，不要切回英文。\n\
- 每次调用工具之前，先用一两句中文写下：刚才的结果说明了什么、接下来要做什么。\n",
        "ja" => "- Write your narration, final reply and extended thinking in Japanese.\n",
        "ko" => "- Write your narration, final reply and extended thinking in Korean.\n",
        _ => "",
    };
    if locale == "zh" {
        return format!(
            "# Fleet 子任务模式 (managed by Claw Fleet — do not edit)\n\
\n\
## 语言\n\
\n\
{language}\
\n\
{section}"
        );
    }
    let language = if language.is_empty() {
        String::new()
    } else {
        format!("## Language\n\n{language}\n")
    };
    format!("# Fleet Sub-task Mode (managed by Claw Fleet — do not edit)\n\n{language}{section}")
}

/// Switch interaction mode on for Fleet-started sessions. The guidance is rendered
/// into each launch's system prompt ([`crate::claude_launch`]) with the title
/// and locale reconciled there; the arguments stay for the callers' sake.
pub fn apply_interaction_mode(_user_title: &str, _locale: &str) -> Result<(), String> {
    crate::control_plane_prefs::set_enabled(crate::control_plane_prefs::Feature::InteractionMode, true)
}

/// Switch interaction mode off for Fleet-started sessions.
pub fn remove_interaction_mode() -> Result<(), String> {
    crate::control_plane_prefs::set_enabled(crate::control_plane_prefs::Feature::InteractionMode, false)
}

/// Take the guidance an older Fleet wrote into `~/.claude` back out: strip the
/// sentinel block from `CLAUDE.md` and delete the guidance file. Only the scope
/// migration calls this; it records nothing in `control_plane_prefs`.
pub(crate) fn remove_interaction_mode_inner() -> Result<(), String> {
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
pub fn is_interaction_mode_installed() -> bool {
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
            "user content above\n\n{BEGIN_MARKER}\n@~/.claude/fleet-interaction-mode.md\n{END_MARKER}\n\nuser content below\n",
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
        // The language rule covers mid-turn narration too, not just card copy.
        assert!(g.contains("全程用中文说话"));
        assert!(g.contains("回合中途的进度叙述"));
        let g2 = render_guidance("", "en");
        assert!(g2.contains("Boss"));
        assert!(g2.contains("老板"));
    }

    #[test]
    fn render_bans_self_coined_codes_in_both_locales() {
        // Agents kept reporting with codes they invented mid-research ("Tc",
        // "T0/Ta/Tb") and session ids the user had never seen defined.
        let zh = render_guidance("师父", "zh");
        assert!(zh.contains("只用师父见过定义的词"));
        assert!(zh.contains("不说「Tc」"));
        let en = render_guidance("", "en");
        assert!(en.contains("Use only words Boss has seen defined"));
        assert!(en.contains("not \"Tc\""));
    }

    #[test]
    fn render_asks_non_english_locales_to_think_in_that_language() {
        // Extended thinking defaults to English regardless of the reply language,
        // so each localized guidance has to request it; English needs no line.
        let zh = render_guidance("老板", "zh");
        assert!(zh.contains("思考过程（extended thinking）也必须用中文写"));
        assert!(render_guidance("", "ja").contains("思考過程（extended thinking）"));
        assert!(render_guidance("", "ko").contains("사고 과정(extended thinking)"));

        // The demand must stay unconditional. Softening it back into "try to" /
        // "it's fine to drift" hands the 97.5%-English prior the out it wants.
        for hedge in [
            "尽量",
            "没关系",
            "できるだけ",
            "構いません",
            "가능한 한",
            "괜찮",
        ] {
            for loc in ["zh", "ja", "ko"] {
                let g = render_guidance("", loc);
                let line = g
                    .lines()
                    .find(|l| l.contains("extended thinking"))
                    .expect("localized guidance must carry a thinking-language line");
                assert!(
                    !line.contains(hedge),
                    "{loc} thinking line must not hedge with {hedge:?}: {line}"
                );
            }
        }

        let en = render_guidance("Boss", "en");
        assert!(
            !en.contains("extended thinking"),
            "English guidance must not spend tokens asking for a language the model already thinks in"
        );
        // The empty thinking_line must not leave a stray blank bullet behind.
        assert!(!en.contains("\n- \n"));
    }

    #[test]
    fn render_asks_non_english_locales_to_report_before_tool_calls() {
        // The pre-tool-call report is the part of the thinking summary that
        // keeps the user's language; it is what actually moves thinking off English.
        let zh = render_guidance("师父", "zh");
        assert!(zh.contains("每次调用工具之前，先用一两句中文向师父汇报"));
        assert!(render_guidance("", "ja").contains("ツールを呼び出す前に毎回"));
        assert!(render_guidance("", "ko").contains("도구를 호출하기 전마다"));
        assert!(!render_guidance("", "en").contains("before every tool call"));
    }

    #[test]
    fn guidance_avoids_phrasings_the_api_refuses_as_reasoning_extraction() {
        // Measured 2026-09-24 on Opus 5.5: guidance that asks the model to expose
        // its reasoning, says someone reads its thinking, or shows sample thoughts
        // gets the whole turn refused with `[reasoning_extraction]`.
        let banned = [
            "判断过程",
            "推理过程",
            "读你的思考",
            "阅读你的思考",
            "思考示例",
            "reads your thinking",
            "explain your reasoning",
        ];
        for loc in ["zh", "ja", "ko", "en"] {
            let g = render_guidance("老板", loc);
            for phrase in banned {
                assert!(
                    !g.contains(phrase),
                    "{loc} guidance contains {phrase:?}, which triggers reasoning_extraction refusals"
                );
            }
        }
    }

    #[test]
    fn render_embeds_unattended_task_exemption() {
        let z = render_guidance("老板", "zh");
        assert!(
            z.contains("定时任务豁免"),
            "zh guidance must carry the unattended schedule/loop exemption so fired sessions don't pop an unanswerable card"
        );
        assert!(z.contains("fleet schedule") && z.contains("fleet loop"));
        let e = render_guidance("Boss", "en");
        assert!(
            e.contains("Unattended-task exemption"),
            "en guidance must carry the unattended schedule/loop exemption"
        );
        assert!(e.contains("fleet schedule") && e.contains("fleet loop"));
    }

    /// A card raised after `fleet handoff` holds the turn open, and the turn
    /// ending is what fires the relay — so the successor waits on a click whose
    /// answer can no longer reach it (the note froze at registration). The
    /// every-turn-asks rule has to say so explicitly, or agents keep shipping a
    /// wrap-up card and the user pays a pointless click per baton.
    #[test]
    fn render_embeds_handoff_registered_exemption() {
        let z = render_guidance("老板", "zh");
        assert!(
            z.contains("接力登记豁免") && z.contains("一张卡都不要再发"),
            "zh guidance must exempt a registered handoff from the every-turn card"
        );
        let e = render_guidance("Boss", "en");
        assert!(
            e.contains("Handoff-registered exemption") && e.contains("no card at all"),
            "en guidance must exempt a registered handoff from the every-turn card"
        );
        for (locale, g) in [("zh", &z), ("en", &e)] {
            assert!(
                g.contains("fleet handoff"),
                "[{locale}] the exemption must name the registration that triggers it"
            );
        }
    }

    #[test]
    fn render_embeds_speech_summary_divider_rule() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains("Speech Summary Divider"),
            "guidance must contain a 'Speech Summary Divider' section so the front-end TTS split is well-defined"
        );
        assert!(
            g.contains("---"),
            "guidance must mention the `---` divider literal so agents know what to emit"
        );
        assert!(
            g.contains("Case A") && g.contains("Case B") && g.contains("Case C"),
            "divider rule must call out that it applies to all three cases"
        );
    }

    /// The card iframe paints a transparent canvas over a themed (usually dark)
    /// card, so an agent that writes `body{color:#1a1a1a}` and no background
    /// ships an unreadable preview. A 2026-09-08 sweep of 678 stored previews
    /// found 621 doing exactly that, which is why the rule lives in the
    /// guidance both locales get — and why the example has to survive `format!`
    /// escaping intact rather than arriving as a doubled brace.
    #[test]
    fn render_warns_against_hard_coded_preview_colours() {
        for locale in ["en", "zh"] {
            let g = render_guidance("Boss", locale);
            assert!(
                g.contains("body{color:#1a1a1a}"),
                "[{locale}] the concrete failing snippet must render with single braces"
            );
            assert!(
                g.contains("CanvasText"),
                "[{locale}] must name the theme-following text colour to use instead"
            );
        }
    }

    #[test]
    fn render_embeds_askuserquestion_schema_for_deferred_case() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains("deferred"),
            "must explain deferred-tool semantics"
        );
        assert!(
            g.contains("\"questions\""),
            "must embed the AskUserQuestion schema as reference so agents can verify their call shape"
        );
        assert!(
            g.contains("multiSelect"),
            "schema must cover the multiSelect field"
        );
        assert!(
            g.contains("2–4") || g.contains("2-4"),
            "schema must state the 2-4 options constraint"
        );
        assert!(
            g.contains("deferred listing does NOT qualify as absent")
                || g.contains("deferred-tool list"),
            "absent-section must disambiguate deferred vs absent"
        );
    }

    #[test]
    fn render_requires_toolsearch_preload_before_first_askuserquestion_call() {
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains("select:AskUserQuestion"),
            "guidance must name the exact ToolSearch query agents should run"
        );
        assert!(
            g.contains("MUST first load") || g.contains("you MUST first load"),
            "guidance must make ToolSearch preload mandatory (not optional) before the first call"
        );
        assert!(
            g.contains("InputValidationError"),
            "guidance must cite the concrete failure mode (InputValidationError) so the rule's purpose is clear"
        );
    }

    #[test]
    fn render_makes_fleet_ask_the_mandatory_primary() {
        // The interaction mode now mandates fleet__ask as the sole preferred
        // decision-card tool, with AskUserQuestion demoted to a fallback used
        // only when fleet__ask is absent. Pin that inversion.
        let g = render_guidance("Boss", "en");
        assert!(
            g.contains("through `fleet__ask` instead"),
            "opening mandate must route terminal turns through fleet__ask, not AskUserQuestion"
        );
        // fleet__ask IS deferred in practice on this harness, so the guidance
        // must teach the ToolSearch preload under its full double-`fleet` name
        // instead of claiming the schema is live from turn 1 — an agent that
        // trusts the old claim reads "not in my toolset" as "absent" and the
        // absent branch tells it to answer in plain text.
        assert!(
            g.contains("select:mcp__fleet__fleet__ask"),
            "guidance must name the exact ToolSearch query that preloads fleet__ask"
        );
        assert!(
            g.contains("deferred listing does NOT mean absent"),
            "guidance must disambiguate a deferred fleet__ask from an absent one"
        );
        assert!(
            g.contains("sole preferred"),
            "fleet__ask must be named the sole preferred decision-card tool"
        );
        assert!(
            g.contains("Fallback: use `AskUserQuestion`")
                || g.contains("fall back to `AskUserQuestion`"),
            "AskUserQuestion must be framed as a fallback, not the primary"
        );
        // The zh branch must invert too.
        let z = render_guidance("老板", "zh");
        assert!(
            z.contains("改为通过 `fleet__ask` 递交"),
            "zh opening mandate must route through fleet__ask"
        );
        assert!(
            z.contains("兜底"),
            "zh guidance must keep AskUserQuestion as a documented fallback (兜底)"
        );
        assert!(
            z.contains("select:mcp__fleet__fleet__ask"),
            "zh guidance must name the ToolSearch query that preloads fleet__ask"
        );
        assert!(
            z.contains("被延迟列出不等于缺席"),
            "zh guidance must disambiguate a deferred fleet__ask from an absent one"
        );
    }

    /// The definition-question checklist names the exact `fleet__ask` fields
    /// `ask_definition` enforces; a rename on either side must reach both.
    #[test]
    fn render_carries_the_definition_checklist_in_both_locales() {
        for (locale, heading) in [("zh", "## 定义/口径类问题"), ("en", "## Definition Questions")] {
            let g = render_guidance("", locale);
            assert!(g.contains(heading), "{locale}: missing {heading}");
            for field in ["`kind: \"definition\"`", "`misjudges`", "`expertOption`", "`pendingParams`"] {
                assert!(g.contains(field), "{locale}: checklist must name {field}");
            }
            assert!(g.contains(crate::ask_definition::KIND_PARAMETER));
        }
    }

    /// The inline `[?…]` marks section rides inside this file (老板's call:
    /// share the interaction-mode switch rather than add a feature), in both
    /// locales, with the user title interpolated.
    #[test]
    fn render_embeds_the_explain_marks_section_in_both_locales() {
        let zh = render_guidance("", "zh");
        assert!(zh.contains(crate::explain_marks_guidance::BEGIN_MARKER));
        assert!(zh.contains("## 正文标注 `[?…]`"));
        assert!(zh.contains("最多 5 处"));
        assert!(zh.contains("老板一点"), "title defaulted to 老板");
        let en = render_guidance("", "en");
        assert!(en.contains(crate::explain_marks_guidance::BEGIN_MARKER));
        assert!(en.contains("## Inline marks `[?…]`"));
        assert!(en.contains("lets Boss ask"), "title defaulted to Boss");
        assert!(
            zh.find("## 正文标注").unwrap() < zh.find("## 选项与任务终态").unwrap(),
            "the section sits with the report-body rules, before options"
        );
    }

    #[test]
    fn render_bans_subagents_from_raising_cards() {
        // A subagent inherits `fleet__ask` (agent types like general-purpose
        // carry `*`), and the old text implied the opposite by listing "subagent
        // contexts" as a case where the tool is absent. Both branches must now
        // ban it outright and say why — the card lands on the parent session and
        // its terminal button closes the parent's task.
        for locale in ["en", "zh"] {
            let g = render_guidance("Boss", locale);
            assert!(
                g.contains("fleet__set_session_title"),
                "{locale}: the subagent ban must name the other two parent-scoped tools too"
            );
            assert!(
                !g.contains("subagent contexts") && !g.contains("subagent 上下文"),
                "{locale}: must stop citing subagents as a case where the tool is absent"
            );
        }
        assert!(
            render_guidance("Boss", "en").contains("raise no cards at all"),
            "en guidance must carry the outright subagent ban heading"
        );
        assert!(
            render_guidance("老板", "zh").contains("一张卡都不许发"),
            "zh guidance must carry the outright subagent ban heading"
        );
    }

    /// Text of the `## <heading>` section, up to the next `## ` heading.
    fn section<'a>(doc: &'a str, heading: &str) -> &'a str {
        let start = doc
            .find(heading)
            .unwrap_or_else(|| panic!("missing section {heading}"));
        let body = &doc[start + heading.len()..];
        &body[..body.find("\n## ").unwrap_or(body.len())]
    }

    /// The kickoff rule is a hard rule in the card guidance, not a trailing line
    /// of the title section: on the 2aa22fa7 trial an agent ran experiments for
    /// a whole session without ever calling `fleet__task`. The section must
    /// name the trigger (research about to start), separate it from the
    /// one-question-one-answer task that stays undecided, and teach the
    /// ToolSearch fallback in case the tool is still deferred.
    #[test]
    fn render_carries_the_kickoff_hard_rule_in_both_locales() {
        let zh = render_guidance("老板", "zh");
        let s = section(&zh, "## 开工卡（硬规则）");
        for needle in [
            "`fleet__task action=kickoff`",
            "准备动手研究之前",
            "查资料",
            "派子任务",
            "跑实验",
            "必须先",
            "问一句答一句",
            "停在「未定」",
            "select:mcp__fleet__fleet__task",
        ] {
            assert!(s.contains(needle), "zh kickoff section lacks {needle}: {s}");
        }

        let en = render_guidance("Boss", "en");
        let s = section(&en, "## Kickoff Card (hard rule)");
        for needle in [
            "`fleet__task action=kickoff`",
            "right before you start researching",
            "spawning sub-tasks",
            "running experiments",
            "MUST first",
            "one question, one answer",
            "stays undecided",
            "select:mcp__fleet__fleet__task",
        ] {
            assert!(s.contains(needle), "en kickoff section lacks {needle}: {s}");
        }
    }

    /// The rule is stated once: only the interaction-mode section carries it,
    /// and a sub-task (which never kicks off) does not get it at all.
    #[test]
    fn kickoff_rule_is_stated_once_and_not_for_sub_tasks() {
        for (title, locale) in [("老板", "zh"), ("Boss", "en")] {
            let g = render_guidance(title, locale);
            assert_eq!(g.matches("action=kickoff").count(), 1, "{locale}");
            let title_section = crate::session_title_guidance::render_session_title_section(
                title,
                locale,
                crate::session_title_guidance::Harness::Claude,
            );
            assert!(!title_section.contains("kickoff"), "{locale}: {title_section}");
            assert!(
                !render_subtask_guidance(title, locale).contains("action=kickoff"),
                "{locale}: sub-tasks never raise a kickoff card"
            );
        }
    }
}
