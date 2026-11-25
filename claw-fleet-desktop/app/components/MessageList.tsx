import { Fragment, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, memo } from "react";
import { useTranslation } from "react-i18next";
import { conversationPlaceholder } from "../conversationPlaceholder";
import type {
  DecisionHistoryRecord,
  LiveThinking,
  RawMessage,
  ToolResultBlock,
} from "../types";
import { buildToolResultMetaMap } from "../toolResults";
import { nextVisibleCount, visibleCountForMatch, windowSlice } from "../messageWindow";
import {
  dayKey,
  daysAgo,
  findMatches,
  formatMsgTime,
  isInterruptMarker,
  isRenderableRow,
  messageSearchText,
  messageToText,
  shortModelName,
  turnUsageByRow,
  type TurnUsage,
} from "../messageRows";
import type { PathLinkContext } from "../markdown/pathLinks";
import { ContentBlocks } from "./blocks/ContentBlocks";
import { ThinkingBlock } from "./blocks/ThinkingBlock";
import { WorkRunBlock } from "./blocks/WorkRunBlock";
import { invoke } from "@tauri-apps/api/core";
import {
  ToolResultFetchContext,
  type ToolResultFetch,
  type FullToolResult,
} from "./blocks/toolResultFetch";
import { UserContent } from "./blocks/UserContent";
import { AgentMail, agentMailOf } from "./blocks/AgentMail";
import { agentMailPlainText } from "../../../shared-ts/agentMail";
import { CopyButton } from "./CopyButton";
import { ReaderModal } from "./ReaderModal";
import { CompactSummaryBlock } from "./blocks/CompactSummaryBlock";
import { MetaFoldBlock } from "./blocks/MetaFoldBlock";
import { FleetEventBlock } from "./blocks/FleetEventBlock";
import { ApiErrorActions, type ApiErrorContext } from "./blocks/ApiErrorActions";
import { classifySyntheticError, rewritableRefusalUuid } from "../../../shared-ts/syntheticError";
import { groupMetaRuns } from "./metaGrouping";
import { groupWorkRuns } from "./workRuns";
import { trailingIndicator, WORKING_STATUSES } from "./trailingIndicator";
import { InFlightToolsContext, inFlightToolIds } from "./blocks/inFlightTools";
import { Skeleton, Spinner } from "./loading";
import styles from "./MessageList.module.css";
import { Presence } from "./Presence";
import { legHeadingOf, type LegHeadingInfo } from "../../../shared-ts/prevLeg";
import type { PrevLegOffer } from "../usePrevLegs";

// ── First-load placeholder ───────────────────────────────────────────────────

// Deterministic so the placeholder does not reshuffle on re-render.
const SKELETON_TURNS: { user: string; lines: string[] }[] = [
  { user: "42%", lines: ["94%", "88%", "91%", "62%"] },
  { user: "30%", lines: ["90%", "84%", "48%"] },
];

/**
 * Message-shaped placeholder for a conversation whose transcript has not
 * arrived: right-aligned user bubbles over full-width assistant prose, in the
 * transcript's own column, so nothing jumps when the real rows land.
 *
 * `userPrompt` puts a real first bubble in place of the first skeleton one —
 * the new-session "starting" pane knows what was just sent, and showing it is
 * the strongest sign the send went through.
 */
export function ConversationSkeleton({ userPrompt }: { userPrompt?: string }) {
  const { t } = useTranslation();
  const turns = userPrompt ? SKELETON_TURNS.slice(0, 1) : SKELETON_TURNS;
  return (
    <div
      className={`${styles.list} ${styles.skeleton_list}`}
      role="status"
      aria-busy="true"
      aria-label={t("loading", "Loading…")}
      data-testid="conversation-skeleton"
    >
      {turns.map((turn, i) => (
        <Fragment key={i}>
          <div className={`${styles.message} ${styles.user}`}>
            {i === 0 && userPrompt ? (
              <div className={styles.content}>
                <div className={`${styles.user_text} ${styles.skeleton_prompt}`}>
                  {userPrompt}
                </div>
              </div>
            ) : (
              <div className={styles.content} style={{ width: turn.user }}>
                <Skeleton height={40} radius="12px 12px 4px 12px" />
              </div>
            )}
          </div>
          <div className={`${styles.message} ${styles.assistant}`}>
            <div className={`${styles.content} ${styles.skeleton_prose}`}>
              {turn.lines.map((w, j) => (
                <Skeleton key={j} height={11} width={w} />
              ))}
            </div>
          </div>
        </Fragment>
      ))}
    </div>
  );
}

// ── Search highlight ─────────────────────────────────────────────────────────

