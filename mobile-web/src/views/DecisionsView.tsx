import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import {
  Check,
  CheckCircle2,
  ChevronLeft,
  ChevronRight,
  CloudOff,
  Eye,
  Pencil,
  Plus,
} from "lucide-react";
import { EmptyState } from "./EmptyState";
import { fileExtIcon } from "./fileIcon";
import { useFollowTail, useVoiceRecorder } from "../useVoiceRecorder";
import { VoiceBar, VoiceMicButton } from "./VoiceBar";
import { VoiceTextarea } from "./VoiceTextarea";
import ReactMarkdown from "react-markdown";
import { mdRemarkPlugins, mdRehypePlugins, normalizeSvgBlankLines } from "../markdown/plugins";
import { mdComponents } from "../markdown/components";
import {
  DecisionExplainAnswers,
  FlipConditionsButton,
  SteelmanButton,
  useDecisionExplainMarks,
} from "./DecisionExplainMarks";
import { SelectionAskBar } from "./SelectionAskBar";
import { fetchDecisionAsset, inlineImgSrcs } from "../decisionAsset";
import { splitContextFiles } from "../userAttachments";
import { IMG_ZOOM_INJECT, parseImgZoom } from "../iframeImgZoom";
import { useLightbox } from "./Lightbox";
import { getLang, t } from "../i18n";
import { itemKey, type WithDevice } from "../deviceRuntime";
import { ErrorBoundary } from "../ErrorBoundary";
import type { FleetTransport } from "../transport";
import type {
  A2uiRenderRequest,
  CommandLeaf,
  ContentBlock,
  ElicitationQuestion,
  ElicitationRequest,
  FleetAskFormField,
  FleetAskQuestion,
  FleetAskRequest,
  GuardRequest,
  PendingDecision,
  PermissionPromptRequest,
  PlanApprovalRequest,
  RawMessage,
  SessionInfo,
} from "../types";
import type { Attachment } from "./Composer";
import { uploadAttachmentFiles } from "./Composer";
import { AttachmentThumbs } from "./AttachmentThumb";
import { SkeletonCard, SkeletonText, Spinner } from "./loading";
import styles from "./DecisionsView.module.css";
import { StructuredCommand } from "./StructuredCommand";
import { basename } from "./taskNotification";
import { canAlwaysAllowTool, mcpServerOf, permissionPrimary } from "./permissionPrimary";
import { stripTtsDivider } from "./decisionCall";

export const KIND_LABEL: Record<string, string> = {
  guard: "命令审批",
  elicitation: "问题请示",
  "fleet-ask": "需要你决定",
  "plan-approval": "方案审批",
  "permission-prompt": "权限请求",
  "a2ui-render": "Agent 界面",
};

interface Props {
  /** Merged inbox: each card carries which device it belongs to. */
  decisions: Array<WithDevice<PendingDecision>>;
  /** A given device's transport. Answers must return to **the device this card belongs to** — the inbox is merged,
   *  and the current scope may not be the card's owner. */
  transportFor: (deviceId: string) => FleetTransport | null;
  connected: boolean;
  agentOnline: boolean;
  decisionsLoaded: boolean;
  /** Link up but no agent status reported yet (App's useSettlingAgents):
   *  `agentOnline` is still its initial `false` and must not read as offline. */
  agentPending?: boolean;
  workspaceOf: (deviceId: string, sessionId: string) => SessionInfo | undefined;
  onAnswered: (deviceId: string, id: string) => void;
  onOpenSession: (deviceId: string, sessionId: string) => void;
  /** The session to open for a card's task: its latest main-conversation hop.
   *  Returns null when the task is not in the snapshot; the card then opens the
   *  asking session. */
  resolveTaskTip?: (deviceId: string, taskId: string) => string | null;
  /** The device's display label; returns null when only one device is configured, so the badge doesn't appear —
   *  single-device users shouldn't pay a line of visual noise for multi-device support. */
  deviceLabelOf: (deviceId: string) => string | null;
  /** Count of configured devices that are offline now. Always 0 when only one device is configured — in that case
   *  "desktop offline" is the whole page's terminal state, no need to count again. */
  offlineDevices?: number;
  /** The card to focus when clicked from a notification. `nonce` lets consecutive taps on the same card re-trigger; `deviceId` comes from
   *  the source tag the relay puts on the notification — needed to pick the right card when two devices have the same number. */
  focusDecision?: { id: string; deviceId?: string; nonce: number } | null;
}

export function DecisionsView({
  decisions,
  transportFor,
  connected,
  agentOnline,
  decisionsLoaded,
  agentPending = false,
  workspaceOf,
  onAnswered,
  onOpenSession,
  resolveTaskTip,
  deviceLabelOf,
  offlineDevices = 0,
  focusDecision,
}: Props) {
  // One focused card at a time + a queue bar, mirroring the desktop panel's
  // active-card/tab model. When the active card resolves, focus falls to the
  // card at the same queue position (desktop's "next after removed").
  // Composite key: cards with the same number on two machines are two different cards.
  const [activeId, setActiveId] = useState<string | null>(null);
  const lastIndexRef = useRef(0);

  const sorted = useMemo(
    () => [...decisions].sort((a, b) => a.arrivedAt - b.arrivedAt),
    [decisions],
  );
  const foundIndex = sorted.findIndex((d) => itemKey(d.deviceId, d.id) === activeId);
  const activeIndex =
    foundIndex >= 0 ? foundIndex : Math.min(lastIndexRef.current, sorted.length - 1);
  useEffect(() => {
    if (foundIndex >= 0) lastIndexRef.current = foundIndex;
  }, [foundIndex]);
  const active = sorted[activeIndex];

  // A long card leaves the page scrolled to its action row; once it resolves,
  // the next card mounts under that same offset with its head off-screen. Snap
  // back to the top whenever the focused card changes (answered, or picked from
  // the queue bar) so each card starts from its head.
  // When a notification click specifies a card, only switch if it actually exists in the current queue — the card may have been answered elsewhere
  // (desktop answered it, or it expired), and keeping the current state is better than jumping to an empty card.
  //
  // Put nonce in the dependency list, not focusDecision itself: the latter is a new object every render, causing the
  // effect to re-run every frame; and depending only on id would make "consecutive taps on the same notification" fail the second time.
  const focusId = focusDecision?.id;
  const focusDeviceId = focusDecision?.deviceId;
  const focusNonce = focusDecision?.nonce;
  useEffect(() => {
    if (!focusId) return;
    // With the source device known, match exactly to that one (relay puts the source tag on the notification); without it, find by id —
    // old relay didn't tag, and "jumping to the wrong card" is better than "no response".
    const hit = focusDeviceId
      ? decisions.find((d) => d.deviceId === focusDeviceId && d.id === focusId)
      : decisions.find((d) => d.id === focusId);
    if (!hit) return;
    setActiveId(itemKey(hit.deviceId, hit.id));
  }, [focusId, focusDeviceId, focusNonce, decisions]);

  const activeCardId = active ? itemKey(active.deviceId, active.id) : null;
  useEffect(() => {
    if (activeCardId === null || window.scrollY === 0) return;
    window.scrollTo({ top: 0, behavior: "smooth" });
  }, [activeCardId]);

  if (decisions.length === 0) {
    // Order mirrors the task page: connectivity first, then whether the first
    // snapshot has landed, then a genuine empty. The two transient states show
    // shimmer skeleton cards so a pending card never flashes an empty state
    // first; only "desktop offline" and "nothing pending" are terminal.
    if (!connected || ((agentOnline || agentPending) && !decisionsLoaded)) {
      // Two placeholders at a decision card's height (chip row, title, two
      // body lines, action row).
      return (
        <div className={styles.list} aria-busy="true" aria-label={t("正在加载待你处理的事…")}>
          <SkeletonCard height={172} />
          <SkeletonCard height={172} />
        </div>
      );
    }
    return agentOnline ? (
      <EmptyState
        icon={CheckCircle2}
        title={t("没有待你处理的事")}
        description={
          // "All answered" only applies to the online devices. Without saying it clearly when a device is offline, this sentence reads as
          // "all machines are fine" — when in fact the offline device's cards just aren't syncing.
          offlineDevices > 0
            ? t(
                "在线设备的决策卡都已作答。另有 {0} 台设备离线，它们的卡暂时同步不过来。",
                offlineDevices,
              )
            : t("都处理完了。有事需要你决定时会自动出现在这里。")
        }
      />
    ) : (
      <EmptyState
        icon={CloudOff}
        title={t("桌面端离线")}
        description={t("暂时收不到新的待处理事项，等桌面端重新上线就会同步过来。")}
      />
    );
  }

  return (
    <div className={styles.list}>
      {sorted.length > 1 && (
        // One card at a time; the counter is the whole queue UI. The arrows
        // flip without answering, for a card that has to wait.
        <div className={styles.queueCounter}>
          <button
            className={styles.queueArrow}
            disabled={activeIndex === 0}
            aria-label={t("上一张")}
            onClick={() => {
              const d = sorted[activeIndex - 1];
              if (d) setActiveId(itemKey(d.deviceId, d.id));
            }}
          >
            <ChevronLeft size={16} />
          </button>
          <span className={styles.queueCount}>
            {activeIndex + 1} / {sorted.length}
          </span>
          <button
            className={styles.queueArrow}
            disabled={activeIndex >= sorted.length - 1}
            aria-label={t("下一张")}
            onClick={() => {
              const d = sorted[activeIndex + 1];
              if (d) setActiveId(itemKey(d.deviceId, d.id));
            }}
          >
            <ChevronRight size={16} />
          </button>
        </div>
      )}
      {active && (
        // A malformed card (e.g., missing the riskTags array) used to turn the whole app white. After wrapping it,
        // the blast radius is just that one card: the queue bar above is still there, so the user can flip to the next card directly; resetKey is
        // a composite key, so flipping away auto-recovers it, no need to manually click retry.
        <ErrorBoundary
          label={t("决策卡 {0}", active.id)}
          resetKey={itemKey(active.deviceId, active.id)}
          variant="inline"
        >
          <DecisionCard
            key={itemKey(active.deviceId, active.id)}
            decision={active}
            client={transportFor(active.deviceId)}
            deviceLabel={deviceLabelOf(active.deviceId)}
            workspaceOf={(sessionId) => workspaceOf(active.deviceId, sessionId)}
            onAnswered={(id) => onAnswered(active.deviceId, id)}
            onOpenSession={(sessionId) => onOpenSession(active.deviceId, sessionId)}
            onOpenTask={(taskId, fallback) =>
              onOpenSession(
                active.deviceId,
                resolveTaskTip?.(active.deviceId, taskId) ?? fallback,
              )
            }
          />
        </ErrorBoundary>
      )}
      {sorted.length > 1 && (
        <div className={styles.queueHint}>
          {t("答完自动到下一张")}
        </div>
      )}
    </div>
  );
}

