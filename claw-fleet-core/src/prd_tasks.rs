//! TASKS.md PRD-plan parsing, shared by the `fleet prd-context` hook and the
//! desktop Backend (session task-progress display).
//!
//! The sentinel format is `<!-- fleet:prd:begin id="X" -->` … `<!-- fleet:prd:end
//! id="X" -->`. Parsing is deliberately silent-degrading: malformed input never
//! panics and never blocks the caller. For the hook we additionally surface
//! detected problems (see [`SentinelProblem`]) so the agent can repair a broken
//! file rather than have its plan silently vanish from the injection.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

// ── Block types ───────────────────────────────────────────────────────────────

/// What a plan's P-tasks are *for* — the distinction between figuring out what
/// to build and building it.
///
/// The failure this exists to prevent: an exploration and an implementation
/// bundled into one plan, where "P3 — research X" sits next to "P4 — implement X"
/// and the agent's findings in P3 silently redefine what P4 means. Separating them
/// makes the handoff explicit — an `Explore` plan's deliverable is a set of `Exec`
/// child plans, which the boss can read before any code is written.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum PlanKind {
    /// Implementation work: the P-tasks change code. The default, so every
    /// pre-existing plan keeps its meaning.
    #[default]
    Exec,
    /// Investigation work: the P-tasks produce understanding, and the plan's
    /// deliverable is the `Exec` child plans it spawns — not edits of its own.
    Explore,
    /// Research work whose deliverable *is* the knowledge: a wiki report with
    /// conclusions, evidence and confidence. It need not spawn any child plan,
    /// its P-list may be rewritten as findings come in (`replan`), and it may end
    /// before every box is ticked once a stop reason is recorded (`stop`) —
    /// budget spent, saturation, or the question answered.
    Research,
}

impl PlanKind {
    /// Sentinel attribute value. `Exec` is the implied default and is therefore
    /// never written out, keeping existing TASKS.md files byte-identical.
    pub fn as_attr(self) -> Option<&'static str> {
        match self {
            PlanKind::Exec => None,
            PlanKind::Explore => Some("explore"),
            PlanKind::Research => Some("research"),
        }
    }

    /// Parse a `kind="..."` slot. Anything unrecognized (including absent) is
    /// `Exec` — an unknown future value must not silently turn a plan into an
    /// exploration.
    pub fn from_attr(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            Some("explore") => PlanKind::Explore,
            Some("research") => PlanKind::Research,
            _ => PlanKind::Exec,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            PlanKind::Exec => "exec",
            PlanKind::Explore => "explore",
            PlanKind::Research => "research",
        }
    }

    /// Bracketed tag appended to a plan heading in the injection, e.g.
    /// ` [research]`. Empty for `Exec`, the unremarkable default.
    pub fn heading_tag(self) -> String {
        match self.as_attr() {
            Some(k) => format!(" [{k}]"),
            None => String::new(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct PrdBlock {
    pub id: Option<String>,
    pub body: String,
    /// Schema version from the begin sentinel's `v="..."` attribute: `2` for
    /// v2, `1` for legacy blocks with no `v` attribute.
    pub version: u8,
    /// `id` of the plan this one is a child of, from the begin sentinel's
    /// `parent="..."` attribute. `None` for a top-level plan. A child plan is
    /// side work spawned mid-parent; when it completes, Fleet points the agent
    /// at the next pending plan in tree order ([`next_plan_in_tree`]).
    pub parent: Option<String>,
    /// `kind="..."` from the begin sentinel. See [`PlanKind`].
    pub kind: PlanKind,
}

/// Attributes parsed off a sentinel comment (`<!-- fleet:prd:begin id="x" v="2" -->`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentinelAttrs {
    pub id: Option<String>,
    pub version: u8,
    /// `parent="..."` slot — the id of this plan's parent, if any. Only
    /// meaningful on a `begin` sentinel; ignored (and typically absent) on `end`.
    pub parent: Option<String>,
    /// `kind="..."` slot. See [`PlanKind`]; absent ⇒ [`PlanKind::Exec`].
    pub kind: PlanKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcedBlock {
    pub id: Option<String>,
    pub body: String,
    pub source: PathBuf,
    pub mtime: SystemTime,
    /// `parent="..."` from the begin sentinel — carried so backtracking can walk
    /// the plan tree across sources. `None` for a top-level plan.
    pub parent: Option<String>,
    /// `kind="..."` from the begin sentinel. See [`PlanKind`].
    pub kind: PlanKind,
}

// ── Display / Backend types ───────────────────────────────────────────────────

/// Compact per-session task progress shown on the session card. Every field
/// describes the one plan this session is provably working on — the summary is
/// only produced when the `task_progress` side-channel attributes the session to
/// an active plan, so `done`/`total` always match the named plan and its P-label.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct TaskPlanSummary {
    pub done: u32,
    pub total: u32,
    /// Display name of the attributed plan — its `**Plan:**` title, falling back
    /// to its sentinel id. `None` for a legacy anonymous block with no title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_plan: Option<String>,
    /// Sentinel id of the attributed plan (e.g. `scene-items`). Carried alongside
    /// `current_plan` because the two diverge whenever the block has a title: the
    /// card shows the title, but humans refer to the plan by its id, and the
    /// launcher's search box matches both.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    /// First still-pending top-level task in the focused plan (e.g. `**P3** — …`).
    /// `None` when the focused plan has no pending task (shouldn't happen for an
    /// active plan, but kept optional for safety).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_task: Option<String>,
}

/// One checkbox line in a plan, for the full task-list view.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct TaskItem {
    pub text: String,
    pub done: bool,
}

/// A full plan with all of its task items, for the detail panel.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct TaskPlanDetail {
    pub id: Option<String>,
    /// Human-readable plan title from the `**Plan:** …` line, when present.
    /// `None` for a plan block with no title line (e.g. a bare anonymous block).
    pub title: Option<String>,
    /// `None` when the plan lives in the main checkout's TASKS.md; otherwise a
    /// relative (or absolute fallback) path to the worktree source file.
    pub source: Option<String>,
    /// `kind="..."` from the begin sentinel. See [`PlanKind`]. Carried so the
    /// task panels can mark an explore plan as one — its P-tasks produce
    /// understanding, and its deliverable is the exec children it spawns, so
    /// reading its checklist as "the work" is a category error the plan tree
    /// already labels and the detail panels used to hide.
    pub kind: PlanKind,
    pub items: Vec<TaskItem>,
    /// Why a research plan was ended early (`fleet plan stop`). Set only for a
    /// [`PlanKind::Research`] plan carrying a stop marker; such a plan counts as
    /// complete even with boxes left unticked. See [`stop_reason`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub stop_reason: Option<String>,
}

/// A structural problem detected while parsing a TASKS.md. Surfaced to the agent
/// as a warning by the hook — we never auto-rewrite the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SentinelProblem {
    /// A `begin` sentinel with no matching `end` (dropped block).
    UnterminatedBegin { id: Option<String> },
    /// An `end` sentinel with no open `begin`.
    UnmatchedEnd { id: Option<String> },
    /// `begin` and `end` ids disagree (block discarded).
    IdMismatch {
        begin_id: Option<String>,
        end_id: Option<String>,
    },
    /// A line that looks like a sentinel but failed to parse (bad quotes, no
    /// `-->`, empty id, …).
    MalformedSentinelLine { line: String },
}

impl SentinelProblem {
    /// Human-readable, single-line description for the warning reminder.
    pub fn describe(&self) -> String {
        let fmt_id = |id: &Option<String>| {
            id.as_deref()
                .map(|s| format!("id=\"{s}\""))
                .unwrap_or_else(|| "(anonymous)".to_string())
        };
        match self {
            SentinelProblem::UnterminatedBegin { id } => {
                format!("`begin {}` 没有匹配的 `end`(块未闭合,已被丢弃)", fmt_id(id))
            }
            SentinelProblem::UnmatchedEnd { id } => {
                format!("`end {}` 没有对应的 `begin`", fmt_id(id))
            }
            SentinelProblem::IdMismatch { begin_id, end_id } => format!(
                "`begin {}` 与 `end {}` 的 id 不一致(块被丢弃)",
                fmt_id(begin_id),
                fmt_id(end_id)
            ),
            SentinelProblem::MalformedSentinelLine { line } => {
                format!("无法解析的 sentinel 行:`{line}`")
            }
        }
    }
}

// ── Git root / source discovery ───────────────────────────────────────────────

/// Walk up from `start` to locate the main checkout root.
///
/// `.git` as a directory → its parent is the main checkout root.
/// `.git` as a file (`gitdir: ...`) → we're in a linked worktree; follow the
/// pointer to the worktree's git dir, read `commondir` to find the common
/// `.git` directory, and return that directory's parent.
/// Returns `None` if `start` is not inside any git repository.
pub fn discover_main_checkout_root(start: &Path) -> Option<PathBuf> {
    let mut p = start.canonicalize().ok()?;
    loop {
        let git = p.join(".git");
        if let Ok(meta) = fs::metadata(&git) {
            if meta.is_dir() {
                return Some(p);
            }
            if meta.is_file() {
                let content = fs::read_to_string(&git).ok()?;
                let gitdir = content
                    .lines()
                    .find_map(|l| l.strip_prefix("gitdir:").map(|s| s.trim()))?;
                let worktree_gitdir = PathBuf::from(gitdir);
                let commondir_path = worktree_gitdir.join("commondir");
                let commondir = fs::read_to_string(&commondir_path).ok()?;
                let common_abs = worktree_gitdir.join(commondir.trim());
                let common = common_abs.canonicalize().ok()?;
                return common.parent().map(|x| x.to_path_buf());
            }
        }
        p = p.parent()?.to_path_buf();
    }
}

/// Enumerate candidate TASKS.md files. In a git repo: main checkout's
/// TASKS.md first, then each `<main>/.worktrees/*/TASKS.md` that exists,
/// sorted alphabetically by path so output ordering is stable across runs.
/// Outside any repo (no main_root): just `<cwd>/TASKS.md` if it exists.
pub fn collect_task_sources(cwd: &Path, main_root: Option<&Path>) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    match main_root {
        Some(root) => {
            let main_tasks = root.join("TASKS.md");
            if main_tasks.exists() {
                paths.push(main_tasks);
            }
            let worktrees_dir = root.join(".worktrees");
            if let Ok(entries) = fs::read_dir(&worktrees_dir) {
                let mut wt: Vec<PathBuf> = entries
                    .flatten()
                    .filter_map(|e| {
                        let p = e.path().join("TASKS.md");
                        if p.exists() {
                            Some(p)
                        } else {
                            None
                        }
                    })
                    .collect();
                wt.sort();
                paths.extend(wt);
            }
        }
        None => {
            let p = cwd.join("TASKS.md");
            if p.exists() {
                paths.push(p);
            }
        }
    }
    paths
}

// ── Block extraction ──────────────────────────────────────────────────────────

/// Scan a TASKS.md body for every active-plan region. A block opens on a
/// line containing `<!-- fleet:prd:begin ... -->` and closes on a matching
/// `<!-- fleet:prd:end ... -->` whose `id` agrees with the opener (both
/// missing counts as agreement, preserving the legacy unmarked form).
/// Mismatched or unterminated blocks are dropped silently — the hook
/// re-runs on every prompt, so a partially-edited file self-heals.
pub fn extract_prd_blocks(content: &str) -> Vec<PrdBlock> {
    extract_prd_blocks_with_problems(content).0
}

/// Like [`extract_prd_blocks`] but also returns every structural problem
/// detected. The returned `Vec<PrdBlock>` is byte-for-byte identical to what
/// [`extract_prd_blocks`] yields — problem detection is additive and never
/// changes which blocks are kept.
pub fn extract_prd_blocks_with_problems(content: &str) -> (Vec<PrdBlock>, Vec<SentinelProblem>) {
    let mut out = Vec::new();
    let mut problems = Vec::new();
    // (id, version, parent, kind, body)
    let mut current: Option<(Option<String>, u8, Option<String>, PlanKind, String)> = None;

    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(attrs) = parse_sentinel(trimmed, "begin") {
            // A second `begin` while one is already open means the previous
            // block was never closed — drop it and start fresh.
            if let Some((open_id, _, _, _, _)) = current.take() {
                problems.push(SentinelProblem::UnterminatedBegin { id: open_id });
            }
            current = Some((
                attrs.id,
                attrs.version,
                attrs.parent,
                attrs.kind,
                String::new(),
            ));
            continue;
        }
        if let Some(attrs) = parse_sentinel(trimmed, "end") {
            let id = attrs.id;
            match current.take() {
                Some((open_id, version, parent, kind, body)) => {
                    if open_id == id {
                        out.push(PrdBlock {
                            id: open_id,
                            body,
                            version,
                            parent,
                            kind,
                        });
                    } else {
                        // id mismatch → discard the dangling block; do not start
                        // a new one from the `end` line.
                        problems.push(SentinelProblem::IdMismatch {
                            begin_id: open_id,
                            end_id: id,
                        });
                    }
                }
                None => {
                    problems.push(SentinelProblem::UnmatchedEnd { id });
                }
            }
            continue;
        }
        // A line that looks like a sentinel but parsed as neither begin nor end
        // is malformed (bad quotes, missing `-->`, empty id, …).
        if looks_like_sentinel(trimmed) {
            problems.push(SentinelProblem::MalformedSentinelLine {
                line: trimmed.to_string(),
            });
        }
        if let Some((_, _, _, _, body)) = current.as_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }
    if let Some((open_id, _, _, _, _)) = current.take() {
        problems.push(SentinelProblem::UnterminatedBegin { id: open_id });
    }
    (out, problems)
}

/// True when a line begins with a PRD sentinel prefix. Only consulted after
/// both `parse_sentinel_line(.., "begin")` and `(.., "end")` returned `None`,
/// so a match here means a genuinely malformed sentinel.
fn looks_like_sentinel(trimmed: &str) -> bool {
    trimmed.starts_with("<!-- fleet:prd:begin") || trimmed.starts_with("<!-- fleet:prd:end")
}

/// Back-compat wrapper: parse a sentinel and return just its `id` slot.
/// `Some(None)` = legacy anonymous, `Some(Some(id))` = id present, `None` =
/// not a sentinel of this kind / malformed / empty id.
pub fn parse_sentinel_line(line: &str, kind: &str) -> Option<Option<String>> {
    parse_sentinel(line, kind).map(|a| a.id)
}

/// Parse a sentinel comment line into its attributes. `kind` is "begin" or
/// "end". Handles both v1 (`id="x"` only, or bare anonymous) and v2
/// (`id="x" v="2"`, attributes in any order). Unknown attributes are tolerated
/// (ignored) so future versions stay forward-compatible. Returns `None` when
/// the line isn't a sentinel of this kind, is malformed (bad quotes, no
/// `-->`), or carries an empty `id`.
pub fn parse_sentinel(line: &str, kind: &str) -> Option<SentinelAttrs> {
    let prefix = format!("<!-- fleet:prd:{kind}");
    let rest = line.strip_prefix(&prefix)?;
    let inner = rest.strip_suffix("-->")?.trim();
    let attrs = parse_attr_map(inner)?;
    let id = attrs
        .iter()
        .find(|(k, _)| k == "id")
        .map(|(_, v)| v.clone());
    if let Some(idv) = &id {
        if idv.is_empty() {
            return None;
        }
    }
    let version = match attrs
        .iter()
        .find(|(k, _)| k == "v")
        .map(|(_, v)| v.as_str())
    {
        Some("2") => 2,
        _ => 1,
    };
    let parent = attrs
        .iter()
        .find(|(k, _)| k == "parent")
        .map(|(_, v)| v.clone())
        .filter(|v| !v.is_empty());
    let plan_kind = PlanKind::from_attr(
        attrs
            .iter()
            .find(|(k, _)| k == "kind")
            .map(|(_, v)| v.as_str()),
    );
    Some(SentinelAttrs {
        id,
        version,
        parent,
        kind: plan_kind,
    })
}

/// Parse the inner text of a sentinel into ordered `key="value"` pairs.
/// Empty inner → `Some(vec![])` (anonymous sentinel). Returns `None` if the
/// text isn't cleanly a sequence of `key="value"` attributes (e.g. an
/// unterminated quote or a bare token), which the caller treats as malformed.
fn parse_attr_map(inner: &str) -> Option<Vec<(String, String)>> {
    let mut out = Vec::new();
    let mut s = inner.trim_start();
    while !s.is_empty() {
        let eq = s.find('=')?;
        let key = s[..eq].trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return None;
        }
        let after = s[eq + 1..].trim_start();
        let after = after.strip_prefix('"')?;
        let close = after.find('"')?;
        out.push((key.to_string(), after[..close].to_string()));
        s = after[close + 1..].trim_start();
    }
    Some(out)
}

/// Migrate a TASKS.md body from v1 to v2: add `v="2"` to every `begin`
/// sentinel that has an `id` but no version yet. Pure and idempotent — running
/// it twice is a no-op. Anonymous (id-less) legacy blocks are left untouched
/// (v2 requires a stable id; the parser still reads them as v1). All other
/// content is preserved byte-for-byte.
pub fn migrate_v1_to_v2(content: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        match parse_sentinel(trimmed, "begin") {
            Some(attrs) if attrs.version == 1 && attrs.id.is_some() => {
                if let Some(idx) = line.rfind("-->") {
                    let before = line[..idx].trim_end();
                    lines.push(format!("{before} v=\"2\" -->"));
                    continue;
                }
                lines.push(line.to_string());
            }
            _ => lines.push(line.to_string()),
        }
    }
    let mut out = lines.join("\n");
    // Preserve a trailing newline if the original had one.
    if content.ends_with('\n') {
        out.push('\n');
    }
    out
}

// ── Mutation helpers (used by the `fleet plan` subcommands) ───────────────────

/// Re-attach a trailing newline iff the source had one — keeps mutations from
/// silently adding/stripping the final newline.
fn join_preserving_eol(lines: Vec<String>, original: &str) -> String {
    // `str::lines()` (used by every caller to split `original`) drops the `\r`
    // of a `\r\n` pair, so re-joining with a bare `"\n"` silently flattens a
    // CRLF file to LF. Re-emit the source's line ending instead.
    let eol = if original.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut s = lines.join(eol);
    if original.ends_with('\n') {
        s.push_str(eol);
    }
    s
}

#[cfg(test)]
mod eol_tests {
    use super::{join_preserving_eol, PlanKind};

    #[test]
    fn crlf_is_preserved_not_flattened_to_lf() {
        // A Windows checkout (git autocrlf) stores TASKS.md with CRLF lines.
        // `str::lines()` strips the `\r`, so joining back with `"\n"` rewrites
        // the whole file to LF — a one-checkbox `fleet plan check` then shows a
        // whole-file diff. The join must re-emit the source's line ending.
        let original = "- [ ] a\r\n- [ ] b\r\n";
        let lines: Vec<String> = original.lines().map(str::to_string).collect();
        assert_eq!(
            join_preserving_eol(lines, original),
            "- [ ] a\r\n- [ ] b\r\n",
            "CRLF source must round-trip as CRLF"
        );
    }

    #[test]
    fn lf_stays_lf() {
        let original = "- [ ] a\n- [ ] b\n";
        let lines: Vec<String> = original.lines().map(str::to_string).collect();
        assert_eq!(join_preserving_eol(lines, original), "- [ ] a\n- [ ] b\n");
    }

    #[test]
    fn no_trailing_newline_is_not_added() {
        let original = "- [ ] a\n- [ ] b";
        let lines: Vec<String> = original.lines().map(str::to_string).collect();
        assert_eq!(join_preserving_eol(lines, original), "- [ ] a\n- [ ] b");
    }

    #[test]
    fn create_plan_does_not_inject_lf_into_a_crlf_file() {
        // Appending a plan to an existing CRLF TASKS.md must not leave lone LFs
        // (a mixed-ending file that the next mutation then flattens wholesale).
        let content = "# TASKS\r\n\r\n<!-- fleet:prd:begin id=\"a\" v=\"2\" -->\r\n\r\n\
                       **Plan:** A\r\n\r\n<!-- fleet:prd:end id=\"a\" -->\r\n";
        let out = super::create_plan(content, "b", "B", None, PlanKind::Exec)
            .expect("create_plan failed");
        let lone_lf = out.matches('\n').count() - out.matches("\r\n").count();
        assert_eq!(
            lone_lf, 0,
            "every LF must be part of a CRLF pair, got: {out:?}"
        );
    }
}

/// Flip a top-level checkbox in-place: line `"- [ ]…"`/`"- [x]…"` → the
/// requested state, preserving everything after the 5-char marker.
fn set_line_checkbox(line: &str, done: bool) -> String {
    let marker = if done { "- [x]" } else { "- [ ]" };
    format!("{marker}{}", &line[5..])
}

/// Return the body of the plan block with `plan_id`, if present.
pub fn plan_body(content: &str, plan_id: &str) -> Option<String> {
    extract_prd_blocks(content)
        .into_iter()
        .find(|b| b.id.as_deref() == Some(plan_id))
        .map(|b| b.body)
}

/// Return the `parent` id declared on the plan block with `plan_id`, if the
/// block exists and carries a non-empty `parent="..."`. `None` when the plan is
/// top-level or absent from this content.
pub fn plan_parent(content: &str, plan_id: &str) -> Option<String> {
    extract_prd_blocks(content)
        .into_iter()
        .find(|b| b.id.as_deref() == Some(plan_id))
        .and_then(|b| b.parent)
}

/// The whole plan block with `plan_id` (body plus sentinel attributes such as
/// its kind), if present.
pub fn plan_block(content: &str, plan_id: &str) -> Option<PrdBlock> {
    extract_prd_blocks(content)
        .into_iter()
        .find(|b| b.id.as_deref() == Some(plan_id))
}

/// Prefix of the line `fleet plan stop` writes into a research plan's body.
/// Chinese because TASKS.md is written for the boss; the parser also accepts an
/// ASCII colon so a hand-written marker is not silently ignored.
pub const STOP_MARKER: &str = "> 停止：";
/// Prefix of each line `fleet plan replan` appends to record why the pending
/// P-tasks were rewritten. Kept as history: one line per replan.
pub const REPLAN_MARKER: &str = "> 重拆：";

/// Reason recorded by the last top-level stop marker in `body`, regardless of
/// the plan's kind. Callers deciding completion want [`has_open_work`].
pub fn stop_reason(body: &str) -> Option<String> {
    body.lines()
        .filter(|l| !l.starts_with(' ') && !l.starts_with('\t'))
        .filter_map(|l| {
            l.strip_prefix(STOP_MARKER)
                .or_else(|| l.strip_prefix("> 停止:"))
                .map(|r| r.trim().to_string())
        })
        .filter(|r| !r.is_empty())
        .last()
}

/// The stop reason that actually counts: only a research plan may be ended by
/// a recorded reason. A marker hand-pasted into an exec or explore plan is
/// inert, so those kinds keep meaning "done when every box is ticked".
pub fn effective_stop_reason(body: &str, kind: PlanKind) -> Option<String> {
    (kind == PlanKind::Research).then(|| stop_reason(body)).flatten()
}

/// Whether a plan still has work the plan gate, the backtrack, the reviver and
/// the injection should treat as outstanding: a pending top-level P-task, and —
/// for a research plan — no recorded stop reason. The single definition of
/// "open", so the stop rule reaches every consumer at once.
pub fn has_open_work(body: &str, kind: PlanKind) -> bool {
    body.lines().any(is_pending_task_line) && effective_stop_reason(body, kind).is_none()
}

