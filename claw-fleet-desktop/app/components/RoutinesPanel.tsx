import { invoke } from "@tauri-apps/api/core";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { CalendarClock, ChevronRight, Repeat, Trash2, RefreshCw, Plus, Pencil, ArrowUpRight, Play } from "lucide-react";
import { EmptyState } from "./EmptyState";
import { SessionOptionPills } from "./SessionOptionPills";
import { agentToolsForSources, toolForAgentSource, type SourceInfo } from "../modelChoices";
import { useUIStore, useSessionsStore } from "../store";
import styles from "./RoutinesPanel.module.css";
import { SkeletonList, Spinner } from "./loading";
import { useDelayedFlag } from "../hooks/useDelayedFlag";
import { repoRootPath } from "../../../shared-ts/repoPath";
import { pathTail } from "../projectList";
import { useChatWorkspace } from "../hooks/useChatWorkspace";

/** A Date → `YYYY-MM-DDTHH:MM` local string, the shape a datetime-local input
 *  wants and the exact form `schedule::parse_at` accepts. */
function toLocalInput(d: Date): string {
  const p = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}T${p(d.getHours())}:${p(d.getMinutes())}`;
}

// ── Types (mirror the Rust serde camelCase records) ──────────────────────────

// One iteration a loop spawned — mirrors Rust `LoopIteration`. Retained (newest
// last, capped) so we can list every run under the loop and jump into each.
interface LoopIteration {
  sessionId: string;
  firedAt: number;
}

interface LoopRecord {
  id: string;
  workspacePath: string;
  prompt: string;
  title?: string;
  intervalSecs: number;
  nextFireAt: number;
  iterationsDone: number;
  maxIterations?: number;
  model?: string;
  effort?: string;
  agentSource?: string;
  lastSessionId?: string;
  history?: LoopIteration[];
}

interface ScheduleRecord {
  id: string;
  workspacePath: string;
  prompt: string;
  title?: string;
  fireAt: number;
  status: "pending" | "fired";
  firedAt?: number;
  model?: string;
  effort?: string;
  agentSource?: string;
  firedSessionId?: string;
}

// Unified "future task" row — a loop or a one-shot schedule.
type FutureTask =
  | { kind: "loop"; id: string; rec: LoopRecord }
  | { kind: "schedule"; id: string; rec: ScheduleRecord };

// Mirrors the Rust `ScheduleUpdate` serde record (camelCase). Every field is
// optional; for model/effort/agentSource, `""` clears back to inherit-default.
interface ScheduleUpdate {
  id: string;
  fireAt?: number;
  prompt?: string;
  /** `""` clears the title back to showing the prompt. */
  title?: string;
  model?: string;
  effort?: string;
  agentSource?: string;
}

// Mirrors the Rust `LoopUpdate` serde record (camelCase). `interval` is the
// human form (`30m` / `6h` / `1d`); `""` clears title/model/effort/agentSource.
interface LoopUpdate {
  id: string;
  interval?: string;
  prompt?: string;
  title?: string;
  model?: string;
  effort?: string;
  agentSource?: string;
}

// ── Helpers ──────────────────────────────────────────────────────────────────

function fmtInterval(secs: number): string {
  if (secs % 86400 === 0) return `${secs / 86400}d`;
  if (secs % 3600 === 0) return `${secs / 3600}h`;
  if (secs % 60 === 0) return `${secs / 60}m`;
  return `${secs}s`;
}

function fmtUntil(ms: number): string {
  const diff = ms - Date.now();
  if (diff <= 0) return "due";
  const s = Math.floor(diff / 1000);
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m`;
  const h = Math.floor(m / 60);
  if (h < 24) return `${h}h${m % 60 ? `${m % 60}m` : ""}`;
  const d = Math.floor(h / 24);
  return `${d}d${h % 24 ? `${h % 24}h` : ""}`;
}

function fmtAbsolute(ms: number): string {
  try {
    return new Date(ms).toLocaleString(undefined, {
      month: "short",
      day: "numeric",
      hour: "2-digit",
      minute: "2-digit",
    });
  } catch {
    return String(ms);
  }
}