function HighlightedText({ text, terms }: { text: string; terms: string[] }) {
  if (!terms.length) return <>{text}</>;
  // Build a regex matching any of the search terms (case-insensitive)
  const escaped = terms.map((t) => t.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"));
  const regex = new RegExp(`(${escaped.join("|")})`, "gi");
  const parts = text.split(regex);
  return (
    <>
      {parts.map((part, i) =>
        regex.test(part) ? (
          <mark key={i} style={{ background: "#fbbf24", color: "#000", borderRadius: "2px" }}>
            {part}
          </mark>
        ) : (
          <span key={i}>{part}</span>
        )
      )}
    </>
  );
}

// ── Tool result lookup ────────────────────────────────────────────────────────

function buildResultMap(
  messages: RawMessage[]
): Map<string, ToolResultBlock> {
  const map = new Map<string, ToolResultBlock>();
  for (const msg of messages) {
    if (msg.type !== "user" || !msg.message) continue;
    const content = msg.message.content;
    if (!Array.isArray(content)) continue;
    for (const block of content) {
      if (block.type === "tool_result") {
        const r = block as ToolResultBlock;
        map.set(r.tool_use_id, r);
      }
    }
  }
  return map;
}

// ── Single message row ────────────────────────────────────────────────────────

interface MsgProps {
  msg: RawMessage;
  resultMap: Map<string, ToolResultBlock>;
  metaMap: Map<string, unknown>;
  decisionRecords: DecisionHistoryRecord[];
  decisionRecordsLoading?: boolean;
  searchTerms?: string[] | null;
  msgIdx?: number;
  /** The hit the search navigation is currently parked on. */
  isActiveMatch?: boolean;
  paths?: PathLinkContext;
  /** The turn's aggregated usage when this row is its final assistant record;
   *  null on mid-turn rows, which render no usage line at all (that line
   *  repeating under every record was the loudest noise in tool-heavy turns). */
  turnUsage?: TurnUsage | null;
  apiErrorCtx?: ApiErrorContext | null;
}

const MessageRow = memo(function MessageRow({ msg, resultMap, metaMap, decisionRecords, decisionRecordsLoading, searchTerms, msgIdx, isActiveMatch, paths, turnUsage, apiErrorCtx }: MsgProps) {
  const { t } = useTranslation();
  // Declared before the early returns below so the hook order stays fixed
  // across the compact-summary / meta-fold branches.
  const [reading, setReading] = useState(false);

  // Same predicate the list uses to build its window and day separators, so the
  // two can never disagree about which records occupy a row.
  if (!isRenderableRow(msg) || !msg.message) return null;

  const isAssistant = msg.type === "assistant";
  const isUser = msg.type === "user";
  const content = msg.message.content;

  // Context-compaction marker: Claude Code injects a synthetic user message
  // tagged `isCompactSummary: true` at the boundary. Render it as a compact
  // banner instead of the giant blob.
  if (isUser && msg.isCompactSummary) {
    let summaryText = "";
    if (typeof content === "string") {
      summaryText = content;
    } else if (Array.isArray(content)) {
      for (const b of content) {
        if (b.type === "text") summaryText += (b as { type: "text"; text: string }).text;
      }
    }
    return (
      <div className={styles.compact_row} data-msg-idx={msgIdx}>
        <CompactSummaryBlock summary={summaryText} />
      </div>
    );
  }

  // A turn the user (or Fleet, on a Decision Card timeout) cut short. Worth a
  // trace — it explains why the turn above stops mid-sentence — but not a
  // full-width user bubble, which is all the row used to be.
  if (isInterruptMarker(msg)) {
    return (
      <div className={styles.interrupt_rule} data-msg-idx={msgIdx} data-testid="interrupt-rule">
        <span className={styles.interrupt_rule_label}>
          {t("detail.interrupted", "已中断")}
        </span>
      </div>
    );
  }

  // Fleet must feed automation payloads through the harness's user-prompt
  // channel, but they are not authored user turns. Keep them in the timeline
  // as passive event cards instead of attributing them to the user bubble.
  if (isUser && msg.fleetEvent) {
    return (
      <div className={styles.compact_row} data-msg-idx={msgIdx}>
        <FleetEventBlock event={msg.fleetEvent} text={messageToText(msg)} />
      </div>
    );
  }

  // Every synthetic `isMeta` user turn — the SKILL.md body a `Skill` load
  // injects, or codex's developer-role boilerplate (sandbox/permissions
  // preamble, the `/root` collaboration prompt, `<multi_agent_mode>`) — is
  // harness/runtime content, not something the user typed. Fold them all into
  // one collapsed divider that self-labels from its body, instead of letting
  // them fall through to a full-width user bubble.
  if (isUser && msg.isMeta) {
    return (
      <div className={styles.compact_row} data-msg-idx={msgIdx}>
        <MetaFoldBlock segments={[messageToText(msg)]} forceOpen={isActiveMatch} />
      </div>
    );
  }

  // A turn that failed instead of replying (expired credentials, a stream
  // error). The backend synthesises this row from the rollout's turn-boundary
  // error — see `codex_turn_error_text`. It is not something the model said, so
  // it gets its own banner rather than an assistant bubble.
  if (msg.isTurnError) {
    return (
      <div className={styles.turn_error} data-msg-idx={msgIdx} data-testid="turn-error">
        <span className={styles.turn_error_icon} aria-hidden>
          ⚠
        </span>
        <div className={styles.turn_error_body}>
          <div className={styles.turn_error_label}>
            {t("detail.turn_failed", "This turn failed")}
          </div>
          <div className={styles.turn_error_text}>{messageToText(msg)}</div>
        </div>
      </div>
    );
  }

  // A turn Claude Code failed out of: it persists the failure as an assistant
  // record whose model is `<synthetic>`, tagged with a machine-readable `error`
  // enum. That is not something the model said, and — unlike an assistant
  // bubble — it usually has exactly one way out (log in again, retry, switch
  // model), so it gets a card that offers it. See `shared-ts/syntheticError`.
  const apiError = classifySyntheticError(msg);
  if (apiError) {
    return (
      <div className={styles.compact_row} data-msg-idx={msgIdx}>
        <ApiErrorActions info={apiError} ctx={apiErrorCtx} />
      </div>
    );
  }

  const isPartial =
    isAssistant && msg.message.stop_reason === null;

  const time = msg.timestamp ? formatMsgTime(msg.timestamp) : null;
  // Mail from another Fleet session: rendered on the left with its sender as a
  // chip, and copied without the reply-address footer meant for the model.
  const mail = isUser ? agentMailOf(content) : null;
  const copyText = mail ? agentMailPlainText(mail) : messageToText(msg);

  // Turn status. Previously a timeline dot in the gutter; now a marker on the
  // usage row, because roles are told apart by layout (full-width assistant vs.
  // right-aligned user bubble) rather than by a gutter rail.
  // Tool-only assistant turns have no prose worth copying or reading. The user
  // row puts this ahead of its bubble; the assistant row hangs it off the right
  // end of the usage footer, where it covers no text and costs no column width.
  const actions = copyText ? (
    <div className={styles.row_actions}>
      <button
        type="button"
        className={styles.read_btn}
        onClick={() => setReading(true)}
        title={t("detail.read")}
        aria-label={t("detail.read")}
      >
        ⤢
      </button>
      <CopyButton text={copyText} />
    </div>
  ) : null;

  const renderUserText = (text: string, key: number) =>
    searchTerms ? <HighlightedText key={key} text={text} terms={searchTerms} /> : text;
  const bubbleFooter =
    isUser && (time || msg.fleetPending) ? (
      <>
        {msg.fleetPending && (
          <span
            className={styles.pending_unread}
            title={msg.fleetPendingStale ? undefined : t("detail.pending_unread_hint")}
          >
            {msg.fleetPendingStale ? t("detail.pending_unread_stale") : t("detail.pending_unread")}
          </span>
        )}
        {time && (
          <span className={styles.msg_time} title={time.full}>
            {time.short}
          </span>
        )}
      </>
    ) : null;

  const stopReason = msg.message.stop_reason;
  const dotClass =
    stopReason === "end_turn"
      ? styles.dot_success
      : stopReason === "tool_use"
        ? isPartial
          ? styles.dot_progress
          : styles.dot_success
        : isPartial
          ? styles.dot_progress
          : "";

  return (
    <div
      className={`${styles.message} ${isAssistant ? styles.assistant : styles.user} ${mail ? styles.mail : ""} ${isActiveMatch ? styles.active_match : ""}`}
      data-msg-idx={msgIdx}
      // Role and record uuid on the row: the selection toolbar reads the first
      // to tell agent prose from the user's, and a side question keeps the
      // second as its durable anchor (indices shift as history loads).
      data-role={isAssistant ? "assistant" : "user"}
      data-msg-uuid={msg.uuid}
    >
      {isUser && actions}
      <Presence when={Boolean(reading)}>{reading && (
        <ReaderModal
          text={copyText}
          title={time?.full}
          paths={paths}
          onClose={() => setReading(false)}
        />
      )}</Presence>
      <div className={styles.content}>
        {isAssistant && Array.isArray(content) && (
          <ContentBlocks
            content={content}
            resultMap={resultMap}
            metaMap={metaMap}
            decisionRecords={decisionRecords}
            decisionRecordsLoading={decisionRecordsLoading}
            isPartial={isPartial}
            searchTerms={searchTerms}
            paths={paths}
            // Every assistant record renders its work blocks in the rail
            // language — lone tool records (runs of one, too short for a
            // WorkRunBlock band) and prose-plus-tools records alike — so the
            // transcript never mixes the old card chrome with rail steps.
            // ContentBlocks keeps prose/images/decision cards flush.
            rail
          />
        )}
        {mail && (
          <AgentMail
            parts={mail}
            renderText={renderUserText}
            footer={bubbleFooter}
          />
        )}
        {isUser && !mail && (
          <div className={styles.user_text}>
            <UserContent content={content} paths={paths} renderText={renderUserText} />
            {/* Inside the bubble, not under it. Loose in `.content` it was an
                orphan — a 10px grey run belonging to no container, sitting in
                the gap between two turns. As a footer it belongs to the thing
                it timestamps. */}
            {bubbleFooter && <div className={styles.bubble_time}>{bubbleFooter}</div>}
          </div>
        )}
        {/* The footer also carries the read/copy pair, so a record with prose
            but no usage counts (a mid-turn text block, a resumed transcript
            that lost them) still renders one — otherwise the controls would
            have nowhere to live on exactly the messages worth copying. That
            case is the common one, though, so it collapses to zero height and
            floats the controls instead of holding an empty 26px line. */}
        {isAssistant && (turnUsage || actions) && (
          <div className={turnUsage ? styles.usage : `${styles.usage} ${styles.usage_bare}`}>
            {turnUsage && (
              <>
                {dotClass && <span className={`${styles.dot} ${dotClass}`} />}
                ↑{turnUsage.inputTokens} ↓{turnUsage.outputTokens}
                {msg.message.model && (
                  <span className={styles.model}> · {shortModelName(msg.message.model)}</span>
                )}
                {time && (
                  <span className={styles.msg_time} title={time.full}>
                    {" · "}
                    {time.short}
                  </span>
                )}
              </>
            )}
            {actions}
          </div>
        )}
      </div>
    </div>
  );
});

// ── Day separator ─────────────────────────────────────────────────────────────

/**
 * Sticky date header shown above the first row of each day.
 *
 * The topmost visible row always gets one, so a reader who scrolled into the
 * middle of an old session can still see which day they are looking at.
 */
function DaySeparator({ isoDay }: { isoDay: string }) {
  const { t } = useTranslation();
  const ago = daysAgo(isoDay, new Date());
  const label =
    ago === 0
      ? t("detail.today")
      : ago === 1
        ? t("detail.yesterday")
        : new Date(`${isoDay}T00:00:00`).toLocaleDateString(undefined, {
            year: "numeric",
            month: "short",
            day: "numeric",
          });
  return (
    <div className={styles.day_sep}>
      <span className={styles.day_sep_label}>{label}</span>
    </div>
  );
}

/**
 * The heading opening a relay leg in a stitched view: which leg the rows
 * below belong to, and when it started. Read top-down like chapter headings.
 */
function LegHeading({ info }: { info: LegHeadingInfo }) {
  const { t, i18n } = useTranslation();
  return (
    <div className={styles.leg_sep} data-testid="leg-heading" data-current={info.current || undefined}>
      <span className={styles.leg_sep_label} title={info.sessionId}>
        {t(info.current ? "detail.leg_heading_current" : "detail.leg_heading", {
          hop: info.hop,
          title: info.title,
          time: new Date(info.startedAt).toLocaleString(i18n.language, {
            month: "short",
            day: "numeric",
            hour: "2-digit",
            minute: "2-digit",
          }),
        })}
      </span>
    </div>
  );
}

// ── Waiting for input indicator ───────────────────────────────────────────────

function WaitingIndicator() {
  const { t } = useTranslation();
  return (
    <div className={styles.waiting}>
      <span className={styles.waiting_dot} />
      {t("detail.waiting_input", "Waiting for input")}
    </div>
  );
}

/** The idle tail of a session that handed off: which leg took over, and a
 *  button that opens it. */
function HandedOffIndicator({ successor }: { successor: SuccessorOffer }) {
  const { t } = useTranslation();
  return (
    <div className={styles.handed_off} data-testid="handed-off">
      <span className={styles.handed_off_label}>
        {t("detail.handed_off", { hop: successor.hop, title: successor.title })}
      </span>
      <button type="button" className={styles.handed_off_btn} onClick={successor.onOpen}>
        {t("detail.open_successor")} →
      </button>
    </div>
  );
}

// ── Live activity indicator ───────────────────────────────────────────────────

/** Animated "still working" indicator pinned under the newest message while
 *  the session is in a working status. */
function WorkingIndicator({ status }: { status: string }) {
  const { t } = useTranslation();
  const label =
    status === "thinking"
      ? t("detail.working_thinking", "Thinking…")
      : status === "executing"
        ? t("detail.working_executing", "Running tools…")
        : status === "streaming"
          ? t("detail.working_streaming", "Responding…")
          : status === "delegating"
            ? t("detail.working_delegating", "Delegating to subagents…")
            : t("detail.working_processing", "Processing…");
  return (
    <div className={styles.working}>
      <span className={styles.working_dots}>
        <span />
        <span />
        <span />
      </span>
      {label}
    </div>
  );
}

// ── MessageList ───────────────────────────────────────────────────────────────

interface Props {
  messages: RawMessage[];
  isLoading: boolean;
  /** The fetch blew its deadline with nothing to show. Replaces the spinner
   *  with an explanation + retry — a transcript fetch that never lands used to
   *  leave this pane on "Loading…" forever. */
  stalled?: boolean;
  /** Why the fetch rejected, if it did. Rendered instead of the timeout
   *  message, which would otherwise blame a backend that answered fine. */
  loadError?: string | null;
  /** Re-run the fetch. Required for the stalled pane's retry button to appear. */
  onRetry?: () => void;
  searchQuery?: string | null;
  /** Live scanner status of the session (e.g. "thinking", "executing");
   *  drives the animated activity indicator under the newest message. */
  status?: string | null;
  /** Live sidecar reasoning for the in-flight turn. When present, its bare
   *  streaming block renders in the trailing slot in place of the generic
   *  "thinking…" spinner, so the reasoning sits inside the message flow rather
   *  than as a detached box below the list. */
  liveThinking?: LiveThinking | null;
  /** Decision records for this session. Inline decision cards read them for the
   *  asset id an image-bearing `fleet__ask` needs to re-serve its preview. */
  decisionRecords?: DecisionHistoryRecord[];
  /** True until `decisionRecords` has been read for this session (success or
   *  failure). Decision cards without a matching record wait instead of
   *  reading as unanswered. */
  decisionRecordsLoading?: boolean;
  /** Pull older messages from disk. Awaited, so the reveal happens after the
   *  fetch lands. Omit when the caller has no deeper history to offer. */
  onLoadEarlier?: () => Promise<void> | void;
  /** True when `messages` already reaches the start of the transcript. */
  fullyLoaded?: boolean;
  /** True while `onLoadEarlier` is in flight. */
  isLoadingEarlier?: boolean;
  /** Workspace context that turns path-shaped inline code into clickable
   *  chips. Callers that know the session's workspace pass it; InspectModal
   *  and other context-free callers leave it out and paths stay inert. */
  paths?: PathLinkContext;
  /** The session's transcript path. Lets a tool card recover the full output
   *  the tail payload truncated (`get_tool_result_full`). Omit and truncated
   *  cards show only their inline preview. */
  jsonlPath?: string;
  /** Session identity behind a failed-turn card's buttons (retry / switch model
   *  / sign in). Omit — an InspectModal, an imported transcript — and the card
   *  still renders, without buttons it could not honour. */
  apiErrorCtx?: ApiErrorContext | null;
  /** "Load leg N": shown at the top once `messages` reaches its start and an
   *  earlier relay leg exists. Clicking prepends that leg (see usePrevLegs). */
  prevLeg?: PrevLegOffer | null;
  /** Leading entries of `messages` that belong to prepended relay legs. They
   *  are display-only: no failed-turn buttons act from them on this session. */
  readOnlyPrefix?: number;
  /** Transcript of a prepended leg's truncated tool output, by tool_use_id;
   *  everything else falls back to `jsonlPath`. */
  toolResultPaths?: Map<string, string>;
  /** Set once this session handed off: the idle tail says where the work
   *  went and links there, instead of "waiting for input". */
  successor?: SuccessorOffer | null;
}

/** The leg that took over from this session, and how to open it. */
export interface SuccessorOffer {
  hop: number;
  title: string;
  onOpen: () => void;
}

/** Messages revealed per click, and the initial size of the render window. */
const PAGE_SIZE = 100;


const NO_DECISIONS: DecisionHistoryRecord[] = [];

export function MessageList({
  messages,
  isLoading,
  stalled = false,
  loadError = null,
  onRetry,
  searchQuery,
  status,
  liveThinking,
  decisionRecords,
  decisionRecordsLoading = false,
  onLoadEarlier,
  fullyLoaded = true,
  isLoadingEarlier = false,
  paths,
  jsonlPath,
  apiErrorCtx,
  prevLeg = null,
  readOnlyPrefix = 0,
  toolResultPaths,
  successor = null,
}: Props) {
  const { t } = useTranslation();
  const listRef = useRef<HTMLDivElement>(null);
  const bottomRef = useRef<HTMLDivElement>(null);
  // Stable identity so memoized MessageRows don't re-render when the caller
  // omits the prop.
  const records = decisionRecords ?? NO_DECISIONS;

  // How many trailing messages to render. Counting from the *end* rather than
  // holding a start index is what lets this window coexist with the store's
  // disk pagination: loading earlier history prepends messages, which shifts
  // every index but leaves a count-from-the-end untouched, so the visible set
  // does not jump under the reader.
  const [visibleCount, setVisibleCount] = useState(PAGE_SIZE);
  // Saved before revealing more; used by useLayoutEffect to restore scroll position
  const scrollAnchor = useRef<{ scrollTop: number; scrollHeight: number } | null>(null);

  const resultMap = useMemo(() => buildResultMap(messages), [messages]);
  const metaMap = useMemo(() => buildToolResultMetaMap(messages), [messages]);

  // tool_use_ids whose output the backend truncated for transport. Their cards
  // fetch the full body on expand (see toolResultFetch + Rust message_trim).
  const truncatedIds = useMemo(() => {
    const ids = new Set<string>();
    for (const msg of messages) {
      if (!msg._fleetTruncated) continue;
      const content = msg.message?.content;
      if (!Array.isArray(content)) continue;
      for (const block of content) {
        if (block.type === "tool_result") ids.add((block as ToolResultBlock).tool_use_id);
      }
    }
    return ids;
  }, [messages]);

  // Keep the on-demand reader available whenever the session has a transcript.
  // Most calls use it only when transport trimming set `_fleetTruncated`, but a
  // completed Read can also arrive without its tool_result in the current
  // message window. Its card must still be able to recover that result on
  // expand instead of staying permanently empty.
  const toolFetch = useMemo<ToolResultFetch | null>(() => {
    if (!jsonlPath) return null;
    return {
      truncatedIds,
      fetchFull: (toolUseId: string) =>
        invoke<FullToolResult>("get_tool_result_full", {
          jsonlPath: toolResultPaths?.get(toolUseId) ?? jsonlPath,
          toolUseId,
        }),
    };
  }, [jsonlPath, truncatedIds, toolResultPaths]);

  // Only records that actually occupy a row. Excluding the 32% of user records
  // that carry nothing but tool results keeps the render window honest (a
  // "100 message" window used to show ~67 rows) and stops a day separator from
  // landing above an invisible message.
  const displayMsgs = useMemo(() => messages.filter(isRenderableRow), [messages]);
  // Rows above this index come from prepended relay legs.
  const readOnlyRows = useMemo(
    () => (readOnlyPrefix > 0 ? messages.slice(0, readOnlyPrefix).filter(isRenderableRow).length : 0),
    [messages, readOnlyPrefix],
  );

  // The refusal card that may still rewind-and-rewrite, folded into the card
  // context so every other card keeps the memoised object it already had.
  const rewritableRefusal = useMemo(() => rewritableRefusalUuid(messages), [messages]);
  const errorCtx = useMemo<ApiErrorContext | null | undefined>(
    () => (apiErrorCtx ? { ...apiErrorCtx, rewritableRefusal } : apiErrorCtx),
    [apiErrorCtx, rewritableRefusal],
  );

  // One `↑ ↓ · model · time` line per turn, on its final assistant row.
  const turnUsage = useMemo(() => turnUsageByRow(displayMsgs), [displayMsgs]);

  // Parse search terms once for matching and highlighting
  const searchTerms = useMemo(() => {
    if (!searchQuery || searchQuery.trim().length < 2) return null;
    return searchQuery.trim().toLowerCase().split(/\s+/).filter(Boolean);
  }, [searchQuery]);

  // Search haystacks are built from the messages alone, so typing another term
  // re-scans strings instead of re-serialising every tool input.
  const haystacks = useMemo(() => displayMsgs.map(messageSearchText), [displayMsgs]);
  const matches = useMemo(
    () => (searchTerms ? findMatches(haystacks, searchTerms) : []),
    [haystacks, searchTerms],
  );

  // Which hit the reader is currently parked on.
  const [activeMatch, setActiveMatch] = useState(0);
  useEffect(() => {
    setActiveMatch(0);
  }, [searchTerms, displayMsgs.length === 0]);

  const searchMatchIndex = matches.length > 0 ? matches[Math.min(activeMatch, matches.length - 1)] : -1;

  // Reset window when switching to a new session (total message count drops)
  const prevCountRef = useRef(displayMsgs.length);
  const sessionSwitchedRef = useRef(false);
  const searchScrolledRef = useRef(false);
  useEffect(() => {
    if (
      displayMsgs.length < prevCountRef.current ||
      (prevCountRef.current === 0 && displayMsgs.length > 0)
    ) {
      sessionSwitchedRef.current = true;
      searchScrolledRef.current = false;

      // Widen the window far enough that the first search hit — plus a little
      // context above it — is actually inside it.
      setVisibleCount(
        searchMatchIndex >= 0
          ? visibleCountForMatch(displayMsgs.length, searchMatchIndex, PAGE_SIZE)
          : PAGE_SIZE,
      );
    }
    prevCountRef.current = displayMsgs.length;
  }, [displayMsgs.length, searchMatchIndex]);

  const { start: effectiveStart, hidden: hiddenCount } = windowSlice(
    displayMsgs.length,
    visibleCount,
  );
  const visibleMsgs = displayMsgs.slice(effectiveStart);

  // Collapse runs of adjacent synthetic `isMeta` user turns into a single fold,
  // so N back-to-back injected turns don't stack N identical "System Context" dividers.
  // A second pass folds runs of tool-call/thinking assistant records into
  // WorkRunBlock bands. Grouping lives at the list level — a MessageRow only
  // sees one message.
  const renderUnits = groupWorkRuns(groupMetaRuns(visibleMsgs));

  // Keep the reader's place when the transcript grows.
  //
  // A *prepend* (older history arriving) needs nothing: the window counts from
  // the end, so the visible set is already unchanged. An *append* (the agent
  // writing a new turn) slides the window forward, dropping the oldest visible
  // message — which is what we want while the reader sits at the bottom, but
  // yanks content away once they have expanded the window to read back. So grow
  // the window by the same delta in that case, pinning its start.
  const prevFirstKeyRef = useRef<string | null>(null);
  const prevLenRef = useRef(displayMsgs.length);
  useEffect(() => {
    const firstKey = displayMsgs[0]?.uuid ?? displayMsgs[0]?.timestamp ?? null;
    const prepended = prevFirstKeyRef.current !== null && firstKey !== prevFirstKeyRef.current;
    const delta = displayMsgs.length - prevLenRef.current;
    prevFirstKeyRef.current = firstKey;
    prevLenRef.current = displayMsgs.length;
    setVisibleCount((v) => nextVisibleCount({ prepended, delta, visibleCount: v, pageSize: PAGE_SIZE }));
  }, [displayMsgs]);

  // After revealing more rows, restore scroll so the viewport doesn't jump
  useLayoutEffect(() => {
    const anchor = scrollAnchor.current;
    if (!anchor || !listRef.current) return;
    const scroller = listRef.current.parentElement;
    if (scroller) {
      scroller.scrollTop = anchor.scrollTop + (listRef.current.scrollHeight - anchor.scrollHeight);
    }
    scrollAnchor.current = null;
  });

  const anchorScroll = useCallback(() => {
    const scroller = listRef.current?.parentElement;
    if (scroller && listRef.current) {
      scrollAnchor.current = {
        scrollTop: scroller.scrollTop,
        scrollHeight: listRef.current.scrollHeight,
      };
    }
  }, []);

  /**
   * The one control for reaching older messages.
   *
   * Two mechanisms used to be exposed as two identical-looking buttons: this
   * component's render window, and the store's disk pagination. They are now
   * stacked behind a single action — reveal what is already in memory, and only
   * go to disk once the window has caught up with what was fetched.
   */
  const canReveal = hiddenCount > 0;
  const canFetch = !fullyLoaded && !!onLoadEarlier;
  const loadEarlier = useCallback(async () => {
    if (scrollAnchor.current || isLoadingEarlier) return;
    if (canReveal) {
      anchorScroll();
      setVisibleCount((v) => v + PAGE_SIZE);
      return;
    }
    if (!canFetch) return;
    await onLoadEarlier?.();
    // The fetch prepends, leaving the visible set unchanged; widen to reveal it.
    anchorScroll();
    setVisibleCount((v) => v + PAGE_SIZE);
  }, [canReveal, canFetch, onLoadEarlier, isLoadingEarlier, anchorScroll]);

  /** Prepend the previous relay leg, keeping the viewport where it was. */
  const showPrevLeg = !canReveal && !canFetch && !!prevLeg;
  const loadPrevLeg = useCallback(async () => {
    if (!prevLeg || prevLeg.loading || scrollAnchor.current) return;
    await prevLeg.onLoad();
    anchorScroll();
    setVisibleCount((v) => v + PAGE_SIZE);
  }, [prevLeg, anchorScroll]);

  /** Scroll a rendered row into the middle of the viewport, if it is mounted. */
  const scrollToRow = useCallback((msgIdx: number) => {
    const row = listRef.current?.querySelector(`[data-msg-idx="${msgIdx}"]`);
    row?.scrollIntoView({ behavior: "smooth", block: "center" });
  }, []);

  /**
   * Step to the next or previous hit, wrapping around.
   *
   * A hit above the render window is unreachable until the window covers it, so
   * widen first; the scroll then happens on the next frame, once the row exists.
   */
  const stepMatch = useCallback(
    (delta: number) => {
      if (matches.length === 0) return;
      const next = (activeMatch + delta + matches.length) % matches.length;
      setActiveMatch(next);
      const target = matches[next];
      setVisibleCount((v) =>
        Math.max(v, visibleCountForMatch(displayMsgs.length, target, PAGE_SIZE)),
      );
      requestAnimationFrame(() => scrollToRow(target));
    },
    [matches, activeMatch, displayMsgs.length, scrollToRow],
  );

  // Jump to the bottom (or to a search match) when the session switches.
  //
  // Only on a *switch*. Keeping up with a growing transcript is the owner's
  // job — `SessionDetail` pins the viewport from a ResizeObserver, and it is
  // the only place that knows whether the reader has deliberately scrolled up.
  // This used to also smooth-scroll to the bottom on every append whenever the
  // viewport was within its own hard-coded 200px of the end, which meant two
  // mechanisms writing the same scroll position from different rules: a reader
  // who had just detached to read back got dragged down anyway, and a smooth
  // animation fought the pin's instant jump for the same pixels.
  useEffect(() => {
    const scroller = listRef.current?.parentElement;
    if (!scroller) return;
    if (!sessionSwitchedRef.current) return;
    sessionSwitchedRef.current = false;

    // If we have a search match, scroll to it instead of the bottom
    if (searchMatchIndex >= 0 && !searchScrolledRef.current) {
      searchScrolledRef.current = true;
      // Find the DOM element for the matching message
      const matchRelIdx = searchMatchIndex - effectiveStart;
      if (matchRelIdx >= 0 && listRef.current) {
        const rows = listRef.current.querySelectorAll("[data-msg-idx]");
        for (const row of rows) {
          if (Number(row.getAttribute("data-msg-idx")) === searchMatchIndex) {
            row.scrollIntoView({ behavior: "instant", block: "center" });
            return;
          }
        }
      }
    }
    bottomRef.current?.scrollIntoView({ behavior: "instant" });
  }, [displayMsgs.length, searchMatchIndex, effectiveStart]);

  // Which indicator (if any) trails the newest message. A fresh user prompt at
  // the tail — the resume gap before the agent's first block lands and the
  // scanner status flips — reads as "working", not "waiting for input".
  const trailing = trailingIndicator(displayMsgs, status);
  // Keeps the trailing work band open while the agent is live in it, so the
  // reader watches tools stream in; it folds itself once the agent moves on.
  const isWorkingNow = !!status && WORKING_STATUSES.has(status);
  // Which tool calls are executing right now, so their own card says so instead
  // of leaving the reader to guess from the spinner at the bottom of the list.
  const inFlightTools = useMemo(
    () => inFlightToolIds(displayMsgs, resultMap, isWorkingNow),
    [displayMsgs, resultMap, isWorkingNow],
  );

  // Only take over the panel when there is genuinely nothing to show — see
  // `conversationPlaceholder` for the exact rule (and its unit tests).
  const placeholder = conversationPlaceholder({
    isLoading,
    stalled,
    failed: loadError != null,
    messageCount: displayMsgs.length,
  });
  if (placeholder === "loading") {
    return <ConversationSkeleton />;
  }
  if (placeholder === "failed") {
    return (
      <div className={styles.loading} data-testid="conversation-failed">
        <div>{t("detail.load_failed")}</div>
        <div className={styles.stalled_reason}>{loadError}</div>
        {onRetry && (
          <button type="button" className={styles.stalled_retry} onClick={onRetry}>
            {t("detail.load_retry")}
          </button>
        )}
      </div>
    );
  }
  if (placeholder === "stalled") {
    return (
      <div className={styles.loading} data-testid="conversation-stalled">
        <div>{t("detail.load_stalled")}</div>
        {onRetry && (
          <button type="button" className={styles.stalled_retry} onClick={onRetry}>
            {t("detail.load_retry")}
          </button>
        )}
      </div>
    );
  }

  return (
    <ToolResultFetchContext.Provider value={toolFetch}>
    <InFlightToolsContext.Provider value={inFlightTools}>
    <div ref={listRef} className={`${styles.list} ${searchTerms ? styles.list_searching : ""}`}>
      {searchTerms && (
        <div className={styles.search_nav}>
          <span className={styles.search_count}>
            {matches.length === 0
              ? t("detail.search_no_match")
              : `${activeMatch + 1} / ${matches.length}`}
          </span>
          <button
            type="button"
            className={styles.search_step}
            onClick={() => stepMatch(-1)}
            disabled={matches.length === 0}
            title={t("detail.search_prev")}
            aria-label={t("detail.search_prev")}
          >
            ↑
          </button>
          <button
            type="button"
            className={styles.search_step}
            onClick={() => stepMatch(1)}
            disabled={matches.length === 0}
            title={t("detail.search_next")}
            aria-label={t("detail.search_next")}
          >
            ↓
          </button>
        </div>
      )}
      {(canReveal || canFetch) && (
        <button
          className={styles.load_earlier}
          onClick={loadEarlier}
          disabled={isLoadingEarlier}
          aria-busy={isLoadingEarlier || undefined}
        >
          {isLoadingEarlier ? (
            <span className={styles.load_earlier_busy}>
              <Spinner size={12} />
              {t("detail.loading_earlier")}
            </span>
          ) : (
            `↑ ${t("detail.load_earlier")}`
          )}
        </button>
      )}
      {showPrevLeg && prevLeg && (
        <button
          className={styles.load_earlier}
          onClick={loadPrevLeg}
          disabled={prevLeg.loading}
          aria-busy={prevLeg.loading || undefined}
          data-testid="load-prev-leg"
        >
          {prevLeg.loading ? (
            <span className={styles.load_earlier_busy}>
              <Spinner size={12} />
              {t("detail.loading_prev_leg", { hop: prevLeg.hop })}
            </span>
          ) : (
            `↑ ${t("detail.load_prev_leg", { hop: prevLeg.hop })}`
          )}
        </button>
      )}
      {renderUnits.map((unit, unitIdx) => {
        const i = unit.startLocal;
        // A separator opens each new day, and also the top of the window — a
        // reader scrolled into the middle of an old session needs the date too.
        // Keyed off the unit's first row; meta and work groups never straddle a day.
        const today = dayKey(visibleMsgs[i].timestamp);
        const prev = i > 0 ? dayKey(visibleMsgs[i - 1].timestamp) : null;
        const showDay = today !== null && (i === 0 || today !== prev);
        const globalStart = effectiveStart + i;
        // The active search hit sits inside this unit — folds follow it open.
        const holdsMatch = (len: number) =>
          searchMatchIndex >= globalStart && searchMatchIndex < globalStart + len;
        if (unit.kind === "work-group") {
          // Same anchor scheme as the meta fold: every folded record keeps a
          // `data-msg-idx` so search navigation can land on the band.
          return (
            <Fragment key={visibleMsgs[i].uuid ?? globalStart}>
              {showDay && <DaySeparator isoDay={today} />}
              <div className={styles.compact_row} data-msg-idx={globalStart}>
                {unit.msgs.slice(1).map((_, k) => (
                  <span key={k} data-msg-idx={globalStart + 1 + k} aria-hidden />
                ))}
                <WorkRunBlock
                  msgs={unit.msgs}
                  resultMap={resultMap}
                  metaMap={metaMap}
                  decisionRecords={records}
                  decisionRecordsLoading={decisionRecordsLoading}
                  searchTerms={searchTerms}
                  paths={paths}
                  defaultOpen={unitIdx === renderUnits.length - 1}
                  live={isWorkingNow && unitIdx === renderUnits.length - 1}
                  forceOpen={holdsMatch(unit.msgs.length)}
                />
              </div>
            </Fragment>
          );
        }
        if (unit.kind === "meta-group") {
          // One divider for the whole run. Each folded turn still carries its own
          // `data-msg-idx` anchor (empty spans) so search-navigation can scroll to
          // any member — they all resolve to the collapsed card's position.
          return (
            <Fragment key={visibleMsgs[i].uuid ?? globalStart}>
              {showDay && <DaySeparator isoDay={today} />}
              <div className={styles.compact_row} data-msg-idx={globalStart}>
                {unit.msgs.slice(1).map((_, k) => (
                  <span key={k} data-msg-idx={globalStart + 1 + k} aria-hidden />
                ))}
                <MetaFoldBlock
                  segments={unit.msgs.map(messageToText)}
                  forceOpen={holdsMatch(unit.msgs.length)}
                />
              </div>
            </Fragment>
          );
        }
        const heading = legHeadingOf(unit.msg);
        if (heading) {
          return (
            <Fragment key={unit.msg.uuid ?? globalStart}>
              {showDay && <DaySeparator isoDay={today} />}
              <LegHeading info={heading} />
            </Fragment>
          );
        }
        return (
          <Fragment key={unit.msg.uuid ?? globalStart}>
            {showDay && <DaySeparator isoDay={today} />}
            <MessageRow
              msg={unit.msg}
              resultMap={resultMap}
              metaMap={metaMap}
              decisionRecords={records}
              decisionRecordsLoading={decisionRecordsLoading}
              searchTerms={searchTerms}
              msgIdx={globalStart}
              isActiveMatch={globalStart === searchMatchIndex}
              paths={paths}
              turnUsage={turnUsage.get(globalStart) ?? null}
              apiErrorCtx={globalStart < readOnlyRows ? null : errorCtx}
            />
          </Fragment>
        );
      })}
      {liveThinking?.streaming && liveThinking.thinking ? (
        // Live reasoning is streaming: show it inline in the message flow. It
        // already conveys "the agent is thinking", so it supersedes the generic
        // spinner rather than stacking a second indicator below it.
        <ThinkingBlock thinking={liveThinking.thinking} live />
      ) : trailing === "working" ? (
        // Use the live status label when the scanner knows what the agent is
        // doing; during the resume gap it hasn't flipped yet, so fall back to
        // the generic "Processing…" spinner.
        <WorkingIndicator status={status && WORKING_STATUSES.has(status) ? status : "processing"} />
      ) : successor ? (
        <HandedOffIndicator successor={successor} />
      ) : (
        trailing === "waiting" && <WaitingIndicator />
      )}
      <div ref={bottomRef} />
    </div>
    </InFlightToolsContext.Provider>
    </ToolResultFetchContext.Provider>
  );
}