/// Record why research plan `plan_id` is ending with boxes left unticked, as a
/// `> 停止：<reason>` line just before its end sentinel. A previous stop line is
/// replaced, not duplicated. Refused for any other kind: exec and explore plans
/// are done when their boxes are, and a stop reason must not become a way to
/// walk past the plan gate.
pub fn record_stop(content: &str, plan_id: &str, reason: &str) -> Result<String, String> {
    let reason = one_line(reason);
    if reason.is_empty() {
        return Err("stop needs a reason: budget spent, saturation (the last round \
                    produced no new finding), or the question is answered"
            .to_string());
    }
    let block = plan_block(content, plan_id).ok_or_else(|| format!("plan '{plan_id}' not found"))?;
    if block.kind != PlanKind::Research {
        return Err(format!(
            "plan '{plan_id}' has kind `{}`; only research plans can be stopped with a reason. \
             Finish its P-tasks, or replan them if the work changed.",
            block.kind.label()
        ));
    }
    let mut out: Vec<String> = Vec::new();
    let mut in_target = false;
    let mut drop_blank = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if std::mem::take(&mut drop_blank) && trimmed.is_empty() {
            continue;
        }
        if let Some(attrs) = parse_sentinel(trimmed, "begin") {
            in_target = attrs.id.as_deref() == Some(plan_id);
            out.push(line.to_string());
            continue;
        }
        if parse_sentinel(trimmed, "end").is_some() {
            if in_target {
                push_marker(&mut out, &format!("{STOP_MARKER}{reason}"));
            }
            in_target = false;
            out.push(line.to_string());
            continue;
        }
        if in_target && is_stop_line(line) {
            // Drop the old marker and the blank line that followed it.
            drop_blank = true;
            continue;
        }
        out.push(line.to_string());
    }
    Ok(join_preserving_eol(out, content))
}

fn is_stop_line(line: &str) -> bool {
    line.starts_with(STOP_MARKER) || line.starts_with("> 停止:")
}

/// Collapse a reason to one trimmed line — it is written as a single marker
/// line, and an embedded newline would break the block's structure.
fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Append a marker line before an end sentinel, separated by blank lines so a
/// later appended `- [ ]` is not swallowed into the blockquote when rendered.
fn push_marker(out: &mut Vec<String>, marker: &str) {
    if out.last().is_some_and(|l| !l.trim().is_empty()) {
        out.push(String::new());
    }
    out.push(marker.to_string());
    out.push(String::new());
}


/// Numeric part of a `**P<n>**` label at the start of a task's text.
fn p_number(task_text: &str) -> Option<u32> {
    let rest = task_text.trim_start().strip_prefix("**P")?;
    let end = rest.find("**")?;
    rest[..end].parse().ok()
}

/// Strip a leading `**P<n>**` label and its ` — ` separator from replan input,
/// so an agent that wrote labels itself does not end up with `**P3** — **P2** — …`.
fn strip_p_label(text: &str) -> &str {
    let t = text.trim();
    if let Some(rest) = t.strip_prefix("**P") {
        if let Some(end) = rest.find("**") {
            if end > 0 && rest[..end].chars().all(|c| c.is_ascii_digit()) {
                return rest[end + 2..]
                    .trim_start()
                    .trim_start_matches(['—', '-', ':', '：'])
                    .trim();
            }
        }
    }
    t
}

/// Replace every still-pending P-task of `plan_id` (with its indented note
/// lines) by `tasks`, and record `reason` as a `> 重拆：` line. Ticked P-tasks
/// stay exactly as they are — a replan rewrites the road ahead, never the
/// record of what was done. New tasks are numbered on from the highest ticked
/// label and take the place of the first removed task (or follow the last
/// ticked one). A stop marker is cleared: replanning reopens the plan.
///
/// Refused without a reason (the point is a visible record of why the plan
/// changed) and with an empty task list (that would be a way to empty a plan
/// and walk past the gate).
pub fn replan(content: &str, plan_id: &str, tasks: &[String], reason: &str) -> Result<String, String> {
    let reason = one_line(reason);
    if reason.is_empty() {
        return Err("replan needs a reason: what finding made the old P-tasks wrong".to_string());
    }
    let tasks: Vec<&str> = tasks.iter().map(|t| strip_p_label(t)).filter(|t| !t.is_empty()).collect();
    if tasks.is_empty() {
        return Err("replan needs at least one new P-task; to end a research plan early use stop".to_string());
    }
    let block = plan_block(content, plan_id).ok_or_else(|| format!("plan '{plan_id}' not found"))?;
    let kept_max = block
        .body
        .lines()
        .filter(|l| top_level_checkbox(l) == Some(true))
        .filter_map(|l| p_number(&checkbox_text(l)))
        .max()
        .unwrap_or_else(|| count_tasks(&block.body).0);
    let new_lines: Vec<String> = tasks
        .iter()
        .enumerate()
        .map(|(i, t)| format!("- [ ] **P{}** — {t}", kept_max + 1 + i as u32))
        .collect();

    let mut out: Vec<String> = Vec::new();
    let mut in_target = false;
    let mut skipping_notes = false;
    let mut insert_at: Option<usize> = None;
    let mut last_done_end: Option<usize> = None;
    let mut drop_blank = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if std::mem::take(&mut drop_blank) && trimmed.is_empty() {
            continue;
        }
        if let Some(attrs) = parse_sentinel(trimmed, "begin") {
            in_target = attrs.id.as_deref() == Some(plan_id);
            skipping_notes = false;
            out.push(line.to_string());
            continue;
        }
        if parse_sentinel(trimmed, "end").is_some() {
            if in_target {
                let at = insert_at.or(last_done_end);
                match at {
                    Some(i) => {
                        for (k, l) in new_lines.iter().enumerate() {
                            out.insert(i + k, l.clone());
                        }
                    }
                    None => {
                        if out.last().is_some_and(|l| !l.trim().is_empty()) {
                            out.push(String::new());
                        }
                        out.extend(new_lines.iter().cloned());
                    }
                }
                push_marker(&mut out, &format!("{REPLAN_MARKER}{reason}"));
            }
            in_target = false;
            out.push(line.to_string());
            continue;
        }
        if !in_target {
            out.push(line.to_string());
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if skipping_notes {
            if indented {
                continue;
            }
            skipping_notes = false;
        }
        match top_level_checkbox(line) {
            Some(false) => {
                insert_at.get_or_insert(out.len());
                skipping_notes = true;
                continue;
            }
            Some(true) => {
                out.push(line.to_string());
                last_done_end = Some(out.len());
                continue;
            }
            None => {}
        }
        if indented && last_done_end == Some(out.len()) {
            // A ticked task's note lines travel with it.
            out.push(line.to_string());
            last_done_end = Some(out.len());
            continue;
        }
        if is_stop_line(line) {
            drop_blank = true;
            continue;
        }
        out.push(line.to_string());
    }
    Ok(join_preserving_eol(out, content))
}

/// Set the `[ ]`/`[x]` state of the top-level task matching `p_label` (matched
/// as the bold token `**<label>**`) inside plan `plan_id`. Errors when the plan
/// or the task isn't found.
pub fn set_checkbox(
    content: &str,
    plan_id: &str,
    p_label: &str,
    done: bool,
) -> Result<String, String> {
    let needle = format!("**{p_label}**");
    let mut in_target = false;
    let mut seen_plan = false;
    let mut found = false;
    let mut out: Vec<String> = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(attrs) = parse_sentinel(trimmed, "begin") {
            in_target = attrs.id.as_deref() == Some(plan_id);
            if in_target {
                seen_plan = true;
            }
            out.push(line.to_string());
            continue;
        }
        if parse_sentinel(trimmed, "end").is_some() {
            in_target = false;
            out.push(line.to_string());
            continue;
        }
        if in_target && !found && top_level_checkbox(line).is_some() && line.contains(&needle) {
            out.push(set_line_checkbox(line, done));
            found = true;
            continue;
        }
        out.push(line.to_string());
    }
    if !seen_plan {
        return Err(format!("plan '{plan_id}' not found"));
    }
    if !found {
        return Err(format!("task '{p_label}' not found in plan '{plan_id}'"));
    }
    Ok(join_preserving_eol(out, content))
}

/// Append a new pending task `- [ ] **<p_label>** — <text>` just before the
/// end sentinel of `plan_id`. Errors when the plan isn't found.
pub fn add_task(content: &str, plan_id: &str, p_label: &str, text: &str) -> Result<String, String> {
    let mut out: Vec<String> = Vec::new();
    let mut in_target = false;
    let mut seen_plan = false;
    let mut inserted = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(attrs) = parse_sentinel(trimmed, "begin") {
            in_target = attrs.id.as_deref() == Some(plan_id);
            if in_target {
                seen_plan = true;
            }
            out.push(line.to_string());
            continue;
        }
        if parse_sentinel(trimmed, "end").is_some() {
            if in_target && !inserted {
                out.push(format!("- [ ] **{p_label}** — {text}"));
                inserted = true;
            }
            in_target = false;
            out.push(line.to_string());
            continue;
        }
        out.push(line.to_string());
    }
    if !seen_plan {
        return Err(format!("plan '{plan_id}' not found"));
    }
    Ok(join_preserving_eol(out, content))
}

/// Append a fresh empty v2 plan block. Errors when `plan_id` already exists.
/// `parent` records a `parent="..."` attribute so the block is a child plan —
/// side work spawned mid-parent that Fleet backtracks from on completion.
pub fn create_plan(
    content: &str,
    plan_id: &str,
    title: &str,
    parent: Option<&str>,
    kind: PlanKind,
) -> Result<String, String> {
    if extract_prd_blocks(content)
        .iter()
        .any(|b| b.id.as_deref() == Some(plan_id))
    {
        return Err(format!("plan '{plan_id}' already exists"));
    }
    let parent_attr = match parent {
        Some(p) if !p.trim().is_empty() => format!(" parent=\"{}\"", p.trim()),
        _ => String::new(),
    };
    // `Exec` writes no attribute, so existing files and the common case stay
    // byte-identical to what earlier Fleet versions produced.
    let kind_attr = match kind.as_attr() {
        Some(k) => format!(" kind=\"{k}\""),
        None => String::new(),
    };
    // Match the existing file's line ending so appending a plan to a CRLF
    // TASKS.md doesn't leave lone LFs (a mixed-ending file the next mutation
    // then flattens wholesale).
    let eol = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let block = format!(
        "<!-- fleet:prd:begin id=\"{plan_id}\" v=\"2\"{parent_attr}{kind_attr} -->{eol}{eol}**Plan:** {title}{eol}{eol}<!-- fleet:prd:end id=\"{plan_id}\" -->{eol}"
    );
    let mut out = content.to_string();
    if out.is_empty() {
        out.push_str(&format!("# TASKS{eol}{eol}"));
    } else {
        if !out.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(eol);
    }
    out.push_str(&block);
    Ok(out)
}

// ── Active-plan filtering ──────────────────────────────────────────────────────

/// Drop completed plans, keep active ones whole. A plan is "complete" when
/// no top-level checkbox is still `[ ]`; in that case we return `None` so the
/// block falls out of the injection. Otherwise we return the body verbatim
/// (trimmed), because some plans use the block as a living PRD document.
pub fn distill_active_block(body: &str) -> Option<String> {
    let has_pending = body.lines().any(is_pending_task_line);
    if !has_pending {
        return None;
    }
    Some(body.trim().to_string())
}

/// True iff a line is a top-level pending P-task (`- [ ]`).
pub fn is_pending_task_line(line: &str) -> bool {
    top_level_checkbox(line) == Some(false)
}

/// `Some(true)` for `- [x]`, `Some(false)` for `- [ ]`, `None` for anything
/// else (including indented sub-items). Top-level only: a checkbox line must
/// start at column 0 so nested detail bullets don't inflate the count.
fn top_level_checkbox(line: &str) -> Option<bool> {
    if line.starts_with(' ') || line.starts_with('\t') {
        return None;
    }
    let rest = line.strip_prefix("- ")?;
    if rest.starts_with("[ ]") {
        Some(false)
    } else if rest.starts_with("[x]") || rest.starts_with("[X]") {
        Some(true)
    } else {
        None
    }
}

/// Count `(done, total)` top-level checkbox tasks in a plan body.
pub fn count_tasks(body: &str) -> (u32, u32) {
    let mut done = 0u32;
    let mut total = 0u32;
    for line in body.lines() {
        match top_level_checkbox(line) {
            Some(true) => {
                done += 1;
                total += 1;
            }
            Some(false) => total += 1,
            None => {}
        }
    }
    (done, total)
}

/// Parse the top-level checkbox lines of a plan body into [`TaskItem`]s,
/// preserving order.
pub fn parse_task_items(body: &str) -> Vec<TaskItem> {
    let mut items = Vec::new();
    for line in body.lines() {
        if let Some(done) = top_level_checkbox(line) {
            items.push(TaskItem {
                text: checkbox_text(line),
                done,
            });
        }
    }
    items
}

/// Extract a plan's display name from its `**Plan:** …` line, if present.
/// Trims the `**Plan:**` marker and surrounding whitespace.
pub fn extract_plan_name(body: &str) -> Option<String> {
    for line in body.lines() {
        let t = line.trim();
        // Accept `**Plan:** xxx` and the bare `Plan: xxx` fallback.
        let Some(rest) = t
            .strip_prefix("**Plan:**")
            .or_else(|| t.strip_prefix("Plan:"))
        else {
            continue;
        };
        let name = rest.trim().trim_end_matches("**").trim();
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    None
}

/// First still-pending top-level task in a plan body (the `- [ ]` text), or
/// `None` when every top-level task is done.
pub fn first_pending_task(body: &str) -> Option<String> {
    body.lines()
        .find(|l| is_pending_task_line(l))
        .map(|l| checkbox_text(l))
}

/// Strip the `- [ ] ` / `- [x] ` prefix and return the trimmed task text.
fn checkbox_text(line: &str) -> String {
    let rest = line.trim_start().strip_prefix("- ").unwrap_or(line);
    let rest = rest
        .strip_prefix("[ ]")
        .or_else(|| rest.strip_prefix("[x]"))
        .or_else(|| rest.strip_prefix("[X]"))
        .unwrap_or(rest);
    rest.trim().to_string()
}

// ── Source loading / dedup ────────────────────────────────────────────────────

/// Read every source, extract its blocks, and collect any problems. When
/// `active_only` is true, fully-completed plans are dropped (the hook +
/// card-summary behaviour); when false, every plan is kept (the detail view).
/// Sources we can't read are silently skipped — the caller re-runs later.
pub fn collect_from_sources(
    sources: &[PathBuf],
    active_only: bool,
) -> (Vec<SourcedBlock>, Vec<(PathBuf, SentinelProblem)>) {
    let mut all: Vec<SourcedBlock> = Vec::new();
    let mut problems: Vec<(PathBuf, SentinelProblem)> = Vec::new();
    for path in sources {
        let Ok(body) = fs::read_to_string(path) else {
            continue;
        };
        let mtime = fs::metadata(path)
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        let (blocks, probs) = extract_prd_blocks_with_problems(&body);
        for p in probs {
            problems.push((path.clone(), p));
        }
        for b in blocks {
            let body = if active_only {
                if !has_open_work(&b.body, b.kind) {
                    continue;
                }
                b.body.trim().to_string()
            } else {
                b.body.trim().to_string()
            };
            all.push(SourcedBlock {
                id: b.id,
                body,
                source: path.clone(),
                mtime,
                parent: b.parent,
                kind: b.kind,
            });
        }
    }
    (all, problems)
}

/// For each source path, read its body and mtime, then extract every active
/// PRD block. Thin wrapper over [`collect_from_sources`] that discards
/// problems — kept for the hook's existing render path.
pub fn load_sourced_blocks(sources: &[PathBuf]) -> Vec<SourcedBlock> {
    collect_from_sources(sources, true).0
}

/// Dedup by `id`: when the same `Some(id)` appears in multiple sources, keep
/// the one whose source file mtime is most recent (ties resolve to first
/// seen). `None` ids (legacy anonymous blocks) are kept independently.
pub fn dedup_blocks_keep_latest_mtime(blocks: Vec<SourcedBlock>) -> Vec<SourcedBlock> {
    let mut chosen: HashMap<String, usize> = HashMap::new();
    for (i, b) in blocks.iter().enumerate() {
        if let Some(id) = &b.id {
            match chosen.get(id) {
                Some(&j) => {
                    if blocks[i].mtime > blocks[j].mtime {
                        chosen.insert(id.clone(), i);
                    }
                }
                None => {
                    chosen.insert(id.clone(), i);
                }
            }
        }
    }
    blocks
        .into_iter()
        .enumerate()
        .filter(|(i, b)| match &b.id {
            None => true,
            Some(id) => chosen.get(id) == Some(i),
        })
        .map(|(_, b)| b)
        .collect()
}

// ── Backtrack (finished plan → next plan in tree order) ───────────────────────

/// Where the tree's work continues once a plan is fully checked, plus that
/// plan's first pending task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BacktrackTarget {
    pub plan_id: String,
    /// First still-pending top-level P-task in that plan (e.g. `**P3** — …`).
    /// `None` only if the pending line couldn't be turned into a P-label.
    pub next_task: Option<String>,
}

/// After `completed_plan` is fully checked, find where its tree continues — see
/// [`next_plan_in_tree`] for the order.
///
/// Multi-source: merges every TASKS.md the workspace can see (main checkout +
/// sibling worktrees), deduped by id with latest mtime winning — the same view
/// the hook renders — so a child living in a worktree can point at a parent in
/// the main checkout. Completed plans are kept in the merge (`active_only` =
/// false) so the walk can climb past a finished parent to a pending grandparent.
pub fn resolve_backtrack_target(cwd: &Path, completed_plan: &str) -> Option<BacktrackTarget> {
    resolve_backtrack_target_scoped(cwd, completed_plan, &BacktrackScope::unscoped())
}

/// Who a backtrack is computed for, and what it has to steer around.
///
/// Both rules come from one failure, seen twice: a main conversation split a
/// parent plan into child plans and spawned sub-task A and B on two of them.
/// When A ticked its plan's last box the walk sent it to B's sibling plan, and
/// the plan gate then refused to let A end its turn — B was trapped the same
/// way.
pub struct BacktrackScope {
    /// Set when the session is a sub-task ([`crate::task_model::is_subtask`]).
    /// A sub-task walks only the subtree of its own root plan and never climbs
    /// out of it into the spawner's work ([`next_plan_for_subtask`]); the main
    /// conversation that spawned it decides what happens next.
    pub subtask: Option<SubtaskScope>,
    /// Whether another live session is on this plan
    /// ([`crate::plan_revive::held_by_others`]). Such a plan and its subtree
    /// are never chosen, and the walk does not climb past it.
    pub claimed_elsewhere: Box<dyn Fn(&str) -> bool>,
    /// Whether a live sub-task was dispatched to this `(plan, step)`
    /// ([`crate::plan_revive::HeldByOthers::steps`]). The main conversation's
    /// walk reads such a step as taken: it is never the next task, and a plan
    /// whose open steps are all taken is not chosen.
    pub held_step: Box<dyn Fn(&str, &str) -> bool>,
}

/// What bounds a sub-task's backtrack.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubtaskScope {
    /// The spawner's plan and step the sub-task's line was dispatched to
    /// ([`crate::task_model::assignment`]), when it was dispatched to one.
    pub assignment: Option<(String, String)>,
    /// Plans the sub-task's line created
    /// ([`crate::task_model::plans_created_by_line`]).
    pub created: HashSet<String>,
}

impl BacktrackScope {
    /// The tree-order walk with nothing to avoid.
    pub fn unscoped() -> Self {
        Self {
            subtask: None,
            claimed_elsewhere: Box::new(|_| false),
            held_step: Box::new(|_, _| false),
        }
    }

    /// Scope for a real session, read from the live stores. The claim set is
    /// computed on first use only: it scans every launch note, watch and
    /// pending card, and most walks end before they need it.
    pub fn for_session(cwd: &Path, session_id: Option<&str>) -> Self {
        let Some(me) = session_id.map(str::to_string) else {
            return Self::unscoped();
        };
        let ws = discover_main_checkout_root(cwd)
            .unwrap_or_else(|| cwd.to_path_buf())
            .to_string_lossy()
            .into_owned();
        let subtask = crate::task_model::is_subtask(&me).then(|| SubtaskScope {
            assignment: crate::task_model::assignment(&me),
            created: crate::task_model::plans_created_by_line(&me),
        });
        let held = std::rc::Rc::new(std::cell::OnceCell::new());
        let load = move || crate::plan_revive::held_by_others(&ws, &me);
        let load = std::rc::Rc::new(load);
        let (held2, load2) = (held.clone(), load.clone());
        Self {
            subtask,
            claimed_elsewhere: Box::new(move |id| held.get_or_init(|| load()).plans.contains(id)),
            held_step: Box::new(move |plan, step| {
                held2
                    .get_or_init(|| load2())
                    .steps
                    .contains(&(plan.to_string(), step.to_string()))
            }),
        }
    }
}

/// [`resolve_backtrack_target`] for the session described by `scope`: a
/// sub-task stays inside its own root plan ([`next_plan_for_subtask`]), and
/// plans another live session is on are skipped. When that leaves nothing,
/// there is no backtrack — the turn may end.
pub fn resolve_backtrack_target_scoped(
    cwd: &Path,
    completed_plan: &str,
    scope: &BacktrackScope,
) -> Option<BacktrackTarget> {
    let main_root = discover_main_checkout_root(cwd);
    let sources = collect_task_sources(cwd, main_root.as_deref());
    let (raw, _) = collect_from_sources(&sources, false);
    let blocks = dedup_blocks_keep_latest_mtime(raw);
    if let Some(sub) = &scope.subtask {
        let assignment = sub.assignment.as_ref().map(|(p, s)| (p.as_str(), s.as_str()));
        return next_plan_for_subtask(
            &blocks,
            completed_plan,
            assignment,
            &|id| sub.created.contains(id),
            &*scope.claimed_elsewhere,
        );
    }
    // The plain walk first: when the tree is done there is no need to pay for
    // the claim scan.
    next_plan_in_tree(&blocks, completed_plan)?;
    let blocks = without_held_steps(blocks, &*scope.held_step);
    next_plan_in_tree_avoiding(&blocks, completed_plan, &*scope.claimed_elsewhere)
}

/// `blocks` with every open step `held` names ticked, so a walk over them
/// neither offers that step nor counts it as work left in its plan.
pub fn without_held_steps(
    blocks: Vec<SourcedBlock>,
    held: &dyn Fn(&str, &str) -> bool,
) -> Vec<SourcedBlock> {
    blocks
        .into_iter()
        .map(|mut b| {
            let Some(id) = b.id.clone() else { return b };
            if !b.body.lines().any(|l| {
                is_pending_task_line(l) && p_label(&checkbox_text(l)).is_some_and(|p| held(&id, p))
            }) {
                return b;
            }
            let mut body: String = b
                .body
                .lines()
                .map(|l| {
                    let taken = is_pending_task_line(l)
                        && p_label(&checkbox_text(l)).is_some_and(|p| held(&id, p));
                    if taken { l.replacen("- [ ]", "- [x]", 1) } else { l.to_string() }
                })
                .collect::<Vec<_>>()
                .join("\n");
            if b.body.ends_with('\n') {
                body.push('\n');
            }
            b.body = body;
            b
        })
        .collect()
}

/// The `Pn` of a task text that starts with `**Pn**`.
fn p_label(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("**")?;
    rest.split_once("**").map(|(label, _)| label.trim()).filter(|l| !l.is_empty())
}