function fmtAgo(ms: number): string {
  const s = Math.floor((Date.now() - ms) / 1000);
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m`;
  const h = Math.floor(m / 60);
  if (h < 24) return `${h}h`;
  return `${Math.floor(h / 24)}d`;
}

function nextFireOf(task: FutureTask): number {
  return task.kind === "loop" ? task.rec.nextFireAt : task.rec.fireAt;
}

// ── Component ────────────────────────────────────────────────────────────────

/**
 * 定时 (routines) of one project: its one-shot schedules and recurring loops,
 * with run history, edit, cancel and "run now" — and a form that creates a
 * routine directly (`create_routine`), instead of opening a session for an
 * agent to do it. Lives in the project page's detail column.
 *
 * `projectPath === null` is the cross-project overview: every routine on the
 * machine, including ones in temp and chat directories that never appear as a
 * project. Creating needs a project, so the overview only lists.
 */
export function RoutinesPanel({ projectPath }: { projectPath: string | null }) {
  const { t } = useTranslation();
  const [loops, setLoops] = useState<LoopRecord[]>([]);
  const [schedules, setSchedules] = useState<ScheduleRecord[]>([]);
  const [loaded, setLoaded] = useState(false);
  const [cancelling, setCancelling] = useState<Set<string>>(new Set());
  const requestNewSession = useUIStore((s) => s.requestNewSession);
  // Loop history rows show a one-line report per run, pulled from the session
  // scan by id. Subscribe so the report fills in as the scan catches up (the
  // iteration's session may not be scanned yet the instant it's spawned).
  const sessions = useSessionsStore((s) => s.sessions);

  const load = useCallback(async () => {
    try {
      const [ls, ss] = await Promise.all([
        invoke<LoopRecord[]>("list_loops"),
        invoke<ScheduleRecord[]>("list_schedules"),
      ]);
      const mine = (w: string) => projectPath === null || repoRootPath(w) === projectPath;
      setLoops(ls.filter((r) => mine(r.workspacePath)));
      setSchedules(ss.filter((r) => mine(r.workspacePath)));
    } catch {
      /* leave last-known state */
    } finally {
      setLoaded(true);
    }
  }, [projectPath]);

  useEffect(() => {
    load();
    // Loops/schedules change out-of-process (CLI, detached timers, reconcile),
    // so there's no Tauri event to listen for — poll while the view is open.
    const id = setInterval(load, 8000);
    return () => clearInterval(id);
  }, [load]);

  // Manual refresh only: the 8s poll stays silent.
  const [refreshing, setRefreshing] = useState(false);
  const showRefreshing = useDelayedFlag(refreshing);
  const refresh = useCallback(async () => {
    if (refreshing) return;
    setRefreshing(true);
    try {
      await load();
    } finally {
      setRefreshing(false);
    }
  }, [load, refreshing]);

  const cancel = useCallback(
    async (task: FutureTask) => {
      if (cancelling.has(task.id)) return;
      setCancelling((prev) => new Set(prev).add(task.id));
      try {
        await invoke(task.kind === "loop" ? "cancel_loop" : "cancel_schedule", {
          id: task.id,
        });
        await load();
      } finally {
        setCancelling((prev) => {
          const next = new Set(prev);
          next.delete(task.id);
          return next;
        });
      }
    },
    [cancelling, load],
  );

  // "Run Now": open a pre-filled new-session draft on the task page, seeded
  // from this task (prompt / workspace / model / effort / agent tool). Same flow
  // as "Create" — the user reviews and sends — so the spawned session carries the
  // NEW_SESSION entrypoint and shows up on the task page as its own tab. The
  // schedule/loop record itself is untouched: it still fires on its own timer.
  const runNow = useCallback(
    (task: FutureTask) => {
      const rec = task.rec;
      requestNewSession({
        prompt: rec.prompt,
        workspace: rec.workspacePath,
        model: rec.model ?? "",
        effort: rec.effort ?? "",
        tool: rec.agentSource || "claude",
      });
    },
    [requestNewSession],
  );

  // Unified list, soonest-due first. Pending items lead; fired history trails.
  const tasks = useMemo<FutureTask[]>(() => {
    const merged: FutureTask[] = [
      ...loops.map((rec) => ({ kind: "loop" as const, id: rec.id, rec })),
      ...schedules.map((rec) => ({ kind: "schedule" as const, id: rec.id, rec })),
    ];
    merged.sort((a, b) => {
      const aFired = a.kind === "schedule" && a.rec.status === "fired";
      const bFired = b.kind === "schedule" && b.rec.status === "fired";
      if (aFired !== bFired) return aFired ? 1 : -1; // pending first
      return nextFireOf(a) - nextFireOf(b);
    });
    return merged;
  }, [loops, schedules]);

  const pendingCount = useMemo(
    () =>
      tasks.filter((x) => !(x.kind === "schedule" && x.rec.status === "fired"))
        .length,
    [tasks],
  );

  const [creating, setCreating] = useState(false);
  const chatWorkspace = useChatWorkspace();
  const workspaceLabel = useCallback(
    (path: string) =>
      chatWorkspace && path === chatWorkspace ? t("routines.chat_dir", "聊天目录") : pathTail(path),
    [chatWorkspace, t],
  );

  // Edit a loop or a pending schedule (prompt / timing / model / effort / source).
  const [editing, setEditing] = useState<FutureTask | null>(null);
  const [sources, setSources] = useState<SourceInfo[]>([]);
  useEffect(() => {
    invoke<SourceInfo[]>("get_sources_config").then(setSources).catch(() => {});
  }, []);

  // Jump from a fired schedule to the session it produced, on the Tasks page.
  const openFiredSession = useCallback((sessionId: string) => {
    useUIStore.getState().requestOpenTask(sessionId);
  }, []);

  // One-line report for a loop iteration: the session's last assistant message
  // (what the run actually concluded with), falling back to its title. `null`
  // when the session isn't in the current scan — then the row shows just its
  // time and still clicks through (openFiredSession lands on the list).
  const reportFor = useCallback(
    (sessionId: string): string | null => {
      const s = sessions.find((x) => x.id === sessionId);
      if (!s) return null;
      const preview = s.lastMessagePreview?.trim();
      if (preview) return preview;
      return s.titleOverride ?? s.aiTitle ?? null;
    },
    [sessions],
  );

  return (
    <div className={styles.panel}>
      <div className={styles.toolbar}>
        <span className={styles.toolbar_title}>
          {t("routines.title", "定时")}
          {loaded && pendingCount > 0 && <span className={styles.toolbar_count}>{pendingCount}</span>}
        </span>
        {projectPath !== null && (
          <button className={styles.create_btn} onClick={() => setCreating(true)}>
            <Plus size={14} strokeWidth={2.4} />
            {t("routines.create", "新建定时")}
          </button>
        )}
        <button
          className={styles.refresh}
          onClick={refresh}
          disabled={refreshing}
          title={t("schedule.refresh", "刷新")}
        >
          {showRefreshing ? <Spinner size={12} /> : <RefreshCw size={14} strokeWidth={2} />}
        </button>
      </div>
      {creating && projectPath !== null && (
        <CreateModal
          projectPath={projectPath}
          toolChoices={agentToolsForSources(sources)}
          onCreated={() => {
            setCreating(false);
            load();
          }}
          onCancel={() => setCreating(false)}
        />
      )}
      {editing && (
        <EditModal
          task={editing}
          toolChoices={agentToolsForSources(sources)}
          onSaved={() => {
            setEditing(null);
            load();
          }}
          onCancel={() => setEditing(null)}
        />
      )}
      <div className={styles.list}>
        {!loaded && <SkeletonList rows={6} avatar />}
        {loaded && tasks.length === 0 && (
          <EmptyState
            icon={<CalendarClock size={28} strokeWidth={1.5} />}
            title={
              projectPath === null
                ? t("routines.all_empty_title", "还没有任何定时")
                : t("routines.empty_title", "这个项目还没有定时")
            }
            subtitle={t("routines.empty_sub", "定个时间或周期，到点自动开一个任务去做。")}
          />
        )}
        {tasks.map((task) => (
          <TaskRow
            key={`${task.kind}:${task.id}`}
            task={task}
            cancelling={cancelling.has(task.id)}
            onCancel={() => cancel(task)}
            onRunNow={
              task.kind === "schedule" && task.rec.status === "fired"
                ? undefined
                : () => runNow(task)
            }
            onEdit={
              task.kind === "loop" || task.rec.status === "pending"
                ? () => setEditing(task)
                : undefined
            }
            onOpenSession={openFiredSession}
            reportFor={reportFor}
            workspaceLabel={projectPath === null ? workspaceLabel : undefined}
          />
        ))}
      </div>
    </div>
  );
}

// ── Create modal ─────────────────────────────────────────────────────────────
// A routine is created right here: title, what to do, when (once at a time, or
// every N), and the same run options the edit form has. `create_routine`
// registers it and arms its timer; nothing goes through an agent session.

const INTERVAL_PRESETS = ["1h", "6h", "1d", "7d"] as const;

function CreateModal({
  projectPath,
  toolChoices,
  onCreated,
  onCancel,
}: {
  projectPath: string;
  toolChoices: { value: string; label: string }[];
  onCreated: () => void;
  onCancel: () => void;
}) {
  const { t } = useTranslation();
  const [title, setTitle] = useState("");
  const [prompt, setPrompt] = useState("");
  const [repeat, setRepeat] = useState(false);
  const [fireLocal, setFireLocal] = useState(() => toLocalInput(new Date(Date.now() + 3600_000)));
  const [interval, setIntervalText] = useState("1d");
  const [model, setModel] = useState("");
  const [effort, setEffort] = useState("");
  const [tool, setTool] = useState("claude");
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const preset = (fn: (d: Date) => Date) => setFireLocal(toLocalInput(fn(new Date())));
  const presets: Array<{ label: string; fn: (d: Date) => Date }> = [
    { label: t("schedule.preset_1h", "+1 小时"), fn: (d) => new Date(d.getTime() + 3600_000) },
    {
      label: t("schedule.preset_tonight", "今晚 20:00"),
      fn: (d) => {
        const x = new Date(d);
        x.setHours(20, 0, 0, 0);
        if (x.getTime() <= d.getTime()) x.setDate(x.getDate() + 1);
        return x;
      },
    },
    {
      label: t("schedule.preset_tomorrow", "明早 09:00"),
      fn: (d) => {
        const x = new Date(d);
        x.setDate(x.getDate() + 1);
        x.setHours(9, 0, 0, 0);
        return x;
      },
    },
    { label: t("schedule.preset_1d", "+1 天"), fn: (d) => new Date(d.getTime() + 86_400_000) },
  ];

  const ready = !!prompt.trim() && (repeat ? !!interval.trim() : !!fireLocal);
  const save = async () => {
    if (saving || !ready) return;
    setSaving(true);
    setError(null);
    try {
      await invoke("create_routine", {
        spec: {
          workspacePath: projectPath,
          prompt: prompt.trim(),
          title: title.trim() || null,
          fireAt: repeat ? null : new Date(fireLocal).getTime(),
          interval: repeat ? interval.trim() : null,
          model: model || null,
          effort: effort || null,
          agentSource: tool,
        },
      });
      onCreated();
    } catch (e) {
      setError(String(e));
      setSaving(false);
    }
  };

  return (
    <div className={styles.modal_overlay} onClick={onCancel}>
      <div className={`${styles.modal} ${styles.modal_wide}`} onClick={(e) => e.stopPropagation()}>
        <div className={styles.modal_title}>{t("routines.create_title", "新建定时")}</div>
        <label className={styles.field_label}>
          {t("schedule.task_title", "标题")}
          <span className={styles.field_optional}>{t("schedule.optional", "可选")}</span>
        </label>
        <input
          className={styles.time_input}
          type="text"
          value={title}
          placeholder={t("routines.title_placeholder", "几个字说清这是干什么的")}
          onChange={(e) => setTitle(e.target.value)}
        />
        <label className={styles.field_label}>{t("routines.prompt", "到点要做的事")}</label>
        <textarea
          className={styles.edit_textarea}
          value={prompt}
          placeholder={t("routines.prompt_placeholder", "像交代一个新任务那样写清楚")}
          onChange={(e) => setPrompt(e.target.value)}
          rows={5}
        />
        <div className={styles.mode_row} role="radiogroup">
          <button
            type="button"
            role="radio"
            aria-checked={!repeat}
            className={`${styles.preset} ${!repeat ? styles.preset_on : ""}`}
            onClick={() => setRepeat(false)}
          >
            <CalendarClock size={12} strokeWidth={2.2} />
            {t("routines.once", "单次")}
          </button>
          <button
            type="button"
            role="radio"
            aria-checked={repeat}
            className={`${styles.preset} ${repeat ? styles.preset_on : ""}`}
            onClick={() => setRepeat(true)}
          >
            <Repeat size={12} strokeWidth={2.2} />
            {t("routines.repeat", "重复")}
          </button>
        </div>
        {repeat ? (
          <>
            <label className={styles.field_label}>{t("routines.every", "每隔")}</label>
            <input
              className={styles.time_input}
              type="text"
              value={interval}
              placeholder="30m / 6h / 1d"
              onChange={(e) => setIntervalText(e.target.value)}
            />
            <div className={styles.presets}>
              {INTERVAL_PRESETS.map((p) => (
                <button key={p} className={styles.preset} onClick={() => setIntervalText(p)}>
                  {p}
                </button>
              ))}
            </div>
          </>
        ) : (
          <>
            <label className={styles.field_label}>{t("schedule.fire_at", "触发时间")}</label>
            <input
              className={styles.time_input}
              type="datetime-local"
              value={fireLocal}
              onChange={(e) => setFireLocal(e.target.value)}
            />
            <div className={styles.presets}>
              {presets.map((p) => (
                <button key={p.label} className={styles.preset} onClick={() => preset(p.fn)}>
                  {p.label}
                </button>
              ))}
            </div>
          </>
        )}
        <label className={styles.field_label}>{t("schedule.run_options", "运行选项")}</label>
        <div className={styles.pills_row}>
          <SessionOptionPills
            model={model}
            effort={effort}
            permissionMode=""
            onModelChange={setModel}
            onEffortChange={setEffort}
            onPermissionModeChange={() => {}}
            showPermission={false}
            placement="above"
            tool={tool}
            toolChoices={toolChoices}
            onToolChange={(v) => {
              setTool(v);
              setModel("");
              setEffort("");
            }}
          />
        </div>
        {error && <div className={styles.error}>{error}</div>}
        <div className={styles.modal_actions}>
          <button className={styles.btn_ghost} onClick={onCancel} disabled={saving}>
            {t("schedule.cancel", "取消")}
          </button>
          <button className={styles.btn_primary} onClick={save} disabled={saving || !ready}>
            {saving && <Spinner size={12} className={styles.btn_spinner} />}
            {t("routines.create_confirm", "创建")}
          </button>
        </div>
      </div>
    </div>
  );
}

// ── Edit modal ───────────────────────────────────────────────────────────────
// Unlike create, editing IS a form: it changes an existing loop's or pending
// schedule's full content (prompt / timing / model / effort / source) via
// update_loop / update_schedule. A loop edits its interval, a schedule its time.

/** Seconds → the shortest exact `parse_interval` form (`90m`, `6h`, `1d`). */
function intervalText(secs: number): string {
  if (secs % 86400 === 0) return `${secs / 86400}d`;
  if (secs % 3600 === 0) return `${secs / 3600}h`;
  if (secs % 60 === 0) return `${secs / 60}m`;
  return `${secs}s`;
}

function EditModal({
  task,
  toolChoices,
  onSaved,
  onCancel,
}: {
  task: FutureTask;
  toolChoices: { value: string; label: string }[];
  onSaved: () => void;
  onCancel: () => void;
}) {
  const { t } = useTranslation();
  const rec = task.rec;
  const isLoop = task.kind === "loop";
  const [prompt, setPrompt] = useState(rec.prompt);
  const [title, setTitle] = useState(rec.title ?? "");
  const [fireLocal, setFireLocal] = useState(
    task.kind === "schedule" ? toLocalInput(new Date(task.rec.fireAt)) : "",
  );
  const initialInterval = task.kind === "loop" ? intervalText(task.rec.intervalSecs) : "";
  const [interval, setIntervalText] = useState(initialInterval);
  const [model, setModel] = useState(rec.model ?? "");
  const [effort, setEffort] = useState(rec.effort ?? "");
  const [tool, setTool] = useState(toolForAgentSource(rec.agentSource));
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const ready = !!prompt.trim() && (isLoop ? !!interval.trim() : !!fireLocal);
  const save = async () => {
    if (saving || !ready) return;
    setSaving(true);
    setError(null);
    try {
      if (isLoop) {
        const update: LoopUpdate = {
          id: rec.id,
          // Only send an interval the user changed: a new one reschedules the
          // next fire a full interval from now.
          interval: interval.trim() !== initialInterval ? interval.trim() : undefined,
          prompt: prompt.trim(),
          title: title.trim(),
          model,
          effort,
          agentSource: tool,
        };
        await invoke("update_loop", { update });
      } else {
        const update: ScheduleUpdate = {
          id: rec.id,
          fireAt: new Date(fireLocal).getTime(), // datetime-local parsed as local time
          prompt: prompt.trim(),
          title: title.trim(), // "" clears back to showing the prompt
          model, // "" clears back to inherit-default
          effort,
          agentSource: tool,
        };
        await invoke("update_schedule", { update });
      }
      onSaved();
    } catch (e) {
      setError(String(e));
      setSaving(false);
    }
  };

  return (
    <div className={styles.modal_overlay} onClick={onCancel}>
      <div className={`${styles.modal} ${styles.modal_wide}`} onClick={(e) => e.stopPropagation()}>
        <div className={styles.modal_title}>{t("schedule.edit_title", "编辑计划任务")}</div>
        <label className={styles.field_label}>
          {t("schedule.task_title", "标题")}
          <span className={styles.field_optional}>{t("schedule.optional", "可选")}</span>
        </label>
        <input
          className={styles.time_input}
          type="text"
          value={title}
          placeholder={t("schedule.title_placeholder", "几个字说清这是干什么的,留空则由 agent 起名")}
          onChange={(e) => setTitle(e.target.value)}
        />
        <label className={styles.field_label}>{t("schedule.prompt", "任务内容")}</label>
        <textarea
          className={styles.edit_textarea}
          value={prompt}
          onChange={(e) => setPrompt(e.target.value)}
          rows={5}
        />
        {isLoop ? (
          <>
            <label className={styles.field_label}>{t("routines.every", "每隔")}</label>
            <input
              className={styles.time_input}
              type="text"
              value={interval}
              placeholder="30m / 6h / 1d"
              onChange={(e) => setIntervalText(e.target.value)}
            />
            <div className={styles.presets}>
              {INTERVAL_PRESETS.map((p) => (
                <button key={p} className={styles.preset} onClick={() => setIntervalText(p)}>
                  {p}
                </button>
              ))}
            </div>
          </>
        ) : (
          <>
            <label className={styles.field_label}>{t("schedule.fire_at", "触发时间")}</label>
            <input
              className={styles.time_input}
              type="datetime-local"
              value={fireLocal}
              onChange={(e) => setFireLocal(e.target.value)}
            />
          </>
        )}
        <label className={styles.field_label}>{t("schedule.run_options", "运行选项")}</label>
        <div className={styles.pills_row}>
          <SessionOptionPills
            model={model}
            effort={effort}
            permissionMode=""
            onModelChange={setModel}
            onEffortChange={setEffort}
            onPermissionModeChange={() => {}}
            showPermission={false}
            placement="above"
            tool={tool}
            toolChoices={toolChoices}
            onToolChange={(v) => {
              // Claude/Codex have distinct model+effort catalogs — reset on switch.
              setTool(v);
              setModel("");
              setEffort("");
            }}
          />
        </div>
        {error && <div className={styles.error}>{error}</div>}
        <div className={styles.modal_actions}>
          <button className={styles.btn_ghost} onClick={onCancel} disabled={saving}>
            {t("schedule.cancel", "取消")}
          </button>
          <button
            className={styles.btn_primary}
            onClick={save}
            disabled={saving || !ready}
          >
            {saving && <Spinner size={12} className={styles.btn_spinner} />}
            {saving ? t("schedule.saving", "保存中") : t("schedule.save", "保存")}
          </button>
        </div>
      </div>
    </div>
  );
}

// ── Row ──────────────────────────────────────────────────────────────────────

function TaskRow({
  task,
  cancelling,
  onCancel,
  onRunNow,
  onEdit,
  onOpenSession,
  reportFor,
  workspaceLabel,
}: {
  task: FutureTask;
  cancelling: boolean;
  onCancel: () => void;
  /** Open a pre-filled new-session draft seeded from this task — absent for
   *  fired schedules (history). */
  onRunNow?: () => void;
  /** Present only for pending schedules — opens the edit form. */
  onEdit?: () => void;
  /** Jump to the session a fired schedule produced, or a loop iteration. */
  onOpenSession?: (sessionId: string) => void;
  /** One-line report for a session id (loop iterations only). */
  reportFor?: (sessionId: string) => string | null;
  /** Set in the cross-project overview: names the directory a routine runs in. */
  workspaceLabel?: (path: string) => string;
}) {
  const { t } = useTranslation();
  const rec = task.rec;
  const isLoop = task.kind === "loop";
  const fired = task.kind === "schedule" && task.rec.status === "fired";

  // Loop run history, newest first. Show a handful; the rest hide behind a toggle.
  const loopHistory = isLoop ? ((task.rec as LoopRecord).history ?? []) : [];
  const runsNewestFirst = useMemo(() => [...loopHistory].reverse(), [loopHistory]);
  const RUNS_COLLAPSED = 5;
  const [showAllRuns, setShowAllRuns] = useState(false);
  const visibleRuns = showAllRuns
    ? runsNewestFirst
    : runsNewestFirst.slice(0, RUNS_COLLAPSED);

  // A titled task leads with its title and keeps the whole prompt behind the
  // toggle — the prompt is often a multi-line script, useless as a row headline.
  // Records written before titles existed keep the old behaviour: the prompt IS
  // the headline, clamped to 2 lines and click-to-expand.
  const title = rec.title?.trim() || null;
  const [expanded, setExpanded] = useState(false);
  const promptRef = useRef<HTMLDivElement>(null);
  const [overflowing, setOverflowing] = useState(false);
  useEffect(() => {
    if (title) return; // no clamp measurement needed — the prompt is hidden
    const el = promptRef.current;
    if (!el) return;
    // When clamped, the box's real content is taller than its rendered height.
    setOverflowing(el.scrollHeight > el.clientHeight + 1);
  }, [rec.prompt, expanded, title]);
  const expandable = overflowing || expanded;
  const toggleTip = expanded
    ? t("schedule.collapse", "点击收起")
    : t("schedule.expand", "点击展开全文");

  // Timing summary line.
  let timing: string;
  if (isLoop) {
    const l = task.rec as LoopRecord;
    timing = `${t("schedule.every", "每")} ${fmtInterval(l.intervalSecs)} · ${t(
      "schedule.next",
      "下次",
    )} ${fmtUntil(l.nextFireAt)}`;
  } else if (fired) {
    const s = task.rec as ScheduleRecord;
    timing = `${t("schedule.fired", "已触发")} ${s.firedAt ? `${fmtAgo(s.firedAt)} ${t("schedule.ago", "前")}` : ""}`;
  } else {
    const s = task.rec as ScheduleRecord;
    timing = `${t("schedule.fires", "触发")} ${fmtAbsolute(s.fireAt)} · ${t("schedule.in", "还有")} ${fmtUntil(s.fireAt)}`;
  }

  return (
    <div className={`${styles.row} ${fired ? styles.row_fired : ""}`}>
      <span className={`${styles.badge} ${isLoop ? styles.badge_loop : styles.badge_once}`}>
        {isLoop ? <Repeat size={12} strokeWidth={2.2} /> : <CalendarClock size={12} strokeWidth={2.2} />}
        {isLoop ? t("schedule.badge_loop", "循环") : t("schedule.badge_once", "单次")}
      </span>
      <div className={styles.body}>
        {title ? (
          <>
            <div
              className={styles.title}
              onClick={() => setExpanded((v) => !v)}
              role="button"
              tabIndex={0}
              onKeyDown={(e) => {
                if (e.key === "Enter" || e.key === " ") {
                  e.preventDefault();
                  setExpanded((v) => !v);
                }
              }}
              title={toggleTip}
            >
              <ChevronRight
                size={12}
                strokeWidth={2.4}
                className={`${styles.title_chev} ${expanded ? styles.title_chev_open : ""}`}
              />
              <span className={styles.title_text}>{title}</span>
            </div>
            {expanded && (
              <div className={`${styles.prompt} ${styles.prompt_expanded} ${styles.prompt_under_title}`}>
                {rec.prompt}
              </div>
            )}
          </>
        ) : (
          <div
            ref={promptRef}
            className={`${styles.prompt} ${expanded ? styles.prompt_expanded : ""} ${expandable ? styles.prompt_clickable : ""}`}
            onClick={expandable ? () => setExpanded((v) => !v) : undefined}
            role={expandable ? "button" : undefined}
            tabIndex={expandable ? 0 : undefined}
            onKeyDown={
              expandable
                ? (e) => {
                    if (e.key === "Enter" || e.key === " ") {
                      e.preventDefault();
                      setExpanded((v) => !v);
                    }
                  }
                : undefined
            }
            title={expandable ? toggleTip : undefined}
          >
            {rec.prompt}
          </div>
        )}
        <div className={styles.meta}>
          <span className={fired ? styles.status_fired : styles.status_pending}>
            {fired ? t("schedule.status_fired", "已触发") : t("schedule.status_pending", "待触发")}
          </span>
          <span className={styles.dot}>·</span>
          <span>{timing}</span>
          {workspaceLabel && (
            <>
              <span className={styles.dot}>·</span>
              <span className={styles.workspace} title={rec.workspacePath}>
                {workspaceLabel(rec.workspacePath)}
              </span>
            </>
          )}
          {rec.agentSource === "codex" && (
            <>
              <span className={styles.dot}>·</span>
              <span>Codex</span>
            </>
          )}
          <span className={styles.dot}>·</span>
          <span className={styles.id}>{rec.id}</span>
          {fired && (task.rec as ScheduleRecord).firedSessionId && onOpenSession && (
            <>
              <span className={styles.dot}>·</span>
              <button
                className={styles.session_link}
                onClick={() => onOpenSession((task.rec as ScheduleRecord).firedSessionId!)}
                title={t("schedule.open_session_tip", "查看触发出的会话")}
              >
                {t("schedule.open_session", "查看会话")}
                <ArrowUpRight size={11} strokeWidth={2.2} />
              </button>
            </>
          )}
        </div>
        {isLoop && loopHistory.length > 0 && (
          <div className={styles.runs}>
            <div className={styles.runs_head}>
              {t("schedule.runs_head", "执行记录")}
              <span className={styles.runs_count}>{loopHistory.length}</span>
            </div>
            {visibleRuns.map((run) => {
              const report = reportFor?.(run.sessionId) ?? null;
              return (
                <button
                  key={run.sessionId}
                  className={styles.run}
                  onClick={() => onOpenSession?.(run.sessionId)}
                  title={t("schedule.open_run_tip", "查看这次执行的会话")}
                >
                  <span className={styles.run_time}>
                    {fmtAgo(run.firedAt)} {t("schedule.ago", "前")}
                  </span>
                  <span className={report ? styles.run_report : styles.run_report_empty}>
                    {report ?? t("schedule.run_no_report", "（会话已不在扫描范围）")}
                  </span>
                  <ArrowUpRight size={11} strokeWidth={2.2} className={styles.run_arrow} />
                </button>
              );
            })}
            {runsNewestFirst.length > RUNS_COLLAPSED && (
              <button
                className={styles.runs_toggle}
                onClick={() => setShowAllRuns((v) => !v)}
              >
                {showAllRuns
                  ? t("schedule.runs_collapse", "收起")
                  : t("schedule.runs_expand", "查看全部 {{count}} 次", {
                      count: runsNewestFirst.length,
                    })}
              </button>
            )}
          </div>
        )}
      </div>
      <div className={styles.row_actions}>
        {onRunNow && (
          <button
            className={styles.run_now}
            onClick={onRunNow}
            title={t(
              "schedule.run_now_tip",
              "用这个任务的参数打开一个新会话草稿，确认后发送即可运行；不影响原计划",
            )}
          >
            <Play size={13} strokeWidth={2} />
            {t("schedule.run_now", "立即运行")}
          </button>
        )}
        {onEdit && (
          <button className={styles.edit} onClick={onEdit} title={t("schedule.edit", "编辑")}>
            <Pencil size={13} strokeWidth={2} />
            {t("schedule.edit", "编辑")}
          </button>
        )}
        <button
          className={styles.cancel}
          disabled={cancelling}
          onClick={onCancel}
          title={t("schedule.cancel", "取消")}
        >
          {cancelling ? <Spinner size={12} /> : <Trash2 size={13} strokeWidth={2} />}
          {cancelling ? t("schedule.cancelling", "取消中") : t("schedule.cancel", "取消")}
        </button>
      </div>
    </div>
  );
}