interface CardProps {
  decision: PendingDecision;
  client: FleetTransport | null;
  /** The device's display name where this card comes from; null for single device, badge doesn't render. */
  deviceLabel?: string | null;
  workspaceOf: (sessionId: string) => SessionInfo | undefined;
  onAnswered: (id: string) => void;
  onOpenSession: (sessionId: string) => void;
  onOpenTask?: (taskId: string, fallbackSessionId: string) => void;
}

/** Question kinds carry their own header; every other kind keeps a chip naming
 *  what is being asked (command approval, permission, plan…). */
const QUESTION_KINDS = new Set(["fleet-ask", "elicitation"]);

function DecisionCard({
  decision,
  client,
  deviceLabel,
  workspaceOf,
  onAnswered,
  onOpenSession,
  onOpenTask,
}: CardProps) {
  const req = decision.request;
  const session = workspaceOf(req.sessionId);
  const workspace = req.workspaceName || session?.workspaceName || "Fleet";
  // req.aiTitle already prefers the override (resolved server-side); the
  // session fallback must too, else a Codex card with no resolved req title
  // drops back to the raw first-prompt ai_title.
  const aiTitle = req.aiTitle || session?.titleOverride || session?.aiTitle;
  const taskRef = req.task ?? null;
  const taskTitle = taskRef?.taskTitle || aiTitle;

  // Answering over the robust req/reply path: the card is removed only once the
  // answer can no longer be lost (answerViaReq resolves) — either the desktop
  // replied, or the relay took custody of the frame and will hand it to the
  // desktop when it reconnects. Under a weak link the old fire-and-forget
  // `answer` would drop the frame, yet the card was removed optimistically — so
  // the desktop stayed blocked while the card vanished. Here a lost frame is
  // resent, and a final failure keeps the card so the boss can retry rather than
  // silently losing the answer.
  //
  // Note the relay-custody case is genuinely weaker than a desktop reply: the
  // card leaves this list before any session has acted on it. That is the right
  // trade — this phone's socket usually lives seconds, so demanding a desktop
  // round trip is what made answers unsendable while cards kept arriving.
  const [sending, setSending] = useState(false);
  const [sendFailed, setSendFailed] = useState(false);
  // The answer buttons live in half a dozen per-kind cards that all funnel into
  // `submit`; the card root records which button was tapped so the spinner can
  // land on that button without threading a pending flag through every kind.
  const lastTapped = useRef<HTMLButtonElement | null>(null);
  const [sendingFrom, setSendingFrom] = useState<HTMLButtonElement | null>(null);
  const submit = useCallback(
    (fields: Record<string, unknown>) => {
      if (!client || sending) return;
      setSendingFrom(lastTapped.current?.isConnected ? lastTapped.current : null);
      setSending(true);
      setSendFailed(false);
      client
        .answerViaReq(decision.kind, decision.id, fields)
        .then(() => onAnswered(decision.id))
        .catch(() => {
          // No delivery verdict (or the desktop rejected): never mark answered
          // without confirmation — that is the bug. Keep the card and surface it.
          setSending(false);
          setSendFailed(true);
        });
    },
    [client, decision.kind, decision.id, onAnswered, sending],
  );

  return (
    <div
      className={`${styles.card} ${sending ? styles.cardBusy : ""}`}
      aria-busy={sending}
      onClickCapture={(e) => {
        lastTapped.current = (e.target as Element).closest("button");
      }}
    >
      {sending &&
        sendingFrom &&
        createPortal(
          <span className={styles.tapSpinner}>
            <Spinner size={12} />
          </span>,
          sendingFrom,
        )}
      {/* 项目 › 任务 › 来自子任务: where the question comes from, in the
          vocabulary of the task list. Each crumb past the project opens what
          it names. */}
      <div className={styles.cardHead}>
        <nav className={styles.crumbs} aria-label={t("来源")}>
          <span className={styles.crumbProject}>{workspace}</span>
          {taskTitle && (
            <>
              <ChevronRight size={12} className={styles.crumbSep} aria-hidden="true" />
              <button
                className={styles.crumbLink}
                onClick={() =>
                  taskRef && onOpenTask
                    ? onOpenTask(taskRef.taskId, req.sessionId)
                    : session && onOpenSession(session.id)
                }
              >
                {taskTitle}
              </button>
            </>
          )}
          {taskRef?.subtaskId && (
            <>
              <ChevronRight size={12} className={styles.crumbSep} aria-hidden="true" />
              <button className={styles.crumbLink} onClick={() => onOpenSession(req.sessionId)}>
                {t("子任务 {0}", taskRef.subtaskTitle || t("（无标题）"))}
              </button>
            </>
          )}
        </nav>
        {/* In a merged inbox, you must see at once which device this card is from — the answer goes back to that device,
            and "which device the command was approved on" is itself part of the decision to approve. */}
        {deviceLabel && <span className={styles.deviceChip}>{deviceLabel}</span>}
      </div>
      {!QUESTION_KINDS.has(decision.kind) && (
        <span className={styles.kindChip} data-kind={decision.kind}>
          {t(KIND_LABEL[decision.kind] ?? decision.kind)}
        </span>
      )}
      {/* `in` rather than a field on the union: guard and permission prompts are
          not parkable (their timeout is a deny, not a pause), so they genuinely
          have no `parked` — the type says so, and it should keep saying so. */}
      {"parked" in req && req.parked === true && (
        <div className={styles.parkedBanner} role="status">
          <span className={styles.parkedBadge}>{t("已超时 · 任务已暂停")}</span>
          <span className={styles.parkedHint}>
            {t(
              "等待超时，Fleet 已经掐掉那一轮并把问题留了下来。回复后会带着你的答复唤醒任务继续。",
            )}
          </span>
        </div>
      )}
      {sending && (
        <div className={styles.sendingBanner} role="status">
          {t("发送中…等待桌面端确认收到")}
        </div>
      )}
      {sendFailed && (
        <div className={styles.sendFailBanner} role="alert">
          <CloudOff size={13} />
          <span>{t("发送失败,答复未送达,卡片已保留,请重试")}</span>
        </div>
      )}
      {decision.kind === "guard" && (
        <GuardCard request={req as GuardRequest} client={client} session={session} submit={submit} />
      )}
      {decision.kind === "permission-prompt" && (
        <PermissionCard request={req as PermissionPromptRequest} submit={submit} />
      )}
      {decision.kind === "plan-approval" && (
        <PlanCard request={req as PlanApprovalRequest} submit={submit} />
      )}
      {decision.kind === "a2ui-render" && (
        <A2uiCard request={req as A2uiRenderRequest} submit={submit} />
      )}
      {(decision.kind === "elicitation" || decision.kind === "fleet-ask") && (
        <QuestionsCard
          request={req as FleetAskRequest}
          isFleetAsk={decision.kind === "fleet-ask"}
          fromSubtask={!!taskRef?.subtaskId}
          client={client}
          session={session}
          submit={submit}
        />
      )}
    </div>
  );
}

// ── guard ────────────────────────────────────────────────────────────────────

function looksLikeSubcommand(tok: string): boolean {
  return /^[a-z][a-z0-9_-]*$/.test(tok);
}

/** `argv[0]` plus the first bare-word subcommand (git push / npm test),
 *  skipping flags and paths — same heuristic as the desktop panel. */
function computeLeafAllowPrefix(argv: string[]): string {
  const head = argv[0];
  if (!head) return "";
  const sub = argv.slice(1).find((t) => looksLikeSubcommand(t));
  return sub ? `${head} ${sub}` : head;
}

/** One prefix per AST leaf that fired the audit and isn't already covered;
 *  legacy payloads (no triggering flags) fall back to every leaf, and a
 *  missing AST falls back to the raw command's first line. */