/// The backtrack for a sub-task that just finished `finished`: the ordinary
/// tree-order walk ([`next_plan_in_tree_avoiding`]), confined to the subtree of
/// the sub-task's own root plan and never climbing out of it.
///
/// The root is the highest plan reached from `finished` through ancestors the
/// sub-task's line created itself (`created`) — `finished` itself when its
/// parent is someone else's. So a sub-task that split its work into child
/// plans walks all of them, while one put on a plan the spawner wrote is not
/// handed that plan's siblings. When that root is the line's own plan hung
/// under someone else's, every plan the line hung under that same parent is
/// walked with it (the parent standing in as an empty root), so a sub-task
/// that split its step into `s1` and `s2` under the spawner's plan is not let
/// go after `s1`.
///
/// Dispatched to step `S` of the spawner's plan `P` (`assignment`), only `S`
/// is its work in `P`: the climb never enters `P`, and once the root's subtree
/// is done the walk points back at `S` while it is still open. Finishing `P`
/// itself ends the walk — `P`'s other steps and child plans are the
/// spawner's.
///
/// Before this, a sub-task never backtracked, and one that split its own work
/// into child plans was let go after the first child.
pub fn next_plan_for_subtask(
    blocks: &[SourcedBlock],
    finished: &str,
    assignment: Option<(&str, &str)>,
    created: &dyn Fn(&str) -> bool,
    avoid: &dyn Fn(&str) -> bool,
) -> Option<BacktrackTarget> {
    let assigned_plan = assignment.map(|(p, _)| p);
    if assigned_plan == Some(finished) {
        return None;
    }
    let parent: HashMap<&str, &str> = blocks
        .iter()
        .filter_map(|b| Some((b.id.as_deref()?, b.parent.as_deref()?)))
        .collect();
    let mut root = finished;
    for _ in 0..64 {
        match parent.get(root) {
            Some(p) if Some(*p) != assigned_plan && created(p) => root = p,
            _ => break,
        }
    }
    // A root the line created under someone else's plan is one of possibly
    // several siblings it hung there (`plan create` defaults the parent to the
    // focused plan, and a dispatched sub-task's focus is the spawner's plan).
    // Those siblings are one piece of work: the walk runs under that plan as a
    // stand-in root that has no work of its own and keeps only the line's
    // children, so finishing one leads to the next and none of the outside
    // plan's own steps or other children are handed out.
    let boundary = parent
        .get(root)
        .copied()
        .filter(|_| created(root))
        .filter(|b| blocks.iter().any(|x| x.id.as_deref() == Some(*b)));
    let mut members: HashSet<&str> = match boundary {
        Some(b) => std::iter::once(b)
            .chain(parent.iter().filter(|(c, p)| **p == b && created(c)).map(|(c, _)| *c))
            .collect(),
        None => HashSet::from([root]),
    };
    let top = boundary.unwrap_or(root);
    // The subtree under `top`, with `top` cut loose from its parent.
    loop {
        let before = members.len();
        for (c, p) in &parent {
            if Some(*p) != boundary && members.contains(p) {
                members.insert(c);
            }
        }
        if members.len() == before {
            break;
        }
    }
    let subtree: Vec<SourcedBlock> = blocks
        .iter()
        .filter(|b| b.id.as_deref().is_some_and(|id| members.contains(id)))
        .map(|b| {
            let is_top = b.id.as_deref() == Some(top);
            SourcedBlock {
                parent: if is_top { None } else { b.parent.clone() },
                body: if boundary.is_some() && is_top { String::new() } else { b.body.clone() },
                ..b.clone()
            }
        })
        .collect();
    // Whoever else is on the outside plan does not own the line's children.
    let avoid = |id: &str| Some(id) != boundary && avoid(id);
    if let Some(t) = next_plan_in_tree_avoiding(&subtree, finished, &avoid) {
        return Some(t);
    }
    // Back to the assigned step, once nothing in the root's subtree is open.
    let (plan, step) = assignment?;
    if subtree.iter().any(|b| has_open_work(&b.body, b.kind)) {
        return None;
    }
    let label = format!("**{step}**");
    let block = blocks.iter().find(|b| b.id.as_deref() == Some(plan))?;
    let open = parse_task_items(&block.body)
        .into_iter()
        .find(|it| !it.done && it.text.contains(&label))?;
    Some(BacktrackTarget {
        plan_id: plan.to_string(),
        next_task: Some(open.text),
    })
}

/// The single definition of "what comes next" in a plan tree, shared by the
/// `plan check` backtrack, the `Stop` plan gate, the per-prompt backstop and
/// the finish-button continuation. They used to disagree: the first three
/// climbed to the nearest ancestor with an open box of its own, skipping a
/// pending sibling sub-plan and stopping altogether when the parent's own boxes
/// were ticked but a child was not; the finish button walked the tree in DFS
/// order. The tree was then finished by whichever path happened to fire.
///
/// Order: the first pending plan below `finished`, else below its nearest
/// ancestor that still has pending work anywhere in its subtree, descending to
/// the deepest pending plan (children before their parent, file order among
/// siblings) — a post-order walk, the same order the reviver's live-edge view
/// ([`crate::plan_revive::collect_views`]) targets. `None` when `finished`
/// itself still has pending tasks, when the whole tree is done, or on a parent
/// cycle.
pub fn next_plan_in_tree(blocks: &[SourcedBlock], finished: &str) -> Option<BacktrackTarget> {
    next_plan_in_tree_avoiding(blocks, finished, &|_| false)
}

/// [`next_plan_in_tree`] treating every plan `avoid` names as someone else's:
/// it is never the target and its subtree is not descended into. While it is
/// pending it still holds its parent back (a later sibling may be chosen, the
/// parent may not), and the climb stops at an avoided ancestor — whoever is on
/// it owns the rest of that subtree.
pub fn next_plan_in_tree_avoiding(
    blocks: &[SourcedBlock],
    finished: &str,
    avoid: &dyn Fn(&str) -> bool,
) -> Option<BacktrackTarget> {
    let mut parent: HashMap<&str, &str> = HashMap::new();
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut body: HashMap<&str, &str> = HashMap::new();
    let mut pending: HashSet<&str> = HashSet::new();
    for b in blocks {
        let Some(id) = b.id.as_deref() else { continue };
        if let Some(p) = b.parent.as_deref() {
            parent.insert(id, p);
            children.entry(p).or_default().push(id);
        }
        body.insert(id, &b.body);
        if has_open_work(&b.body, b.kind) {
            pending.insert(id);
        }
    }
    if pending.contains(finished) {
        return None;
    }
    // `depth` bounds both recursions against parent cycles.
    fn subtree_pending(
        id: &str,
        children: &HashMap<&str, Vec<&str>>,
        pending: &HashSet<&str>,
        depth: u32,
    ) -> bool {
        depth < 64
            && (pending.contains(id)
                || children.get(id).is_some_and(|cs| {
                    cs.iter().any(|c| subtree_pending(c, children, pending, depth + 1))
                }))
    }
    // The deepest pending plan under `id`, children before their parent. A
    // pending child subtree that is avoided (or holds only avoided work) is
    // skipped in favour of its later siblings, but it still holds the parent
    // back: the parent comes after all of its children.
    fn descend<'a>(
        id: &'a str,
        children: &HashMap<&'a str, Vec<&'a str>>,
        pending: &HashSet<&str>,
        avoid: &dyn Fn(&str) -> bool,
        depth: u32,
    ) -> Option<&'a str> {
        if depth >= 64 {
            return None;
        }
        let mut held_back = false;
        for c in children.get(id).into_iter().flatten() {
            if !subtree_pending(c, children, pending, depth + 1) {
                continue;
            }
            if !avoid(c) {
                if let Some(t) = descend(c, children, pending, avoid, depth + 1) {
                    return Some(t);
                }
            }
            held_back = true;
        }
        (!held_back && pending.contains(id) && !avoid(id)).then_some(id)
    }
    let mut cursor = finished;
    for _ in 0..64 {
        if cursor != finished && avoid(cursor) {
            return None;
        }
        if let Some(t) = descend(cursor, &children, &pending, avoid, 0) {
            return Some(BacktrackTarget {
                plan_id: t.to_string(),
                next_task: body.get(t).and_then(|b| first_pending_task(b)),
            });
        }
        cursor = parent.get(cursor)?;
    }
    None
}

// ── Rendering (hook) ──────────────────────────────────────────────────────────

/// Render the deduped blocks for the hook injection. Each active plan is
/// compacted to two lines — a heading (`## Plan: <id>[ — <title>] (<done>/<total>)`
/// plus a `— source:` suffix for worktree blocks) and its first still-pending
/// task (`- [ ] **Pn** — …`). The full checklist and per-task progress notes
/// stay in the source TASKS.md, which the hook header points the agent at;
/// keeping only the frontier here caps the per-prompt injection cost regardless
/// of how much history a plan's completed tasks accumulate.
///
/// A lone legacy anonymous block (no `id`) is still returned verbatim: those
/// predate the checkbox convention and may use the body as a free-form PRD
/// document, so compacting could drop content that has no `## Plan:` header.
///
/// At most [`UNATTRIBUTED_PLAN_CAP`] plans are listed; the rest become a single
/// counted line. Two lines per plan is cheap until a workspace has dozens of
/// them — this repo was at 22 active plans (7.2 KB per injection) and an
/// unattributed session in a busier workspace produced 24–27 KB blocks, over
/// Claude Code's inline ceiling, so the whole reminder was swapped for a
/// `<persisted-output>` pointer and the model saw no plans at all.
pub fn render_with_sources(blocks: &[SourcedBlock], main_root: Option<&Path>) -> String {
    if blocks.len() == 1 && blocks[0].id.is_none() {
        return blocks[0].body.trim().to_string();
    }
    let primary: Option<PathBuf> = main_root.map(|r| r.join("TASKS.md"));
    let shown = blocks.len().min(UNATTRIBUTED_PLAN_CAP);
    let mut out = String::new();
    for (i, b) in blocks.iter().take(shown).enumerate() {
        if i > 0 {
            out.push_str("\n\n");
        }
        let tag = display_source(&b.source, main_root, primary.as_deref());
        out.push_str(&render_compact_block(b, tag));
    }
    let hidden = blocks.len() - shown;
    if hidden > 0 {
        let plan_word = if hidden == 1 { "plan" } else { "plans" };
        out.push_str(&format!(
            "\n\n… and {hidden} more active {plan_word} not expanded here — \
             `fleet plan list` shows them all.",
        ));
    }
    out
}

/// Put the plans somebody is actually on first, newest focus first; everything
/// else keeps its file order behind them.
///
/// Only [`UNATTRIBUTED_PLAN_CAP`] plans survive into an unattributed session's
/// listing, so *which* ones is now a real choice. File order is arbitrary —
/// whoever appended their block last — while a focus record means a session
/// claimed that plan with `fleet plan create/resume/check`, which is the best
/// signal available for "this is live work".
fn order_by_focus(blocks: Vec<SourcedBlock>, focus: &HashMap<String, u64>) -> Vec<SourcedBlock> {
    let mut indexed: Vec<(usize, SourcedBlock)> = blocks.into_iter().enumerate().collect();
    indexed.sort_by_key(|(i, b)| {
        // Newest focus first: negate so a bigger timestamp sorts earlier.
        let recency =
            b.id.as_deref()
                .and_then(|id| focus.get(id))
                .map(|t| -(*t as i128));
        (recency.is_none(), recency.unwrap_or(0), *i)
    });
    indexed.into_iter().map(|(_, b)| b).collect()
}

/// How many plans an unattributed session sees expanded. A session with no
/// focus is not supposed to pick from this menu (it claims one with
/// `fleet plan resume`, and the injection then narrows to that plan), so the
/// list is a reminder that work is in flight, not a work queue — eight is
/// enough for that and keeps this section near 2.5 KB.
const UNATTRIBUTED_PLAN_CAP: usize = 8;

/// One plan compacted to its heading (`## Plan: <id>[ — <title>] (<done>/<total>)`
/// with an optional `— source: <s>` suffix) plus its first still-pending task
/// on the next line. See [`render_with_sources`].
fn render_compact_block(b: &SourcedBlock, tag: Option<String>) -> String {
    let label = b.id.as_deref().unwrap_or("(anonymous)");
    let (done, total) = count_tasks(&b.body);
    let mut head = format!("## Plan: {label}");
    head.push_str(&b.kind.heading_tag());
    if let Some(title) = extract_plan_name(&b.body) {
        head.push_str(&format!(" — {title}"));
    }
    head.push_str(&format!(" ({done}/{total})"));
    if let Some(s) = tag {
        head.push_str(&format!(" — source: {s}"));
    }
    match first_pending_task(&b.body) {
        Some(task) => format!("{head}\n- [ ] {task}"),
        None => head,
    }
}

// ── Cursor-neighborhood rendering (focused plan + its path to the root) ───────

/// One rung on a focused plan's path to its tree root: enough to place the
/// agent in the tree without pulling in the ancestor's whole checklist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AncestorLink {
    pub plan_id: String,
    pub title: Option<String>,
    pub done: u32,
    pub total: u32,
}

/// Walk `plan`'s `parent="..."` links upward, nearest ancestor first, over a
/// pre-built id → block map. Unlike [`next_plan_in_tree`] this does not stop
/// at the first ancestor with pending work — the whole chain is the agent's
/// position in the tree. A parent that is missing from the map ends the walk; a
/// parent pointing back into the chain is a cycle and also ends it (the partial
/// chain up to that point is still returned, so a corrupt link degrades the
/// display instead of hiding the path entirely).
fn ancestor_chain(by_id: &HashMap<&str, &SourcedBlock>, plan: &str) -> Vec<AncestorLink> {
    let mut out: Vec<AncestorLink> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(plan.to_string());
    let Some(start) = by_id.get(plan) else {
        return out;
    };
    let mut cursor = start.parent.clone();
    while let Some(pid) = cursor {
        if !visited.insert(pid.clone()) {
            break; // cycle
        }
        let Some(block) = by_id.get(pid.as_str()) else {
            break; // dangling parent
        };
        let (done, total) = count_tasks(&block.body);
        out.push(AncestorLink {
            plan_id: pid,
            title: extract_plan_name(&block.body),
            done,
            total,
        });
        cursor = block.parent.clone();
    }
    out
}

/// The focused plan rendered **whole** (every checkbox plus its indented
/// progress notes, verbatim from TASKS.md), preceded by its path to the tree
/// root and followed by a one-line tally of the plans deliberately left out.
///
/// This is the cursor-neighborhood shape: exactly one plan is expanded, so
/// there is no menu of competing "next tasks" to drift toward, and the notes
/// the boss wrote are actually in context instead of being a pointer the agent
/// has to choose to follow. The flat all-plans listing
/// ([`render_with_sources`]) remains the fallback for a session with no focus
/// record — a fresh session still needs the panorama to pick up work.
fn render_cursor_neighborhood(
    focused: &SourcedBlock,
    ancestors: &[AncestorLink],
    other_active: &[&SourcedBlock],
    tag: Option<String>,
) -> String {
    let mut out = String::new();

    if !ancestors.is_empty() {
        out.push_str("**你在计划树里的位置**(由近到远,根在最后):\n");
        for (i, a) in ancestors.iter().enumerate() {
            let title = a.title.as_deref().unwrap_or("(无标题)");
            let indent = "  ".repeat(i);
            out.push_str(&format!(
                "{indent}↳ 父 `{}` — {title} ({}/{})\n",
                a.plan_id, a.done, a.total
            ));
        }
        out.push('\n');
    }

    let label = focused.id.as_deref().unwrap_or("(anonymous)");
    let (done, total) = count_tasks(&focused.body);
    let mut head = format!("## 你当前归属的 plan: {label}");
    head.push_str(&focused.kind.heading_tag());
    if let Some(title) = extract_plan_name(&focused.body) {
        head.push_str(&format!(" — {title}"));
    }
    head.push_str(&format!(" ({done}/{total})"));
    if let Some(s) = tag {
        head.push_str(&format!(" — source: {s}"));
    }
    out.push_str(&head);
    out.push_str("\n\n");
    if focused.kind == PlanKind::Explore {
        out.push_str(
            "> **这是一个 explore plan。** 它的交付物是**若干个 exec 子 plan**,不是代码改动。\
             做完调研后用 `fleet plan create <id> --parent ",
        );
        out.push_str(label);
        out.push_str(
            "` 把结论拆成可执行的子计划,让老板在动手前能逐条看到要做什么;\
             除了调研必需的临时脚本,不要在这个 plan 里改生产代码。\n\n",
        );
    }
    if focused.kind == PlanKind::Research {
        out.push_str(
            "> **这是一个 research plan。** 交付物是知识本身:一份 wiki 报告(`fleet__wiki publish`),\
             每条结论带证据、置信度,并写明没覆盖什么;不必派生子 plan,不改生产代码,也不需要 worktree。\
             发现推翻了原拆分时,用 `fleet__plan action=replan plan_id=",
        );
        out.push_str(label);
        out.push_str(
            " tasks=[...] reason=...` 重拆未完成的 P;答案已够(问题已答 / 最近一轮没有新结论 / 预算用完)\
             就 `fleet__plan action=stop plan_id=",
        );
        out.push_str(label);
        out.push_str(" reason=...` 记下停止理由后收尾,不必硬勾剩下的框。\n\n");
    }
    out.push_str(focused.body.trim());

    if !other_active.is_empty() {
        let ids = other_active
            .iter()
            .filter_map(|b| b.id.as_deref())
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(
            "\n\n---\n\n本 workspace 另有 {} 个 active plan **未展开**(它们不是你当前的工作,\
             除非老板明确改派,不要挑其中的任务做):{}。需要全景时跑 `fleet plan list`。",
            other_active.len(),
            if ids.is_empty() {
                "(无 id)".to_string()
            } else {
                ids
            }
        ));
    }

    out
}

/// Pure core of the hook body: pick the cursor-neighborhood shape when
/// `focused_id` names an *active* plan in `all_blocks`, else the flat listing.
/// Returns `(rendered, cursor_focus, active_blocks)` — the caller needs the
/// active set to decide whether there is anything to inject at all.
///
/// Split out of [`render_active_plans_reminder`] so tests can drive the focus
/// directly instead of writing a record into the process-global `~/.fleet`
/// (same rationale as [`next_plan_in_tree`]).
///
/// A focus record naming a plan that is missing here (another workspace's plan,
/// a deleted block) or already complete falls through to the flat listing: a
/// stale cursor must not blank out the panorama. When the focused plan is done
/// but has pending ancestors, `backtrack_backstop` supplies the directive.
fn render_plans_body(
    all_blocks: &[SourcedBlock],
    focused_id: Option<&str>,
    main_root: Option<&Path>,
) -> (String, bool, Vec<SourcedBlock>) {
    let active: Vec<SourcedBlock> = all_blocks
        .iter()
        .filter(|b| has_open_work(&b.body, b.kind))
        .cloned()
        .collect();

    let focused = focused_id.filter(|id| active.iter().any(|b| b.id.as_deref() == Some(*id)));

    let Some(id) = focused else {
        return (render_with_sources(&active, main_root), false, active);
    };

    let by_id: HashMap<&str, &SourcedBlock> = all_blocks
        .iter()
        .filter_map(|b| b.id.as_deref().map(|i| (i, b)))
        .collect();
    let primary: Option<PathBuf> = main_root.map(|r| r.join("TASKS.md"));
    let block = active
        .iter()
        .find(|b| b.id.as_deref() == Some(id))
        .expect("focused was filtered to the active set");
    let others: Vec<&SourcedBlock> = active
        .iter()
        .filter(|b| b.id.as_deref() != Some(id))
        .collect();
    let tag = display_source(&block.source, main_root, primary.as_deref());
    let ancestors = ancestor_chain(&by_id, id);
    let out = render_cursor_neighborhood(block, &ancestors, &others, tag);
    (out, true, active)
}

/// `None` when `source` is the main TASKS.md (the implicit norm — no
/// annotation needed). Otherwise a relative path under `main_root` when
/// possible, else the absolute path as a fallback.
pub fn display_source(
    source: &Path,
    main_root: Option<&Path>,
    primary: Option<&Path>,
) -> Option<String> {
    if primary.map_or(false, |p| source == p) {
        return None;
    }
    // Normalize to forward slashes so the rendered context is platform-stable.
    let to_string = |p: &Path| p.display().to_string().replace('\\', "/");
    if let Some(root) = main_root {
        if let Ok(rel) = source.strip_prefix(root) {
            return Some(to_string(rel));
        }
    }
    Some(to_string(source))
}

/// Format detected sentinel problems into a warning block for the hook
/// injection. Returns `None` when there are no problems. We never auto-rewrite
/// TASKS.md — this nudges the agent to repair it so a broken block doesn't
/// silently vanish from the macro plan.
pub fn render_problem_warning(problems: &[(PathBuf, SentinelProblem)]) -> Option<String> {
    if problems.is_empty() {
        return None;
    }
    let mut out = String::from(
        "⚠️ 检测到 TASKS.md 可能损坏(受影响的块已被跳过,未自动改写文件)。\
请检查并修正以下 sentinel,否则相关计划不会被注入:",
    );
    for (path, prob) in problems {
        let p = path.display().to_string().replace('\\', "/");
        out.push_str(&format!("\n  - {p}: {}", prob.describe()));
    }
    Some(out)
}

// ── High-level workspace queries (Backend) ────────────────────────────────────

/// Progress of the one active plan `session_id` is provably working on, for the
/// session card. Scans the same source set the hook injects (main checkout +
/// sibling worktrees).
///
/// Attribution comes solely from the per-session `task_progress` side-channel,
/// the precise signal recorded by the `fleet plan` subcommands. `None` — the
/// card renders nothing — whenever that attribution is missing or unusable:
/// no TASKS.md, no active plan, no `session_id`, no side-channel record (legacy
/// hand-edited files, non-Fleet sessions), or a record naming a plan that is no
/// longer active. A workspace's other active plans are never guessed at from
/// mtime; the detail Tasks tab (`list_workspace_task_plans`) hides on the same
/// terms.
pub fn summarize_workspace_tasks(cwd: &Path, session_id: Option<&str>) -> Option<TaskPlanSummary> {
    // Reading the side-channel is the only impure step; the scan + focus
    // resolution below is pure, so it unit-tests without touching `~/.fleet`
    // (or racing the process-global FLEET_HOME that other suites mutate).
    let rec = crate::task_progress::read(session_id?)?;
    summarize_with_focus(cwd, &rec)
}

/// `summarize_workspace_tasks` once the session's focus record is in hand.
fn summarize_with_focus(
    cwd: &Path,
    rec: &crate::task_progress::TaskProgressRecord,
) -> Option<TaskPlanSummary> {
    let main_root = discover_main_checkout_root(cwd);
    // The record names the workspace it was claimed in. Honour it, so a record
    // from a different workspace that reuses this plan id can't bleed onto this
    // session's card. Compare main roots, not raw cwds: a session inside
    // `<main>/.worktrees/foo` has its record stamped with `<main>`.
    if !same_workspace(main_root.as_deref().unwrap_or(cwd), &rec.workspace_path) {
        return None;
    }
    let sources = collect_task_sources(cwd, main_root.as_deref());
    if sources.is_empty() {
        return None;
    }
    let (raw, _) = collect_from_sources(&sources, true);
    let deduped = dedup_blocks_keep_latest_mtime(raw);
    let focused = deduped
        .iter()
        .find(|b| b.id.as_deref() == Some(rec.plan_id.as_str()))?;
    // Counts reflect ONLY the attributed plan, so the X/Y matches the P-label.
    // Summing across every plan in the workspace was the old bug: the count
    // showed the workspace total while the label named one plan.
    let (done, total) = count_tasks(&focused.body);
    Some(TaskPlanSummary {
        done,
        total,
        current_plan: extract_plan_name(&focused.body).or_else(|| focused.id.clone()),
        plan_id: focused.id.clone(),
        current_task: rec
            .current_task
            .clone()
            .or_else(|| first_pending_task(&focused.body)),
    })
}

/// List plans (active *and* completed) with all of their task items, for the
/// detail view. Scans the same source set as the hook.
///
/// `session_id` scopes the result to *one session's* focused plan:
/// - `None` → every plan in the workspace (the `fleet plan list`/`get` view).
/// - `Some(sid)` → only the plan this session is focused on, resolved from the
///   per-session `task_progress` side-channel (the same signal the session card
///   uses). When the session has **no** record — a legacy hand-edited file or a
///   non-Fleet session — the result is empty, so the detail Tasks tab hides
///   instead of dumping every plan the workspace ever had.
pub fn list_workspace_task_plans(cwd: &Path, session_id: Option<&str>) -> Vec<TaskPlanDetail> {
    // Resolve the session's focus from the side-channel here (the only impure
    // step); the actual scanning + filtering lives in the pure inner function
    // so it stays unit-testable without touching `~/.fleet`.
    let scope = match session_id {
        None => PlanScope::All,
        Some(sid) => match crate::task_progress::read(sid) {
            Some(rec) => PlanScope::Only(rec.plan_id),
            None => PlanScope::None,
        },
    };
    list_workspace_task_plans_scoped(cwd, scope)
}

/// How much of the workspace's plan set a query wants to see.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PlanScope {
    /// Every plan in the workspace (the `fleet plan list`/`get` view).
    All,
    /// Only the plan with this sentinel id (the session-focused detail view).
    Only(String),
    /// The session has no focus record → show nothing (hide the detail tab).
    None,
}

/// Scan + dedup the workspace's plans, then narrow to `scope`. Pure w.r.t. the
/// per-session side-channel — `scope` already encodes the resolved focus — so
/// the three-way filtering can be tested against a tempdir alone.
fn list_workspace_task_plans_scoped(cwd: &Path, scope: PlanScope) -> Vec<TaskPlanDetail> {
    if matches!(scope, PlanScope::None) {
        return Vec::new();
    }
    let main_root = discover_main_checkout_root(cwd);
    let sources = collect_task_sources(cwd, main_root.as_deref());
    if sources.is_empty() {
        return Vec::new();
    }
    let (raw, _) = collect_from_sources(&sources, false);
    let mut deduped = dedup_blocks_keep_latest_mtime(raw);
    // A stale focus record pointing at another workspace's plan matches nothing
    // here, so `retain` naturally yields an empty (hidden) tab.
    if let PlanScope::Only(plan_id) = &scope {
        deduped.retain(|b| b.id.as_deref() == Some(plan_id.as_str()));
    }
    let primary: Option<PathBuf> = main_root.as_ref().map(|r| r.join("TASKS.md"));
    deduped
        .into_iter()
        .map(|b| TaskPlanDetail {
            source: display_source(&b.source, main_root.as_deref(), primary.as_deref()),
            title: extract_plan_name(&b.body),
            id: b.id,
            kind: b.kind,
            items: parse_task_items(&b.body),
            stop_reason: effective_stop_reason(&b.body, b.kind),
        })
        .collect()
}

/// Among the workspace's TASKS.md sources (main + worktrees), the file that
/// contains plan `plan_id`. When several do, the most recently modified wins —
/// the same dedup rule the hook uses. `None` if no source has the plan.
pub fn find_plan_source(cwd: &Path, plan_id: &str) -> Option<PathBuf> {
    let main_root = discover_main_checkout_root(cwd);
    let sources = collect_task_sources(cwd, main_root.as_deref());
    let mut hits: Vec<(PathBuf, SystemTime)> = Vec::new();
    for p in sources {
        let Ok(body) = fs::read_to_string(&p) else {
            continue;
        };
        if extract_prd_blocks(&body)
            .iter()
            .any(|b| b.id.as_deref() == Some(plan_id))
        {
            let m = fs::metadata(&p)
                .and_then(|m| m.modified())
                .unwrap_or(UNIX_EPOCH);
            hits.push((p, m));
        }
    }
    hits.into_iter().max_by_key(|(_, m)| *m).map(|(p, _)| p)
}

/// Whether a focus record's `workspace_path` names the same workspace as
/// `main_root`. Both sides are canonicalized so macOS's `/var` → `/private/var`
/// symlink (and any `..` in the recorded path) doesn't read as a mismatch; an
/// unresolvable path falls back to a literal compare.
fn same_workspace(main_root: &Path, recorded: &str) -> bool {
    let rec_path = Path::new(recorded);
    match (main_root.canonicalize(), rec_path.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => main_root == rec_path,
    }
}

/// Display text of the task a session focusing on `plan_id` is now on: the item
/// whose bold token matches `task` (e.g. `P4`) when given, else the plan's first
/// pending item. `Ok(None)` means the plan exists but has no such task — a
/// P-token with no matching item falls back to the bare `**P4**` token, and an
/// all-done plan yields `None`. `Err` when the plan is in no TASKS.md here.
///
/// Shared by `fleet plan resume/check` and the handoff relay so both stamp the
/// side-channel with the same text the card renders.
pub fn resolve_current_task(
    cwd: &Path,
    plan_id: &str,
    task: Option<&str>,
) -> Result<Option<String>, String> {
    let path = find_plan_source(cwd, plan_id)
        .ok_or_else(|| format!("plan '{plan_id}' not found in any TASKS.md"))?;
    let content = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let body = plan_body(&content, plan_id).ok_or_else(|| format!("plan '{plan_id}' not found"))?;
    Ok(match task {
        Some(t) => parse_task_items(&body)
            .into_iter()
            .find(|it| it.text.contains(&format!("**{t}**")))
            .map(|it| it.text)
            .or_else(|| Some(format!("**{t}**"))),
        None => first_pending_task(&body),
    })
}

// ── Active-plans reminder (shared by `fleet prd-context` + codex prompt-prepend) ─

/// Backstop directive for the tree-order backtrack. Returns `Some(text)` when
/// `session_id`'s attributed plan is now fully complete and its tree still has
/// a pending plan ([`next_plan_in_tree`]) — the same condition `plan check`
/// acts on, re-checked here every prompt in case focus was left on a completed
/// child (hand-edited box, handoff successor, etc.). Scoped like `plan check`
/// ([`BacktrackScope::for_session`]): never for a sub-task, never onto a plan
/// another live session is on. `None` in every other case.
fn backtrack_backstop(cwd: &Path, session_id: Option<&str>) -> Option<String> {
    let sid = session_id?;
    let rec = crate::task_progress::read(sid)?;
    let focused = rec.plan_id.as_str();
    let src = find_plan_source(cwd, focused)?;
    let content = std::fs::read_to_string(&src).ok()?;
    let block = plan_block(&content, focused)?;
    if has_open_work(&block.body, block.kind) {
        return None;
    }
    let target =
        resolve_backtrack_target_scoped(cwd, focused, &BacktrackScope::for_session(cwd, Some(sid)))?;
    let next = target.next_task.as_deref().unwrap_or("第一个未完成的 P");
    Some(format!(
        "⤴ 回溯提醒:你当前归属的 plan `{focused}` 已全部完成,但它所在的计划树还没走完。\
         按计划树顺序,下一个是 plan `{next_plan}`。请运行 `fleet plan resume {next_plan}` \
         并从 {next} 继续执行,不要因为一个 plan 完成就结束工作。",
        next_plan = target.plan_id,
    ))
}

/// Phrase every rendering of the plan reminder contains, and nothing else
/// Fleet injects does.
///
/// [`crate::prd_context_dedup`] recognises an already-injected reminder by
/// this substring, so the two headers below are only free to differ in ways
/// that keep it intact. It lives here, next to the text it describes, because
/// the previous marker was a whole sentence copied into the dedup module: the
/// cursor-focus header was later reworded, the copy was not, and every
/// attributed session — which is to say every session doing work — re-sent up
/// to 12 KB on every single prompt with nothing noticing.
pub const PLAN_REMINDER_MARK: &str = "Fleet PRD Discipline mode";

/// Build the `<system-reminder>` block that re-injects a workspace's active
/// TASKS.md plans (merged across the main checkout and sibling worktrees).
///
/// This is the single source of truth for the injected text: the `fleet
/// prd-context` UserPromptSubmit hook (Claude Code) wraps the return value in a
/// `hookSpecificOutput` JSON envelope, and the codex prompt-prepend path (B2)
/// prepends it directly to the codex prompt. Returns `None` when there is
/// nothing to inject (no TASKS.md anywhere, or a clean file with no active plan
/// and no structural problem) — callers then no-op.
pub fn render_active_plans_reminder(cwd: &Path, session_id: Option<&str>) -> Option<String> {
    // The role line, the goal and the task type's workflow ride together
    // above the plans: all of them say what this session answers to.
    let task = session_id.map(|sid| {
        let (title, locale) = crate::claude_launch::guidance_voice();
        task_lead_for(&crate::task_model::TaskGraph::load(), sid, &title, &locale)
    });
    let flow_off = crate::task_workflow_guidance::flow_block_off(cwd);
    let lead: Vec<String> = [
        crate::task_roles_guidance::render_role_reminder(session_id),
        task.as_ref().and_then(|t| t.goal_block.clone()),
        task.and_then(|t| t.workflow).filter(|_| !flow_off),
    ]
    .into_iter()
    .flatten()
    .collect();
    wrap_reminder(lead, render_plans_reminder_body(cwd, session_id))
}

/// What a brand-new session is known to be before it has an id of its own.
///
/// Codex mints its thread id only after its first prompt has been handed
/// over, so that prompt cannot be rendered from the task graph or the task
/// profile the way every later turn is. The launcher passes what it does know
/// instead: who spawned it, and the type `fleet__task split` is about to file
/// for it.
#[derive(Debug, Clone, Copy, Default)]
pub struct FreshSession<'a> {
    /// The session that spawned this one (`fleet__spawn`); `None` for a
    /// task's main conversation.
    pub spawned_by: Option<&'a str>,
    /// The type a split will write into the new task's profile once the
    /// thread id is known.
    pub preset_type: Option<crate::task_profile::TaskType>,
    /// The session this one relays from (`fleet handoff`). A successor joins
    /// its predecessor's task, so it is rendered from the predecessor's place
    /// — sub-task or main conversation, profiled or not — instead of as a new
    /// task. Takes precedence over the two fields above.
    pub continues: Option<&'a str>,
}

/// [`render_active_plans_reminder`] for a session whose id does not exist yet
/// (a new codex thread's first prompt). Its lead section is worked out from
/// [`FreshSession`] rather than looked up: a main conversation gets its preset
/// type's workflow (none while undecided), and a sub-task gets its task's
/// workflow in the sub-task wording.
pub fn render_fresh_session_reminder(cwd: &Path, fresh: &FreshSession) -> Option<String> {
    let (title, locale) = crate::claude_launch::guidance_voice();
    let graph = crate::task_model::TaskGraph::load();
    let flow_off = crate::task_workflow_guidance::flow_block_off(cwd);
    let workflow = fresh_session_workflow(&graph, fresh, &title, &locale).filter(|_| !flow_off);
    let lead = [fresh_session_role(&graph, fresh, &title, &locale), workflow]
        .into_iter()
        .flatten()
        .collect();
    wrap_reminder(lead, render_plans_reminder_body(cwd, None))
}

/// The role line a new thread's later turns would get from
/// [`crate::task_roles_guidance::render_role_reminder`]: present only for a
/// sub-task, naming the task it answers to. Without it a codex sub-task —
/// often a single `exec` turn — reads its standing guidance as a main
/// conversation's and raises cards nobody but the server refuses.
fn fresh_session_role(
    graph: &crate::task_model::TaskGraph,
    fresh: &FreshSession,
    title: &str,
    locale: &str,
) -> Option<String> {
    let task = match (fresh.continues, fresh.spawned_by) {
        (Some(predecessor), _) => graph.place(predecessor).parent_task_id?,
        (None, Some(parent)) => {
            let place = graph.place(parent);
            place.parent_task_id.unwrap_or(place.task_id)
        }
        (None, None) => return None,
    };
    Some(crate::task_roles_guidance::subtask_role_line(&task, title, locale))
}

fn fresh_session_workflow(
    graph: &crate::task_model::TaskGraph,
    fresh: &FreshSession,
    title: &str,
    locale: &str,
) -> Option<String> {
    if let Some(predecessor) = fresh.continues {
        // Same lookup `task_lead_for` does for an id that exists: the
        // predecessor's place is the successor's place.
        let place = graph.place(predecessor);
        let is_subtask = place.parent_task_id.is_some();
        let task = place.parent_task_id.unwrap_or(place.task_id);
        let task_type = crate::task_profile::read(&task).map(|p| p.task_type);
        return workflow_for(task_type, is_subtask, title, locale);
    }
    match fresh.spawned_by {
        Some(parent) => {
            let place = graph.place(parent);
            let task = place.parent_task_id.unwrap_or(place.task_id);
            let task_type = crate::task_profile::read(&task).map(|p| p.task_type);
            workflow_for(task_type, true, title, locale)
        }
        None => workflow_for(fresh.preset_type, false, title, locale),
    }
}

/// The workflow part of the lead section: the type's block worded for the
/// reader's role. A task with no profile is undecided, which gets nothing —
/// its type is settled by a kickoff card the boss approves, not reported.
fn workflow_for(
    task_type: Option<crate::task_profile::TaskType>,
    is_subtask: bool,
    title: &str,
    locale: &str,
) -> Option<String> {
    use crate::task_workflow_guidance as wf;
    let role = if is_subtask { wf::Role::Subtask } else { wf::Role::Lead };
    wf::render_block(task_type.unwrap_or_default(), role, title, locale)
}

/// The per-turn task nudge: a one-line `<system-reminder>` that callers emit
/// *after* [`render_active_plans_reminder`] on every turn, including the turns
/// on which the dedup suppressed the reminder itself.
///
/// Today only a research task's main conversation gets one
/// ([`crate::task_workflow_guidance::research_next_line`]). The full research
/// block is sent once and then recedes up a long transcript — the v1 sampling
/// found it acted on as often as it was seen, which was once — so the next
/// step is restated every turn in a few dozen characters.
///
/// It stays out of the dedup by construction: it never carries
/// [`PLAN_REMINDER_MARK`], so a turn that injected only the nudge is skipped
/// when the dedup looks for the previous reminder, and a turn that injected
/// both is compared on its leading `<system-reminder>` only
/// ([`crate::prd_context_dedup`]).
pub fn render_task_nudge(cwd: &Path, session_id: Option<&str>) -> Option<String> {
    let sid = session_id?;
    // Part of the workflow block for the task-type ablation's purposes.
    if crate::task_workflow_guidance::flow_block_off(cwd) {
        return None;
    }
    let (_, locale) = crate::claude_launch::guidance_voice();
    task_nudge_for(&crate::task_model::TaskGraph::load(), cwd, sid, &locale)
}

fn task_nudge_for(
    graph: &crate::task_model::TaskGraph,
    cwd: &Path,
    sid: &str,
    locale: &str,
) -> Option<String> {
    let place = graph.place(sid);
    // A sub-task has no research plan of its own to advance.
    if place.parent_task_id.is_some() {
        return None;
    }
    let profile = crate::task_profile::read(&place.task_id)?;
    if profile.task_type != crate::task_profile::TaskType::Research {
        return None;
    }
    let step = research_step(cwd, crate::task_progress::read(sid).as_ref());
    let line = crate::task_workflow_guidance::research_next_line(&step, locale);
    Some(format!("<system-reminder>\n{line}\n</system-reminder>"))
}

/// Where the session's research plan stands. The focus record names the plan
/// the session is on; the research plan is that one or its nearest research
/// ancestor (an exec child opened mid-research still answers to it).
fn research_step(
    cwd: &Path,
    rec: Option<&crate::task_progress::TaskProgressRecord>,
) -> crate::task_workflow_guidance::ResearchStep {
    use crate::task_workflow_guidance::ResearchStep;
    let Some(rec) = rec else {
        return ResearchStep::NoPlan;
    };
    let main_root = discover_main_checkout_root(cwd);
    if !same_workspace(main_root.as_deref().unwrap_or(cwd), &rec.workspace_path) {
        return ResearchStep::NoPlan;
    }
    let sources = collect_task_sources(cwd, main_root.as_deref());
    let (raw, _) = collect_from_sources(&sources, false);
    research_step_in(&dedup_blocks_keep_latest_mtime(raw), &rec.plan_id)
}

/// Pure core of [`research_step`].
fn research_step_in(
    blocks: &[SourcedBlock],
    focused: &str,
) -> crate::task_workflow_guidance::ResearchStep {
    use crate::task_workflow_guidance::ResearchStep;
    let by_id: HashMap<&str, &SourcedBlock> = blocks
        .iter()
        .filter_map(|b| b.id.as_deref().map(|i| (i, b)))
        .collect();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut cursor = Some(focused);
    while let Some(id) = cursor {
        if !seen.insert(id) {
            break;
        }
        let Some(block) = by_id.get(id) else {
            break;
        };
        if block.kind == PlanKind::Research {
            let plan_id = id.to_string();
            return match has_open_work(&block.body, block.kind)
                .then(|| first_pending_task(&block.body))
                .flatten()
            {
                Some(task) => ResearchStep::Next { plan_id, task },
                None => ResearchStep::Done { plan_id },
            };
        }
        cursor = block.parent.as_deref();
    }
    ResearchStep::NoPlan
}

/// Put the lead section above the plans body, or wrap it alone when there is
/// no plan to show.
fn wrap_reminder(lead: Vec<String>, body: Option<String>) -> Option<String> {
    let goal = (!lead.is_empty()).then(|| cap_lead(&lead.join("\n\n")));
    match (goal, body) {
        (None, body) => body,
        // The trailing mark lets `prd_context_dedup` recognise a lead-only
        // reminder too; without it a workflow block (~2 KB) would be re-sent
        // every turn in a workspace with no active plan.
        (Some(g), None) => Some(format!(
            "<system-reminder>\n{g}\n\n(re-injected by {PLAN_REMINDER_MARK} when it changes)\n</system-reminder>"
        )),
        // Above the plans, not below: the finish line is what the next task is
        // measured against, and a reader who stops early should hit it first.
        (Some(g), Some(body)) => Some(body.replacen(
            "<system-reminder>\n",
            &format!("<system-reminder>\n{g}\n\n"),
            1,
        )),
    }
}

/// The goal block alone, as the reminder would render it in Chinese.
#[cfg(test)]
fn render_chain_goal_block(session_id: Option<&str>) -> Option<String> {
    task_lead_for(&crate::task_model::TaskGraph::load(), session_id?, "", "zh").goal_block
}

/// The task-level part of the lead section: the goal block (task goal, the
/// current stage's goal, and for a main conversation the goal-drift test) and
/// the workflow block for the task's type.
///
/// The goals sit in the per-turn injection rather than only in a successor's
/// opening prompt because the opening prompt is the first thing a compaction
/// summarises away — and a long relay chain is exactly where the objective
/// gets lost.
struct TaskLead {
    goal_block: Option<String>,
    workflow: Option<String>,
}

/// Resolve [`TaskLead`] for `sid`.
///
/// Two goals, never conflated: the **task goal** (the task profile's, the
/// finish line and the split test) and the **stage goal** (the relay chain's,
/// written by a hop's `--goal`, the step in hand). A main line without a task
/// goal is anchored on the boss's first message instead, and told to write the
/// goal down; a stage goal never stands in for it.
///
/// A sub-task reads the profile of the task it belongs to for the workflow,
/// but gets only its own chain's stage line — the task's goal is the main
/// conversation's finish line, and the sub-task's is the brief it opened with.
fn task_lead_for(
    graph: &crate::task_model::TaskGraph,
    sid: &str,
    title: &str,
    locale: &str,
) -> TaskLead {
    use crate::task_workflow_guidance as wf;
    let place = graph.place(sid);
    let is_subtask = place.parent_task_id.is_some();
    let profile = crate::task_profile::read(place.parent_task_id.as_deref().unwrap_or(&place.task_id));
    let task_type = profile.as_ref().map(|p| p.task_type).unwrap_or_default();

    let chain = crate::handoff::chain_containing(sid);
    let position = chain
        .as_ref()
        .and_then(|c| c.hop_of(sid).map(|hop| (hop, c.session_ids().len())));
    let stage = chain
        .as_ref()
        .and_then(|c| c.goal.clone())
        .filter(|g| !g.trim().is_empty());
    let goal_block = if is_subtask {
        stage.map(|stage| render_subtask_stage_line(&stage, position))
    } else {
        let task_goal = profile
            .as_ref()
            .and_then(|p| p.goal.clone())
            .filter(|g| !g.trim().is_empty());
        // Nothing to say for a lone session with no goal of either kind.
        (task_goal.is_some() || stage.is_some() || position.is_some()).then(|| {
            let finish = crate::task_profile::pick_finish_line(task_goal, || {
                crate::task_origin::first_user_words(&place.task_id)
            });
            let label = profile.as_ref().map(|_| wf::type_label(task_type, locale));
            let mut block = render_goal_lines(finish.as_ref(), stage.as_deref(), position, label);
            block.push('\n');
            block.push_str(&wf::drift_line(title, locale));
            block
        })
    };
    let profiled_type = profile.as_ref().map(|p| p.task_type);
    let workflow = workflow_for(profiled_type, is_subtask, title, locale);
    TaskLead {
        goal_block,
        workflow,
    }
}

/// Body of a main conversation's goal block. `finish` is the task's finish
/// line (its goal, or the boss's opening words when none is written), `stage`
/// the relay chain's current stage goal, `position` `(hop, chain length)` when
/// the session sits on a relay chain, `type_label` the task's type when it has
/// a profile.
fn render_goal_lines(
    finish: Option<&crate::task_profile::FinishLine>,
    stage: Option<&str>,
    position: Option<(u32, usize)>,
    type_label: Option<&str>,
) -> String {
    use crate::task_profile::FinishLine;
    let kind = type_label.map(|t| format!("（类型：{t}）")).unwrap_or_default();
    let mut lines = Vec::new();
    match finish {
        Some(FinishLine::Goal(goal)) => lines.push(format!("本任务目标：{goal}{kind}")),
        Some(FinishLine::OpeningWords(words)) => {
            lines.push(format!(
                "本任务还没写下目标{kind}。老板在这个任务里的第一句原话：「{words}」"
            ));
            lines.push(
                "先用 `fleet__task action=set goal=…` 写下任务目标（一句话「做完时……」），以老板原话\
                 为准——不要拿手上这一段代替整个任务。"
                    .to_string(),
            );
        }
        None => lines.push(format!(
            "本任务还没写下目标{kind}。先用 `fleet__task action=set goal=…` 写下来；拿不准老板最初要\
             什么，就用 `fleet__handoff action=show` 读第 1 棒。"
        )),
    }
    match (stage, position) {
        (Some(stage), Some((hop, len))) => {
            lines.push(format!("本阶段目标（你是第 {hop}/{len} 棒）：{stage}"))
        }
        (Some(stage), None) => lines.push(format!("本阶段目标：{stage}")),
        (None, Some((hop, len))) => lines.push(format!("你是接力链的第 {hop}/{len} 棒。")),
        (None, None) => {}
    }
    let judge = match finish {
        Some(FinishLine::Goal(_)) => "任务目标",
        _ => "老板原话所说的那件事",
    };
    lines.push(format!(
        "收工的判据是**{judge}**达成——**不是**本阶段目标，也不是你手上这个 plan 做完。计划树全勾了、\
         本阶段也达成了，只要任务没做完，就不要把决策卡标成 `taskComplete: true`，而是定下一阶段\
         （交接时用 `--goal` 写新的阶段目标）。任务目标真的变了（老板改了路线、或这件事已经不成立），\
         用 `fleet__task` 的 `goal` + `goalReason` 显式改，并在卡里告诉老板。"
    ));
    lines.join("\n")
}

/// A sub-task's goal block: only its chain's stage goal — its finish line is
/// the brief it was spawned with, which its own role section already points at.
fn render_subtask_stage_line(stage: &str, position: Option<(u32, usize)>) -> String {
    let head = match position {
        Some((hop, len)) => format!("本阶段目标（你是第 {hop}/{len} 棒）：{stage}"),
        None => format!("本阶段目标：{stage}"),
    };
    format!("{head}\n这只是手上这一段；子任务交付以统筹派活时的简报为准。")
}

/// Ceiling for the lead section (role line, recovery list, goal, workflow),
/// which sits outside [`BODY_CAP_BYTES`]. A workflow block is ~1.8 KB and the
/// goal block ~1.5 KB — ~2.5 KB when it quotes the boss's opening words for a
/// task with no written goal; the rest is headroom for a long recovery list.
const LEAD_CAP_BYTES: usize = 5 * 1024;