function computeGuardAllowPrefixes(req: GuardRequest): string[] {
  const view = req.structuredCommand;
  if (view && view.leaves.length > 0) {
    const anyTriggering = view.leaves.some((leaf: CommandLeaf) => leaf.triggering === true);
    const eligible = anyTriggering
      ? view.leaves.filter((leaf) => leaf.triggering === true && leaf.already_allowed !== true)
      : view.leaves;
    const out: string[] = [];
    const seen = new Set<string>();
    for (const leaf of eligible) {
      const p = computeLeafAllowPrefix(leaf.argv);
      if (p && !seen.has(p)) {
        seen.add(p);
        out.push(p);
      }
    }
    if (out.length > 0) return out;
    if (anyTriggering) return []; // all triggering leaves already covered
  }
  const firstLine = req.command.split("\n")[0]?.trim() ?? "";
  const fallback = firstLine
    ? computeLeafAllowPrefix(firstLine.split(/\s+/).filter((t) => t.length > 0))
    : "";
  return fallback ? [fallback] : [];
}

/** Walk the transcript tail backwards for the last assistant prose — the same
 *  context the desktop's get_guard_context feeds the LLM analysis. */
function lastAssistantText(rows: RawMessage[]): string {
  for (let i = rows.length - 1; i >= 0; i--) {
    const msg = rows[i];
    if (msg.type !== "assistant" || msg.isSidechain) continue;
    const content = msg.message?.content;
    if (typeof content === "string") {
      if (content.trim()) return content.trim();
      continue;
    }
    if (!Array.isArray(content)) continue;
    const text = content
      .filter((b) => b.type === "text" && b.text?.trim())
      .map((b) => b.text)
      .join("\n\n");
    if (text) return text;
  }
  return "";
}

/** Auto-triggered LLM risk analysis for a guard card. */
function GuardAnalysis({
  request,
  client,
  session,
}: {
  request: GuardRequest;
  client: FleetTransport | null;
  session: SessionInfo | undefined;
}) {
  const [state, setState] = useState<"loading" | "unavailable" | string>("loading");
  const fired = useRef(false);

  useEffect(() => {
    if (!client || fired.current) return;
    fired.current = true;
    let cancelled = false;
    (async () => {
      let context = "";
      if (session?.jsonlPath) {
        try {
          const rows = await client.request<RawMessage[]>("tail", {
            path: session.jsonlPath,
            n: 20,
          });
          context = lastAssistantText(rows);
        } catch {
          // context is best-effort
        }
      }
      try {
        const { analysis } = await client.request<{ analysis: string }>(
          "guard_analyze",
          // Follow the app's language setting (defaults to device locale).
          { command: request.command, context, lang: getLang() },
          40_000, // the desktop-side LLM call itself may take up to 30s
        );
        if (!cancelled) setState(analysis);
      } catch {
        if (!cancelled) setState("unavailable");
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [client, request.command, request.id, session?.jsonlPath]);

  // No client means the request never goes out: nothing to wait for.
  if (state === "unavailable" || (state === "loading" && !client)) return null;
  return (
    <div className={styles.analysis}>
      <div className={styles.analysisHead}>{t("AI 风险分析")}</div>
      {state === "loading" ? (
        <SkeletonText lines={3} />
      ) : (
        <div className={styles.markdown}>
          <ReactMarkdown
            remarkPlugins={mdRemarkPlugins}
            rehypePlugins={mdRehypePlugins}
            components={mdComponents}
          >
            {normalizeSvgBlankLines(state)}
          </ReactMarkdown>
        </div>
      )}
    </div>
  );
}

function GuardCard({
  request,
  client,
  session,
  submit,
}: {
  request: GuardRequest;
  client: FleetTransport | null;
  session: SessionInfo | undefined;
  submit: (f: Record<string, unknown>) => void;
}) {
  const [reason, setReason] = useState("");
  const [showReason, setShowReason] = useState(false);
  const [prefixMenuOpen, setPrefixMenuOpen] = useState(false);
  const allowPrefixes = useMemo(() => computeGuardAllowPrefixes(request), [request]);
  const sourceTag = request.riskTags[0] ?? null;

  const alwaysAllow = (prefix: string) =>
    submit({ allow: true, alwaysAllow: { prefix, sourceTag } });

  return (
    <div>
      <StructuredCommand command={request.command} view={request.structuredCommand} />
      {request.riskTags.length > 0 && (
        <div className={styles.chipRow}>
          {request.riskTags.map((t) => (
            <span key={t} className={styles.riskChip}>
              {t}
            </span>
          ))}
        </div>
      )}
      <GuardAnalysis request={request} client={client} session={session} />
      {showReason && (
        <VoiceTextarea
          className={styles.reasonInput}
          placeholder={t("拒绝理由（可选，会转告给 AI）")}
          value={reason}
          onChange={setReason}
          rows={2}
        />
      )}
      {prefixMenuOpen && allowPrefixes.length > 1 && (
        <div className={styles.prefixMenu}>
          {allowPrefixes.map((p) => (
            <button key={p} className={styles.prefixItem} onClick={() => alwaysAllow(p)}>
              {t("总是允许")} <code>{p}</code>
            </button>
          ))}
        </div>
      )}
      <div className={styles.actions}>
        <button
          className={styles.dangerButton}
          onClick={() => {
            if (!showReason) {
              setShowReason(true);
              return;
            }
            submit({ allow: false, reason: reason || undefined });
          }}
        >
          {showReason ? t("确认拒绝") : t("拒绝")}
        </button>
        {allowPrefixes.length > 0 && (
          <button
            className={styles.ghostButton}
            onClick={() => {
              if (allowPrefixes.length === 1) alwaysAllow(allowPrefixes[0]);
              else setPrefixMenuOpen((v) => !v);
            }}
          >
            {allowPrefixes.length === 1 ? t("总是允许 {0}", allowPrefixes[0]) : t("总是允许…")}
          </button>
        )}
        <button className={styles.primaryButton} onClick={() => submit({ allow: true })}>
          {t("允许")}
        </button>
      </div>
    </div>
  );
}

// ── permission-prompt ────────────────────────────────────────────────────────

function PermissionCard({
  request,
  submit,
}: {
  request: PermissionPromptRequest;
  submit: (f: Record<string, unknown>) => void;
}) {
  const [reason, setReason] = useState("");
  const [showReason, setShowReason] = useState(false);
  const [showRaw, setShowRaw] = useState(false);
  const input = useMemo<Record<string, unknown>>(
    () =>
      request.toolInput && typeof request.toolInput === "object"
        ? (request.toolInput as Record<string, unknown>)
        : {},
    [request.toolInput],
  );
  const primary = useMemo(() => permissionPrimary(request.toolName, input), [request.toolName, input]);
  const rawJson = useMemo(() => {
    try {
      return JSON.stringify(request.toolInput, null, 2);
    } catch {
      return String(request.toolInput);
    }
  }, [request.toolInput]);
  const mcpServer = mcpServerOf(request.toolName);
  const primaryKeyCount = primary.kind === "pattern" && primary.path ? 2 : 1;
  const hasExtraParams = primary.kind !== "json" && Object.keys(input).length > primaryKeyCount;
  return (
    <div>
      <div className={styles.toolName}>
        {t("工具：")}
        <code>{request.toolName}</code>
      </div>
      {primary.kind === "file" ? (
        <div className={styles.permFile}>
          <div className={styles.permFileHead}>
            <span className={styles.permFileIcon} aria-hidden>
              {fileExtIcon(primary.path)}
            </span>
            <span className={styles.permFileName}>{basename(primary.path)}</span>
          </div>
          <div className={styles.permFilePath}>{primary.path}</div>
        </div>
      ) : primary.kind === "pattern" ? (
        <pre className={styles.command}>
          {primary.path ? `${primary.text}\n${t("位于")} ${primary.path}` : primary.text}
        </pre>
      ) : (
        primary.text &&
        primary.text !== "null" &&
        primary.text !== "{}" && <pre className={styles.command}>{truncate(primary.text, 6000)}</pre>
      )}
      {hasExtraParams && (
        <button type="button" className={styles.rawToggle} onClick={() => setShowRaw((v) => !v)}>
          {showRaw ? t("隐藏参数详情") : t("查看参数详情")}
        </button>
      )}
      {hasExtraParams && showRaw && <pre className={styles.command}>{truncate(rawJson, 6000)}</pre>}
      {showReason && (
        <VoiceTextarea
          className={styles.reasonInput}
          placeholder={t("拒绝理由（可选）")}
          value={reason}
          onChange={setReason}
          rows={2}
        />
      )}
      <div className={styles.actions}>
        <button
          className={styles.dangerButton}
          onClick={() => {
            if (!showReason) {
              setShowReason(true);
              return;
            }
            submit({ allow: false, reason: reason || undefined });
          }}
        >
          {showReason ? t("确认拒绝") : t("拒绝")}
        </button>
        {canAlwaysAllowTool(request.toolName) && (
          // Grants exactly this tool for every Fleet session; the `fleet mcp`
          // gate persists it on reading the `always_allow` response.
          <button
            className={styles.ghostButton}
            onClick={() => submit({ allow: true, alwaysAllow: true })}
          >
            {t("始终允许")}
          </button>
        )}
        <button className={styles.primaryButton} onClick={() => submit({ allow: true })}>
          {t("允许")}
        </button>
      </div>
      {/* On its own row: it covers every tool of the server, writes included. */}
      {mcpServer && (
        <div className={styles.actions}>
          <button
            className={styles.ghostButton}
            onClick={() => submit({ allow: true, alwaysAllow: true, alwaysAllowServer: true })}
          >
            {t("始终允许整个 {0} 服务（含写操作）", mcpServer)}
          </button>
        </div>
      )}
    </div>
  );
}

// ── plan-approval ────────────────────────────────────────────────────────────

function PlanCard({
  request,
  submit,
}: {
  request: PlanApprovalRequest;
  submit: (f: Record<string, unknown>) => void;
}) {
  const [expanded, setExpanded] = useState(false);
  const [rejecting, setRejecting] = useState(false);
  const [feedback, setFeedback] = useState("");
  const [editing, setEditing] = useState(false);
  const [editedPlan, setEditedPlan] = useState(request.planContent);
  const long = request.planContent.length > 600;
  const content = expanded || !long ? request.planContent : request.planContent.slice(0, 600);
  const edited = editing && editedPlan.trim() !== request.planContent.trim();
  return (
    <div>
      {request.planFilePath && <div className={styles.planPath}>{request.planFilePath}</div>}
      {editing ? (
        <textarea
          className={styles.planEditor}
          value={editedPlan}
          onChange={(e) => setEditedPlan(e.target.value)}
          rows={12}
        />
      ) : (
        <div className={styles.markdown}>
          <ReactMarkdown
            remarkPlugins={mdRemarkPlugins}
            rehypePlugins={mdRehypePlugins}
            components={mdComponents}
          >
            {normalizeSvgBlankLines(content)}
          </ReactMarkdown>
          {long && (
            <button className={styles.expandButton} onClick={() => setExpanded((v) => !v)}>
              {expanded ? t("收起") : t("展开完整方案")}
            </button>
          )}
        </div>
      )}
      <button
        className={styles.editToggle}
        onClick={() =>
          setEditing((v) => {
            // Leaving edit mode discards the draft (desktop "Cancel edit"
            // semantics) — otherwise a stale draft looks kept but never sends.
            if (v) setEditedPlan(request.planContent);
            return !v;
          })
        }
      >
        {editing ? (
          t("放弃编辑")
        ) : (
          <>
            <Pencil size={13} />
            {t("编辑方案")}
          </>
        )}
      </button>
      {rejecting && (
        <VoiceTextarea
          className={styles.reasonInput}
          placeholder={t("驳回意见（会转告给 AI 修改方案）")}
          value={feedback}
          onChange={setFeedback}
          rows={3}
        />
      )}
      <div className={styles.actions}>
        <button
          className={styles.dangerButton}
          onClick={() => {
            if (!rejecting) {
              setRejecting(true);
              return;
            }
            submit({ decision: "reject", feedback: feedback || undefined });
          }}
        >
          {rejecting ? t("确认驳回") : t("驳回")}
        </button>
        <button
          className={styles.primaryButton}
          onClick={() =>
            submit(
              edited
                ? { decision: "approve", editedPlan }
                : { decision: "approve" },
            )
          }
        >
          {edited ? t("批准已编辑版") : t("批准")}
        </button>
      </div>
    </div>
  );
}

// ── a2ui-render ──────────────────────────────────────────────────────────────

/** Best-effort text scrape of an A2UI message tree, so the placeholder card
 *  can hint at what the surface asks instead of showing an opaque blob. */
function extractA2uiTexts(tree: unknown, out: string[] = []): string[] {
  if (out.length >= 8 || tree === null || typeof tree !== "object") return out;
  if (Array.isArray(tree)) {
    for (const item of tree) extractA2uiTexts(item, out);
    return out;
  }
  for (const [key, value] of Object.entries(tree as Record<string, unknown>)) {
    if (out.length >= 8) break;
    if (typeof value === "string") {
      if ((key === "text" || key === "label" || key === "title") && value.trim()) {
        out.push(value.trim());
      }
    } else {
      extractA2uiTexts(value, out);
    }
  }
  return out;
}

/** fleet__render_a2ui placeholder: the mobile client cannot render the A2UI
 *  surface (no @a2ui runtime), but it must never swallow the decision — show
 *  what we can and let Boss cancel so the agent isn't left waiting blind. */
function A2uiCard({
  request,
  submit,
}: {
  request: A2uiRenderRequest;
  submit: (f: Record<string, unknown>) => void;
}) {
  const [cancelling, setCancelling] = useState(false);
  const texts = useMemo(() => extractA2uiTexts(request.messageTree), [request.messageTree]);
  return (
    <div>
      <div className={styles.a2uiNotice}>
        {t("Agent 发来一张自定义界面（A2UI）。移动端暂不支持渲染，请在桌面端处理这张卡。")}
      </div>
      {texts.length > 0 && (
        <ul className={styles.a2uiTexts}>
          {texts.map((t, i) => (
            <li key={i}>{truncate(t, 120)}</li>
          ))}
        </ul>
      )}
      <div className={styles.actions}>
        <button
          className={styles.dangerButton}
          onClick={() => {
            if (!cancelling) {
              setCancelling(true);
              return;
            }
            submit({ cancelled: true, actionContext: {} });
          }}
        >
          {cancelling ? t("确认取消这张卡") : t("取消（告知 agent）")}
        </button>
      </div>
    </div>
  );
}

// ── the user's last input ───────────────────────────────────────────────────
// Port of the desktop's useLastUserInput: what the *user* last said before this
// question — the prompt they typed, or the answer they gave to the previous
// card — shown above the question so the round's starting point stays visible.

const TRANSCRIPT_TAIL = 200;
const MAX_CHARS = 4000;
// Question labels are clipped to one short line — an ask-family answer key is
// the question's whole body, which is often an entire report.
const MAX_LABEL_CHARS = 48;

function isAskToolName(name: string): boolean {
  return (
    name === "AskUserQuestion" ||
    name === "ExitPlanMode" ||
    name === "mcp__fleet__fleet__render_a2ui" ||
    name.includes("fleet__ask")
  );
}

function blocksOf(msg: RawMessage): ContentBlock[] {
  const content = msg.message?.content;
  return Array.isArray(content) ? content : [];
}

/** Strip the machinery Claude Code wraps around a typed prompt — system-reminder
 *  blocks (hook context, memory recalls) and slash-command envelopes — plus the
 *  composer's own trailing `Context files:` block, which is a wall of absolute
 *  attachment paths, not something the user said. */
export function stripPromptEnvelope(text: string): string {
  const stripped = text
    .replace(/<system-reminder>[\s\S]*?<\/system-reminder>/g, "")
    .replace(/<command-(name|message|args)>[\s\S]*?<\/command-\1>/g, "")
    .replace(/<local-command-std(out|err)>[\s\S]*?<\/local-command-std\1>/g, "")
    .trim();
  return splitContextFiles(stripped).body.trim();
}

/** Shorten an answer key into a one-line question label. `fleet__ask` keys are
 *  the question's whole body — a TTS summary line, a `---` separator, then the
 *  report — so the first line is the closest thing to a title. */
/** Marks an agent puts on the option it recommends. */
const RECOMMENDED_MARK = /[(（]\s*(recommended|推荐)\s*[)）]/i;

/** Which option is the recommended one: the first carrying a recommended mark,
 *  else the first option — agents list their pick first, and that is the one
 *  answered about half the time. */
export function recommendedIndex(options: ReadonlyArray<{ label: string }>): number {
  const marked = options.findIndex((o) => RECOMMENDED_MARK.test(o.label));
  return marked >= 0 ? marked : 0;
}

/** A one-tap card: a single single-select question with options and no form.
 *  Tapping an option is the whole answer. */
export function isQuickAnswer(
  questions: ReadonlyArray<{
    multiSelect?: boolean | null;
    options?: ReadonlyArray<unknown> | null;
    formFields?: ReadonlyArray<unknown> | null;
  }>,
): boolean {
  if (questions.length !== 1) return false;
  const q = questions[0];
  return !q.multiSelect && (q.options?.length ?? 0) > 0 && (q.formFields?.length ?? 0) === 0;
}

export function answerLabel(key: string): string {
  const head = key.split(/\n---\n/)[0].split("\n")[0];
  const plain = head.replace(/[*`#>]/g, "").replace(/\s+/g, " ").trim();
  return plain.length > MAX_LABEL_CHARS ? `${plain.slice(0, MAX_LABEL_CHARS)}…` : plain;
}

/** `fleet__ask` / `AskUserQuestion` answer payloads are
 *  `{"answers": {<question body>: <value>}}` — each key is clipped to a short
 *  label and paired with its value. Anything else falls back to one unlabelled
 *  entry holding the raw text. */
export function formatAnswer(raw: string): AnswerEntry[] {
  try {
    const parsed = JSON.parse(raw) as unknown;
    if (parsed && typeof parsed === "object") {
      const answers = (parsed as { answers?: unknown }).answers;
      if (answers && typeof answers === "object") {
        const out: AnswerEntry[] = [];
        for (const [key, v] of Object.entries(answers as Record<string, unknown>)) {
          const value = (typeof v === "string" ? v : JSON.stringify(v)).trim();
          if (!value) continue;
          const label = answerLabel(key);
          out.push({ label: label === value ? "" : label, value });
        }
        if (out.length) return out;
      }
    }
  } catch {
    // Not JSON — fall through to the raw text.
  }
  return raw ? [{ label: "", value: raw }] : [];
}

function clampText(text: string): string {
  return text.length > MAX_CHARS ? `${text.slice(0, MAX_CHARS)}…` : text;
}

export interface AnswerEntry {
  label: string;
  value: string;
}

export interface LastUserInput {
  kind: "prompt" | "answer";
  /** Flat text — the prompt itself, or the answer values joined. */
  text: string;
  /** Per-question breakdown; only set when `kind === "answer"`. */
  answers?: AnswerEntry[];
}

/** Walk backwards to the user's last real input: a typed prompt, or their
 *  answer to the previous ask-family card (plain Bash/Read tool_results and
 *  failed ask calls are NOT user input). */
export function findLastUserInput(messages: RawMessage[]): LastUserInput | null {
  const toolNameById = new Map<string, string>();
  for (const m of messages) {
    for (const b of blocksOf(m)) {
      if (b.type === "tool_use" && b.id && b.name) toolNameById.set(b.id, b.name);
    }
  }
  for (let i = messages.length - 1; i >= 0; i--) {
    const msg = messages[i];
    if (msg.type !== "user" || !msg.message) continue;
    // Harness-injected `role=user` records are not the user speaking — see the
    // desktop twin in claw-fleet-desktop/app/hooks/useLastUserInput.ts. The
    // common one is the companion row next to an image tool_result
    // ("[Image: original 2560x1640, displayed at …]"), which would otherwise
    // shadow the prompt the user actually typed.
    if (msg.isMeta) continue;
    const content = msg.message.content;
    if (typeof content === "string") {
      const text = stripPromptEnvelope(content);
      if (text) return { kind: "prompt", text: clampText(text) };
      continue;
    }
    const blocks = blocksOf(msg);
    const typed = blocks
      .filter((b) => b.type === "text" && b.text)
      .map((b) => stripPromptEnvelope(b.text as string))
      .filter(Boolean)
      .join("\n")
      .trim();
    if (typed) return { kind: "prompt", text: clampText(typed) };
    for (const b of blocks) {
      if (b.type !== "tool_result" || !b.tool_use_id) continue;
      // A failed ask call was never actually answered — keep looking further back.
      if (b.is_error) continue;
      const name = toolNameById.get(b.tool_use_id);
      if (!name || !isAskToolName(name)) continue;
      const content = b.content as ContentBlock[] | string | undefined;
      const raw =
        typeof content === "string"
          ? content.trim()
          : (Array.isArray(content) ? content : [])
              .filter((c) => c.type === "text" && c.text)
              .map((c) => c.text as string)
              .join("\n")
              .trim();
      const answers = formatAnswer(raw).map((a) => ({
        label: a.label,
        value: clampText(a.value),
      }));
      if (answers.length) {
        return { kind: "answer", text: answers.map((a) => a.value).join("\n"), answers };
      }
    }
  }
  return null;
}

function LastUserInputBlock({
  session,
  client,
}: {
  session: SessionInfo | undefined;
  client: FleetTransport | null;
}) {
  const [input, setInput] = useState<LastUserInput | null>(null);
  const canFetch = !!client && !!session?.jsonlPath;
  // The tail is in flight: hold the block's place above the question instead of
  // popping it in later. A failed or empty read ends it (block stays absent).
  const [loading, setLoading] = useState(canFetch);
  useEffect(() => {
    if (!client || !session?.jsonlPath) return;
    let cancelled = false;
    setLoading(true);
    client
      .request<RawMessage[]>("tail", { path: session.jsonlPath, n: TRANSCRIPT_TAIL })
      .then((rows) => {
        if (!cancelled) setInput(findLastUserInput(rows));
      })
      .catch(() => {})
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [client, session?.jsonlPath]);

  if (!input && loading && canFetch) {
    return (
      <div className={styles.preceding}>
        <SkeletonText lines={2} />
      </div>
    );
  }
  if (!input) return null;
  return (
    <div className={styles.preceding}>
      <div className={styles.precedingLabel}>
        {input.kind === "answer" ? t("你上一轮的回答") : t("你上一轮说的")}
      </div>
      <div className={styles.precedingBody}>
        {(input.answers ?? [{ label: "", value: input.text }]).map((a, i) => (
          <div key={i} className={styles.precedingQa}>
            {a.label ? <div className={styles.precedingQ}>{a.label}</div> : null}
            <div className={styles.markdown}>
              <ReactMarkdown
                remarkPlugins={mdRemarkPlugins}
                rehypePlugins={mdRehypePlugins}
                components={mdComponents}
              >
                {normalizeSvgBlankLines(a.value)}
              </ReactMarkdown>
            </div>
          </div>
        ))}
      </div>
    </div>
  );
}

// ── elicitation / fleet-ask ──────────────────────────────────────────────────

function QuestionsCard({
  request,
  isFleetAsk,
  fromSubtask,
  client,
  session,
  submit,
}: {
  request: FleetAskRequest;
  isFleetAsk: boolean;
  /** The card comes from a sub-task: finishing the task belongs to the main
   *  conversation alone, so the terminal finish/abandon button is not drawn. */
  fromSubtask: boolean;
  client: FleetTransport | null;
  session: SessionInfo | undefined;
  submit: (f: Record<string, unknown>) => void;
}) {
  // Side questions from inside the question — a long-press, or a tap on one of
  // the agent's `[?text]` marks, brings up the same bar the transcript has; the
  // answer lands under the question (see DecisionExplainMarks).
  const explainMarks = useDecisionExplainMarks(client, session);
  const questionBodyRef = useRef<HTMLDivElement>(null);
  // question text → selected option labels
  const [selections, setSelections] = useState<Record<string, string[]>>({});
  const [custom, setCustom] = useState<Record<string, string>>({});
  // question text → user flipped a single-select into multi-select
  const [multiOverride, setMultiOverride] = useState<Record<string, boolean>>({});
  // question text → uploaded attachments appended to the answer as @path
  const [attachments, setAttachments] = useState<Record<string, Attachment[]>>({});
  // path → `blob:` URL of the bytes just picked, so the thumbnail is instant and
  // costs no round trip. A card lives and dies inside one page life, so unlike
  // the composer's draft there is no restore path to fall back from.
  const previews = useRef(new Map<string, string>());
  const [uploadingQ, setUploadingQ] = useState<string | null>(null);
  const [form, setForm] = useState<Record<string, string>>(() => {
    const init: Record<string, string> = {};
    for (const q of request.questions) {
      for (const f of q.formFields ?? []) {
        if (f.default !== undefined && f.default !== null) init[f.name] = String(f.default);
        else if (f.kind === "checkbox") init[f.name] = "false";
        else if (f.kind === "range") init[f.name] = String(f.min ?? 0);
      }
    }
    return init;
  });
  const [error, setError] = useState<string | null>(null);
  // Stepped wizard over 2+ questions, mirroring the desktop panel.
  const [step, setStep] = useState(0);
  // `${question} ${label}` → preview expanded before selection.
  const [previewOpen, setPreviewOpen] = useState<Record<string, boolean>>({});

  // Same head-off-screen problem one level down: the "previous/next question" buttons and the
  // step dots sit below a long question, so stepping leaves the next question's
  // header scrolled past. Snap back on every step change, like the card-level
  // effect above.
  useEffect(() => {
    if (window.scrollY === 0) return;
    window.scrollTo({ top: 0, behavior: "smooth" });
  }, [step]);

  /** Desktop `hasAnswer`: option / custom text / attachment / form-only,
   *  with required form fields filled. Gates Next/Submit instead of erroring
   *  after the fact. */
  const answeredQuestion = (q: ElicitationQuestion | FleetAskQuestion): boolean => {
    const picked = selections[q.question] ?? [];
    // Custom text is always live now (the "Other" box is always visible), so it
    // folds into the answer whenever non-empty — matching the desktop panel's
    // always-present composer instead of the old "其他…" toggle sentinel.
    const customText = (custom[q.question] ?? "").trim();
    const atts = attachments[q.question] ?? [];
    const fields = (q as FleetAskQuestion).formFields ?? [];
    const requiredOk = fields.every((f) => !f.required || (form[f.name] ?? "").trim());
    const answered =
      picked.length > 0 || customText.length > 0 || atts.length > 0 || fields.length > 0;
    return answered && requiredOk;
  };

  /** Desktop's per-option pencil: seed the Other composer with the option's
   *  text so it can be tweaked instead of retyped. */
  const editToOther = (q: ElicitationQuestion | FleetAskQuestion, o: { label: string; description?: string }) => {
    // Just seed the always-visible "Other" box; its non-empty text is enough to
    // count as an answer (same as desktop's pencil → composer flow).
    setCustom((p) => ({
      ...p,
      [q.question]: o.description ? `${o.label} — ${o.description}` : o.label,
    }));
  };

  const toggle = (q: ElicitationQuestion | FleetAskQuestion, label: string) => {
    const effectiveMulti = q.multiSelect || multiOverride[q.question] === true;
    setSelections((prev) => {
      const cur = prev[q.question] ?? [];
      if (effectiveMulti) {
        return {
          ...prev,
          [q.question]: cur.includes(label) ? cur.filter((l) => l !== label) : [...cur, label],
        };
      }
      return { ...prev, [q.question]: cur.includes(label) ? [] : [label] };
    });
  };

  const flipMultiOverride = (q: ElicitationQuestion | FleetAskQuestion) => {
    setMultiOverride((prev) => {
      const next = !prev[q.question];
      if (!next) {
        // Back to single-select: trim selections to at most one.
        setSelections((sel) => {
          const cur = sel[q.question] ?? [];
          return cur.length > 1 ? { ...sel, [q.question]: [cur[0]] } : sel;
        });
      }
      return { ...prev, [q.question]: next };
    });
  };

  const addQuestionFiles = async (question: string, files: FileList | null) => {
    if (!client || !files || files.length === 0) return;
    setUploadingQ(question);
    try {
      const uploaded = await uploadAttachmentFiles(client, files);
      setAttachments((prev) => {
        const cur = prev[question] ?? [];
        const next = [...cur];
        for (const { previewUrl, ...a } of uploaded) {
          if (previewUrl) previews.current.set(a.path, previewUrl);
          if (!next.some((x) => x.path === a.path)) next.push(a);
        }
        return { ...prev, [question]: next };
      });
    } catch (e) {
      window.alert(e instanceof Error ? e.message : t("附件上传失败"));
    } finally {
      setUploadingQ(null);
    }
  };

  // v3 决策卡:fleet__ask 的那颗结束按钮是一等的、永远在的,不占 options 名额。
  // agent 的 `taskComplete` 只决定它是「结束任务」(会话记成功) 还是「放弃任务」
  // (会话记未完成)。elicitation 没有这个轴 —— 只有「等待输入」时弹出的任务完成卡
  // (turnCompletion) 另有一颗独立的「结束任务」按钮,与「拒绝回答」并排,永远记成
  // completed;agent 中途提问的那种卡保持原样。
  const taskComplete = isFleetAsk && (request as FleetAskRequest).taskComplete === true;
  const doSubmit = (declined: boolean, terminal = false) => {
    if (declined) {
      submit(
        isFleetAsk
          ? {
              cancelled: true,
              answers: {},
              taskOutcome: taskComplete ? "completed" : "abandoned",
            }
          : terminal
            ? { declined: true, answers: {}, taskOutcome: "completed" }
            : { declined: true, answers: {} },
      );
      return;
    }
    const answers: Record<string, string> = {};
    for (const q of request.questions) {
      const picked = selections[q.question] ?? [];
      // The "Other" box is always live; its non-empty text folds into the
      // answer alongside any picked options, mirroring the desktop composer.
      const customText = (custom[q.question] ?? "").trim();
      const parts = [...picked];
      if (customText) parts.push(customText);
      const atts0 = attachments[q.question] ?? [];
      const hasForm = (q.formFields?.length ?? 0) > 0;
      // Desktop gates submit on option / custom text / attachment (form-only
      // questions are covered by the required-field pass below).
      if (parts.length === 0 && atts0.length === 0 && !hasForm) {
        setError(t("「{0}」还没有作答", q.header || truncate(q.question, 20)));
        return;
      }
      let answer = parts.join(", ");
      // Same marker string the desktop appends when the user flipped a
      // single-select question into multi-select.
      if (answer && multiOverride[q.question] === true && !q.multiSelect) {
        answer = `${answer} [用户将此题从单选改为多选 / user switched this question from single-select to multi-select]`;
      }
      const atts = attachments[q.question] ?? [];
      if (atts.length > 0) {
        const mentions = atts.map((a) => `@${a.path}`).join(" ");
        answer = answer ? `${answer} ${mentions}` : mentions;
      }
      if (answer) answers[q.question] = answer;
    }
    for (const q of request.questions) {
      for (const f of q.formFields ?? []) {
        const v = form[f.name] ?? "";
        if (f.required && !v.trim()) {
          setError(t("「{0}」是必填项", f.label));
          return;
        }
        answers[f.name] = v;
      }
    }
    submit(isFleetAsk ? { cancelled: false, answers } : { declined: false, answers });
  };

  const total = request.questions.length;
  const multiQ = total > 1;
  const qi = Math.min(step, total - 1);
  const allAnswered = request.questions.every(answeredQuestion);
  const quick =
    isQuickAnswer(request.questions) && multiOverride[request.questions[0].question] !== true;

  /** Quick mode: the tapped option is the answer, sent at once. Attachments
   *  already picked ride along, as they would with 提交. */
  const answerWith = (q: ElicitationQuestion | FleetAskQuestion, label: string) => {
    const atts = attachments[q.question] ?? [];
    const mentions = atts.map((a) => `@${a.path}`).join(" ");
    const answers = { [q.question]: mentions ? `${label} ${mentions}` : label };
    submit(isFleetAsk ? { cancelled: false, answers } : { declined: false, answers });
  };

  return (
    <div>
      <LastUserInputBlock session={session} client={client} />
      {multiQ && (
        <div className={styles.stepBar}>
          <span className={styles.stepLabel}>
            {t("第 {0} / {1} 题", qi + 1, total)}
          </span>
          <div className={styles.stepDots}>
            {request.questions.map((qq, i) => (
              <button
                key={i}
                className={styles.stepDot}
                data-state={i === qi ? "active" : answeredQuestion(qq) ? "done" : "todo"}
                onClick={() => setStep(i)}
                aria-label={t("第 {0} 题", i + 1)}
              />
            ))}
          </div>
        </div>
      )}
      {[request.questions[qi]].map((q) => (
        <div key={qi} className={styles.question}>
          {q.header && <div className={styles.questionHeader}>{q.header}</div>}
          {/* Stamped like a transcript row so `readAssistantSelection` accepts a
              selection here; the index is the question's, the anchor sent is empty. */}
          <div ref={questionBodyRef} className={styles.markdown} data-role="assistant" data-msg-idx={qi}>
            <ReactMarkdown
              remarkPlugins={mdRemarkPlugins}
              rehypePlugins={mdRehypePlugins}
              components={mdComponents}
            >
              {normalizeSvgBlankLines(stripTtsDivider(q.question))}
            </ReactMarkdown>
          </div>
          {explainMarks.enabled && (
            <FlipConditionsButton explain={explainMarks} question={stripTtsDivider(q.question)} msgIdx={qi} />
          )}
          <SelectionAskBar
            scroller={questionBodyRef}
            enabled={explainMarks.enabled}
            busy={explainMarks.busy}
            onAsk={explainMarks.ask}
          />
          <DecisionExplainAnswers
            answers={explainMarks.answers}
            busy={explainMarks.busy}
            onDismiss={explainMarks.dismiss}
            onFollowUp={explainMarks.followUp}
          />
          {isFleetAsk && (q as FleetAskQuestion).html && (
            <HtmlPreview
              html={(q as FleetAskQuestion).html!}
              images={(q as FleetAskQuestion).images}
              requestId={request.id}
              qidx={qi}
              client={client}
            />
          )}
          {isFleetAsk && !(q as FleetAskQuestion).html && (q as FleetAskQuestion).images?.length ? (
            <ImageGallery
              images={(q as FleetAskQuestion).images!}
              requestId={request.id}
              qidx={qi}
              client={client}
            />
          ) : null}
          {quick &&
            (() => {
              const opts = q.options ?? [];
              const rec = recommendedIndex(opts);
              // The recommended option leads, as a filled button; the rest follow
              // in the agent's order as outlined ones.
              const ordered = [opts[rec], ...opts.filter((_, i) => i !== rec)];
              return ordered.map((o, i) => (
                <div key={o.label}>
                  <button
                    className={styles.quickOption}
                    data-primary={i === 0}
                    onClick={() => answerWith(q, o.label)}
                  >
                    <span className={styles.optionLabel}>{o.label}</span>
                    {o.description && <span className={styles.optionDesc}>{o.description}</span>}
                  </button>
                  {o.preview && (
                    <button
                      className={styles.quickPreviewToggle}
                      onClick={() =>
                        setPreviewOpen((p) => ({
                          ...p,
                          [`${q.question} ${o.label}`]: !p[`${q.question} ${o.label}`],
                        }))
                      }
                    >
                      <Eye size={13} />
                      {t("预览此选项")}
                    </button>
                  )}
                  {explainMarks.enabled && (
                    <SteelmanButton
                      explain={explainMarks}
                      question={stripTtsDivider(q.question)}
                      option={o}
                      msgIdx={qi}
                      variant="link"
                      className={styles.quickPreviewToggle}
                    />
                  )}
                  {o.preview && previewOpen[`${q.question} ${o.label}`] && (
                    <div className={styles.optionPreview}>
                      <ReactMarkdown
                        remarkPlugins={mdRemarkPlugins}
                        rehypePlugins={mdRehypePlugins}
                        components={mdComponents}
                      >
                        {normalizeSvgBlankLines(o.preview)}
                      </ReactMarkdown>
                    </div>
                  )}
                </div>
              ));
            })()}
          {!quick && (q.options ?? []).map((o) => {
            const selected = (selections[q.question] ?? []).includes(o.label);
            const previewKey = `${q.question} ${o.label}`;
            // Desktop shows a focused option's preview BEFORE selection (the
            // point of preview is comparing candidates); no hover on touch,
            // so an explicit toggle stands in.
            const previewShown = o.preview ? selected || previewOpen[previewKey] === true : false;
            return (
              <div key={o.label}>
                <div className={styles.optionRow}>
                  <button
                    className={styles.option}
                    data-selected={selected}
                    onClick={() => toggle(q, o.label)}
                  >
                    {/* No leading radio/checkbox mark — selection reads from the
                        card's coral border + soft fill, matching desktop's clean
                        option cards. */}
                    <span className={styles.optionBody}>
                      <span className={styles.optionLabel}>{o.label}</span>
                      {o.description && <span className={styles.optionDesc}>{o.description}</span>}
                    </span>
                  </button>
                  <div className={styles.optionSide}>
                    {o.preview && (
                      <button
                        className={styles.optionSideBtn}
                        data-active={previewShown}
                        onClick={() =>
                          setPreviewOpen((p) => ({ ...p, [previewKey]: !previewShown }))
                        }
                        aria-label={t("预览此选项")}
                      >
                        <Eye size={14} />
                      </button>
                    )}
                    {explainMarks.enabled && (
                      <SteelmanButton
                        explain={explainMarks}
                        question={stripTtsDivider(q.question)}
                        option={o}
                        msgIdx={qi}
                        variant="side"
                        className={`${styles.optionSideBtn} ${styles.optionSideText}`}
                      />
                    )}
                    <button
                      className={styles.optionSideBtn}
                      onClick={() => editToOther(q, o)}
                      aria-label={t("编辑此选项（复制到「其他」）")}
                    >
                      <Pencil size={14} />
                    </button>
                  </div>
                </div>
                {previewShown && o.preview && (
                  <div className={styles.optionPreview}>
                    <ReactMarkdown
                      remarkPlugins={mdRemarkPlugins}
            rehypePlugins={mdRehypePlugins}
                      components={mdComponents}
                    >
                      {normalizeSvgBlankLines(o.preview)}
                    </ReactMarkdown>
                  </div>
                )}
              </div>
            );
          })}
          {/* Always-visible "Other" composer — mirrors the desktop panel: a
              labelled bordered box with an inline `+` attach button and a
              borderless textarea. Its non-empty text folds into the answer, so
              no explicit "其他…" toggle is needed. Option-less questions drop
              the label and let the box stand as the primary answer surface. */}
          <OtherComposer
            label={!quick && (q.options?.length ?? 0) > 0 ? t("其他") : undefined}
            placeholder={
              quick
                ? t("或者直接说……")
                : (q.options?.length ?? 0) > 0
                  ? t("自定义回答")
                  : t("自由回答…")
            }
            value={custom[q.question] ?? ""}
            onChange={(v) => setCustom((p) => ({ ...p, [q.question]: v }))}
            question={q.question}
            attachments={attachments[q.question] ?? []}
            uploading={uploadingQ === q.question}
            client={client}
            previews={previews.current}
            onPick={(files) => void addQuestionFiles(q.question, files)}
            onRemove={(path) => {
              const url = previews.current.get(path);
              if (url) {
                URL.revokeObjectURL(url);
                previews.current.delete(path);
              }
              setAttachments((prev) => ({
                ...prev,
                [q.question]: (prev[q.question] ?? []).filter((a) => a.path !== path),
              }));
            }}
          />
          {(q.options?.length ?? 0) > 0 && !q.multiSelect && (
            <div className={styles.questionTools}>
              <button
                className={styles.toolToggle}
                data-active={multiOverride[q.question] === true}
                onClick={() => flipMultiOverride(q)}
              >
                {multiOverride[q.question] ? t("已改为多选") : t("改为多选")}
              </button>
            </div>
          )}
          {(q.formFields ?? []).map((f) => (
            <FormFieldControl
              key={f.name}
              field={f}
              value={form[f.name] ?? ""}
              onChange={(v) => setForm((p) => ({ ...p, [f.name]: v }))}
            />
          ))}
        </div>
      ))}
      {error && <div className={styles.error}>{error}</div>}
      <div className={styles.actions}>
        {!fromSubtask &&
          !isFleetAsk &&
          (request as ElicitationRequest).turnCompletion === true && (
            <button
              className={`${styles.ghostButton} ${styles.finishButton}`}
              onClick={() => doSubmit(true, true)}
            >
              {t("结束任务")}
            </button>
          )}
        {!(fromSubtask && isFleetAsk) && (
          <button
            className={`${styles.ghostButton} ${
              isFleetAsk ? (taskComplete ? styles.finishButton : styles.abandonButton) : ""
            }`}
            onClick={() => doSubmit(true)}
          >
            {isFleetAsk ? (taskComplete ? t("结束任务") : t("放弃任务")) : t("拒绝回答")}
          </button>
        )}
        {multiQ && qi > 0 && (
          <button className={styles.ghostButton} onClick={() => setStep(qi - 1)}>
            {t("上一题")}
          </button>
        )}
        {multiQ && qi < total - 1 ? (
          <button
            className={styles.primaryButton}
            disabled={!answeredQuestion(request.questions[qi])}
            onClick={() => setStep(qi + 1)}
          >
            {t("下一题")}
          </button>
        ) : quick && !allAnswered ? null : (
          // Quick mode answers by tapping an option; this button only appears
          // once something has been typed or attached instead.
          <button
            className={styles.primaryButton}
            disabled={!allAnswered}
            onClick={() => doSubmit(false)}
          >
            {quick ? t("发送") : t("提交")}
          </button>
        )}
      </div>
    </div>
  );
}

/** Always-visible "Other" composer — the desktop panel's clean equivalent of
 *  the old "其他…" toggle. A labelled bordered box holds attachment chips, an
 *  inline `+` picker (answers gain `@path` mentions), and a borderless textarea
 *  whose non-empty text folds into the answer. `label` is omitted for
 *  option-less questions, where the box is the primary answer surface. */
function OtherComposer({
  label,
  placeholder,
  value,
  onChange,
  question,
  attachments,
  uploading,
  client,
  previews,
  onPick,
  onRemove,
}: {
  label?: string;
  placeholder: string;
  value: string;
  onChange: (v: string) => void;
  question: string;
  attachments: Attachment[];
  uploading: boolean;
  client: FleetTransport | null;
  previews: Map<string, string>;
  onPick: (files: FileList | null) => void;
  onRemove: (path: string) => void;
}) {
  const inputRef = useRef<HTMLInputElement | null>(null);
  // Recognition results arrive async; meanwhile the user may have typed more; read the most recent rendered value from the ref,
  // not the potentially stale value in the closure.
  // Answering decision cards is the most common input scenario on mobile, and this is where voice matters most — it uses the same voice bar as the composer,
  // not some gesture unique to this spot.
  const rec = useVoiceRecorder({ value, onChange });
  const taRef = useFollowTail<HTMLTextAreaElement>(rec.recording, rec.preview);
  return (
    <div className={styles.otherBlock}>
      {label && <span className={styles.otherLabel}>{label}</span>}
      <div className={styles.otherBox}>
        {/* Same tiles as the transcript and the composer: an image the user
            just attached is worth seeing before they send the answer, not just
            its filename. Non-images still render as a removable name chip. */}
        {attachments.length > 0 && (
          <div className={styles.otherChips}>
            <AttachmentThumbs
              paths={attachments.map((a) => a.path)}
              client={client}
              previews={previews}
              onRemove={onRemove}
              compact
            />
          </div>
        )}
        <div className={styles.otherRow}>
          {!rec.active && (
            <button
              className={styles.otherAttach}
              disabled={uploading}
              aria-busy={uploading || undefined}
              onClick={() => inputRef.current?.click()}
              aria-label={t("为「{0}」添加附件", question)}
            >
              {uploading ? <Spinner size={12} /> : <Plus size={14} />}
            </button>
          )}
          {/* While recording, the input box stays in place showing real-time transcription (read-only); the voice bar starts a new line —
              this line is too narrow to fit the cancel/waveform/timer/stop buttons. */}
          <textarea
            ref={taRef}
            className={styles.otherInput}
            placeholder={uploading ? t("上传中…") : placeholder}
            value={rec.recording ? rec.preview : value}
            readOnly={rec.recording}
            onChange={(e) => onChange(e.target.value)}
            rows={2}
          />
          {!rec.active && rec.available && <VoiceMicButton rec={rec} />}
        </div>
        {rec.active && (
          <div className={styles.otherVoiceRow}>
            <VoiceBar rec={rec} />
          </div>
        )}
        <input
          ref={inputRef}
          type="file"
          multiple
          hidden
          aria-label={t("为「{0}」添加附件", question)}
          onChange={(e) => {
            onPick(e.target.files);
            e.target.value = "";
          }}
        />
      </div>
    </div>
  );
}

function FormFieldControl({
  field,
  value,
  onChange,
}: {
  field: FleetAskFormField;
  value: string;
  onChange: (v: string) => void;
}) {
  const label = (
    <div className={styles.fieldLabel}>
      {field.label}
      {field.required && <span className={styles.required}>*</span>}
    </div>
  );
  switch (field.kind) {
    case "textarea":
      return (
        <div className={styles.field}>
          {label}
          <VoiceTextarea
            rows={3}
            placeholder={field.placeholder ?? undefined}
            value={value}
            onChange={onChange}
          />
        </div>
      );
    case "select":
      return (
        <div className={styles.field}>
          {label}
          <select value={value} onChange={(e) => onChange(e.target.value)}>
            <option value="">{t("请选择…")}</option>
            {(field.options ?? []).map((o) => (
              <option key={o} value={o}>
                {o}
              </option>
            ))}
          </select>
        </div>
      );
    case "radio":
      return (
        <div className={styles.field}>
          {label}
          <div className={styles.radioRow}>
            {(field.options ?? []).map((o) => (
              <button
                key={o}
                className={styles.radioChip}
                data-selected={value === o}
                onClick={() => onChange(o)}
              >
                {o}
              </button>
            ))}
          </div>
        </div>
      );
    case "checkbox":
      return (
        <div className={styles.field}>
          <button
            className={styles.checkboxRow}
            onClick={() => onChange(value === "true" ? "false" : "true")}
          >
            <span className={styles.optionMark} data-multi={true}>
              {value === "true" && <Check size={12} />}
            </span>
            {field.label}
          </button>
        </div>
      );
    case "range":
      return (
        <div className={styles.field}>
          {label}
          <div className={styles.rangeRow}>
            <input
              type="range"
              min={field.min ?? 0}
              max={field.max ?? 100}
              step={field.step ?? 1}
              value={value || String(field.min ?? 0)}
              onChange={(e) => onChange(e.target.value)}
            />
            <span className={styles.rangeValue}>{value || String(field.min ?? 0)}</span>
          </div>
        </div>
      );
    default: {
      const type =
        field.kind === "datetime" ? "datetime-local" : field.kind === "number" ? "number" : field.kind;
      return (
        <div className={styles.field}>
          {label}
          <input
            type={type}
            placeholder={field.placeholder ?? undefined}
            value={value}
            onChange={(e) => onChange(e.target.value)}
          />
        </div>
      );
    }
  }
}

// ── fleet-ask html / images ──────────────────────────────────────────────────

type AssetState =
  | { status: "loading" }
  | { status: "ok"; uri: string }
  | { status: "error" };

interface AssetsResult {
  states: Record<string, AssetState>;
  /** Re-fetch one asset by name — wired to the card's tap-to-retry affordance
   *  so a transient timeout (slow phone link) isn't a dead end. */
  retry: (name: string) => void;
}

function useAssets(
  names: string[],
  requestId: string,
  qidx: number,
  client: FleetTransport | null,
): AssetsResult {
  const [states, setStates] = useState<Record<string, AssetState>>({});
  // A late resolve after the card unmounts is harmless but noisy; gate on it.
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  const load = useCallback(
    (name: string) => {
      if (!client) return;
      setStates((p) => ({ ...p, [name]: { status: "loading" } }));
      fetchDecisionAsset(client, requestId, qidx, name)
        .then((a) => {
          if (mounted.current) {
            setStates((p) => ({
              ...p,
              [name]: { status: "ok", uri: `data:${a.mime};base64,${a.base64}` },
            }));
          }
        })
        .catch(() => {
          // Previously swallowed silently → the <img> spun forever on a slow
          // link (timeout) or a missing asset. Surface it so the card can retry.
          if (mounted.current) setStates((p) => ({ ...p, [name]: { status: "error" } }));
        });
    },
    [client, requestId, qidx],
  );

  useEffect(() => {
    for (const name of names) load(name);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [requestId, qidx, client, names.join("|")]);

  return { states, retry: load };
}

// Height handshake constants — mirror the desktop's decisionFrame.ts. The
// payload crosses a trust boundary (agent-authored document), so validate and
// clamp before applying.
const FRAME_MIN_HEIGHT = 120;
const FRAME_MAX_HEIGHT = 1400;
const FRAME_DEAD_BAND = 2;

function parseFrameHeight(data: unknown): number | null {
  if (!data || typeof data !== "object") return null;
  const raw = (data as { __fleetAskHeight?: unknown }).__fleetAskHeight;
  if (typeof raw !== "number" || !Number.isFinite(raw) || raw <= 0) return null;
  return Math.min(FRAME_MAX_HEIGHT, Math.max(FRAME_MIN_HEIGHT, Math.ceil(raw)));
}

function HtmlPreview({
  html,
  images,
  requestId,
  qidx,
  client,
}: {
  html: string;
  images: { name: string }[] | undefined;
  requestId: string;
  qidx: number;
  client: FleetTransport | null;
}) {
  const names = useMemo(() => (images ?? []).map((i) => i.name), [images]);
  const { states, retry } = useAssets(names, requestId, qidx, client);
  const { open: openLightbox } = useLightbox();
  const resolved = useMemo(() => {
    const uris = new Map<string, string>();
    for (const name of names) {
      const st = states[name];
      if (st?.status === "ok") uris.set(name, st.uri);
    }
    const out = inlineImgSrcs(html, uris);
    // Append the tap-to-zoom bridge so images inside the sandbox open the
    // app-level lightbox (the sandbox is opaque-origin, so it must postMessage).
    return out + IMG_ZOOM_INJECT;
  }, [html, names, states]);
  const failed = useMemo(
    () => names.filter((n) => states[n]?.status === "error"),
    [names, states],
  );
  // Until every referenced image resolves, the srcDoc still holds raw
  // `src="name"` refs the sandbox renders as broken-image glyphs (the torn
  // thumbnails in Boss's screenshot). Hold the iframe back behind a shimmer
  // until the assets settle; an errored asset stops being "pending" so the
  // iframe mounts and the tap-to-retry surface below can take over.
  // Without a client nothing is fetched, so nothing is pending: mount the
  // iframe as-is and say why the images are missing rather than shimmer forever.
  const assetsPending = useMemo(
    () => !!client && names.some((n) => !states[n] || states[n].status === "loading"),
    [client, names, states],
  );
  const assetsOffline = !client && names.length > 0;

  // `sandbox="allow-scripts"` without `allow-same-origin` (same as the desktop
  // AutoHeightFrame): the document keeps an opaque origin — no DOM/storage
  // access — but can run the height-reporting script that `mcp_ipc` injected
  // into `q.html` at request time and post `__fleetAskHeight` up.
  const ref = useRef<HTMLIFrameElement | null>(null);
  const [height, setHeight] = useState<number | null>(null);
  useEffect(() => {
    setHeight(null);
    const onMessage = (e: MessageEvent) => {
      // Opaque origins all stringify to "null" — identify our frame by source.
      if (!ref.current || e.source !== ref.current.contentWindow) return;
      const zoomSrc = parseImgZoom(e.data);
      if (zoomSrc) {
        openLightbox(zoomSrc);
        return;
      }
      const h = parseFrameHeight(e.data);
      if (h === null) return;
      setHeight((cur) => (cur === null || Math.abs(h - cur) > FRAME_DEAD_BAND ? h : cur));
    };
    window.addEventListener("message", onMessage);
    return () => window.removeEventListener("message", onMessage);
  }, [resolved, openLightbox]);

  return (
    <>
      {assetsPending ? (
        <div
          className={`${styles.skeleton} ${styles.previewSkeleton}`}
          role="img"
          aria-label={t("加载预览…")}
        />
      ) : (
        <iframe
          ref={ref}
          className={styles.htmlPreview}
          sandbox="allow-scripts"
          srcDoc={resolved}
          // CSS keeps the legacy 220px fallback for documents that never report
          // (html stored before the script injection existed).
          style={height === null ? undefined : { height: `${height}px` }}
          title={t("预览")}
        />
      )}
      {failed.length > 0 && (
        <button
          type="button"
          className={styles.assetError}
          onClick={() => failed.forEach(retry)}
        >
          {t("{0} 张图片加载失败，点按重试", String(failed.length))}
        </button>
      )}
      {assetsOffline && (
        <div className={styles.assetOffline}>{t("桌面端未连接，预览里的图片暂时无法加载")}</div>
      )}
    </>
  );
}

function ImageGallery({
  images,
  requestId,
  qidx,
  client,
}: {
  images: { name: string; caption?: string | null }[];
  requestId: string;
  qidx: number;
  client: FleetTransport | null;
}) {
  const names = useMemo(() => images.map((i) => i.name), [images]);
  const { states, retry } = useAssets(names, requestId, qidx, client);
  const { open } = useLightbox();
  return (
    <div className={styles.gallery}>
      {images.map((img) => {
        const st = states[img.name];
        return (
          <figure key={img.name}>
            {st?.status === "ok" ? (
              <img
                src={st.uri}
                alt={img.caption ?? img.name}
                onClick={() => open(st.uri, img.caption ?? img.name)}
              />
            ) : st?.status === "error" ? (
              <button
                type="button"
                className={styles.assetError}
                onClick={() => retry(img.name)}
              >
                {t("图片加载失败，点按重试")}
              </button>
            ) : (
              <div
                className={`${styles.skeleton} ${styles.imgSkeleton}`}
                role="img"
                aria-label={t("加载图片…")}
              />
            )}
            {img.caption && <figcaption>{img.caption}</figcaption>}
          </figure>
        );
      })}
    </div>
  );
}

// ── helpers ──────────────────────────────────────────────────────────────────

function truncate(s: string, n: number): string {
  return s.length > n ? s.slice(0, n) + "…" : s;
}