/// Truncate an oversized lead section on a char boundary, saying so.
fn cap_lead(lead: &str) -> String {
    if lead.len() <= LEAD_CAP_BYTES {
        return lead.to_string();
    }
    let mut end = LEAD_CAP_BYTES;
    while end > 0 && !lead.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n…(task section truncated at {} KB)",
        &lead[..end],
        LEAD_CAP_BYTES / 1024
    )
}

fn render_plans_reminder_body(cwd: &Path, session_id: Option<&str>) -> Option<String> {
    let main_root = discover_main_checkout_root(cwd);
    let sources = collect_task_sources(cwd, main_root.as_deref());
    if sources.is_empty() {
        return None;
    }

    // Collect *every* block (completed included) in one pass: the active set is
    // a filter over it, and the focused plan's ancestor chain needs the
    // completed ones too — a finished parent is still a rung on the path to the
    // root. Reading each source once keeps this cheaper than the previous
    // active-only pass plus the backstop's separate re-read.
    let (all_raw, problems) = collect_from_sources(&sources, false);
    let warning = render_problem_warning(&problems);
    let all_blocks = order_by_focus(
        dedup_blocks_keep_latest_mtime(all_raw),
        &crate::task_progress::latest_focus_by_plan(),
    );
    let backtrack_note = backtrack_backstop(cwd, session_id);

    // Cursor mode: this session is attributed to one of the active plans, so
    // expand only that plan (whole, notes included) plus its path to the root.
    // Anything else would hand the agent a menu of competing next-tasks.
    let focused_id: Option<String> = session_id
        .and_then(crate::task_progress::read)
        .map(|r| r.plan_id);

    let (rendered, cursor_focus, deduped) =
        render_plans_body(&all_blocks, focused_id.as_deref(), main_root.as_deref());

    if deduped.is_empty() && warning.is_none() {
        return None;
    }

    let sources_list = sources
        .iter()
        .map(|p| format!("  - {}", p.display()))
        .collect::<Vec<_>>()
        .join("\n");

    if deduped.is_empty() {
        let warn = warning.unwrap_or_default();
        return Some(format!(
            "<system-reminder>\n{warn}\n\nSources scanned:\n{sources_list}\n</system-reminder>",
        ));
    }

    let n = deduped.len();
    let plan_word = if n == 1 { "plan" } else { "plans" };
    let warn_block = match &warning {
        Some(w) => format!("\n\n{w}"),
        None => String::new(),
    };
    let backtrack_block = match &backtrack_note {
        Some(b) => format!("\n\n{b}"),
        None => String::new(),
    };
    let header = if cursor_focus {
        format!(
            "Fleet PRD Discipline mode re-injects this on every prompt. This \
workspace has {n} active {plan_word}, but only **the one you are attributed \
to** is expanded below — whole, including every per-task progress note. That \
is deliberate: your job this turn is the next unchecked P-task of *that* plan, \
not whichever of the {n} looks quickest. Work it to completion following the \
Rule 4 cadence, and tick boxes with `fleet plan check` (a hand-edited checkbox \
records no attribution, so your card goes blank and the cursor is lost). If \
the work genuinely belongs to a different plan, say so and re-point the focus \
explicitly with `fleet plan resume <id>` — do not silently start executing \
another plan's tasks. TASKS.md is the durable macro plan: defer to it over \
your in-context memory of what is done. Only modify the block whose `id` \
matches your plan. When the same `id` appears in multiple TASKS.md files, the \
most recently modified file wins — keep a given `id` in exactly one file."
        )
    } else {
        format!(
            "The workspace `TASKS.md` (re-injected on every prompt by Fleet PRD \
Discipline mode) holds {n} active {plan_word} below — merged across the main \
checkout and any sibling worktrees. This file is the durable macro plan — \
defer to it over your in-context memory of which P-tasks are done. This \
session is not attributed to any of them, so each is compacted to its title, \
progress, and next pending task (at most {UNATTRIBUTED_PLAN_CAP} are listed; \
`fleet plan list` shows the rest); read the source file shown for the full \
checklist and per-task notes. Once you start one, claim it with `fleet plan \
resume <id>` (or `fleet plan create`) — the injection then narrows to just \
that plan and its ancestors. After each P-task, update the checkbox in the \
source file shown for that plan. Only modify the block whose `id` matches the \
plan you are working on; treat every other block as another agent's in-flight \
work. When the same `id` appears in multiple TASKS.md files, the most recently \
modified file wins — keep a given `id` in exactly one file."
        )
    };
    Some(format!(
        "<system-reminder>\n{header}\n\
\n\
Sources scanned:\n{sources_list}\n\
\n\
{}{warn_block}{backtrack_block}\n\
</system-reminder>",
        cap_body(&rendered),
    ))
}

/// Ceiling for the plans section, in bytes.
///
/// Claude Code stores an oversized hook `additionalContext` out of line and
/// injects a `<persisted-output>` pointer instead, which costs the model the
/// entire macro plan. Measured across 2336 real injections on this machine:
/// every inline copy was ≤ 16.5 KB and every externalised one was ≥ 24.2 KB,
/// so the ceiling sits between those. 12 KB is comfortably under the lower
/// bound with room for the header and the sources list.
const BODY_CAP_BYTES: usize = 12 * 1024;

/// Truncate an oversized plans section at a plan boundary.
///
/// [`UNATTRIBUTED_PLAN_CAP`] bounds the *count* of plans, not their size: one
/// focused plan with a long checklist, or eight plans with long titles and
/// per-task notes, can still run past [`BODY_CAP_BYTES`]. Cutting between
/// plans keeps every plan that survives intact and readable, and the note says
/// what was dropped so the omission never looks like the plan finishing.
fn cap_body(body: &str) -> String {
    if body.len() <= BODY_CAP_BYTES {
        return body.to_string();
    }
    let mut kept = String::new();
    let mut dropped = 0usize;
    for (i, chunk) in body.split("\n\n## ").enumerate() {
        // `split` ate the separator; only the first chunk keeps its own prefix.
        let piece = if i == 0 {
            chunk.to_string()
        } else {
            format!("\n\n## {chunk}")
        };
        if !kept.is_empty() && kept.len() + piece.len() > BODY_CAP_BYTES {
            dropped += 1;
            continue;
        }
        kept.push_str(&piece);
    }
    // A single chunk over the cap (one plan with a huge checklist) has nothing
    // to cut between, so fall back to a byte cut on a char boundary.
    if kept.len() > BODY_CAP_BYTES {
        let mut end = BODY_CAP_BYTES;
        while end > 0 && !kept.is_char_boundary(end) {
            end -= 1;
        }
        kept.truncate(end);
        kept.push_str("\n…(truncated)");
    }
    if dropped > 0 {
        let section_word = if dropped == 1 { "section" } else { "sections" };
        kept.push_str(&format!(
            "\n\n…({dropped} more {section_word} omitted to keep this reminder \
             under {} KB — read the source TASKS.md shown above)",
            BODY_CAP_BYTES / 1024
        ));
    }
    kept
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn extract_returns_empty_when_no_sentinels() {
        let blocks = extract_prd_blocks("# TASKS\n\nno markers here\n");
        assert!(blocks.is_empty());
    }

    #[test]
    fn extract_single_anonymous_block_legacy() {
        let body = "# TASKS\n\n<!-- fleet:prd:begin -->\nplan body\n<!-- fleet:prd:end -->\n";
        let blocks = extract_prd_blocks(body);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].id, None);
        assert!(blocks[0].body.contains("plan body"));
    }

    #[test]
    fn extract_multiple_id_tagged_blocks_coexist() {
        let body = "\
<!-- fleet:prd:begin id=\"alpha\" -->\n\
alpha body\n\
<!-- fleet:prd:end id=\"alpha\" -->\n\
\n\
filler outside any block\n\
\n\
<!-- fleet:prd:begin id=\"beta\" -->\n\
beta body\n\
<!-- fleet:prd:end id=\"beta\" -->\n";
        let blocks = extract_prd_blocks(body);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].id.as_deref(), Some("alpha"));
        assert!(blocks[0].body.contains("alpha body"));
        assert_eq!(blocks[1].id.as_deref(), Some("beta"));
        assert!(blocks[1].body.contains("beta body"));
    }

    #[test]
    fn extract_drops_block_with_mismatched_end_id() {
        let body = "\
<!-- fleet:prd:begin id=\"alpha\" -->\n\
alpha body\n\
<!-- fleet:prd:end id=\"beta\" -->\n";
        // alpha is opened but never properly closed → discarded.
        assert!(extract_prd_blocks(body).is_empty());
    }

    #[test]
    fn extract_drops_unterminated_block_when_new_one_starts() {
        let body = "\
<!-- fleet:prd:begin id=\"alpha\" -->\n\
alpha body\n\
<!-- fleet:prd:begin id=\"beta\" -->\n\
beta body\n\
<!-- fleet:prd:end id=\"beta\" -->\n";
        let blocks = extract_prd_blocks(body);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].id.as_deref(), Some("beta"));
    }

    #[test]
    fn extract_ignores_content_outside_sentinels() {
        let body = "\
prelude that should be ignored\n\
<!-- fleet:prd:begin id=\"x\" -->\n\
inside\n\
<!-- fleet:prd:end id=\"x\" -->\n\
trailing notes outside\n";
        let blocks = extract_prd_blocks(body);
        assert_eq!(blocks.len(), 1);
        assert!(!blocks[0].body.contains("prelude"));
        assert!(!blocks[0].body.contains("trailing notes"));
        assert!(blocks[0].body.contains("inside"));
    }

    // ── Problem detection (P2) ──────────────────────────────────────────────

    #[test]
    fn problems_flag_unterminated_begin() {
        let body = "<!-- fleet:prd:begin id=\"x\" -->\n- [ ] P1\nno end here\n";
        let (blocks, problems) = extract_prd_blocks_with_problems(body);
        assert!(blocks.is_empty(), "unterminated block is dropped");
        assert_eq!(
            problems,
            vec![SentinelProblem::UnterminatedBegin {
                id: Some("x".to_string())
            }]
        );
    }

    #[test]
    fn problems_flag_id_mismatch() {
        let body = "<!-- fleet:prd:begin id=\"a\" -->\nbody\n<!-- fleet:prd:end id=\"b\" -->\n";
        let (blocks, problems) = extract_prd_blocks_with_problems(body);
        assert!(blocks.is_empty());
        assert_eq!(
            problems,
            vec![SentinelProblem::IdMismatch {
                begin_id: Some("a".to_string()),
                end_id: Some("b".to_string()),
            }]
        );
    }

    #[test]
    fn problems_flag_unmatched_end() {
        let body = "some text\n<!-- fleet:prd:end id=\"x\" -->\n";
        let (_, problems) = extract_prd_blocks_with_problems(body);
        assert_eq!(
            problems,
            vec![SentinelProblem::UnmatchedEnd {
                id: Some("x".to_string())
            }]
        );
    }

    #[test]
    fn problems_flag_unclosed_quote_as_malformed() {
        // Missing closing quote → parse_sentinel_line returns None → flagged.
        let body = "<!-- fleet:prd:begin id=\"foo -->\nbody\n";
        let (_, problems) = extract_prd_blocks_with_problems(body);
        assert!(
            problems
                .iter()
                .any(|p| matches!(p, SentinelProblem::MalformedSentinelLine { .. })),
            "unclosed quote should be flagged: {problems:?}"
        );
    }

    #[test]
    fn problems_empty_for_clean_file() {
        let body = "<!-- fleet:prd:begin id=\"x\" -->\n- [ ] P1\n<!-- fleet:prd:end id=\"x\" -->\n";
        let (blocks, problems) = extract_prd_blocks_with_problems(body);
        assert_eq!(blocks.len(), 1);
        assert!(problems.is_empty());
    }

    // ── count_tasks / parse_task_items ──────────────────────────────────────

    #[test]
    fn count_tasks_counts_top_level_only() {
        // NB: written without `\`-continuation so the nested line keeps its
        // leading whitespace (continuation strips it, which would defeat the
        // top-level test).
        let body = "**Plan:** mixed\n- [x] **P1** — done\n  - [ ] nested should not count\n- [ ] **P2** — todo\n- [X] **P3** — done caps\n";
        assert_eq!(count_tasks(body), (2, 3));
    }

    #[test]
    fn parse_task_items_extracts_text_and_state() {
        let body = "- [x] **P1** — first\n  - sub detail\n- [ ] **P2** — second\n";
        let items = parse_task_items(body);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].text, "**P1** — first");
        assert!(items[0].done);
        assert_eq!(items[1].text, "**P2** — second");
        assert!(!items[1].done);
    }

    // ── Sourced helpers ─────────────────────────────────────────────────────

    fn sb(id: Option<&str>, body: &str, source: &Path, mtime: SystemTime) -> SourcedBlock {
        SourcedBlock {
            id: id.map(|s| s.to_string()),
            body: body.to_string(),
            source: source.to_path_buf(),
            mtime,
            parent: None,
            kind: PlanKind::Exec,
        }
    }

    #[test]
    fn render_single_legacy_block_keeps_old_shape() {
        let main = PathBuf::from("/repo");
        let blocks = vec![sb(None, "the body\n", &main.join("TASKS.md"), UNIX_EPOCH)];
        let out = render_with_sources(&blocks, Some(&main));
        assert_eq!(out, "the body");
    }

    #[test]
    fn render_multiple_blocks_get_plan_headings() {
        let main = PathBuf::from("/repo");
        let a = "**Plan:** Alpha work\n- [x] **P1** — done\n- [ ] **P2** — next A\n";
        let b = "**Plan:** Beta work\n- [ ] **P1** — next B\n";
        let blocks = vec![
            sb(Some("a"), a, &main.join("TASKS.md"), UNIX_EPOCH),
            sb(Some("b"), b, &main.join("TASKS.md"), UNIX_EPOCH),
        ];
        let out = render_with_sources(&blocks, Some(&main));
        assert!(out.contains("## Plan: a — Alpha work (1/2)"));
        assert!(out.contains("## Plan: b — Beta work (0/1)"));
        // Only the first pending task per plan survives — not the whole checklist.
        assert!(out.contains("- [ ] **P2** — next A"));
        assert!(out.contains("- [ ] **P1** — next B"));
        assert!(!out.contains("**P1** — done"));
        assert!(!out.contains("source:"));
    }

    #[test]
    fn render_worktree_blocks_get_source_suffix() {
        let main = PathBuf::from("/repo");
        let wt_path = main.join(".worktrees").join("featX").join("TASKS.md");
        let a = "**Plan:** Alpha\n- [ ] **P1** — a next\n";
        let z = "**Plan:** Zed\n- [ ] **P1** — z next\n";
        let blocks = vec![
            sb(Some("a"), a, &main.join("TASKS.md"), UNIX_EPOCH),
            sb(Some("z"), z, &wt_path, UNIX_EPOCH),
        ];
        let out = render_with_sources(&blocks, Some(&main));
        assert!(out.contains("## Plan: a — Alpha (0/1)\n"));
        assert!(out.contains("## Plan: z — Zed (0/1) — source: .worktrees/featX/TASKS.md"));
    }

    #[test]
    fn render_compacts_to_heading_plus_next_task() {
        let main = PathBuf::from("/repo");
        let body = "**Plan:** Big plan\n\
- [x] **P1** — done one\n\
  - sub bullet with long progress notes that must not appear\n\
- [x] **P2** — done two\n\
- [ ] **P3** — the next thing\n\
- [ ] **P4** — later\n";
        let blocks = vec![sb(Some("big"), body, &main.join("TASKS.md"), UNIX_EPOCH)];
        let out = render_with_sources(&blocks, Some(&main));
        assert_eq!(
            out,
            "## Plan: big — Big plan (2/4)\n- [ ] **P3** — the next thing"
        );
        assert!(!out.contains("sub bullet"));
        assert!(!out.contains("P4"));
        assert!(!out.contains("done one"));
    }

    #[test]
    fn render_normalizes_backslashes_in_worktree_path() {
        let main = PathBuf::from("/repo");
        let wt_path = main.join(r".worktrees\featX\TASKS.md");
        let blocks = vec![sb(Some("z"), "Z body\n", &wt_path, UNIX_EPOCH)];
        let out = render_with_sources(&blocks, Some(&main));
        assert!(out.contains("source: .worktrees/featX/TASKS.md"));
        assert!(!out.contains('\\'));
    }

    #[test]
    fn dedup_picks_newer_mtime_for_same_id() {
        let main = PathBuf::from("/repo");
        let wt = main.join(".worktrees").join("featX").join("TASKS.md");
        let old = UNIX_EPOCH;
        let new = UNIX_EPOCH + Duration::from_secs(60);
        let blocks = vec![
            sb(Some("shared"), "main copy", &main.join("TASKS.md"), old),
            sb(Some("shared"), "worktree copy", &wt, new),
            sb(Some("solo"), "main solo", &main.join("TASKS.md"), old),
        ];
        let out = dedup_blocks_keep_latest_mtime(blocks);
        assert_eq!(out.len(), 2);
        let shared = out
            .iter()
            .find(|b| b.id.as_deref() == Some("shared"))
            .unwrap();
        assert_eq!(shared.body, "worktree copy");
        assert_eq!(shared.source, wt);
        assert!(out.iter().any(|b| b.id.as_deref() == Some("solo")));
    }

    #[test]
    fn dedup_keeps_anonymous_blocks_from_each_source() {
        let main = PathBuf::from("/repo");
        let wt = main.join(".worktrees").join("featX").join("TASKS.md");
        let t = UNIX_EPOCH;
        let blocks = vec![
            sb(None, "main anon", &main.join("TASKS.md"), t),
            sb(None, "wt anon", &wt, t),
        ];
        let out = dedup_blocks_keep_latest_mtime(blocks);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn dedup_preserves_first_seen_order() {
        let main = PathBuf::from("/repo");
        let t = UNIX_EPOCH;
        let blocks = vec![
            sb(Some("b"), "Bx", &main.join("TASKS.md"), t),
            sb(Some("a"), "Ax", &main.join("TASKS.md"), t),
            sb(Some("c"), "Cx", &main.join("TASKS.md"), t),
        ];
        let out = dedup_blocks_keep_latest_mtime(blocks);
        let ids: Vec<&str> = out.iter().filter_map(|b| b.id.as_deref()).collect();
        assert_eq!(ids, vec!["b", "a", "c"]);
    }

    /// The goal block rides the per-turn injection, above the plans — the
    /// opening prompt is the first thing a compaction drops, and a long chain
    /// is exactly where the objective goes missing. A chain's goal is the
    /// current stage's, never presented as the task's.
    #[test]
    fn the_stage_goal_leads_the_reminder_and_names_the_hop() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::paths::fleet_home_guard(dir.path());
        let cdir = crate::session::get_fleet_dir()
            .unwrap()
            .join("handoffs")
            .join("chain");
        std::fs::create_dir_all(&cdir).unwrap();
        let chain = crate::handoff::HandoffChain {
            chain_id: "c1".into(),
            workspace_path: "/ws".into(),
            plan_id: None,
            goal: Some("27 页前端全重写并切到 Go 后端上线".into()),
            goal_history: Vec::new(),
            links: vec![crate::handoff::HandoffLink {
                from_session_id: "s1".into(),
                to_session_id: "s2".into(),
                note: "n".into(),
                plan_id: None,
                next_task: None,
                handed_at: 0,
            }],
        };
        std::fs::write(cdir.join("c1.json"), serde_json::to_string(&chain).unwrap()).unwrap();

        // No TASKS.md in this temp cwd: the goal alone is still worth injecting.
        let ws = dir.path().join("ws-no-tasks");
        std::fs::create_dir_all(&ws).unwrap();
        let out = render_active_plans_reminder(&ws, Some("s2")).expect("goal alone injects");
        assert!(out.contains("本阶段目标（你是第 2/2 棒）：27 页前端全重写"), "{out}");
        assert!(out.contains("本任务还没写下目标"), "no task goal, no transcript to quote: {out}");
        assert!(!out.contains("本任务目标："), "{out}");
        assert!(
            out.contains("taskComplete"),
            "names the flag it governs: {out}"
        );

        // A session on no chain, with no profile, gets nothing: an undecided
        // task is no longer nudged to label itself.
        assert!(render_active_plans_reminder(&ws, Some("stranger")).is_none());
        // Neither does a chain with no stated goal.
        assert!(
            render_chain_goal_block(Some("s1")).is_some(),
            "hop 1 sees it too"
        );
    }

    /// The task profile's goal and the chain's stage goal render as two
    /// separate lines, and a main-line session that never relayed still sees
    /// the task goal.
    #[test]
    fn task_goal_and_stage_goal_render_as_two_lines() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::paths::fleet_home_guard(dir.path());
        let cdir = crate::session::get_fleet_dir()
            .unwrap()
            .join("handoffs")
            .join("chain");
        std::fs::create_dir_all(&cdir).unwrap();
        let chain = crate::handoff::HandoffChain {
            chain_id: "c1".into(),
            workspace_path: "/ws".into(),
            plan_id: None,
            goal: Some("这一段的目标".into()),
            goal_history: Vec::new(),
            links: vec![crate::handoff::HandoffLink {
                from_session_id: "t1".into(),
                to_session_id: "t2".into(),
                note: "n".into(),
                plan_id: None,
                next_task: None,
                handed_at: 0,
            }],
        };
        std::fs::write(cdir.join("c1.json"), serde_json::to_string(&chain).unwrap()).unwrap();
        let by = crate::task_profile::ProfileSetter::Boss;
        crate::task_profile::set("t1", None, Some("画像里的目标"), None, by).unwrap();
        crate::task_profile::set("solo", None, Some("单会话的目标"), None, by).unwrap();

        let out = render_chain_goal_block(Some("t2")).expect("goal block");
        assert!(out.starts_with("本任务目标：画像里的目标"), "{out}");
        assert!(out.contains("本阶段目标（你是第 2/2 棒）：这一段的目标"), "{out}");
        assert!(out.contains("收工的判据是**任务目标**达成"), "{out}");

        let out = render_chain_goal_block(Some("solo")).expect("no chain, profile goal");
        assert!(out.starts_with("本任务目标：单会话的目标"), "{out}");
        assert!(render_chain_goal_block(Some("nobody")).is_none());
    }

    /// The workflow block follows the task's type: dev and research get their
    /// own, general and a missing profile get none, and a sub-task reads the
    /// type of the task it belongs to but gets the sub-task wording and no
    /// drift line (it cannot split a task).
    #[test]
    fn task_lead_injects_the_workflow_for_the_task_type() {
        use crate::task_profile::{set, ProfileSetter, TaskType};
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::paths::fleet_home_guard(dir.path());
        let by = ProfileSetter::Boss;
        set("dev-t", Some(TaskType::Dev), Some("修好 X"), None, by).unwrap();
        set("res-t", Some(TaskType::Research), Some("弄清 Y"), None, by).unwrap();
        set("gen-t", Some(TaskType::General), Some("聊聊 Z"), None, by).unwrap();
        let graph = crate::task_model::TaskGraph::new(
            Vec::<Vec<String>>::new(),
            vec![("sub-1".to_string(), "res-t".to_string())],
        );
        let lead = |sid: &str| task_lead_for(&graph, sid, "", "zh");

        let dev = lead("dev-t");
        let goal = dev.goal_block.expect("dev goal");
        assert!(goal.starts_with("本任务目标：修好 X（类型：开发）"), "{goal}");
        assert!(goal.contains("fleet__task action=split"), "drift line: {goal}");
        assert!(dev.workflow.is_none(), "dev has no workflow block since the ablation");

        let res = lead("res-t");
        assert!(res.goal_block.unwrap().contains("（类型：研究）"));
        assert!(res.workflow.expect("research workflow").contains("知识台账"));

        let gen = lead("gen-t");
        assert!(gen.goal_block.unwrap().contains("（类型：未定）"));
        assert!(gen.workflow.is_none(), "general keeps today's behaviour");

        let none = lead("nobody");
        assert!(none.goal_block.is_none());
        assert!(none.workflow.is_none(), "an undecided task is not nudged to self-report");

        // A type an agent wrote itself is a guess and reads as undecided.
        set("agent-t", Some(TaskType::Research), Some("弄清 W"), None, ProfileSetter::Agent).unwrap();
        assert!(lead("agent-t").workflow.is_none());

        let sub = lead("sub-1");
        assert!(sub.goal_block.is_none(), "the task goal is not the sub-task's finish line");
        let wf = sub.workflow.expect("sub-task inherits the task's type");
        assert!(wf.contains("你是子任务") && wf.contains("没查到什么"), "{wf}");
        assert!(!wf.contains("计划卡"), "{wf}");
    }

    /// A new codex thread's first prompt is rendered before it has an id. A
    /// main conversation gets nothing (an undecided task is not nudged), a
    /// preset type yields that type's lead workflow, and a sub-task gets its
    /// task's workflow in the sub-task wording.
    #[test]
    fn fresh_session_workflow_follows_role_and_preset() {
        use crate::task_profile::{set, ProfileSetter, TaskType};
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::paths::fleet_home_guard(dir.path());
        set("res-t", Some(TaskType::Research), Some("弄清 Y"), None, ProfileSetter::Boss).unwrap();
        let graph = crate::task_model::TaskGraph::new(
            Vec::<Vec<String>>::new(),
            vec![("res-sub".to_string(), "res-t".to_string())],
        );
        let render = |fresh: FreshSession| fresh_session_workflow(&graph, &fresh, "", "zh");

        assert!(render(FreshSession::default()).is_none(), "an undecided main conversation");

        let split = render(FreshSession {
            preset_type: Some(TaskType::Research),
            ..Default::default()
        })
        .expect("preset research workflow");
        assert!(split.contains("知识台账") && !split.contains("你是子任务"), "{split}");
        let general = render(FreshSession {
            preset_type: Some(TaskType::General),
            ..Default::default()
        });
        assert!(general.is_none(), "a preset profile is never nudged: {general:?}");

        // Spawned by the task's main conversation, or by one of its sub-tasks.
        for parent in ["res-t", "res-sub"] {
            let sub = render(FreshSession {
                spawned_by: Some(parent),
                ..Default::default()
            })
            .expect("sub-task inherits the task's type");
            assert!(sub.contains("你是子任务") && sub.contains("没查到什么"), "{sub}");
            assert!(!sub.contains("fleet__task action=set"), "{sub}");
        }
        let orphan = render(FreshSession {
            spawned_by: Some("unprofiled"),
            ..Default::default()
        });
        assert!(
            orphan.as_deref().is_none_or(|s| !s.contains("fleet__task action=set")),
            "{orphan:?}"
        );
    }

    /// A new thread spawned as a sub-task gets the sub-task role line on its
    /// first prompt — also for a general or unprofiled task, where no
    /// workflow block rides along — and a main conversation gets none.
    #[test]
    fn fresh_sub_task_gets_its_role_line() {
        use crate::task_profile::{set, ProfileSetter, TaskType};
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::paths::fleet_home_guard(dir.path());
        set("gen-t", Some(TaskType::General), Some("做 Z"), None, ProfileSetter::Agent).unwrap();
        let graph = crate::task_model::TaskGraph::new(
            vec![vec!["gen-t".to_string()], vec!["main-a".to_string(), "main-b".to_string()]],
            vec![
                ("gen-sub".to_string(), "gen-t".to_string()),
                ("sub-hop".to_string(), "gen-t".to_string()),
            ],
        );
        let role = |fresh: FreshSession| fresh_session_role(&graph, &fresh, "", "zh");

        for parent in ["gen-t", "gen-sub", "unprofiled"] {
            let line = role(FreshSession {
                spawned_by: Some(parent),
                ..Default::default()
            })
            .expect("a spawned thread is a sub-task");
            assert!(line.contains("你的角色：子任务") && line.contains("一张卡都不发"), "{line}");
        }
        let via_sub = role(FreshSession {
            spawned_by: Some("gen-sub"),
            ..Default::default()
        })
        .unwrap();
        assert!(via_sub.contains("gen-t"), "names the task, not the spawning sub-task: {via_sub}");

        let relay = role(FreshSession {
            continues: Some("sub-hop"),
            ..Default::default()
        });
        assert!(relay.is_some_and(|l| l.contains("gen-t")), "a sub-task's successor stays a sub-task");
        for main in [
            FreshSession::default(),
            FreshSession {
                continues: Some("main-b"),
                ..Default::default()
            },
            FreshSession {
                preset_type: Some(TaskType::Dev),
                ..Default::default()
            },
        ] {
            assert!(role(main).is_none(), "{main:?}");
        }
    }

    /// A codex handoff successor's first prompt follows its predecessor's
    /// task: a profiled main-conversation chain gets that type's lead
    /// workflow, a sub-task chain gets the sub-task wording, and an undecided
    /// main-conversation chain gets nothing.
    #[test]
    fn fresh_session_workflow_for_a_relay_follows_the_predecessor() {
        use crate::task_profile::{set, ProfileSetter, TaskType};
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::paths::fleet_home_guard(dir.path());
        set("lead-1", Some(TaskType::Research), Some("弄清 Y"), None, ProfileSetter::Boss).unwrap();
        set("res-t", Some(TaskType::Research), Some("弄清 Z"), None, ProfileSetter::Boss).unwrap();
        let graph = crate::task_model::TaskGraph::new(
            vec![
                vec!["lead-1".to_string(), "lead-2".to_string()],
                vec!["sub-a".to_string(), "sub-b".to_string()],
                vec!["solo-1".to_string(), "solo-2".to_string()],
            ],
            vec![("sub-a".to_string(), "res-t".to_string())],
        );
        let relay = |predecessor: &str| {
            fresh_session_workflow(
                &graph,
                &FreshSession {
                    continues: Some(predecessor),
                    ..Default::default()
                },
                "",
                "zh",
            )
        };

        let lead = relay("lead-2").expect("the task's research workflow");
        assert!(lead.contains("知识台账") && !lead.contains("你是子任务"), "{lead}");
        assert!(!lead.contains("fleet__task action=set"), "{lead}");

        let sub = relay("sub-b").expect("sub-task inherits the task's type");
        assert!(sub.contains("你是子任务") && sub.contains("没查到什么"), "{sub}");
        assert!(!sub.contains("fleet__task action=set"), "{sub}");

        assert!(relay("solo-2").is_none(), "an undecided main chain is not nudged");
    }

    /// The end-to-end shape of the above: a workspace with no TASKS.md gets a
    /// lead-only reminder for a fresh session whose type is known, and nothing
    /// for an undecided one.
    #[test]
    fn fresh_session_reminder_without_plans_follows_the_preset() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::paths::fleet_home_guard(dir.path());
        let ws = tempfile::tempdir().unwrap();
        assert!(render_active_plans_reminder(ws.path(), None).is_none());
        assert!(render_fresh_session_reminder(ws.path(), &FreshSession::default()).is_none());
        let fresh = FreshSession {
            preset_type: Some(crate::task_profile::TaskType::Research),
            ..Default::default()
        };
        let out = render_fresh_session_reminder(ws.path(), &fresh).expect("preset reminder");
        assert!(out.starts_with("<system-reminder>\n"), "{out}");
        assert!(out.contains("知识台账") || out.contains("ledger"), "{out}");
        assert!(out.contains(PLAN_REMINDER_MARK), "{out}");
    }

    /// `prd_context_dedup` skips an unchanged reminder, so the same profile
    /// must render byte-identical twice.
    #[test]
    fn task_lead_renders_byte_stable() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::paths::fleet_home_guard(dir.path());
        crate::task_profile::set(
            "res-t",
            Some(crate::task_profile::TaskType::Research),
            Some("弄清 Y"),
            None,
            crate::task_profile::ProfileSetter::Boss,
        )
        .unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let a = render_active_plans_reminder(&ws, Some("res-t")).expect("lead alone injects");
        let b = render_active_plans_reminder(&ws, Some("res-t")).unwrap();
        assert_eq!(a, b);
        assert!(a.contains("弄清 Y") && a.len() <= LEAD_CAP_BYTES + 128, "{a}");
    }

    fn sbk(id: &str, body: &str, parent: Option<&str>, kind: PlanKind) -> SourcedBlock {
        SourcedBlock {
            id: Some(id.to_string()),
            body: body.to_string(),
            source: PathBuf::from("/r/TASKS.md"),
            mtime: UNIX_EPOCH,
            parent: parent.map(|s| s.to_string()),
            kind,
        }
    }

    #[test]
    fn research_step_follows_focus_up_to_the_research_plan() {
        use crate::task_workflow_guidance::ResearchStep;
        let blocks = [
            sbk("q", "- [x] **P1** — 拆问题\n- [ ] **P2** — 对比三家\n", None, PlanKind::Research),
            sbk("probe", "- [ ] **P1** — 写探针\n", Some("q"), PlanKind::Exec),
            sbk("done", "- [x] **P1** — a\n", None, PlanKind::Research),
            sbk("fix", "- [ ] **P1** — b\n", None, PlanKind::Exec),
        ];
        let next = ResearchStep::Next {
            plan_id: "q".into(),
            task: "**P2** — 对比三家".into(),
        };
        assert_eq!(research_step_in(&blocks, "q"), next);
        // An exec child opened mid-research still answers to its research parent.
        assert_eq!(research_step_in(&blocks, "probe"), next);
        assert_eq!(
            research_step_in(&blocks, "done"),
            ResearchStep::Done { plan_id: "done".into() }
        );
        assert_eq!(research_step_in(&blocks, "fix"), ResearchStep::NoPlan);
        assert_eq!(research_step_in(&blocks, "gone"), ResearchStep::NoPlan);
    }

    /// The acceptance shape for design v2 §3 option B: a kicked-off research
    /// task's main conversation gets the full research layer once (deduped)
    /// and the next-step line on every turn, the deduplicated one included.
    #[test]
    fn research_main_conversation_gets_layer_once_and_next_step_every_turn() {
        use crate::task_profile::{set, ProfileSetter, TaskType};
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::paths::fleet_home_guard(dir.path());
        set("res-main", Some(TaskType::Research), Some("弄清 HF 事件模型能否用于回测"), None, ProfileSetter::Boss).unwrap();
        set("dev-main", Some(TaskType::Dev), Some("修好 X"), None, ProfileSetter::Boss).unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(
            ws.join("TASKS.md"),
            "<!-- fleet:prd:begin id=\"hf-events\" v=\"2\" kind=\"research\" -->\n\n\
**Plan:** HF 事件模型能否用于回测\n\n\
- [x] **P1** — 数据源与覆盖期\n\
- [ ] **P2** — 事件定义与前视偏差\n\
- [ ] **P3** — 与现有因子的相关性\n\n\
<!-- fleet:prd:end id=\"hf-events\" -->\n",
        )
        .unwrap();
        crate::task_progress::set_current("res-main", &ws.to_string_lossy(), "hf-events", None).unwrap();
        crate::claude_launch::reconcile_guidance("老板", "zh").unwrap();

        let reminder = render_active_plans_reminder(&ws, Some("res-main")).expect("reminder");
        let nudge = render_task_nudge(&ws, Some("res-main")).expect("nudge");
        assert!(reminder.contains("## 本任务的流程：研究（已开工）"), "{reminder}");
        assert!(nudge.contains("研究：下一步 **P2** — 事件定义与前视偏差"), "{nudge}");
        if std::env::var_os("FLEET_PRINT_RESEARCH_INJECTION").is_some() {
            println!("=== turn 1 ===\n{reminder}\n\n{nudge}\n=== turn 2 ===\n{nudge}");
        }

        // Turn 1 carried both; on turn 2 the dedup drops the reminder, the
        // nudge still goes in, and turn 3 still dedupes against turn 1.
        let attachment = |text: &str| {
            serde_json::json!({
                "type": "attachment",
                "attachment": {"type": "hook_additional_context", "content": [text]},
            })
            .to_string()
        };
        let transcript = dir.path().join("t.jsonl");
        std::fs::write(&transcript, format!("{}\n", attachment(&format!("{reminder}\n\n{nudge}")))).unwrap();
        assert!(!crate::prd_context_dedup::claude_needs_injection(&transcript, &reminder));
        std::fs::write(
            &transcript,
            format!(
                "{}\n{}\n",
                attachment(&format!("{reminder}\n\n{nudge}")),
                attachment(&nudge)
            ),
        )
        .unwrap();
        assert!(!crate::prd_context_dedup::claude_needs_injection(&transcript, &reminder));
        assert_eq!(render_task_nudge(&ws, Some("res-main")), Some(nudge.clone()));

        // Ticking P2 moves the line on.
        let tasks = std::fs::read_to_string(ws.join("TASKS.md")).unwrap();
        std::fs::write(ws.join("TASKS.md"), tasks.replace("- [ ] **P2**", "- [x] **P2**")).unwrap();
        let moved = render_task_nudge(&ws, Some("res-main")).unwrap();
        assert!(moved.contains("下一步 **P3**"), "{moved}");

        // A research task with no attributed plan is told to create one.
        set("res-bare", Some(TaskType::Research), None, None, ProfileSetter::Boss).unwrap();
        let bare = render_task_nudge(&ws, Some("res-bare")).unwrap();
        assert!(bare.contains("kind=research"), "{bare}");

        // Dev, unprofiled and sub-task sessions get no nudge.
        assert!(render_task_nudge(&ws, Some("dev-main")).is_none());
        assert!(render_task_nudge(&ws, Some("nobody")).is_none());
        assert!(render_task_nudge(&ws, None).is_none());
        let graph = crate::task_model::TaskGraph::new(
            Vec::<Vec<String>>::new(),
            vec![("res-sub".to_string(), "res-main".to_string())],
        );
        assert!(task_nudge_for(&graph, &ws, "res-sub", "zh").is_none());
        assert!(task_nudge_for(&graph, &ws, "res-main", "zh").is_some());

        // The task-type ablation's no-block arm gets no nudge either.
        let fleet_dir = crate::session::get_fleet_dir().unwrap();
        let list = fleet_dir.join(crate::task_workflow_guidance::FLOW_BLOCK_OFF_FILE);
        std::fs::create_dir_all(list.parent().unwrap()).unwrap();
        std::fs::write(&list, format!("{}\n", ws.display())).unwrap();
        assert!(render_task_nudge(&ws, Some("res-main")).is_none());
    }

    #[test]
    fn cap_lead_cuts_on_a_char_boundary_and_says_so() {
        let long = "研".repeat(LEAD_CAP_BYTES);
        let out = cap_lead(&long);
        assert!(out.ends_with("truncated at 5 KB)"), "{out}");
        assert!(out.len() <= LEAD_CAP_BYTES + 64);
        assert_eq!(cap_lead("short"), "short");
    }

    #[test]
    fn render_active_plans_reminder_none_when_no_tasks_file() {
        let tmp = tempfile::tempdir().unwrap();
        // No TASKS.md anywhere → nothing to inject.
        assert!(render_active_plans_reminder(tmp.path(), None).is_none());
    }

    #[test]
    fn render_active_plans_reminder_wraps_active_plan() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("TASKS.md"),
            "# TASKS\n\n\
<!-- fleet:prd:begin id=\"demo\" v=\"2\" -->\n\n\
**Plan:** Demo work\n\n\
- [ ] **P1** — first task\n\n\
<!-- fleet:prd:end id=\"demo\" -->\n",
        )
        .unwrap();
        let out = render_active_plans_reminder(tmp.path(), None).expect("active plan → Some");
        // Same envelope the `fleet prd-context` hook emits, so codex sees an
        // identical block to Claude.
        assert!(out.starts_with("<system-reminder>"));
        assert!(out.trim_end().ends_with("</system-reminder>"));
        assert!(out.contains("1 active plan"));
        assert!(out.contains("## Plan: demo"));
        assert!(out.contains("**P1** — first task"));
        assert!(out.contains("Sources scanned:"));
    }

    /// Write `n` active plans, each with a body of `filler_lines` note lines,
    /// and render the reminder an unattributed session would get.
    fn reminder_for_plans(n: usize, filler_lines: usize) -> String {
        let tmp = tempfile::tempdir().unwrap();
        let mut md = String::from("# TASKS\n\n");
        for i in 0..n {
            md.push_str(&format!(
                "<!-- fleet:prd:begin id=\"plan-{i}\" v=\"2\" -->\n\n\
                 **Plan:** 计划 {i}\n\n- [ ] **P1** — 第一个任务\n"
            ));
            for j in 0..filler_lines {
                md.push_str(&format!(
                    "  - 备注 {j}:一条足够长的验收说明,用来把这个块撑大\n"
                ));
            }
            md.push_str(&format!("\n<!-- fleet:prd:end id=\"plan-{i}\" -->\n\n"));
        }
        std::fs::write(tmp.path().join("TASKS.md"), md).unwrap();
        render_active_plans_reminder(tmp.path(), None).expect("active plans → Some")
    }

    /// Two lines per plan is cheap at three plans and 24 KB at seventy — past
    /// Claude Code's inline ceiling, where the whole reminder is replaced by a
    /// `<persisted-output>` pointer. Only the first few are listed.
    #[test]
    fn unattributed_listing_is_capped_and_says_how_many_it_hid() {
        let out = reminder_for_plans(UNATTRIBUTED_PLAN_CAP + 5, 0);
        assert!(
            out.contains(&format!("## Plan: plan-{}", UNATTRIBUTED_PLAN_CAP - 1)),
            "the last plan inside the cap must be listed"
        );
        assert!(
            !out.contains(&format!("## Plan: plan-{UNATTRIBUTED_PLAN_CAP}")),
            "plans past the cap must not be listed:\n{out}"
        );
        assert!(
            out.contains("and 5 more active plans not expanded here"),
            "the hidden count must be stated:\n{out}"
        );
        // The count in the header still describes the whole workspace.
        assert!(out.contains(&format!("holds {} active plans", UNATTRIBUTED_PLAN_CAP + 5)));
    }

    #[test]
    fn focused_plans_sort_ahead_of_untouched_ones() {
        let block = |id: &str| SourcedBlock {
            id: Some(id.to_string()),
            body: format!("**Plan:** {id}\n- [ ] **P1** — 任务\n"),
            source: PathBuf::from("/ws/TASKS.md"),
            kind: PlanKind::Exec,
            parent: None,
            mtime: SystemTime::UNIX_EPOCH,
        };
        let blocks = vec![block("a"), block("b"), block("c"), block("d")];
        let focus = HashMap::from([("c".to_string(), 200u64), ("a".to_string(), 100u64)]);

        let ids: Vec<String> = order_by_focus(blocks, &focus)
            .into_iter()
            .filter_map(|b| b.id)
            .collect();
        // c (newest focus), a (older focus), then b and d in file order.
        assert_eq!(ids, ["c", "a", "b", "d"]);
    }

    #[test]
    fn a_short_list_is_untouched_by_the_cap() {
        let out = reminder_for_plans(3, 0);
        for i in 0..3 {
            assert!(out.contains(&format!("## Plan: plan-{i}")));
        }
        assert!(!out.contains("not expanded here"));
    }

    /// The count cap alone does not bound the size — a focused plan is rendered
    /// whole, checklist and per-task notes included, so one plan can exceed the
    /// ceiling by itself. `cap_body` is the backstop for that.
    #[test]
    fn oversized_body_is_cut_at_a_plan_boundary() {
        let section = |i: usize| format!("## Plan: plan-{i}\n{}", "note line 备注\n".repeat(200));
        let body = (0..8).map(section).collect::<Vec<_>>().join("\n\n");
        assert!(body.len() > BODY_CAP_BYTES, "fixture must exceed the cap");

        let out = cap_body(&body);
        assert!(
            out.len() < 16 * 1024,
            "must stay under Claude Code's inline ceiling, got {} bytes",
            out.len()
        );
        assert!(
            out.contains("omitted to keep this reminder under 12 KB"),
            "the omission must be stated:\n{}",
            &out[..out.len().min(400)]
        );
        // What survives are whole sections, not a section cut mid-line.
        assert!(out.contains("## Plan: plan-0"));
        assert!(!out.contains("…(truncated)"));
    }

    #[test]
    fn a_short_body_is_untouched_by_the_byte_cap() {
        let body = "## Plan: plan-0\n- [ ] **P1** — 任务";
        assert_eq!(cap_body(body), body);
    }

    #[test]
    fn cap_body_cuts_a_single_huge_section_on_a_char_boundary() {
        // One section with no `\n\n## ` boundary to cut at — CJK, so a naive
        // byte truncation would split a character and panic.
        let body = format!("## Plan: solo\n{}", "备注一二三四五".repeat(4000));
        let out = cap_body(&body);
        assert!(out.len() <= BODY_CAP_BYTES + 32);
        assert!(out.ends_with("…(truncated)"));
    }

    #[test]
    fn render_active_plans_reminder_none_for_clean_file_without_plan() {
        let tmp = tempfile::tempdir().unwrap();
        // A TASKS.md with no sentinel block and no structural problem → no-op.
        std::fs::write(
            tmp.path().join("TASKS.md"),
            "# TASKS\n\njust notes, no plan\n",
        )
        .unwrap();
        assert!(render_active_plans_reminder(tmp.path(), None).is_none());
    }

    #[test]
    fn collect_task_sources_main_only_when_no_worktrees() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path();
        std::fs::write(main.join("TASKS.md"), "main body").unwrap();
        let sources = collect_task_sources(main, Some(main));
        assert_eq!(sources, vec![main.join("TASKS.md")]);
    }

    #[test]
    fn collect_task_sources_includes_all_worktrees_sorted() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path();
        std::fs::write(main.join("TASKS.md"), "main body").unwrap();
        let wt_dir = main.join(".worktrees");
        std::fs::create_dir_all(wt_dir.join("beta")).unwrap();
        std::fs::create_dir_all(wt_dir.join("alpha")).unwrap();
        std::fs::create_dir_all(wt_dir.join("gamma")).unwrap();
        std::fs::write(wt_dir.join("alpha").join("TASKS.md"), "a").unwrap();
        std::fs::write(wt_dir.join("beta").join("TASKS.md"), "b").unwrap();
        let sources = collect_task_sources(main, Some(main));
        assert_eq!(
            sources,
            vec![
                main.join("TASKS.md"),
                wt_dir.join("alpha").join("TASKS.md"),
                wt_dir.join("beta").join("TASKS.md"),
            ]
        );
    }

    #[test]
    fn collect_task_sources_falls_back_to_cwd_outside_git() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("TASKS.md"), "lone").unwrap();
        let sources = collect_task_sources(tmp.path(), None);
        assert_eq!(sources, vec![tmp.path().join("TASKS.md")]);
    }

    #[test]
    fn discover_main_root_for_plain_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(main.join(".git")).unwrap();
        std::fs::create_dir_all(main.join("sub")).unwrap();
        assert_eq!(
            discover_main_checkout_root(&main.join("sub")),
            Some(main.clone())
        );
        assert_eq!(discover_main_checkout_root(&main), Some(main));
    }

    #[test]
    fn discover_main_root_from_worktree_follows_pointer() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().canonicalize().unwrap();
        let main_gitdir = main.join(".git");
        std::fs::create_dir_all(&main_gitdir).unwrap();
        let wt_path = main.join(".worktrees").join("feat");
        std::fs::create_dir_all(&wt_path).unwrap();
        let wt_gitdir = main_gitdir.join("worktrees").join("feat");
        std::fs::create_dir_all(&wt_gitdir).unwrap();
        std::fs::write(
            wt_path.join(".git"),
            format!("gitdir: {}", wt_gitdir.display()),
        )
        .unwrap();
        std::fs::write(wt_gitdir.join("commondir"), "../..").unwrap();
        let resolved = discover_main_checkout_root(&wt_path);
        assert_eq!(resolved, Some(main));
    }

    #[test]
    fn discover_main_root_none_when_not_in_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let result = discover_main_checkout_root(tmp.path());
        assert!(result.is_none() || result.is_some());
    }

    #[test]
    fn load_sourced_blocks_reads_and_distills() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("TASKS.md");
        std::fs::write(
            &path,
            "<!-- fleet:prd:begin id=\"x\" -->\n\
- [ ] **P1** — pending\n\
<!-- fleet:prd:end id=\"x\" -->\n\
<!-- fleet:prd:begin id=\"done\" -->\n\
- [x] **P1** — all done\n\
<!-- fleet:prd:end id=\"done\" -->\n",
        )
        .unwrap();
        let out = load_sourced_blocks(&[path.clone()]);
        assert_eq!(out.len(), 1, "completed plan dropped, active kept");
        assert_eq!(out[0].id.as_deref(), Some("x"));
        assert_eq!(out[0].source, path);
    }

    #[test]
    fn parse_sentinel_handles_id_and_legacy() {
        assert_eq!(
            parse_sentinel_line("<!-- fleet:prd:begin -->", "begin"),
            Some(None)
        );
        assert_eq!(
            parse_sentinel_line("<!-- fleet:prd:begin id=\"foo\" -->", "begin"),
            Some(Some("foo".to_string()))
        );
        assert_eq!(
            parse_sentinel_line("<!-- fleet:prd:end id=\"foo\" -->", "end"),
            Some(Some("foo".to_string()))
        );
        assert_eq!(parse_sentinel_line("<!-- fleet:prd:end -->", "begin"), None);
        assert_eq!(
            parse_sentinel_line("<!-- fleet:prd:begin id=\"\" -->", "begin"),
            None
        );
        assert_eq!(parse_sentinel_line("# TASKS", "begin"), None);
    }

    #[test]
    fn parse_sentinel_reads_version_attr() {
        // v1: no `v` attr → version 1.
        let v1 = parse_sentinel("<!-- fleet:prd:begin id=\"x\" -->", "begin").unwrap();
        assert_eq!(v1.id.as_deref(), Some("x"));
        assert_eq!(v1.version, 1);
        // v2: `v="2"` in either order.
        let v2 = parse_sentinel("<!-- fleet:prd:begin id=\"x\" v=\"2\" -->", "begin").unwrap();
        assert_eq!(v2.id.as_deref(), Some("x"));
        assert_eq!(v2.version, 2);
        let v2b = parse_sentinel("<!-- fleet:prd:begin v=\"2\" id=\"x\" -->", "begin").unwrap();
        assert_eq!(v2b.id.as_deref(), Some("x"));
        assert_eq!(v2b.version, 2);
        // anonymous legacy
        let anon = parse_sentinel("<!-- fleet:prd:begin -->", "begin").unwrap();
        assert_eq!(anon.id, None);
        assert_eq!(anon.version, 1);
        // unknown attrs tolerated (forward-compat)
        let fut = parse_sentinel(
            "<!-- fleet:prd:begin id=\"x\" v=\"2\" foo=\"bar\" -->",
            "begin",
        )
        .unwrap();
        assert_eq!(fut.version, 2);
        // malformed → None
        assert!(parse_sentinel("<!-- fleet:prd:begin id=\"x -->", "begin").is_none());
        assert!(parse_sentinel("<!-- fleet:prd:begin garbage -->", "begin").is_none());
    }

    #[test]
    fn extract_records_block_version() {
        let body = "<!-- fleet:prd:begin id=\"a\" -->\n- [ ] P1\n<!-- fleet:prd:end id=\"a\" -->\n\
<!-- fleet:prd:begin id=\"b\" v=\"2\" -->\n- [ ] P1\n<!-- fleet:prd:end id=\"b\" -->\n";
        let blocks = extract_prd_blocks(body);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].version, 1);
        assert_eq!(blocks[1].version, 2);
    }

    #[test]
    fn migrate_adds_version_to_v1_id_blocks() {
        let v1 = "# TASKS\n\n<!-- fleet:prd:begin id=\"auth\" -->\n\
**Plan:** x\n- [ ] **P1** — a\n<!-- fleet:prd:end id=\"auth\" -->\n";
        let migrated = migrate_v1_to_v2(v1);
        assert!(migrated.contains("<!-- fleet:prd:begin id=\"auth\" v=\"2\" -->"));
        // end sentinel untouched, body untouched
        assert!(migrated.contains("<!-- fleet:prd:end id=\"auth\" -->"));
        assert!(migrated.contains("- [ ] **P1** — a"));
        // idempotent
        assert_eq!(migrate_v1_to_v2(&migrated), migrated);
    }

    #[test]
    fn migrate_leaves_anonymous_and_v2_untouched() {
        let anon = "<!-- fleet:prd:begin -->\n- [ ] P1\n<!-- fleet:prd:end -->\n";
        assert_eq!(
            migrate_v1_to_v2(anon),
            anon,
            "anonymous legacy block left as-is"
        );
        let v2 = "<!-- fleet:prd:begin id=\"x\" v=\"2\" -->\n- [ ] P1\n<!-- fleet:prd:end id=\"x\" -->\n";
        assert_eq!(migrate_v1_to_v2(v2), v2, "already-v2 block unchanged");
    }

    #[test]
    fn migrate_preserves_indentation_and_no_trailing_newline() {
        let v1 = "  <!-- fleet:prd:begin id=\"x\" -->\n- [ ] P1\n  <!-- fleet:prd:end id=\"x\" -->";
        let migrated = migrate_v1_to_v2(v1);
        assert!(migrated.contains("  <!-- fleet:prd:begin id=\"x\" v=\"2\" -->"));
        assert!(
            !migrated.ends_with('\n'),
            "no trailing newline added when source had none"
        );
    }

    // ── Mutation helpers ────────────────────────────────────────────────────

    const TWO_PLAN: &str = "<!-- fleet:prd:begin id=\"a\" v=\"2\" -->\n\
**Plan:** Alpha\n\
- [ ] **P1** — first\n\
- [ ] **P2** — second\n\
<!-- fleet:prd:end id=\"a\" -->\n\
<!-- fleet:prd:begin id=\"b\" v=\"2\" -->\n\
**Plan:** Beta\n\
- [ ] **P1** — beta first\n\
<!-- fleet:prd:end id=\"b\" -->\n";

    #[test]
    fn set_checkbox_ticks_only_matching_plan_and_task() {
        let out = set_checkbox(TWO_PLAN, "a", "P1", true).unwrap();
        assert!(out.contains("- [x] **P1** — first"));
        // P2 in same plan untouched; plan b's P1 untouched.
        assert!(out.contains("- [ ] **P2** — second"));
        assert!(out.contains("- [ ] **P1** — beta first"));
    }

    #[test]
    fn set_checkbox_unchecks() {
        let checked = set_checkbox(TWO_PLAN, "a", "P1", true).unwrap();
        let back = set_checkbox(&checked, "a", "P1", false).unwrap();
        assert_eq!(back, TWO_PLAN);
    }

    #[test]
    fn set_checkbox_errors_on_missing_plan_or_task() {
        assert!(set_checkbox(TWO_PLAN, "nope", "P1", true).is_err());
        assert!(set_checkbox(TWO_PLAN, "a", "P9", true).is_err());
    }

    #[test]
    fn add_task_appends_before_end() {
        let out = add_task(TWO_PLAN, "b", "P2", "beta second").unwrap();
        assert!(out.contains("- [ ] **P2** — beta second"));
        // inserted inside plan b, before its end sentinel
        let beta_idx = out.find("beta second").unwrap();
        let end_idx = out.find("<!-- fleet:prd:end id=\"b\" -->").unwrap();
        assert!(beta_idx < end_idx);
        assert!(add_task(TWO_PLAN, "missing", "P1", "x").is_err());
    }

    #[test]
    fn create_plan_appends_v2_block_and_rejects_dupes() {
        let out = create_plan(TWO_PLAN, "c", "Gamma", None, PlanKind::Exec).unwrap();
        assert!(out.contains("<!-- fleet:prd:begin id=\"c\" v=\"2\" -->"));
        assert!(out.contains("**Plan:** Gamma"));
        assert!(create_plan(&out, "c", "again", None, PlanKind::Exec).is_err());
        // create into empty content seeds a header
        let fresh = create_plan("", "x", "X", None, PlanKind::Exec).unwrap();
        assert!(fresh.starts_with("# TASKS"));
        assert!(fresh.contains("id=\"x\" v=\"2\""));
    }

    #[test]
    fn create_plan_with_parent_writes_parent_attr_and_is_parseable() {
        let out = create_plan("", "child", "Child", Some("root"), PlanKind::Exec).unwrap();
        assert!(
            out.contains("id=\"child\" v=\"2\" parent=\"root\" -->"),
            "parent attribute must land on the begin sentinel: {out}"
        );
        // round-trips back out through the parser
        assert_eq!(plan_parent(&out, "child").as_deref(), Some("root"));
        // blank parent degrades to a top-level plan (no attr written)
        let blank = create_plan("", "x", "X", Some("   "), PlanKind::Exec).unwrap();
        assert!(!blank.contains("parent="));
        assert_eq!(plan_parent(&blank, "x"), None);
    }

    #[test]
    fn parse_sentinel_reads_parent_slot_any_order() {
        // parent alongside id+v, order-independent, empty parent ignored
        let a = parse_sentinel(
            "<!-- fleet:prd:begin id=\"c\" v=\"2\" parent=\"p\" -->",
            "begin",
        )
        .unwrap();
        assert_eq!(a.parent.as_deref(), Some("p"));
        let b = parse_sentinel(
            "<!-- fleet:prd:begin parent=\"p\" id=\"c\" v=\"2\" -->",
            "begin",
        )
        .unwrap();
        assert_eq!(b.parent.as_deref(), Some("p"));
        let none = parse_sentinel("<!-- fleet:prd:begin id=\"c\" v=\"2\" -->", "begin").unwrap();
        assert_eq!(none.parent, None);
        let empty =
            parse_sentinel("<!-- fleet:prd:begin id=\"c\" parent=\"\" -->", "begin").unwrap();
        assert_eq!(empty.parent, None, "empty parent slot is treated as absent");
    }

    /// Build a parented SourcedBlock for backtrack-walk tests.
    fn sbp(id: &str, body: &str, parent: Option<&str>) -> SourcedBlock {
        SourcedBlock {
            id: Some(id.to_string()),
            body: body.to_string(),
            source: PathBuf::from("/r/TASKS.md"),
            mtime: UNIX_EPOCH,
            parent: parent.map(|s| s.to_string()),
            kind: PlanKind::Exec,
        }
    }

    fn by_id_map<'a>(blocks: &'a [SourcedBlock]) -> HashMap<&'a str, &'a SourcedBlock> {
        blocks
            .iter()
            .filter_map(|b| b.id.as_deref().map(|id| (id, b)))
            .collect()
    }

    // ── Plan kind: explore vs exec (P4) ───────────────────────────────────────

    /// `kind="explore"` round-trips through the sentinel, and `exec` writes no
    /// attribute at all so existing files stay byte-identical.
    #[test]
    fn plan_kind_round_trips_and_exec_writes_no_attribute() {
        let explore = create_plan("", "look", "Look into it", None, PlanKind::Explore).unwrap();
        assert!(
            explore.contains("id=\"look\" v=\"2\" kind=\"explore\""),
            "{explore}"
        );
        let blocks = extract_prd_blocks(&explore);
        assert_eq!(blocks[0].kind, PlanKind::Explore);

        let exec = create_plan("", "build", "Build it", None, PlanKind::Exec).unwrap();
        assert!(
            exec.contains("id=\"build\" v=\"2\" -->"),
            "no kind attr: {exec}"
        );
        assert!(
            !exec.contains("kind="),
            "exec is the implied default: {exec}"
        );
        assert_eq!(extract_prd_blocks(&exec)[0].kind, PlanKind::Exec);
    }

    /// Both attributes coexist, in either order, and an unknown kind degrades to
    /// `Exec` rather than silently turning a plan into an exploration.
    #[test]
    fn plan_kind_coexists_with_parent_and_unknown_values_are_exec() {
        let out = create_plan("", "kid", "Kid", Some("par"), PlanKind::Explore).unwrap();
        assert!(out.contains("parent=\"par\" kind=\"explore\""), "{out}");
        let b = extract_prd_blocks(&out);
        assert_eq!(b[0].parent.as_deref(), Some("par"));
        assert_eq!(b[0].kind, PlanKind::Explore);

        let reordered = parse_sentinel(
            "<!-- fleet:prd:begin id=\"z\" kind=\"explore\" v=\"2\" parent=\"p\" -->",
            "begin",
        )
        .unwrap();
        assert_eq!(reordered.kind, PlanKind::Explore);

        let weird =
            parse_sentinel("<!-- fleet:prd:begin id=\"z\" kind=\"design\" -->", "begin").unwrap();
        assert_eq!(weird.kind, PlanKind::Exec, "unknown kind ⇒ exec");
        let absent = parse_sentinel("<!-- fleet:prd:begin id=\"z\" -->", "begin").unwrap();
        assert_eq!(absent.kind, PlanKind::Exec);
    }

    /// A focused explore plan carries its contract into the injection: the
    /// deliverable is exec child plans, not code edits. Without this the
    /// distinction would be a sentinel attribute nothing ever acts on.
    #[test]
    fn explore_plan_injection_states_the_child_plan_contract() {
        let blocks = [SourcedBlock {
            id: Some("look".to_string()),
            body: "**Plan:** Investigate\n\n- [ ] **P1** — 读源码\n".to_string(),
            source: PathBuf::from("/r/TASKS.md"),
            mtime: UNIX_EPOCH,
            parent: None,
            kind: PlanKind::Explore,
        }];
        let (out, cursor, _) = render_plans_body(&blocks, Some("look"), None);
        assert!(cursor);
        assert!(out.contains("[explore]"), "kind is visible: {out}");
        assert!(
            out.contains("交付物是**若干个 exec 子 plan**"),
            "states the deliverable: {out}"
        );
        assert!(
            out.contains("--parent look"),
            "tells it how to spawn the children: {out}"
        );
    }

    /// The flat listing also marks explore plans, so a session with no focus can
    /// tell the two apart when picking work up.
    #[test]
    fn flat_listing_marks_explore_plans() {
        let mut b = sbp("look", "**Plan:** L\n\n- [ ] **P1** — x\n", None);
        b.kind = PlanKind::Explore;
        let blocks = [b, sbp("build", "**Plan:** B\n\n- [ ] **P1** — y\n", None)];
        let (out, _, _) = render_plans_body(&blocks, None, None);
        assert!(out.contains("## Plan: look [explore] — L"), "{out}");
        assert!(out.contains("## Plan: build — B"), "exec unmarked: {out}");
        assert!(
            !out.contains("build [explore]"),
            "exec must not be marked: {out}"
        );
    }

    // ── Plan kind: research, stop and replan ──────────────────────────────────

    const RESEARCH: &str = "\
<!-- fleet:prd:begin id=\"other\" v=\"2\" -->

**Plan:** Other

- [ ] **P1** — untouched


<!-- fleet:prd:end id=\"other\" -->

<!-- fleet:prd:begin id=\"r\" v=\"2\" kind=\"research\" -->

**Plan:** Study it

- [x] **P1** — survey
  - note: kept with P1
- [ ] **P2** — compare A and B
  - note: goes with P2
- [ ] **P3** — write up

<!-- fleet:prd:end id=\"r\" -->
";

    fn exec_twin() -> String {
        RESEARCH.replace(" kind=\"research\"", "")
    }

    #[test]
    fn research_kind_round_trips_and_is_tagged() {
        let out = create_plan("", "r", "R", None, PlanKind::Research).unwrap();
        assert!(out.contains("v=\"2\" kind=\"research\""), "{out}");
        assert_eq!(extract_prd_blocks(&out)[0].kind, PlanKind::Research);
        assert_eq!(PlanKind::from_attr(Some("research")), PlanKind::Research);
        assert_eq!(PlanKind::Research.heading_tag(), " [research]");
        assert_eq!(PlanKind::Exec.heading_tag(), "");

        let mut b = sbp("r", "**Plan:** R\n\n- [ ] **P1** — x\n", None);
        b.kind = PlanKind::Research;
        let (flat, _, _) = render_plans_body(std::slice::from_ref(&b), None, None);
        assert!(flat.contains("## Plan: r [research] — R"), "{flat}");
        let (focused, cursor, _) = render_plans_body(&[b], Some("r"), None);
        assert!(cursor);
        assert!(focused.contains("research plan"), "{focused}");
        assert!(focused.contains("wiki"), "names the report deliverable: {focused}");
        assert!(focused.contains("action=replan plan_id=r"), "{focused}");
        assert!(focused.contains("action=stop plan_id=r"), "{focused}");
    }

    #[test]
    fn stop_closes_a_research_plan_everywhere() {
        let out = record_stop(RESEARCH, "r", "  问题已答:\n A 胜出 ").unwrap();
        assert!(out.contains("> 停止：问题已答: A 胜出\n"), "{out}");
        let b = plan_block(&out, "r").unwrap();
        assert!(!has_open_work(&b.body, b.kind));
        assert_eq!(effective_stop_reason(&b.body, b.kind).as_deref(), Some("问题已答: A 胜出"));
        // Boxes are not ticked behind the agent's back.
        assert!(out.contains("- [ ] **P2** — compare A and B"));
        // The other plan is byte-identical.
        assert_eq!(plan_body(&out, "other"), plan_body(RESEARCH, "other"));

        // A second stop replaces the first rather than stacking.
        let again = record_stop(&out, "r", "预算用完").unwrap();
        assert_eq!(again.matches("> 停止：").count(), 1, "{again}");
        assert!(again.contains("> 停止：预算用完"));
        let body = plan_body(&again, "r").unwrap();
        assert!(!body.contains("\n\n\n"), "no blank-line gap left: {body}");
    }

    #[test]
    fn stop_is_refused_without_reason_or_outside_research() {
        assert!(record_stop(RESEARCH, "r", "   ").is_err());
        let err = record_stop(&exec_twin(), "r", "done enough").unwrap_err();
        assert!(err.contains("only research plans"), "{err}");
        assert!(record_stop(RESEARCH, "missing", "x").is_err());
    }

    /// A stop marker hand-pasted into an exec plan is inert.
    #[test]
    fn stop_marker_does_not_close_exec_or_explore_plans() {
        let body = "- [ ] **P1** — x\n\n> 停止：nope\n";
        assert!(has_open_work(body, PlanKind::Exec));
        assert!(has_open_work(body, PlanKind::Explore));
        assert!(!has_open_work(body, PlanKind::Research));
        assert_eq!(effective_stop_reason(body, PlanKind::Exec), None);
    }

    #[test]
    fn stopped_research_child_backtracks_to_parent() {
        let mut par = sbp("par", "- [ ] **P2** — parent tail\n", None);
        par.kind = PlanKind::Exec;
        let mut kid = sbp("kid", "- [ ] **P1** — open\n\n> 停止：饱和\n", Some("par"));
        kid.kind = PlanKind::Research;
        let t = next_plan_in_tree(&[par, kid], "kid").expect("stopped child ⇒ climb");
        assert_eq!(t.plan_id, "par");
    }

    #[test]
    fn replan_keeps_ticked_tasks_and_replaces_pending_ones() {
        let tasks = vec![
            "deep-dive A".to_string(),
            "**P9** — benchmark B".to_string(),
        ];
        let out = replan(RESEARCH, "r", &tasks, "survey showed C is irrelevant").unwrap();
        let body = plan_body(&out, "r").unwrap();
        assert!(
            body.contains("- [x] **P1** — survey\n  - note: kept with P1\n- [ ] **P2** — deep-dive A\n- [ ] **P3** — benchmark B\n"),
            "{body}"
        );
        assert!(!body.contains("compare A and B"), "{body}");
        assert!(!body.contains("goes with P2"), "pending notes go with their task: {body}");
        assert!(!body.contains("write up"), "{body}");
        assert!(body.contains("> 重拆：survey showed C is irrelevant"), "{body}");
        assert_eq!(plan_body(&out, "other"), plan_body(RESEARCH, "other"));
        // Replan is open to every kind.
        assert!(replan(&exec_twin(), "r", &tasks, "why").is_ok());
    }

    #[test]
    fn replan_refuses_without_reason_or_tasks() {
        let tasks = vec!["x".to_string()];
        let err = replan(RESEARCH, "r", &tasks, "  ").unwrap_err();
        assert!(err.contains("reason"), "{err}");
        assert!(replan(RESEARCH, "r", &[], "why").is_err());
        assert!(replan(RESEARCH, "r", &["  ".to_string()], "why").is_err());
        assert!(replan(RESEARCH, "missing", &tasks, "why").is_err());
    }

    #[test]
    fn replan_reopens_a_stopped_plan_and_appends_when_nothing_is_pending() {
        let stopped = record_stop(RESEARCH, "r", "饱和").unwrap();
        let out = replan(&stopped, "r", &["new angle".to_string()], "老板追问").unwrap();
        let b = plan_block(&out, "r").unwrap();
        assert!(stop_reason(&b.body).is_none(), "{}", b.body);
        assert!(has_open_work(&b.body, b.kind));

        let all_done = "<!-- fleet:prd:begin id=\"d\" v=\"2\" -->\n\n**Plan:** D\n\n- [x] **P1** — a\n- [x] **P2** — b\n\n<!-- fleet:prd:end id=\"d\" -->\n";
        let out = replan(all_done, "d", &["c".to_string()], "more").unwrap();
        assert!(out.contains("- [x] **P2** — b\n- [ ] **P3** — c\n"), "{out}");
    }

    // ── Cursor-neighborhood rendering (P1) ────────────────────────────────────

    /// Two plans with per-task notes; focus on one. Only the focused plan is
    /// expanded — whole, notes included — while the other collapses to a single
    /// tally line. This is the anti-drift property: the injection offers exactly
    /// one next task, so there is no cheaper-looking alternative to pick.
    #[test]
    fn cursor_mode_expands_only_focused_plan_including_notes() {
        let blocks = [
            sbp(
                "mine",
                "**Plan:** My work\n\n- [x] **P1** — done bit\n- [ ] **P2** — the real task\n  - 备注:这条 note 必须进上下文\n",
                None,
            ),
            sbp(
                "theirs",
                "**Plan:** Other work\n\n- [ ] **P1** — tempting short task\n",
                None,
            ),
        ];
        let (out, cursor, active) = render_plans_body(&blocks, Some("mine"), None);
        assert!(cursor, "focus on an active plan ⇒ cursor mode");
        assert_eq!(active.len(), 2, "both plans are still active");

        assert!(
            out.contains("你当前归属的 plan: mine"),
            "focused plan headed: {out}"
        );
        assert!(out.contains("**P2** — the real task"));
        assert!(
            out.contains("备注:这条 note 必须进上下文"),
            "per-task notes must survive into the injection: {out}"
        );
        // The competing plan's task text must NOT be in context — only its id,
        // in the collapsed tally.
        assert!(
            !out.contains("tempting short task"),
            "unfocused plan's task text must not appear: {out}"
        );
        assert!(out.contains("另有 1 个 active plan"));
        assert!(
            out.contains("theirs"),
            "collapsed line still names the id: {out}"
        );
    }

    /// A focused child renders its path to the root, including an ancestor that
    /// is already complete (the rung still places the agent in the tree). The
    /// ancestor contributes one line, not its checklist.
    #[test]
    fn cursor_mode_renders_ancestor_path_including_completed_rungs() {
        let blocks = [
            sbp(
                "root",
                "**Plan:** Root goal\n\n- [ ] **P9** — root tail\n",
                None,
            ),
            sbp(
                "mid",
                "**Plan:** Middle\n\n- [x] **P1** — mid done\n",
                Some("root"),
            ),
            sbp(
                "leaf",
                "**Plan:** Leaf\n\n- [ ] **P1** — leaf task\n",
                Some("mid"),
            ),
        ];
        let (out, cursor, _) = render_plans_body(&blocks, Some("leaf"), None);
        assert!(cursor);
        assert!(out.contains("你在计划树里的位置"), "path header: {out}");
        assert!(
            out.contains("父 `mid` — Middle (1/1)"),
            "completed rung shown: {out}"
        );
        assert!(
            out.contains("父 `root` — Root goal (0/1)"),
            "root rung shown: {out}"
        );
        assert!(out.contains("**P1** — leaf task"), "focused body expanded");
        assert!(
            !out.contains("root tail"),
            "ancestor's checklist must stay collapsed to one line: {out}"
        );
    }

    /// No focus record ⇒ the flat panorama, unchanged. A fresh session must
    /// still be able to see every plan to pick work up.
    #[test]
    fn no_focus_falls_back_to_flat_listing() {
        let blocks = [
            sbp("a", "**Plan:** A\n\n- [ ] **P1** — a1\n", None),
            sbp("b", "**Plan:** B\n\n- [ ] **P1** — b1\n", None),
        ];
        let (out, cursor, _) = render_plans_body(&blocks, None, None);
        assert!(!cursor, "no focus ⇒ flat mode");
        assert!(out.contains("## Plan: a"));
        assert!(out.contains("## Plan: b"));
        assert!(!out.contains("你当前归属的 plan"));
    }

    /// A stale cursor — pointing at another workspace's plan, or at one that is
    /// already complete — must not blank the panorama out; it falls back to the
    /// flat listing. (For the completed-plan case `backtrack_backstop` supplies
    /// the "climb to the parent" directive separately.)
    #[test]
    fn stale_or_completed_focus_falls_back_to_flat_listing() {
        let blocks = [
            sbp("a", "**Plan:** A\n\n- [ ] **P1** — a1\n", None),
            sbp("done", "**Plan:** Done\n\n- [x] **P1** — d\n", None),
        ];
        // Focus naming a plan that isn't here at all.
        let (out, cursor, active) = render_plans_body(&blocks, Some("elsewhere"), None);
        assert!(!cursor, "unknown plan id ⇒ flat mode");
        assert!(out.contains("## Plan: a"));
        assert_eq!(active.len(), 1, "completed plan is not active");
        // Focus naming a plan that exists but is fully checked.
        let (out2, cursor2, _) = render_plans_body(&blocks, Some("done"), None);
        assert!(!cursor2, "completed focus ⇒ flat mode");
        assert!(out2.contains("## Plan: a"));
    }

    /// A parent cycle must not hang the walk, and the partial path is still
    /// rendered rather than swallowed.
    #[test]
    fn ancestor_chain_survives_a_parent_cycle() {
        let blocks = [
            sbp("x", "- [ ] **P1** — x\n", Some("y")),
            sbp("y", "- [ ] **P1** — y\n", Some("x")),
        ];
        let chain = ancestor_chain(&by_id_map(&blocks), "x");
        assert_eq!(chain.len(), 1, "walk stops at the cycle: {chain:?}");
        assert_eq!(chain[0].plan_id, "y");
    }

    #[test]
    fn backtrack_skips_completed_parent_to_pending_grandparent() {
        let blocks = [
            sbp("gp", "- [ ] **P2** — g\n- [x] **P1** — g0\n", None),
            sbp("par", "- [x] **P1** — p\n", Some("gp")),
            sbp("child", "- [x] **P1** — c\n", Some("par")),
        ];
        let t = next_plan_in_tree(&blocks, "child").unwrap();
        assert_eq!(t.plan_id, "gp");
        assert_eq!(t.next_task.as_deref(), Some("**P2** — g"));
    }

    #[test]
    fn backtrack_returns_immediate_parent_when_it_has_pending() {
        let blocks = [
            sbp("par", "- [x] **P1** — p1\n- [ ] **P3** — p3\n", None),
            sbp("child", "- [x] **P1** — c\n", Some("par")),
        ];
        let t = next_plan_in_tree(&blocks, "child").unwrap();
        assert_eq!(t.plan_id, "par");
        assert_eq!(t.next_task.as_deref(), Some("**P3** — p3"));
    }

    #[test]
    fn backtrack_none_when_no_parent_or_all_ancestors_complete() {
        // no parent at all
        let top = [sbp("solo", "- [x] **P1** — x\n", None)];
        assert_eq!(next_plan_in_tree(&top, "solo"), None);
        // parent chain fully complete
        let done = [
            sbp("par", "- [x] **P1** — p\n", None),
            sbp("child", "- [x] **P1** — c\n", Some("par")),
        ];
        assert_eq!(next_plan_in_tree(&done, "child"), None);
    }

    #[test]
    fn backtrack_none_on_cycle_and_missing_ancestor() {
        // a → b → a cycle, both complete so the walk keeps climbing and must
        // detect the loop instead of spinning forever.
        let cyc = [
            sbp("a", "- [x] **P1** — a\n", Some("b")),
            sbp("b", "- [x] **P1** — b\n", Some("a")),
        ];
        assert_eq!(next_plan_in_tree(&cyc, "a"), None);
        // parent id names a plan absent from the merged view
        let missing = [sbp("child", "- [x] **P1** — c\n", Some("ghost"))];
        assert_eq!(next_plan_in_tree(&missing, "child"), None);
    }

    /// A pending sibling sub-plan comes before the parent's own open boxes —
    /// the order the reviver and the finish button already used. The old
    /// ancestor-only climb sent the agent to `par`'s P3 and left `sib` to be
    /// picked up by a revived session later.
    #[test]
    fn backtrack_visits_a_pending_sibling_before_the_parent() {
        let blocks = [
            sbp("par", "- [x] **P1** — p1\n- [ ] **P3** — p3\n", None),
            sbp("child", "- [x] **P1** — c\n", Some("par")),
            sbp("sib", "- [ ] **P1** — s1\n", Some("par")),
        ];
        let t = next_plan_in_tree(&blocks, "child").unwrap();
        assert_eq!(t.plan_id, "sib");
        assert_eq!(t.next_task.as_deref(), Some("**P1** — s1"));
    }

    /// The parent's own boxes are all ticked but a child is still open: the
    /// tree is not finished. The old climb found no ancestor with an open box
    /// of its own and let the turn end.
    #[test]
    fn backtrack_finds_a_pending_child_under_a_ticked_parent() {
        let blocks = [
            sbp("par", "- [x] **P1** — p1\n", None),
            sbp("child", "- [x] **P1** — c\n", Some("par")),
            sbp("sib", "- [ ] **P1** — s1\n", Some("par")),
        ];
        assert_eq!(next_plan_in_tree(&blocks, "child").unwrap().plan_id, "sib");
        // Same for a finished plan whose own child is still open.
        assert_eq!(next_plan_in_tree(&blocks, "par").unwrap().plan_id, "sib");
    }

    /// A sibling another live session is on is not handed to the session that
    /// just finished, and while it is open the parent's own boxes wait too —
    /// the parent comes after all of its children.
    #[test]
    fn avoiding_a_claimed_sibling_leaves_no_target_and_holds_the_parent_back() {
        let blocks = [
            sbp("par", "- [ ] **P4** — parent tail\n", None),
            sbp("a", "- [x] **P1** — a\n", Some("par")),
            sbp("b", "- [ ] **P1** — b\n", Some("par")),
        ];
        assert_eq!(next_plan_in_tree_avoiding(&blocks, "a", &|id| id == "b"), None);
        // Unscoped, the order is unchanged.
        assert_eq!(next_plan_in_tree(&blocks, "a").unwrap().plan_id, "b");
    }

    /// A later unclaimed sibling is still reachable past a claimed one.
    #[test]
    fn avoiding_a_claimed_sibling_moves_on_to_the_next_unclaimed_one() {
        let blocks = [
            sbp("par", "- [ ] **P4** — parent tail\n", None),
            sbp("a", "- [x] **P1** — a\n", Some("par")),
            sbp("b", "- [ ] **P1** — b\n", Some("par")),
            sbp("c", "- [ ] **P1** — c\n", Some("par")),
        ];
        let t = next_plan_in_tree_avoiding(&blocks, "a", &|id| id == "b").unwrap();
        assert_eq!(t.plan_id, "c");
    }

    /// An ancestor another live session is on owns the rest of its subtree:
    /// the climb stops there instead of handing out its open work.
    #[test]
    fn avoiding_stops_the_climb_at_a_claimed_ancestor() {
        let blocks = [
            sbp("gp", "- [ ] **P2** — g\n", None),
            sbp("par", "- [ ] **P3** — p\n", Some("gp")),
            sbp("a", "- [x] **P1** — a\n", Some("par")),
        ];
        assert_eq!(next_plan_in_tree_avoiding(&blocks, "a", &|id| id == "par"), None);
        assert_eq!(next_plan_in_tree(&blocks, "a").unwrap().plan_id, "par");
    }

    #[test]
    fn plan_body_returns_named_block() {
        assert!(plan_body(TWO_PLAN, "a").unwrap().contains("Alpha"));
        assert_eq!(plan_body(TWO_PLAN, "zzz"), None);
    }

    #[test]
    fn distill_excludes_fully_completed_plan() {
        let body =
            "**Plan:** all done\n\n- [x] **P1** — first\n  - detail a\n- [x] **P2** — second\n";
        assert_eq!(distill_active_block(body), None);
    }

    #[test]
    fn distill_keeps_plan_with_pending_task() {
        let body =
            "**Plan:** mixed\n\n- [x] **P1** — done\n- [ ] **P2** — todo\n  - actionable detail\n";
        let out = distill_active_block(body).expect("active plan kept");
        assert!(out.contains("**Plan:** mixed"));
        assert!(out.contains("- [ ] **P2** — todo"));
        assert!(out.contains("actionable detail"));
    }

    /// Build a focus record without touching `~/.fleet`, so these tests neither
    /// pollute the developer's real records nor race the process-global
    /// FLEET_HOME that `session_launch`'s tests mutate.
    fn focus_rec(
        ws: &Path,
        plan_id: &str,
        task: Option<&str>,
    ) -> crate::task_progress::TaskProgressRecord {
        crate::task_progress::TaskProgressRecord {
            workspace_path: ws.to_string_lossy().into_owned(),
            plan_id: plan_id.to_string(),
            current_task: task.map(str::to_string),
            updated: 0,
            backtracked_from: None,
        }
    }

    #[test]
    fn summarize_workspace_counts_the_attributed_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path();
        std::fs::write(
            main.join("TASKS.md"),
            "<!-- fleet:prd:begin id=\"x\" -->\n\
- [x] **P1** — done\n\
- [ ] **P2** — todo\n\
- [ ] **P3** — todo\n\
<!-- fleet:prd:end id=\"x\" -->\n",
        )
        .unwrap();
        let s = summarize_with_focus(main, &focus_rec(main, "x", None)).expect("summary");
        assert_eq!(s.done, 1);
        assert_eq!(s.total, 3);
        // No task recorded on the side-channel → first pending task in the plan.
        assert_eq!(s.current_task.as_deref(), Some("**P2** — todo"));
    }

    /// With several active plans, the side-channel record — not mtime, not scan
    /// order — decides which one the card describes.
    #[test]
    fn summarize_session_focus_selects_the_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path();
        std::fs::create_dir_all(main.join(".git")).unwrap();
        std::fs::write(
            main.join("TASKS.md"),
            "<!-- fleet:prd:begin id=\"alpha\" v=\"2\" -->\n\
**Plan:** Alpha\n- [ ] **P1** — a\n<!-- fleet:prd:end id=\"alpha\" -->\n\
<!-- fleet:prd:begin id=\"beta\" v=\"2\" -->\n\
**Plan:** Beta\n- [ ] **P1** — b\n<!-- fleet:prd:end id=\"beta\" -->\n",
        )
        .unwrap();
        // Beta is second in scan order; the record still wins.
        let s = summarize_with_focus(main, &focus_rec(main, "beta", Some("**P1** — b"))).unwrap();
        assert_eq!(s.current_plan.as_deref(), Some("Beta"));
        assert_eq!(s.current_task.as_deref(), Some("**P1** — b"));
    }

    #[test]
    fn summarize_counts_only_the_focused_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path();
        std::fs::create_dir_all(main.join(".git")).unwrap();
        // alpha: 1 done / 2 total, beta: 0 done / 3 total. Aggregate = 1/5.
        std::fs::write(
            main.join("TASKS.md"),
            "<!-- fleet:prd:begin id=\"alpha\" v=\"2\" -->\n\
**Plan:** Alpha\n- [x] **P1** — a1\n- [ ] **P2** — a2\n<!-- fleet:prd:end id=\"alpha\" -->\n\
<!-- fleet:prd:begin id=\"beta\" v=\"2\" -->\n\
**Plan:** Beta\n- [ ] **P1** — b1\n- [ ] **P2** — b2\n- [ ] **P3** — b3\n<!-- fleet:prd:end id=\"beta\" -->\n",
        )
        .unwrap();
        // Focus this session on beta.
        let s = summarize_with_focus(main, &focus_rec(main, "beta", None)).unwrap();
        // Counts must reflect ONLY beta (0/3), not the 1/5 workspace aggregate.
        assert_eq!(s.current_plan.as_deref(), Some("Beta"));
        assert_eq!(s.done, 0, "done should count only the focused plan");
        assert_eq!(s.total, 3, "total should count only the focused plan");
    }

    /// No per-session attribution record → the card must render nothing rather
    /// than guessing at the most-recently-modified plan. Mirrors the detail
    /// Tasks tab, which already hides in this case.
    #[test]
    fn summarize_hides_when_session_unattributed() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path();
        std::fs::create_dir_all(main.join(".git")).unwrap();
        std::fs::write(
            main.join("TASKS.md"),
            "<!-- fleet:prd:begin id=\"alpha\" v=\"2\" -->\n\
**Plan:** Alpha\n- [ ] **P1** — a\n<!-- fleet:prd:end id=\"alpha\" -->\n\
<!-- fleet:prd:begin id=\"beta\" v=\"2\" -->\n\
**Plan:** Beta\n- [ ] **P1** — b\n<!-- fleet:prd:end id=\"beta\" -->\n",
        )
        .unwrap();
        // No session id at all → nothing to attribute to.
        assert!(summarize_workspace_tasks(main, None).is_none());
        // A session whose id has no side-channel record → still nothing. (`read`
        // misses in whichever dir FLEET_HOME resolves to, so this needs no
        // tempdir of its own.)
        let sid = "test-summarize-never-recorded-sid";
        assert!(summarize_workspace_tasks(main, Some(sid)).is_none());
    }

    /// The record carries the workspace it was written in. A record left over
    /// from another workspace that happens to reuse the same plan id must not
    /// bleed into this session's card.
    #[test]
    fn summarize_hides_when_focus_record_is_from_another_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let main = tmp.path();
        std::fs::create_dir_all(main.join(".git")).unwrap();
        std::fs::write(
            main.join("TASKS.md"),
            "<!-- fleet:prd:begin id=\"shared-id\" v=\"2\" -->\n\
**Plan:** Ours\n- [ ] **P1** — a\n<!-- fleet:prd:end id=\"shared-id\" -->\n",
        )
        .unwrap();
        // Same plan id, but the record says it was claimed in `other`.
        let rec = focus_rec(other.path(), "shared-id", None);
        assert!(
            summarize_with_focus(main, &rec).is_none(),
            "a record from another workspace must not attribute this session"
        );
    }

    /// A session running inside `<main>/.worktrees/foo` has its record stamped
    /// with the *main checkout* path (that is what `fleet plan resume` and the
    /// handoff relay both store). The workspace check must compare main roots,
    /// not raw cwds, or every worktree session loses its card.
    #[test]
    fn summarize_accepts_record_from_main_root_when_cwd_is_a_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().canonicalize().unwrap();
        let main_gitdir = main.join(".git");
        std::fs::create_dir_all(&main_gitdir).unwrap();
        std::fs::write(
            main.join("TASKS.md"),
            "<!-- fleet:prd:begin id=\"wt\" v=\"2\" -->\n\
**Plan:** WT\n- [ ] **P1** — a\n<!-- fleet:prd:end id=\"wt\" -->\n",
        )
        .unwrap();
        // A real linked worktree: `.git` file → `<main>/.git/worktrees/feat`,
        // which holds a `commondir` pointing back at the main `.git`.
        let wt = main.join(".worktrees").join("feat");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_gitdir = main_gitdir.join("worktrees").join("feat");
        std::fs::create_dir_all(&wt_gitdir).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}", wt_gitdir.display())).unwrap();
        std::fs::write(wt_gitdir.join("commondir"), "../..").unwrap();

        let rec = focus_rec(&main, "wt", None);
        let s = summarize_with_focus(&wt, &rec)
            .expect("worktree session must keep its card when the record names the main root");
        assert_eq!(s.current_plan.as_deref(), Some("WT"));
    }

    /// A focus record naming a plan that is no longer active (finished, deleted,
    /// or belonging to another workspace) is not evidence of what this session is
    /// doing — hide rather than fall back to another plan.
    #[test]
    fn summarize_hides_when_focus_record_is_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path();
        std::fs::create_dir_all(main.join(".git")).unwrap();
        std::fs::write(
            main.join("TASKS.md"),
            "<!-- fleet:prd:begin id=\"alpha\" v=\"2\" -->\n\
**Plan:** Alpha\n- [ ] **P1** — a\n<!-- fleet:prd:end id=\"alpha\" -->\n",
        )
        .unwrap();
        let s = summarize_with_focus(main, &focus_rec(main, "gone", None));
        assert!(s.is_none(), "stale focus must not fall back to Alpha");
    }

    #[test]
    fn extract_plan_name_reads_plan_marker() {
        let body = "intro\n\n**Plan:** Migrate auth crate\n\n- [ ] P1\n";
        assert_eq!(
            extract_plan_name(body).as_deref(),
            Some("Migrate auth crate")
        );
        assert_eq!(extract_plan_name("no plan line\n- [ ] P1\n"), None);
    }

    #[test]
    fn first_pending_task_skips_done() {
        let body = "- [x] **P1** — done\n- [ ] **P2** — next\n- [ ] **P3** — later\n";
        assert_eq!(first_pending_task(body).as_deref(), Some("**P2** — next"));
        assert_eq!(first_pending_task("- [x] all done\n"), None);
    }

    #[test]
    fn summarize_picks_plan_name_as_current_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path();
        std::fs::write(
            main.join("TASKS.md"),
            "<!-- fleet:prd:begin id=\"x\" -->\n\
**Plan:** 重构会话中间件\n\
- [x] **P1** — done\n\
- [ ] **P2** — 当前任务\n\
<!-- fleet:prd:end id=\"x\" -->\n",
        )
        .unwrap();
        let s = summarize_with_focus(main, &focus_rec(main, "x", None)).expect("summary");
        assert_eq!(s.current_plan.as_deref(), Some("重构会话中间件"));
        assert_eq!(s.current_task.as_deref(), Some("**P2** — 当前任务"));
    }

    /// The sentinel id survives alongside the title — the launcher searches both,
    /// and humans name plans by id (`scene-items`) far more often than by title.
    #[test]
    fn summarize_carries_plan_id_beside_the_title() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path();
        std::fs::write(
            main.join("TASKS.md"),
            "<!-- fleet:prd:begin id=\"scene-items\" -->\n\
**Plan:** 场景物品交互\n\
- [ ] **P1** — 建模\n\
<!-- fleet:prd:end id=\"scene-items\" -->\n",
        )
        .unwrap();
        let s = summarize_with_focus(main, &focus_rec(main, "scene-items", None)).expect("summary");
        assert_eq!(s.plan_id.as_deref(), Some("scene-items"));
        assert_eq!(s.current_plan.as_deref(), Some("场景物品交互"));
    }

    /// The attributed plan may live in a sibling worktree's TASKS.md rather than
    /// the main checkout's — the record resolves against the whole source set.
    #[test]
    fn summarize_resolves_plan_living_in_a_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path();
        std::fs::create_dir_all(main.join(".git")).unwrap();
        std::fs::write(
            main.join("TASKS.md"),
            "<!-- fleet:prd:begin id=\"old\" -->\n\
**Plan:** 旧计划\n- [ ] **P1** — 旧任务\n\
<!-- fleet:prd:end id=\"old\" -->\n",
        )
        .unwrap();
        let wt = main.join(".worktrees").join("feat");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(
            wt.join("TASKS.md"),
            "<!-- fleet:prd:begin id=\"new\" -->\n\
**Plan:** 新计划\n- [ ] **P1** — 新任务\n\
<!-- fleet:prd:end id=\"new\" -->\n",
        )
        .unwrap();
        let s = summarize_with_focus(main, &focus_rec(main, "new", None)).expect("summary");
        assert_eq!(s.current_plan.as_deref(), Some("新计划"));
        assert_eq!(s.current_task.as_deref(), Some("**P1** — 新任务"));
    }

    #[test]
    fn render_problem_warning_none_when_clean() {
        assert_eq!(render_problem_warning(&[]), None);
    }

    #[test]
    fn render_problem_warning_lists_each_problem_with_path() {
        let probs = vec![
            (
                PathBuf::from("/repo/TASKS.md"),
                SentinelProblem::UnterminatedBegin {
                    id: Some("alpha".to_string()),
                },
            ),
            (
                PathBuf::from("/repo/.worktrees/x/TASKS.md"),
                SentinelProblem::IdMismatch {
                    begin_id: Some("a".to_string()),
                    end_id: Some("b".to_string()),
                },
            ),
        ];
        let out = render_problem_warning(&probs).expect("warning");
        assert!(out.contains("TASKS.md 可能损坏"));
        assert!(out.contains("/repo/TASKS.md"));
        assert!(out.contains("没有匹配的 `end`"));
        assert!(out.contains("/repo/.worktrees/x/TASKS.md"));
        assert!(out.contains("id 不一致"));
    }

    #[test]
    fn list_workspace_task_plans_returns_items() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path();
        std::fs::write(
            main.join("TASKS.md"),
            "<!-- fleet:prd:begin id=\"x\" -->\n\
**Plan:** Ship the thing\n\
- [x] **P1** — done\n\
- [ ] **P2** — todo\n\
<!-- fleet:prd:end id=\"x\" -->\n",
        )
        .unwrap();
        // `None` session → every plan (the CLI `plan list`/`get` view).
        let plans = list_workspace_task_plans(main, None);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].id.as_deref(), Some("x"));
        // Human-readable title lifted from the `**Plan:**` line.
        assert_eq!(plans[0].title.as_deref(), Some("Ship the thing"));
        assert_eq!(plans[0].items.len(), 2);
        assert!(plans[0].items[0].done);
        assert!(!plans[0].items[1].done);
    }

    #[test]
    fn scoped_view_filters_to_one_plan_and_hides_when_no_focus() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path();
        std::fs::write(
            main.join("TASKS.md"),
            "<!-- fleet:prd:begin id=\"alpha\" v=\"2\" -->\n\
**Plan:** Alpha work\n\
- [ ] **P1** — a\n\
<!-- fleet:prd:end id=\"alpha\" -->\n\
<!-- fleet:prd:begin id=\"beta\" v=\"2\" -->\n\
**Plan:** Beta work\n\
- [x] **P1** — b done\n\
<!-- fleet:prd:end id=\"beta\" -->\n",
        )
        .unwrap();
        // All → both plans, each carrying its title.
        let all = list_workspace_task_plans_scoped(main, PlanScope::All);
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|p| p.title.as_deref() == Some("Alpha work")));
        assert!(all.iter().any(|p| p.title.as_deref() == Some("Beta work")));
        // Only(id) → just the focused plan, even though it's already complete.
        let only_beta = list_workspace_task_plans_scoped(main, PlanScope::Only("beta".into()));
        assert_eq!(only_beta.len(), 1);
        assert_eq!(only_beta[0].id.as_deref(), Some("beta"));
        assert_eq!(only_beta[0].title.as_deref(), Some("Beta work"));
        // Only(unknown) → nothing (stale record pointing elsewhere).
        assert!(list_workspace_task_plans_scoped(main, PlanScope::Only("ghost".into())).is_empty());
        // None → session has no focus record → hide the tab entirely.
        assert!(list_workspace_task_plans_scoped(main, PlanScope::None).is_empty());
    }
}
