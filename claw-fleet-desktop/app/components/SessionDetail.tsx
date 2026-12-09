import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import { useTranslation } from "react-i18next";
import {
  INITIAL_TAIL,
  LOAD_EARLIER_STEP,
  useDecisionStore,
  useDetailStore,
  useSessionsStore,
  useUIStore,
} from "../store";
import { usePrevLegs, useSuccessorLeg } from "../usePrevLegs";
import { CalendarClock, PanelRight } from "lucide-react";
import { canResumeSession, canEnqueueSession, preferredSessionTitle, shouldFollowSession, isLiveMember, LIVE_STATUSES, SCHEDULE_ENTRYPOINT } from "../types";
import type { DecisionHistoryRecord, Delivery, LiveThinking, NoteFile, PendingDecision, RawMessage, SessionInfo, TailDelta, TaskPlanDetail } from "../types";
import { isRenderableRow } from "../messageRows";
import { reconcileMessages } from "../messageReuse";
import {
  landedUserTexts,
  settlePending,
  shouldEchoSend,
  stillPending,
  transcriptStarted,
} from "../optimisticEcho";
import { appendTailDelta } from "../tailDelta";
import { arrivedSince, nextLiveTail, recordId } from "../liveTailWindow";
import { withStallWatch } from "../loadDeadline";
import {
  initialFollowState,
  nextFollowState,
  type FollowInput,
  type FollowState,
} from "../followState";
import { nestedScrollerWillConsume } from "../nestedScroll";
import { repoRootPath } from "../../../shared-ts/repoPath";
import { currentViewMetrics, formatSnapshot, takeScrollSnapshot } from "../scrollSnapshot";
import { AgentNavProvider, type AgentNav } from "./AgentNavContext";
import { HandoffChainRow } from "./HandoffChainRow";
import { TaskProfileBar } from "./TaskProfileBar";
import { PlanProgressRow } from "./PlanProgressRow";
import { WaitedByRow, WatchStatusRow } from "./WatchStatusRow";
import { MessageList } from "./MessageList";
import type { ApiErrorContext } from "./blocks/ApiErrorActions";
import type { PathLinkContext } from "../markdown/pathLinks";
import { wikiSlugIndex, type WikiLinkContext } from "../markdown/wikiLinks";
import { WikiLinksProvider } from "../markdown/wikiLinksContext";
import { WebLinkProvider } from "../markdown/webLinks";
import { IngestOpenProvider, type IngestOpenContext } from "./blocks/ingestOpenContext";
import { refetchWikiDocsForMissingSlug, useWikiDocs } from "../hooks/useWikiDocs";
import { ResumeComposer } from "./ResumeComposer";
import { DecisionDock } from "./DecisionDock";
import { collectReviewDocs, TaskRail, taskRailHasContent, useTaskArtifacts } from "./TaskRail";
import { ReaderHostContext } from "./readerHost";
import { useReaderOutsideDismiss } from "../hooks/useReaderOutsideDismiss";
import type { TaskRow } from "./homeRows";
import { formatSpan } from "./TaskList";
import type { ExplorerEntry } from "./ExplorerPane";
import { SessionHeaderMenu } from "./SessionHeaderMenu";
import { getItem, setItem } from "../storage";
import { AgentScopeSwitcher } from "./AgentScopeSwitcher";
import { effortChipLabel, effortTitle, formatModel, OutOfCreditsNotice } from "./SessionCard";
import { inlinePendingFleetAsk, withCodexDecisionHistory } from "./codexDecision";
import { PROSE_MIN_PX, READER_MIN_PX, useChromeYield } from "../hooks/useChromeYield";
import { useDocCardWidth } from "../hooks/useDocCardWidth";
import { useWorkflowTrees } from "../hooks/useWorkflowTrees";
import { isWorkflowAgent } from "../workflowAgent";
import { subscribeDecisionHistoryRefresh } from "../decisionHistoryRefresh";
import {
  closeAgent,
  closeAllDocs,
  closeAux,
  closeDoc,
  closeOtherDocs,
  collapseDoc,
  auxDocLabel,
  escapeTarget,
  isAuxFacet,
  openDoc,
  pruneTab,
  showFacet,
  toggleAgent,
  toggleDoc,
  toggleExplain,
  explainCardId,
  type AuxDocKind,
  type AuxFacet,
  type AuxFacetItem,
} from "../detailAux";
import { useSessionAux } from "../useSessionAux";
import { useStableCallback } from "../useStableCallback";
import { rememberDoc, useDocHistory } from "../hooks/useDocHistory";
import { useSessionExplains } from "../hooks/useSessionExplains";
import {
  locateExplainRow,
  selectQuoteIn,
  threadRootId,
  type AssistantSelection,
} from "../selectionExplain";
import type { ExplainPreset, ExplainRecord } from "../explainApi";
import { SelectionToolbar } from "./SelectionToolbar";
import { SessionAuxPanel } from "./SessionAuxPanel";
import { SessionAuxRail } from "./SessionAuxRail";
import { SessionFacetPanel } from "./SessionFacetPanel";
import { IncognitoBadge } from "./IncognitoBadge";
import styles from "./SessionDetail.module.css";
import { DecisionRecordsLoadedContext } from "./DecisionHistory";
import { SkeletonNumber, Spinner } from "./loading";
import { showLatestSync } from "../conversationPlaceholder";
import { followGrowthBehavior, liveThinkingLanded, retainLiveThinking } from "../streamContinuity";
import { singleFlight } from "../singleFlight";


/** Max subagents listed in the scope dropdown (AgentScopeSwitcher). Active ones
 *  win the slots first, then the most-recently-active finished ones. A parent
 *  that fanned out hundreds of subagents would otherwise flood the menu. */
const SUBAGENT_TAB_CAP = 12;

/** Standalone-mode live tail: re-pull the transcript tail at this cadence
 *  while the session is in an active status. */
const LIVE_TAIL_POLL_MS = 1500;

/** After a resume/enqueue submit, keep the live-tail + live-thinking pollers
 *  armed for this long even though the session is still flipping to `live` via
 *  the next rescan. Without this the user's optimistic bubble would just sit
 *  there while nothing polls the JSONL, so the real transcript (and the reply)
 *  would only appear once rescan flips status — the exact idle wait we're removing. */
const RESUME_GRACE_MS = 30_000;

/** A pending follow-up the user just submitted, shown immediately as a user
 *  bubble while `claude --resume` cold-starts and writes it into the JSONL.
 *  Removed once the real transcript row with the same text lands. */
interface OptimisticSend {
  id: string;
  text: string;
  /** Injected into a running turn: delivered, but unread until the agent's
   *  next tool boundary. */
  injected?: boolean;
}

const LAUNCH_ECHO_PREFIX = "optimistic-launch-";

/** Rail order for subagent cards: oldest first, by when they were spawned. It
 *  used to be most-recently-active first, which reshuffled the stack every
 *  time a parallel sibling printed — dragging an expanded transcript up and
 *  down under the reader. Creation time never changes, so a card keeps its slot
 *  and new agents append below. Id breaks ties (and orders a missing time). */
function byCreation(a: SessionInfo, b: SessionInfo): number {
  return a.createdAtMs - b.createdAtMs || a.id.localeCompare(b.id);
}

/** Is this echo still waiting for its transcript row? A launch prompt is
 *  matched by "the transcript has started", not by text: the CLI records it
 *  with the attached-file list appended, so a text match would never retire it.
 *  See `transcriptStarted` for why user rows alone are not the test. */
function echoPending(o: OptimisticSend, landed: Set<string>, started: boolean): boolean {
  if (o.id.startsWith(LAUNCH_ECHO_PREFIX)) return !started;
  return stillPending(o.text, landed);
}

/** Build a synthetic `user` RawMessage from an optimistic send so it flows
 *  through the normal MessageList renderer (bubble layout, scroll-to-bottom,
 *  day separators). Passes `isRenderableRow` because it carries a text block. */
function optimisticToMessage(o: OptimisticSend): RawMessage {
  return {
    type: "user",
    uuid: o.id,
    timestamp: new Date().toISOString(),
    message: { role: "user", content: [{ type: "text", text: o.text }] },
    ...(o.injected ? { fleetPending: true } : {}),
  };
}

// The context objects below are memoised in SessionDetail and handed to memo'd
// rows, so they outlive the render that built them. Their closures are made
// here, at module level, so each holds only its arguments — a closure written
// inline in the component would pin that render's whole scope (messages and
// all) and chain it to older ones. See useStableCallback.ts.

/** Open a subagent's session — a workflow fan-out agent from the DAG, or a
 *  Task subagent from its tool card. Claude's scan registers both as
 *  `agent-<agentId>` (the jsonl file's stem, see session.rs); dsh delegates by
 *  spawning a real session, so there the agent id IS the session id. Try the
 *  prefixed form first so a Claude id can never be shadowed by a bare match. */
function findAgentSession(sessions: SessionInfo[], agentId: string): SessionInfo | undefined {
  return (
    sessions.find((s) => s.id === `agent-${agentId}`) ??
    sessions.find((s) => s.id === agentId && s.isSubagent)
  );
}

function makeAgentNav(sessions: SessionInfo[], open: (agentId: string) => void): AgentNav {
  return {
    open,
    has: (agentId) => findAgentSession(sessions, agentId) !== undefined,
  };
}

function makeWikiLinks(
  slugs: Map<string, string>,
  loaded: boolean,
  inFlight: boolean,
  openAuxDoc: (kind: AuxDocKind, ref: string) => void,
): WikiLinkContext {
  return {
    hasSlug: (slug) => {
      if (slugs.has(slug)) return true;
      // Not known yet (first read, or the re-read a miss asked for): `null`
      // keeps the ref live instead of graying it out ahead of the answer.
      if (!loaded || inFlight) return null;
      // Off the render path: the re-read flips `inFlight` synchronously, and
      // hasSlug runs while the markdown renderer is rendering.
      queueMicrotask(() => refetchWikiDocsForMissingSlug(slug));
      return false;
    },
    // Beside the prose, same as a clicked path.
    openSlug: (slug) => openAuxDoc("wiki", slugs.get(slug) ?? slug),
  };
}

/** "Triggered by schedule X" provenance chip. Shown only for sessions
 *  a one-shot schedule fired (entrypoint === SCHEDULE_ENTRYPOINT); reverse-maps the
 *  session id back to the schedule via list_schedules' firedSessionId to name the id.
 *  Clicking opens the routines of the session's project. Falls back to a generic "scheduled"
 *  label if the schedule record was cancelled/forgotten and no id is recoverable. */
function ScheduleProvenanceChip({ session }: { session: SessionInfo }) {
  const { t } = useTranslation();
  const setViewMode = useUIStore((s) => s.setViewMode);
  const [scheduleId, setScheduleId] = useState<string | null>(null);
  // Until the lookup answers, the generic "scheduled" label would be a guess
  // that then swaps to the id; hold the id's place instead.
  const [resolved, setResolved] = useState(false);
  const isScheduled = session.entrypoint === SCHEDULE_ENTRYPOINT;
  useEffect(() => {
    if (!isScheduled) return;
    let alive = true;
    setScheduleId(null);
    setResolved(false);
    invoke<{ id: string; firedSessionId?: string }[]>("list_schedules")
      .then((list) => {
        if (!alive) return;
        const hit = list.find((s) => s.firedSessionId === session.id);
        if (hit) setScheduleId(hit.id);
      })
      .catch(() => {})
      .finally(() => {
        if (alive) setResolved(true);
      });
    return () => {
      alive = false;
    };
  }, [isScheduled, session.id]);
  if (!isScheduled) return null;
  return (
    <button
      className={styles.schedule_chip}
      title={t("detail.triggered_by_schedule_tip", "由 Fleet 定时任务触发,点击查看计划")}
      onClick={() => {
        useUIStore
          .getState()
          .updateMainViewState("projects", { selectedPath: repoRootPath(session.workspacePath), tab: "routines" });
        setViewMode("projects");
      }}
    >
      <CalendarClock size={11} strokeWidth={2.2} />
      {!resolved ? (
        <SkeletonNumber width={88} height="0.8em" />
      ) : scheduleId ? (
        t("detail.triggered_by_schedule", { id: scheduleId })
      ) : (
        t("detail.triggered_by_schedule_generic")
      )}
    </button>
  );
}

export function SessionDetail({
  inline = false,
  sessionInfo = null,
  searchQuery: standaloneSearchQuery = null,
  paused = false,
  chromeAdaptive = true,
  launchPrompt = null,
  onLaunchLanded,
  taskCards = null,
  projectName = null,
  task = null,
  onOpenSession,
}: {
  inline?: boolean;
  /** The task the open session belongs to (its main conversation or one of
   *  its sub-tasks). Set, the pane is a task page: the header shows project,
   *  elapsed time and spend, and the task rail (sub-tasks, steps, material)
   *  stands beside the conversation. */
  task?: TaskRow | null;
  /** Opens another session of the task — a sub-task, or back to the main
   *  conversation — from the task rail. */
  onOpenSession?: (sessionId: string) => void;
  /** Cards raised by this task's sub-task sessions. They join this session's
   *  own cards in the pinned decision dock, so the whole task is answered
   *  from its main conversation. */
  taskCards?: PendingDecision[] | null;
  /** Project chip text for the dock's "project › task › sub-task" crumbs. */
  projectName?: string | null;
  /** Standalone mode only: the prompt this session was launched with moments
   *  ago, echoed as its first bubble until the transcript records it. Read
   *  when the pane switches to the session; later changes are ignored. */
  launchPrompt?: string | null;
  /** Called once the transcript has started, so the host can forget
   *  `launchPrompt` and not re-seed the echo when the pane comes back to this
   *  session later. */
  onLaunchLanded?: () => void;
  /** May this pane fold the window's chrome away when a doc reader leaves the
   *  transcript too narrow (see useChromeYield)? True for the two hosts that ARE
   *  the page—the standalone pane and Tasks detail column. False for the
   *  DecisionPanel, an overlay that has no business rearranging the page it
   *  floats over. */
  chromeAdaptive?: boolean;
  /** When set, the component runs in standalone mode: its own local
   *  session/messages state, independent from the global useDetailStore.
   *  Used by DecisionPanel's inline detail column and HistoryView so they
   *  don't fight the global detail store. Unlike global mode (backend watcher
   *  + `session-tail` push, single-slot), standalone mode live-tails by
   *  re-polling `get_messages_tail` while the session is active. */
  sessionInfo?: SessionInfo | null;
  /** Standalone mode only: highlight term forwarded to MessageList (e.g.
   *  the FTS query that matched this session in HistoryView). Ignored in
   *  global-store mode, which reads the query from useDetailStore. */
  searchQuery?: string | null;
  /** Standalone mode only: this instance is mounted but hidden (a background
   *  tab in HistoryView's tab bar). Kept alive so its messages, scroll and
   *  view-tab survive a tab switch, but every poller is frozen — otherwise
   *  each open tab of an active session would keep hitting `read_live_thinking`
   *  every 700ms and `get_messages_tail` every 1.5s in the background. Coming
   *  back to the foreground refetches the tail once, immediately. */
  paused?: boolean;
} = {}) {
  const { t } = useTranslation();
  const isStandalone = sessionInfo != null;
  const global = useDetailStore();

  // Local mirror state for standalone mode.
  const [localSession, setLocalSession] = useState<SessionInfo | null>(sessionInfo ?? null);
  const [localMessages, setLocalMessages] = useState<RawMessage[]>([]);
  const [localLoading, setLocalLoading] = useState(false);
  const [localLoadingEarlier, setLocalLoadingEarlier] = useState(false);
  const [localStalled, setLocalStalled] = useState(false);
  /** Why the standalone fetch rejected. Kept apart from `localStalled` so a
   *  fast failure is not reported as a 20s timeout — see
   *  `conversationPlaceholder`. */
  const [localError, setLocalError] = useState<string | null>(null);
  /** Bumped by the stalled pane's retry button to re-run the fetch effect. */
  const [reloadKey, setReloadKey] = useState(0);
  const [localFullyLoaded, setLocalFullyLoaded] = useState(false);
  const [localTail, setLocalTail] = useState<number>(INITIAL_TAIL);
  // Render-synced mirrors for the live-tail interval callback, which must read
  // the latest values without re-arming the interval on every change.
  const localTailRef = useRef(localTail);
  localTailRef.current = localTail;
  const localLoadingRef = useRef(localLoading);
  localLoadingRef.current = localLoading;
  /** Last record of the previous poll's window — how the next poll measures
   *  what the agent appended. Cleared with the messages it describes. */
  const prevLastIdRef = useRef<string | null>(null);
  /** Byte cursor for incremental follow, or null when this pane is on the
   *  whole-window path (source without a file behind it, or a failed read). */
  const tailOffsetRef = useRef<number | null>(null);

  // Optimistic follow-ups: submitting a resume/enqueue spawns a detached
  // `claude --resume` that only writes the message into the JSONL once the CLI
  // has cold-started (seconds). We echo the user's text immediately so the
  // conversation isn't blank during that window, then drop it once the real
  // transcript row lands. `resumeGrace` arms the tail pollers right away rather
  // than waiting for rescan to flip the session to `live`.
  const [optimisticSends, setOptimisticSends] = useState<OptimisticSend[]>([]);
  const launchPromptRef = useRef(launchPrompt);
  launchPromptRef.current = launchPrompt;
  const [resumeGrace, setResumeGrace] = useState(false);
  const optimisticSeq = useRef(0);

  // External sessionInfo prop changed → reset local state and refetch. The
  // path counts too: a just-spawned session opens on its provisional row
  // (`fresh_spawns`), whose predicted transcript path the scanned row corrects
  // if the CLI chose a different project directory.
  useEffect(() => {
    if (!isStandalone) return;
    if (
      sessionInfo &&
      (sessionInfo.id !== localSession?.id || sessionInfo.jsonlPath !== localSession?.jsonlPath)
    ) {
      setLocalSession(sessionInfo);
      setLocalMessages([]);
      prevLastIdRef.current = null;
      tailOffsetRef.current = null;
      setLocalLoadingEarlier(false);
      setLocalTail(INITIAL_TAIL);
      setLocalFullyLoaded(false);
    }
  }, [isStandalone, sessionInfo?.id, sessionInfo?.jsonlPath]);

  // Fetch the tail when localSession.jsonlPath changes — and again whenever a
  // background tab returns to the foreground, which is what makes `paused` a
  // dependency here. That second case is load-bearing: the live-tail poll below
  // only arms for *active* sessions, so a session that finished while its tab
  // was hidden would otherwise be left showing a stale transcript missing its
  // final messages. Refetching the *current* window (not INITIAL_TAIL) keeps
  // any earlier history the user had already loaded in this tab.
  useEffect(() => {
    if (!isStandalone || !localSession || paused) return;
    let cancelled = false;
    const tail = localTailRef.current;
    setLocalLoading(true);
    setLocalStalled(false);
    setLocalError(null);
    // dsh:// fetches log their whole lifecycle: the Rust side of this command
    // logs entry/exit for the same paths, so if a request goes dark the log
    // says on which side of the IPC boundary it happened. Claude paths stay
    // quiet — they poll every 1.5s and would flood the log.
    const probeDsh = localSession.jsonlPath?.startsWith("dsh://")
      ? (event: string) => {
          void invoke("log_frontend_debug", {
            msg: `tail-fetch ${event} tail=${tail} [${localSession.jsonlPath}]`,
          }).catch(() => {});
        }
      : null;
    probeDsh?.("fired");
    // Take the live-follow cursor and *then* read the window — awaited, not
    // raced. A record written between the two arrives in both and is deduped by
    // `appendTailDelta`; the other order would place it before a cursor that
    // never delivers it, and it would be lost. The cost is one metadata read
    // (a `stat` locally, one round trip remotely) before the transcript paints.
    //
    // A failure — or an offset of 0, meaning no file stands behind this path
    // (dsh://) — leaves the cursor null and the poll below stays on the
    // whole-window path it used before incremental follow existed.
    tailOffsetRef.current = null;
    const withCursor = invoke<TailDelta>("get_messages_since", {
      jsonlPath: localSession.jsonlPath,
      offset: null,
    })
      .then((d) => {
        if (!cancelled && d.offset > 0) tailOffsetRef.current = d.offset;
      })
      .catch(() => {});
    // Deadline, not abort: `get_messages_tail` can stay pending forever when the
    // backend stops answering (proven by freezing dsh's web server—the pane
    // sat on "Loading…" for 80s+ with no error). A late result still renders.
    withStallWatch(
      withCursor.then(() =>
        invoke<RawMessage[]>("get_messages_tail", {
          jsonlPath: localSession.jsonlPath,
          tail,
        }),
      ),
      () => {
        probeDsh?.(cancelled ? "stalled(cancelled)" : "stalled");
        if (cancelled) return;
        setLocalLoading(false);
        setLocalStalled(true);
      },
    )
      .then((msgs) => {
        probeDsh?.(`resolved ${msgs.length} msgs${cancelled ? " (cancelled)" : ""}`);
        if (cancelled) return;
        setLocalMessages((prev) => reconcileMessages(prev, msgs));
        setLocalFullyLoaded(msgs.length < tail);
        setLocalLoading(false);
        setLocalStalled(false);
        setLocalError(null);
      })
      .catch((e) => {
        probeDsh?.(`rejected ${String(e).slice(0, 200)}${cancelled ? " (cancelled)" : ""}`);
        if (cancelled) return;
        setLocalLoading(false);
        // A rejection with nothing on screen used to render as a silent blank
        // pane; say so instead, and give the reader a retry. Not `stalled` —
        // this fetch answered, and its reason is worth more than a guess.
        setLocalStalled(false);
        setLocalError(String(e));
      });
    return () => {
      cancelled = true;
    };
  }, [isStandalone, localSession?.jsonlPath, paused, reloadKey]);

  // Callbacks below that close over render state go through useStableCallback,
  // not useCallback(fn, deps): a memoised closure pins its whole render scope,
  // and two with different deps chain dead renders (and their `messages`)
  // together without bound. See useStableCallback.ts.
  const standaloneLoadEarlier = useStableCallback(async () => {
    if (!isStandalone || !localSession || localFullyLoaded) return;
    const nextTail = localTail + LOAD_EARLIER_STEP;
    setLocalLoading(true);
    setLocalLoadingEarlier(true);
    setLocalTail(nextTail);
    try {
      const msgs = await invoke<RawMessage[]>("get_messages_tail", {
        jsonlPath: localSession.jsonlPath,
        tail: nextTail,
      });
      setLocalMessages((prev) => reconcileMessages(prev, msgs));
      setLocalFullyLoaded(msgs.length < nextTail);
    } finally {
      setLocalLoading(false);
      setLocalLoadingEarlier(false);
    }
  });

  // Resolved values — flip between local mirror and global store based on mode.
  const session = isStandalone ? localSession : global.session;
  const messages = isStandalone ? localMessages : global.messages;
  const isLoading = isStandalone ? localLoading : global.isLoading;
  const loadStalled = isStandalone ? localStalled : global.loadStalled;
  const loadError = isStandalone ? localError : global.loadError;
  const retryLoad = useStableCallback(() => {
    if (isStandalone) setReloadKey((k) => k + 1);
    else void global.retryLoad();
  });
  const fullyLoaded = isStandalone ? localFullyLoaded : global.fullyLoaded;
  const searchQuery = isStandalone ? standaloneSearchQuery : global.searchQuery;
  const close = global.close;
  const open = useStableCallback((s: SessionInfo) => {
    if (isStandalone) {
      setLocalSession(s);
      setLocalMessages([]);
      prevLastIdRef.current = null;
      tailOffsetRef.current = null;
      setLocalTail(INITIAL_TAIL);
      setLocalFullyLoaded(false);
    } else {
      global.open(s);
    }
  });
  const loadEarlier = isStandalone ? standaloneLoadEarlier : global.loadEarlier;
  const isLoadingEarlier = isStandalone
    ? localLoadingEarlier
    : isLoading && messages.length > 0;
  const syncingLatest = showLatestSync({
    isLoading,
    isLoadingEarlier,
    messageCount: messages.length,
  });

  // Text of every real user *bubble* already in the transcript, so we can tell
  // which optimistic sends have landed and drop them (dedup by trimmed text).
  // See `optimisticEcho.ts` for why folded meta rows do not count.
  const realUserTexts = useMemo(() => landedUserTexts(messages), [messages]);
  const started = useMemo(() => transcriptStarted(messages), [messages]);

  // Optimistic sends that haven't yet appeared in the real transcript.
  const pendingOptimistic = useMemo(
    () => optimisticSends.filter((o) => echoPending(o, realUserTexts, started)),
    [optimisticSends, realUserTexts, started],
  );

  // The launch prompt is delivered for good once the transcript starts; tell
  // the host so a later visit to this session does not echo it again.
  const onLaunchLandedRef = useRef(onLaunchLanded);
  onLaunchLandedRef.current = onLaunchLanded;
  useEffect(() => {
    if (started && launchPromptRef.current) onLaunchLandedRef.current?.();
  }, [started]);

  // Once a send has landed in the real transcript, prune it from state so the
  // list doesn't keep re-appending it (and the memo above stays cheap). Only
  // set state when something actually changed, to avoid a render loop.
  useEffect(() => {
    setOptimisticSends((prev) => {
      const next = prev.filter((o) => echoPending(o, realUserTexts, started));
      return next.length === prev.length ? prev : next;
    });
  }, [realUserTexts, started]);

  // Let the grace window expire so the pollers fall back to status-driven
  // arming once the resumed turn is well underway (or has already gone live).
  useEffect(() => {
    if (!resumeGrace) return;
    const timer = window.setTimeout(() => setResumeGrace(false), RESUME_GRACE_MS);
    return () => window.clearTimeout(timer);
  }, [resumeGrace]);

  // Called by ResumeComposer the moment a follow-up is accepted by the backend.
  // A bubble is owed whenever the message is on its way *now*: a resume, or an
  // enqueue that went straight into the live turn. Only a genuinely queued
  // message is honestly represented by the "Queued" chip instead — it has not
  // been delivered yet.
  //
  // An injected message does get a real transcript row, but not until the agent
  // absorbs it at its next tool boundary, which can be minutes into a long tool
  // call. Without the echo the send looked like it did nothing at all.
  const handleResumed = useCallback((
    finalPrompt: string,
    mode: "resume" | "enqueue",
    delivery?: Delivery,
  ) => {
    if (!shouldEchoSend(mode, delivery)) return;
    const text = finalPrompt.trim();
    if (text) {
      optimisticSeq.current += 1;
      const id = `optimistic-${Date.now()}-${optimisticSeq.current}`;
      const injected = mode === "enqueue";
      setOptimisticSends((prev) => [...prev, { id, text, injected }]);
    }
    // Grace is for a cold-starting `claude --resume` only; an injected message
    // went to a session that is already live and being polled.
    if (mode === "resume") setResumeGrace(true);
  }, []);

  const sessions = useSessionsStore((s) => s.sessions);
  const liveSession = useMemo(() => {
    if (!session) return null;
    return sessions.find((s) => s.id === session.id) ?? session;
  }, [session, sessions]);
  const preferredTitle = liveSession ? preferredSessionTitle(liveSession) : null;
  const pendingDecisions = useDecisionStore((s) => s.decisions);
  const [decisionRecords, setDecisionRecords] = useState<DecisionHistoryRecord[]>([]);
  // Which session `decisionRecords` was last read for. Until it matches the one
  // on screen, an empty list means "not read yet", not "no decisions".
  const [decisionsReadFor, setDecisionsReadFor] = useState<string | null>(null);
  const timelineMessages = useMemo(
    () => settlePending(
      withCodexDecisionHistory(liveSession, messages, decisionRecords),
      liveSession ? LIVE_STATUSES.has(liveSession.status) : true,
    ),
    [liveSession, messages, decisionRecords],
  );
  // Durable transcript/history rows first; optimistic user bubbles always stay
  // at the live edge and disappear once their real transcript row lands.
  const displayedMessages = useMemo(
    () => pendingOptimistic.length === 0
      ? timelineMessages
      : [...timelineMessages, ...pendingOptimistic.map(optimisticToMessage)],
    [timelineMessages, pendingOptimistic],
  );
  // The leg this session handed off to, offered at the transcript's idle tail.
  const successor = useSuccessorLeg(liveSession);
  const openSuccessor = useStableCallback(() => {
    if (successor) onOpenSession?.(successor.sessionId);
  });
  const hasOpenSession = !!onOpenSession;
  const successorOffer = useMemo(
    () =>
      successor && hasOpenSession
        ? { hop: successor.hop, title: successor.title, onOpen: openSuccessor }
        : null,
    [successor, hasOpenSession, openSuccessor],
  );
  // Earlier relay legs the reader chose to prepend. Display-only: everything
  // above that acts on this session keeps reading `displayedMessages`.
  const prevLegs = usePrevLegs({
    session: liveSession,
    messages: displayedMessages,
    fullyLoaded,
    loadEarlier,
    isLoadingEarlier,
  });
  const inlineFleetAsk = useMemo(
    () => inlinePendingFleetAsk(liveSession, pendingDecisions, decisionRecords),
    [liveSession, pendingDecisions, decisionRecords],
  );
  // Every card this session is waiting on, answered in place. A fleet__ask the
  // decision history already records as answered is dropped (the reply has not
  // reached the store yet); inlinePendingFleetAsk owns that rule.
  const sessionCards = useMemo(
    () =>
      pendingDecisions.filter(
        (d) =>
          d.request.sessionId === liveSession?.id &&
          (d.kind !== "fleet-ask" || d.id === inlineFleetAsk?.id),
      ),
    [pendingDecisions, liveSession?.id, inlineFleetAsk?.id],
  );
  const dockCards = useMemo(() => {
    if (!taskCards?.length) return sessionCards;
    const own = new Set(sessionCards.map((d) => d.id));
    return [...sessionCards, ...taskCards.filter((d) => !own.has(d.id))];
  }, [sessionCards, taskCards]);
  // A question card carries its own answer box; the follow-up composer would
  // be a second place to type into, so it steps aside while one is up.
  const dockAsks = dockCards.some((d) => d.kind === "elicitation" || d.kind === "fleet-ask");
  const reasoningPercent =
    liveSession && liveSession.totalOutputTokens > 0
      ? (liveSession.reasoningOutputTokens / liveSession.totalOutputTokens) * 100
      : 0;

  // Build tabs: [mainSession, ...activeSubagents]
  // Show tabs only when viewing a main agent that has active subagents,
  // or when viewing a subagent (show sibling tabs + parent).
  const scrollRef = useRef<HTMLDivElement>(null);
  const autoScrollingRef = useRef(false);
  const [isFollowing, setIsFollowing] = useState(true);
  // The composer floats over the bottom of the transcript (chatbot-style), so
  // the scroller has to reserve exactly its height as bottom padding or the
  // last message hides underneath it. Measured, not guessed: the box grows with
  // the draft, the option pills and the queued-follow-up chips.
  const dockRef = useRef<HTMLDivElement>(null);
  /* The messages pane. The expanded doc card's width is a ratio of *this* box,
     and the transcript reserves the same number as a right-hand band. */
  const messagesPaneRef = useRef<HTMLDivElement>(null);
  // Where an expanded rail row draws its reader (see readerHost). State, not a
  // ref: the rail's portals have to re-render once the element exists.
  const [readerHost, setReaderHost] = useState<HTMLDivElement | null>(null);
  /* The row holding the two slabs, and the width it would have to have to seat
     the drawer *beside* the rail — see `railCovered` below. Both measured: the
     second one comes off a zero-height probe (`.fit_probe`) whose width is that
     sum expressed in CSS, so the comparison uses the same clamp()/% the layout
     uses instead of a copy of those numbers here that would silently rot when
     the CSS is tuned. */
  const bodyRowRef = useRef<HTMLDivElement>(null);
  const fitProbeRef = useRef<HTMLDivElement>(null);
  const [bodyRowW, setBodyRowW] = useState(0);
  const [railFitW, setRailFitW] = useState(0);
  const rowMounted = liveSession != null;
  useEffect(() => {
    const row = bodyRowRef.current;
    const probe = fitProbeRef.current;
    if (!row || !probe) return;
    const read = () => {
      setBodyRowW(row.clientWidth);
      setRailFitW(probe.getBoundingClientRect().width);
    };
    const ro = new ResizeObserver(read);
    ro.observe(row);
    ro.observe(probe);
    read();
    return () => ro.disconnect();
  }, [rowMounted]);
  const [dockHeight, setDockHeight] = useState(0);
  /* The conversation is no longer one tab among many — it owns this column for
     good. Beside it are two surfaces, at two different levels: a permanent rail
     of cards for what is in play right now (running subagents, docs the agent
     named), and a drawer that floats over the transcript to show one looked-up
     thing at a time (Skills, Decision, Token, Tasks, Background Tasks, Temp Files,
     Workflow, or one doc at full width). See detailAux.ts for the state and why the
     two are no longer one tab strip. */
  /* Scoped to this session: the component is re-pointed rather than remounted,
     so the hook is what keeps one conversation's doc cards out of the next
     one's rail. See useSessionAux. */
  const [aux, setAux] = useSessionAux(liveSession?.id);
  /* The rail's visibility, when the reader has an opinion about it. `null` is
     the default and means "follow the content": present exactly when there are
     cards, zero width otherwise. The toolbar switch writes a boolean here, so
     it always flips what is actually on screen — that is the whole contract of
     a switch, and it is why this is an override rather than a plain boolean
     that would have to fight the auto behaviour. Reset per session below. */
  const [railOverride, setRailOverride] = useState<boolean | null>(null);
  /* Side questions about this session's prose (选区追问), read from disk and
     polled while a fork is answering. Scoped to the session like `aux`. */
  const {
    explains,
    all: allExplains,
    hidden: hiddenExplains,
    loaded: explainsLoaded,
    ask: askExplainRecord,
    dismiss: dismissExplain,
    restore: restoreExplain,
  } = useSessionExplains(liveSession?.id);
  const { docs: docHistory, forget: forgetDoc, forgetAll: forgetAllDocs } = useDocHistory(
    liveSession?.id,
  );
  const [explainBusy, setExplainBusy] = useState(false);
  /* The header's numeric chips — spend, tokens, reasoning share, compactions —
     are reference figures you look up, not identity you read at a glance. Seven
     of them in a row turned the title area into a status bar, so they collapse
     behind one toggle and the row keeps only what names the session. Context %
     is the exception: see the render for why the warn state stays out. */
  // Also the ··· menu's developer view. Remembered across sessions and
  // launches: someone who wants the internals wants them on every task.
  const [metricsOpen, setMetricsOpenState] = useState(() => getItem("detail-dev-view") === "1");
  const setMetricsOpen = (next: (v: boolean) => boolean) =>
    setMetricsOpenState((v) => {
      const n = next(v);
      setItem("detail-dev-view", n ? "1" : "0");
      return n;
    });
  const [taskPlans, setTaskPlans] = useState<TaskPlanDetail[]>([]);
  // Which `workspace\0session` key `taskPlans` was last read (or failed to
  // read) for. Until it matches the one on screen, an empty list means "not
  // read yet", not "no plans".
  const [taskPlansReadFor, setTaskPlansReadFor] = useState<string | null>(null);
  const [liveThinking, setLiveThinking] = useState<LiveThinking | null>(null);

  // Claude Code Workflow runs for this session → reconstructed DAG, surfaced as
  // a session-level "Workflow" tab (not inline in the conversation). Publishing
  // the run rollup to the store drives the SessionCard chip.
  const setWorkflowRunCount = useSessionsStore((s) => s.setWorkflowRunCount);
  const workflowTrees = useWorkflowTrees(liveSession?.jsonlPath ?? null, !!liveSession, paused);
  const hasWorkflows = workflowTrees.length > 0;
  useEffect(() => {
    const sid = liveSession?.id;
    if (!sid) return;
    const running = workflowTrees.filter((tr) =>
      tr.agents.some((a) => a.status === "running"),
    ).length;
    setWorkflowRunCount(sid, { total: workflowTrees.length, running });
  }, [liveSession?.id, workflowTrees, setWorkflowRunCount]);
  // Live thinking: while the session is actively streaming, poll its
  // stream-json sidecar for the token-level reasoning the CLI is emitting right
  // now (the JSONL transcript only lands a *completed* thinking block, so this
  // is the only way to show reasoning as it streams — same payload the VS Code
  // extension renders, just teed to a file). Stops polling once the session
  // leaves an active status; clears when the stream is no longer streaming.
  const liveSessionId = liveSession?.id;
  // `resumeGrace` keeps the tail/live-thinking pollers armed in the seconds
  // right after a submit, before rescan flips the session to a live status.
  const liveActive = (!!liveSession && shouldFollowSession(liveSession)) || resumeGrace;
  useEffect(() => {
    if (!liveSessionId || !liveActive) {
      setLiveThinking(null);
      return;
    }
    // Backgrounded (hidden tab): freeze on the last reasoning we showed rather
    // than clearing it. This is the hottest poller in the component (700ms), so
    // leaving it running for every open tab is exactly what we're avoiding.
    if (paused) return;
    let cancelled = false;
    const poll = () => {
      // Keyed by session: two tabs on the same session share a sample, two
      // different sessions don't. At 700ms this is the hottest poller in the
      // app, so a backend that answers slower than the interval would otherwise
      // stack one copy per tick (7 of them on the 2026-09-10 cold start).
      singleFlight(`read_live_thinking:${liveSessionId}`, () =>
        invoke<LiveThinking | null>("read_live_thinking", { sessionId: liveSessionId }),
      )
        .then((lt) => {
          if (!cancelled)
            setLiveThinking((previous) => retainLiveThinking(previous, lt, liveSessionId));
        })
        // A failed sample carries no evidence that the stream disappeared.
        // The inactive-status branch above clears it when the turn really ends.
        .catch(() => {});
    };
    poll();
    const timer = window.setInterval(poll, 700);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [liveSessionId, liveActive, paused]);

  // The sidecar and transcript are separate transports. Keep the live block
  // through an empty sidecar sample, then retire it in the same render that its
  // durable assistant message arrives so the handoff neither flashes nor
  // duplicates the reasoning.
  useEffect(() => {
    setLiveThinking((previous) =>
      previous && liveThinkingLanded(messages, previous) ? null : previous,
    );
  }, [messages]);

  // This component is not remounted when the open session changes — the props
  // are re-derived and every piece of state has to be re-scoped by hand. The
  // retained reasoning is state, so gate it on ownership at the render instead
  // of waiting for the next 700ms sample to reject it: otherwise switching from
  // a streaming session leaves its reasoning pinned above the new session's
  // composer for a beat (and, for a session with no sidecar at all, forever).
  const shownLiveThinking =
    liveThinking && liveThinking.sessionId === liveSessionId ? liveThinking : null;

  // Standalone-mode live tail: the initial fetch above is a one-shot, which
  // was fine when the only standalone consumer was DecisionPanel (a pending
  // decision blocks the agent, so the transcript is static) — but HistoryView
  // renders *running* sessions this way. While the session is active, re-pull
  // the tail on an interval. `get_messages_tail` goes through the Backend
  // trait, so local and remote sessions both work. The status flip to
  // non-active lags the final transcript writes by a scan cycle, so the last
  // polls before the interval stops still catch the closing messages.
  // Frozen while backgrounded; the fetch effect above catches the tab up the
  // moment it returns to the foreground.
  const standaloneJsonlPath = isStandalone ? localSession?.jsonlPath : undefined;
  useEffect(() => {
    if (!standaloneJsonlPath || !liveActive || paused) return;
    let cancelled = false;
    let inFlight = false;
    const poll = () => {
      // Skip while a load-earlier refetch is in flight — it fetches a wider
      // window and would race a stale-tail overwrite from us.
      if (inFlight || localLoadingRef.current) return;
      inFlight = true;
      // Incremental follow: read only what the agent appended since last tick.
      // The window path below re-read the whole fetched window every 1.5s,
      // which on a 4513-record transcript took 1–3s per poll — longer than the
      // interval scheduling it. Falls back the moment the cursor is gone
      // (unsupported source, or an error that invalidated it).
      const offset = tailOffsetRef.current;
      if (offset !== null) {
        invoke<TailDelta>("get_messages_since", {
          jsonlPath: standaloneJsonlPath,
          offset,
        })
          .then((d) => {
            if (cancelled) return;
            tailOffsetRef.current = d.offset;
            if (d.messages.length > 0) {
              setLocalMessages((prev) => appendTailDelta(prev, d.messages));
            }
          })
          .catch(() => {
            // Drop back to the window path rather than going quiet: a follower
            // that stops delivering messages looks exactly like an idle agent.
            if (!cancelled) tailOffsetRef.current = null;
          })
          .finally(() => {
            inFlight = false;
          });
        return;
      }
      // Fallback: no byte cursor for this source (dsh://) or the cursor read
      // failed. Re-request a window and grow it only by what actually arrived —
      // see `liveTailWindow` for what the old unconditional +1000 cost.
      const tail = localTailRef.current;
      invoke<RawMessage[]>("get_messages_tail", {
        jsonlPath: standaloneJsonlPath,
        tail,
      })
        .then((msgs) => {
          if (cancelled) return;
          setLocalMessages((prev) => reconcileMessages(prev, msgs));
          setLocalFullyLoaded(msgs.length < tail);
          // Keep the window's start pinned as the transcript grows, so nothing
          // the reader has scrolled back to slides out of the top. Growth is
          // measured against the previous window's last record — see
          // `liveTailWindow` for the rule and what it costs to get wrong.
          const arrived = arrivedSince(prevLastIdRef.current, msgs);
          prevLastIdRef.current = recordId(msgs[msgs.length - 1]);
          const grown = nextLiveTail({ tail, returned: msgs.length, arrived });
          if (grown !== tail) setLocalTail(grown);
        })
        .catch(() => {})
        .finally(() => {
          inFlight = false;
        });
    };
    const timer = window.setInterval(poll, LIVE_TAIL_POLL_MS);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [standaloneJsonlPath, liveActive, paused]);

  // Open a subagent's session (see findAgentSession). No-op if a scan hasn't
  // surfaced it yet.
  const openAgentSession = useStableCallback((agentId: string) => {
    const target = findAgentSession(sessions, agentId);
    if (target) open(target);
  });

  // Rebuilt when `sessions` moves so memo'd rows re-ask `has`; the closures are
  // made by a module-level factory so they hold `sessions`, not this render.
  const agentNav = useMemo(
    () => makeAgentNav(sessions, openAgentSession),
    [sessions, openAgentSession],
  );

  useEffect(() => {
    setDecisionRecords([]);
    // Switching sessions must not carry another session's pending echo over —
    // except the prompt this session was just launched with, which the CLI
    // will not write for a few seconds yet.
    const launched = launchPromptRef.current?.trim();
    setOptimisticSends(
      launched ? [{ id: `${LAUNCH_ECHO_PREFIX}${liveSession?.id ?? ""}`, text: launched }] : [],
    );
    setResumeGrace(!!launched);
    // "I pinned the rail open on that session" is not an opinion about the next
    // one — hand the new session back to the content-follows default.
    setRailOverride(null);
  }, [liveSession?.id]);

  // Resume entry: only for "New Session" entrypoint tag main sessions whose
  // process has exited—spawns `claude --resume <sid> -p <follow-up>` detached via
  // the generic resume chain. The form itself (prompt + attachments +
  // model/effort/permission overrides) lives in ResumeComposer, docked at the
  // bottom of the "Conversation" tab whenever the session is resumable—no
  // separate "Resume Session" toggle to click.
  const canResume = !!liveSession && canResumeSession(liveSession);
  // While the turn is still running, the same dock offers to *queue* a
  // follow-up instead of resuming (which would race the live turn).
  const canEnqueue = !!liveSession && canEnqueueSession(liveSession);

  useEffect(() => {
    const sid = liveSession?.id;
    if (!sid) return;
    let cancelled = false;

    const refresh = () =>
      invoke<DecisionHistoryRecord[]>("list_session_decisions", {
        sessionId: sid,
        jsonlPath: liveSession?.jsonlPath ?? null,
      })
        .then((r) => {
          if (cancelled) return;
          setDecisionRecords(r ?? []);
          setDecisionsReadFor(sid);
        })
        .catch(() => {
          if (cancelled) return;
          setDecisionRecords([]);
          setDecisionsReadFor(sid);
        });

    void refresh();
    const unsubscribe = subscribeDecisionHistoryRefresh(refresh);
    return () => {
      cancelled = true;
      unsubscribe();
    };
  }, [liveSession?.id, liveSession?.jsonlPath]);

  // Honor an explicit initial facet (e.g. the user clicked the card's plan row
  // → open straight to Tasks). Opens it in the aux column; the conversation is
  // always on screen either way.
  useEffect(() => {
    if (isStandalone) return;
    const facet = global.initialTab;
    if (!facet || !isAuxFacet(facet)) return;
    setAux((st) => showFacet(st, facet));
  }, [isStandalone, global.session?.id, global.initialTab]);

  // TASKS.md plan for THIS session — scoped to the plan the session is focused
  // on (via its task-progress record), not every plan the workspace ever had.
  // Fetched through the Backend trait so it works for both local and remote
  // sessions. No session id → nothing to scope to → show nothing.
  const workspacePath = liveSession?.workspacePath;
  const sessionId = liveSession?.id;

  /** Open a doc—a repo file, a wiki doc, or a URL the agent named—in the
   *  auxiliary column. Every surface that renders agent prose routes here:
   *  the thing the transcript named opens beside the sentence that named it,
   *  instead of taking over the window (the Repo / Wiki pages) or landing in
   *  the window's tab strip, where reading it costs sight of the conversation. */
  const openAuxDoc = useStableCallback((kind: AuxDocKind, ref: string, label?: string) => {
    setAux((st) => openDoc(st, kind, ref, label));
    // The rail keeps 8 and clears on a session switch; the reading list
    // keeps every ref so the facet panel can offer this one back later.
    if (sessionId) rememberDoc(sessionId, kind, ref, label || auxDocLabel(kind, ref));
  });
  const openFileInAux = useStableCallback((absPath: string) => openAuxDoc("file", absPath));

  /** What a transcript's ingest card (Artifacts / Wiki) does when clicked: open
   *  the thing in the rail, or—when it is already open there—hand it to its
   *  page. The card reads `expanded` to tell those two apart. */
  const ingestOpen = useMemo<IngestOpenContext>(
    () => ({ open: openAuxDoc, expandedId: aux.expanded }),
    [openAuxDoc, aux.expanded],
  );

  // Paths the agent wrote in backticks become clickable chips. Memoised because
  // MessageRow is memo'd — a fresh object each render would re-render every row.
  const pathLinks = useMemo<PathLinkContext | undefined>(() => {
    if (!workspacePath) return undefined;
    return { workspaceRoot: workspacePath, openInFiles: openFileInAux };
  }, [workspacePath, openFileInAux]);

  // What a failed-turn card needs to act: the same live-refreshed session the
  // rest of this pane reads, narrowed to the four fields the card uses.
  // Memoised for the same reason `pathLinks` is — MessageRow is memo'd, and a
  // fresh object every render would re-render every row in the transcript.
  const apiErrorCtx = useMemo<ApiErrorContext | null>(() => {
    const s = liveSession ?? session;
    if (!s?.id || !s.workspacePath) return null;
    return {
      sessionId: s.id,
      workspacePath: s.workspacePath,
      agentSource: s.agentSource,
      isSubagent: s.isSubagent,
      live: canEnqueueSession(s),
    };
  }, [liveSession, session]);

  // `[[slug]]` refs the agent wrote become links. Agents are told to publish
  // findings to the wiki and to cross-reference them that way, so the refs were
  // already all over the transcripts — as plain text, because nothing here had
  // ever handed the renderer a wiki context. Provided (not threaded) for the
  // reason spelled out in wikiLinksContext.
  //
  // Unknown slugs render grayed out rather than clickable, which is exactly the
  // signal worth having: it marks a doc the agent said it would write and
  // didn't. But the list is fetched once per app run, so a doc the session
  // published a minute ago is missing from it and its ref would gray out too —
  // a miss buys one re-read (once per slug) before we believe it.
  const { docs: wikiDocs, loaded: wikiLoaded, inFlight: wikiInFlight } = useWikiDocs();
  const wikiLinks = useMemo<WikiLinkContext>(
    () => makeWikiLinks(wikiSlugIndex(wikiDocs), wikiLoaded, wikiInFlight, openAuxDoc),
    [wikiDocs, wikiLoaded, wikiInFlight, openAuxDoc],
  );

  const taskPlansKey = workspacePath && sessionId ? `${workspacePath}\0${sessionId}` : null;
  // The live plan summary rides every scan; when it moves (a step added or
  // checked, a new plan focused) the detailed list read below is stale, so
  // re-read it. Without this, steps added mid-run only showed after
  // switching sessions away and back.
  const livePlan = liveSession?.taskPlan;
  const livePlanSig = livePlan
    ? `${livePlan.planId ?? ""}|${livePlan.done}|${livePlan.total}|${livePlan.currentTask ?? ""}`
    : "";
  useEffect(() => {
    if (!workspacePath || !sessionId) {
      setTaskPlans([]);
      return;
    }
    let cancelled = false;
    const key = `${workspacePath}\0${sessionId}`;
    invoke<TaskPlanDetail[]>("get_task_plans", { workspacePath, sessionId })
      .then((r) => {
        if (cancelled) return;
        setTaskPlans(r ?? []);
        setTaskPlansReadFor(key);
      })
      .catch(() => {
        if (cancelled) return;
        setTaskPlans([]);
        setTaskPlansReadFor(key);
      });
    return () => {
      cancelled = true;
    };
  }, [workspacePath, sessionId, livePlanSig]);
  const hasTaskPlans = taskPlans.length > 0;
  // No session/workspace means nothing to read, which counts as settled.
  const taskPlansLoaded = taskPlansKey === null || taskPlansReadFor === taskPlansKey;

  // Claude Code gives every session a private scratch dir and tells it to keep
  // temp files there rather than in /tmp. Probe the top level once per session:
  // an empty list (or an error — the session predates the convention, ran on
  // another machine, or never wrote a file) means no tab at all. Goes through
  // the Backend trait, so remote sessions resolve it on the probe host.
  const [scratchpadCount, setScratchpadCount] = useState(0);
  useEffect(() => {
    if (!workspacePath || !sessionId) {
      setScratchpadCount(0);
      return;
    }
    let cancelled = false;
    invoke<ExplorerEntry[]>("list_scratchpad_dir", {
      workspace: workspacePath,
      sessionId,
      relPath: "",
    })
      .then((entries) => {
        if (!cancelled) setScratchpadCount(entries?.length ?? 0);
      })
      .catch(() => {
        if (!cancelled) setScratchpadCount(0);
      });
    return () => {
      cancelled = true;
    };
  }, [workspacePath, sessionId]);
  const hasScratchpad = scratchpadCount > 0;

  // Checkpoint notes (`~/.fleet/notes/`) — the agent's own store for surviving a
  // context compaction. Probed on the same terms as the scratchpad: the facet
  // only appears for a session that actually took notes. The count spans the
  // handoff chain, because so does what the agent could read.
  const [noteCount, setNoteCount] = useState(0);
  useEffect(() => {
    if (!sessionId) {
      setNoteCount(0);
      return;
    }
    let cancelled = false;
    invoke<NoteFile[]>("list_session_notes", { sessionId })
      .then((files) => {
        if (!cancelled) setNoteCount(files?.length ?? 0);
      })
      .catch(() => {
        if (!cancelled) setNoteCount(0);
      });
    return () => {
      cancelled = true;
    };
  }, [sessionId]);
  const hasNotes = noteCount > 0;

  // Background tasks the session was still waiting on when it last ended a turn
  // (shells, monitors, subagents — see `bg_guard`). Only populated while the
  // session's latest hook event is that Stop and within the 5-min freshness
  // window, so the tab naturally appears only when there's something to show.
  const bgTasks = liveSession?.backgroundTasks ?? [];
  const hasBgTasks = bgTasks.length > 0;

  /* Clicking a doc card expands it into a reader in place, and clicking the
     expanded one collapses it back — the card is its own on/off control. */
  const pickDoc = useCallback((id: string) => {
    setAux((st) => toggleDoc(st, id));
  }, []);
  /* Same for a subagent card: its transcript expands in the rail rather than
     replacing the conversation the card is floating over. */
  const pickAgent = useCallback((s: SessionInfo) => {
    setAux((st) => toggleAgent(st, s.id));
  }, []);
  const dropAgent = useCallback((s: SessionInfo) => {
    setAux((st) => closeAgent(st, s.id));
  }, []);
  /* Picking a facet from the overflow menu only ever *opens* it: a menu item
     that sometimes closed the panel you just asked for would read as the click
     having missed. */
  const openFacet = useCallback((id: AuxFacet) => {
    setAux((st) => showFacet(st, id));
  }, []);
  const closeAuxPanel = useCallback(() => {
    setAux((st) => closeAux(st));
  }, []);
  const openWebInAux = useStableCallback(
    (url: string) => {
      openAuxDoc("web", url);
    },
  );
  const dropDoc = useCallback((id: string) => {
    setAux((st) => closeDoc(st, id));
  }, []);
  /* The rail caps at MAX_AUX_DOCS and a talkative session fills it, so clearing
     the stack is offered from the cards' own menus rather than only one ✕ at a
     time. */
  const dropOtherDocs = useCallback((id: string) => {
    setAux((st) => closeOtherDocs(st, id));
  }, []);
  const dropAllDocs = useCallback(() => {
    setAux((st) => closeAllDocs(st));
  }, []);
  /* A side-question card expands into its exchange the way a doc card does. */
  const pickExplain = useCallback((id: string) => {
    setAux((st) => toggleExplain(st, id));
  }, []);
  /** ✕ on a side-question card hides the whole chain it renders, not one turn
   *  of it — a card that dropped a turn and kept the rest would be a card the
   *  reader cannot get rid of. */
  const dropExplain = useStableCallback(
    (ids: string[]) => {
      for (const id of ids) dismissExplain(id);
      setAux((st) => (ids.some((id) => st.expanded === explainCardId(id)) ? { ...st, expanded: null } : st));
    },
  );
  /** A library row for a side question: un-hide it if the rail had dropped it,
   *  then expand it there. Same destination either way — the panel's job is to
   *  hand things back to the rail, not to become a second reader. */
  const reopenExplain = useStableCallback(
    (id: string) => {
      // A library row is one record, but the rail's card is its whole chain:
      // restore every turn of it, and expand the card by its root id.
      const picked = allExplains.find((r) => r.id === id);
      const root = picked ? threadRootId(picked) : id;
      const chain = allExplains.filter((r) => threadRootId(r) === root);
      for (const r of chain) restoreExplain(r.id);
      if (chain.length === 0) restoreExplain(id);
      setAux((st) => ({ ...st, expanded: explainCardId(root) }));
      setRailOverride((v) => (v === false ? null : v));
    },
  );
  /** A library row for a doc: the same call the transcript link makes, so a
   *  doc recovered from the list is indistinguishable from one just opened. */
  const reopenDoc = useStableCallback(
    (kind: AuxDocKind, ref: string, label: string) => {
      openAuxDoc(kind, ref, label);
      setRailOverride((v) => (v === false ? null : v));
    },
  );
  /** A library row for a subagent, live or long finished. Expanding pins it,
   *  which is what puts a retired agent back on the rail (see `railAgents`). */
  const reopenAgent = useCallback((s: SessionInfo) => {
    setAux((st) => toggleAgent(st, s.id));
    setRailOverride((v) => (v === false ? null : v));
  }, []);
  /** Scroll the transcript back to the passage a side question quoted, flash
   *  its row, and re-select the passage itself. The uuid is the durable key;
   *  the index is the fallback for a record (or a row) without one. */
  const locateExplain = useCallback((rec: ExplainRecord) => {
    const root = scrollRef.current;
    if (!root) return;
    const row = locateExplainRow(root, rec.anchor, styles.explain_flash);
    if (row) selectQuoteIn(row, rec.quote);
  }, []);
  /** Submit a question about a selected passage: fork the session and put the
   *  answer's card in the rail, expanded, with the rail shown if it was hidden. */
  const askExplain = useStableCallback(
    async (sel: AssistantSelection, preset: ExplainPreset, question?: string) => {
      const sid = liveSession?.id;
      const path = liveSession?.jsonlPath;
      if (!sid || !path) return;
      setExplainBusy(true);
      try {
        const rec = await askExplainRecord({
          sessionId: sid,
          sessionPath: path,
          workspacePath: workspacePath || undefined,
          quote: sel.quote,
          preset,
          question: preset === "custom" ? question : undefined,
          anchor: { msgUuid: sel.msgUuid ?? undefined, msgIdx: sel.msgIdx },
          thread: [],
        });
        setRailOverride((v) => (v === false ? null : v));
        setAux((st) => ({ ...st, expanded: explainCardId(rec.id) }));
      } finally {
        setExplainBusy(false);
      }
    },
  );
  /** Continue a settled side question: the same passage, the prior Q/A folded
   *  into a fresh fork of the session (the fork itself is never resumed). */
  const followUpExplain = useStableCallback(
    async (prev: ExplainRecord, question: string) => {
      const sid = liveSession?.id;
      const path = liveSession?.jsonlPath;
      if (!sid || !path) return;
      setExplainBusy(true);
      try {
        const rec = await askExplainRecord({
          sessionId: sid,
          sessionPath: path,
          workspacePath: workspacePath || undefined,
          quote: prev.quote,
          preset: "custom",
          question,
          anchor: prev.anchor ?? undefined,
          thread: [...(prev.thread ?? []), prev.id],
        });
        // The chain's card is keyed by its *root*, so expanding the new
        // record's own id would leave the reader staring at a collapsed card.
        setAux((st) => ({ ...st, expanded: explainCardId(threadRootId(rec)) }));
      } finally {
        setExplainBusy(false);
      }
    },
  );

  // `isFollowing` drives the footer, but the pin below runs from a
  // ResizeObserver callback that must not re-subscribe on every state change —
  // so mirror the state into a ref and write both through one reducer.
  const followRef = useRef<FollowState>(initialFollowState);
  const applyFollow = useCallback((input: FollowInput) => {
    const next = nextFollowState(followRef.current, input);
    if (next.following === followRef.current.following && next.detached === followRef.current.detached) {
      return;
    }
    followRef.current = next;
    setIsFollowing(next.following);
  }, []);

  useEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    const onScroll = () => {
      if (autoScrollingRef.current) {
        const dist = el.scrollHeight - el.scrollTop - el.clientHeight;
        if (dist <= 1) autoScrollingRef.current = false;
        return;
      }
      applyFollow({
        kind: "scroll",
        distFromBottom: el.scrollHeight - el.scrollTop - el.clientHeight,
      });
    };
    // An upward gesture detaches immediately, before the scroll it causes is
    // even dispatched. Position alone can't express "I want to read back": the
    // reader is still inside the slack window at that point, so the distance
    // rule would keep following and the pin would drag them back down.
    const onWheel = (ev: WheelEvent) => {
      // Wheel bubbles, so scrolling *inside* a card in the transcript lands
      // here too. Reading back through a subagent's result is not a request to
      // stop following the transcript, so let the card have its own gesture.
      if (nestedScrollerWillConsume(el, ev)) return;
      autoScrollingRef.current = false;
      applyFollow({ kind: "gesture", intent: ev.deltaY });
    };
    const onPointerDown = () => {
      autoScrollingRef.current = false;
    };
    el.addEventListener("scroll", onScroll, { passive: true });
    el.addEventListener("wheel", onWheel, { passive: true });
    el.addEventListener("pointerdown", onPointerDown, { passive: true });
    return () => {
      el.removeEventListener("scroll", onScroll);
      el.removeEventListener("wheel", onWheel);
      el.removeEventListener("pointerdown", onPointerDown);
    };
  }, [applyFollow, session]);

  // A different session starts pinned again.
  useEffect(() => {
    followRef.current = initialFollowState;
    setIsFollowing(true);
  }, [liveSession?.id]);

  // Pin the viewport to the newest message for as long as the reader has not
  // scrolled away to read history.
  //
  // A transcript's height is not final on the frame it mounts: message images
  // carry no intrinsic size, and syntax highlighting and markdown settle over
  // later frames. Jumping to `scrollHeight` once inside a rAF — as this used to
  // — measures a container that is still nearly empty on a long transcript, so
  // the browser clamps scrollTop back to ~0; the old code then latched a
  // done-flag, and nothing ever corrected the position once the content grew.
  // That parked the reader at the top of several thousand px of messages.
  // Re-pin on every height change instead.
  const hasMessages = messages.length > 0;
  const hasLiveThinking = !!(shownLiveThinking?.streaming && shownLiveThinking.thinking);
  const hasDockCards = dockCards.length > 0;
  useEffect(() => {
    const el = scrollRef.current;
    if (!el) return;

    let previousHeight: number | null = null;
    const pin = () => {
      const nextHeight = el.scrollHeight;
      const behavior = followGrowthBehavior(previousHeight, nextHeight);
      previousHeight = nextHeight;
      if (!followRef.current.following || behavior === null) return;
      autoScrollingRef.current = behavior === "smooth";
      if (behavior === "smooth") {
        el.scrollTo({ top: nextHeight, behavior });
      } else {
        el.scrollTop = nextHeight;
      }
    };

    // Observe the children, not the scroll box: the box's own border box never
    // changes size, it is the content inside it that grows. Re-subscribing when
    // the child set changes (loading placeholder -> list, live thinking block)
    // is why those flags are in the dependency list — the inline decision
    // dock is one such child: a card arriving must keep a following reader
    // at the bottom, and answering it must not leave them stranded.
    const ro = new ResizeObserver(pin);
    for (const child of Array.from(el.children)) ro.observe(child);
    pin();
    return () => ro.disconnect();
  }, [liveSession?.id, hasMessages, hasLiveThinking, inlineFleetAsk?.id, hasDockCards]);

  const scrollToBottom = useCallback(() => {
    scrollRef.current?.scrollTo({ top: scrollRef.current.scrollHeight, behavior: "smooth" });
  }, []);

  // ── Scroll-freeze snapshot (⌥⇧S) ────────────────────────────────────────────
  // The transcript occasionally refuses to scroll until the window is resized,
  // and no explanation has survived scrutiny yet — see `scrollSnapshot.ts` for
  // what the readings are meant to separate. Take one while it is stuck and one
  // after the resize that released it; both land on the clipboard.
  //
  // A hotkey rather than a devtools one-liner because opening the inspector
  // resizes the webview, which is the very thing known to clear the freeze: the
  // act of going to look would destroy the state being looked at.
  const [snapshots, setSnapshots] = useState<string[]>([]);
  // Render-synced so the keydown listener (mounted once) reads current values
  // without re-subscribing. What the DOM cannot say about itself: a pane
  // measured holding one message while its owner had 1621 renderable records is
  // only a contradiction once both halves are in the same reading.
  const probeCountsRef = useRef<Record<string, string | number | boolean>>({});
  probeCountsRef.current = {
    msgs: messages.length,
    displayed: displayedMessages.length,
    renderable: displayedMessages.filter(isRenderableRow).length,
    tail: isStandalone ? localTail : global.loadedTail ?? -1,
    fullyLoaded,
    isLoading,
    stalled: loadStalled,
    failed: loadError != null,
    following: followRef.current.following,
    detached: followRef.current.detached,
    // The conversation is no longer a tab; what varies is which auxiliary
    // panel is up beside it (null = closed).
    tab: aux.active ?? "—",
    dockH: dockHeight,
  };
  useEffect(() => {
    const onKey = (ev: KeyboardEvent) => {
      if (!ev.altKey || !ev.shiftKey || ev.code !== "KeyS") return;
      const el = scrollRef.current;
      if (!el) return;
      ev.preventDefault();
      const stamp = new Date().toTimeString().slice(0, 8);
      const text = formatSnapshot(
        takeScrollSnapshot(el, currentViewMetrics(), stamp, probeCountsRef.current),
      );
      setSnapshots((prev) => [...prev, text]);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);
  useEffect(() => {
    if (snapshots.length === 0) return;
    writeText(snapshots.join("\n\n")).catch(() => {});
  }, [snapshots]);

  // Keep the transcript's bottom padding equal to the floating dock's height.
  // The dock mounts and unmounts with the composer / follow pill, so this
  // re-subscribes on those flags; its *size* changes (a growing draft) come
  // through the observer.
  const showsComposer = (canResume || canEnqueue) && !!liveSession;
  const composerShown = showsComposer && !dockAsks;
  useEffect(() => {
    const el = dockRef.current;
    if (!el) {
      setDockHeight(0);
      return;
    }
    const measure = () => setDockHeight(el.offsetHeight);
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    measure();
    return () => ro.disconnect();
  }, [composerShown, isFollowing, liveSession?.id]);

  // Padding is applied by React on the next paint, which grows scrollHeight
  // under a reader who is pinned to the newest message. Re-pin in the same
  // frame so a composer that expands while typing doesn't leave the last
  // message drifting up behind it.
  useLayoutEffect(() => {
    if (!followRef.current.following) return;
    const el = scrollRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [dockHeight]);

  /** Subagents of this session family that are running *right now* — the cards
   *  at the top of the auxiliary rail. Workflow fan-out agents are included
   *  (unlike the scope dropdown, which excludes them to stay a menu): "view all
   *  agent states for this task" means all of them, and the deck caps its render
   *  rather than its input. Sorted most-recently-active first so the cap keeps
   *  the ones actually moving. */
  const liveSubagents = useMemo((): SessionInfo[] => {
    if (!liveSession) return [];
    const parentId = liveSession.isSubagent
      ? liveSession.parentSessionId
      : liveSession.id;
    if (!parentId) return [];
    return sessions
      .filter(
        (s) =>
          s.isSubagent &&
          s.parentSessionId === parentId &&
          s.id !== liveSession.id &&
          isLiveMember(s),
      )
      .sort(byCreation);
  }, [liveSession, sessions]);

  /** The same family, finished ones included — what the library facet lists.
   *  The rail only ever shows the live ones (and one pinned leftover), so this
   *  is the only place a subagent that ended an hour ago can be found again
   *  without leaving the conversation. */
  const allSubagents = useMemo((): SessionInfo[] => {
    if (!liveSession) return [];
    const parentId = liveSession.isSubagent ? liveSession.parentSessionId : liveSession.id;
    if (!parentId) return [];
    return sessions
      .filter((s) => s.isSubagent && s.parentSessionId === parentId && s.id !== liveSession.id)
      .sort((a, b) => b.lastActivityMs - a.lastActivityMs);
  }, [liveSession, sessions]);

  const tabs = useMemo((): SessionInfo[] => {
    if (!liveSession) return [];

    let mainSession: SessionInfo | undefined;
    let subagents: SessionInfo[];

    // Exclude workflow fan-out agents — surfaced only for "open from DAG node",
    // not as conversation tabs (100+ per run). See isWorkflowAgent.
    if (liveSession.isSubagent && liveSession.parentSessionId) {
      mainSession = sessions.find((s) => s.id === liveSession.parentSessionId);
      subagents = sessions.filter(
        (s) =>
          s.isSubagent &&
          s.parentSessionId === liveSession.parentSessionId &&
          !isWorkflowAgent(s)
      );
    } else {
      mainSession = liveSession;
      subagents = sessions.filter(
        (s) =>
          s.isSubagent &&
          s.parentSessionId === liveSession.id &&
          !isWorkflowAgent(s)
      );
    }

    if (subagents.length === 0) return [];

    // Show finished subagents too, not just the running one: once a subagent
    // goes Idle (or stalls at RateLimited) it used to vanish from the selector,
    // leaving the only way back into its transcript the "open subagent" button
    // buried in its Agent card. Order active first, then most-recently-active
    // finished ones, and cap the list — a parent that fanned out dozens/hundreds
    // of subagents would otherwise flood the scope dropdown. The menu scrolls
    // (see AgentScopeSwitcher) so the capped set stays reachable.
    const active = subagents.filter((s) => isLiveMember(s));
    const finished = subagents
      .filter((s) => !isLiveMember(s))
      .sort((a, b) => b.lastActivityMs - a.lastActivityMs);
    let ordered = [...active, ...finished].slice(0, SUBAGENT_TAB_CAP);

    // Never drop the subagent currently being viewed, even if more-recent
    // siblings pushed it past the cap — its tab must stay selectable.
    if (
      liveSession.isSubagent &&
      !ordered.some((s) => s.id === liveSession.id)
    ) {
      ordered = [liveSession, ...ordered.slice(0, SUBAGENT_TAB_CAP - 1)];
    }

    return mainSession ? [mainSession, ...ordered] : ordered;
  }, [liveSession, sessions]);

  const libraryCount = allExplains.length + docHistory.length + allSubagents.length;

  /* The session's facets—Skills, Decision, Token, Tasks, Background Tasks,
     Temp Files, Notes, Workflow—are things you go *look up*, one at a time, so
     they live in the header's overflow menu rather than as seven permanent tabs
     above the panel. Conditional ones appear on the same terms their old tabs
     did: only when the session has something to show. The tab strip then carries
     only what the session itself put there (see `auxTabs`). */
  const auxFacets = useMemo((): AuxFacetItem[] => {
    const list: AuxFacetItem[] = [];
    // First in the menu, and unconditional: it is the one facet that answers
    // "where did that card go", so it has to be findable even when the session
    // has nothing in it yet (its empty state says as much).
    list.push({
      id: "library",
      label: libraryCount > 0
        ? `${t("detail.tab_library", "本会话资料")} (${libraryCount})`
        : t("detail.tab_library", "本会话资料"),
    });
    list.push({ id: "skills", label: t("detail.tab_skills") });
    list.push({ id: "decisions", label: t("detail.tab_decisions") });
    list.push({ id: "tokens", label: t("detail.tab_tokens") });
    if (hasTaskPlans) list.push({ id: "tasks", label: t("detail.tab_tasks") });
    if (hasBgTasks) {
      list.push({ id: "bgtasks", label: `${t("detail.tab_bgtasks")} (${bgTasks.length})` });
    }
    if (hasScratchpad) {
      list.push({
        id: "scratchpad",
        label: `${t("detail.tab_scratchpad")} (${scratchpadCount})`,
      });
    }
    if (hasNotes) {
      list.push({ id: "notes", label: `${t("detail.tab_notes")} (${noteCount})` });
    }
    if (hasWorkflows) {
      list.push({
        id: "workflow",
        label: `${t("detail.tab_workflow")} (${workflowTrees.length})`,
      });
    }
    return list;
  }, [
    t,
    libraryCount,
    hasTaskPlans,
    hasBgTasks,
    bgTasks.length,
    hasScratchpad,
    scratchpadCount,
    hasNotes,
    noteCount,
    hasWorkflows,
    workflowTrees.length,
  ]);

  // Every facet the drawer could legitimately show—one this session actually
  // offers. A selection whose subject disappeared (the session took another turn
  // and emptied Background Tasks, say) would otherwise hold the drawer open on
  // nothing. Docs are not in here: they live in the rail, and `closeDoc` already
  // collapses the reader when its card goes.
  const auxIds = useMemo(
    () => new Set<string>(auxFacets.map((f) => f.id)),
    [auxFacets],
  );
  useEffect(() => {
    setAux((st) => pruneTab(st, (id) => auxIds.has(id)));
  }, [auxIds]);

  const activeFacet = aux.active;
  const auxOpen = activeFacet != null;
  // The drawer names the one thing it holds, in place of the tab strip.
  const drawerTitle = activeFacet
    ? auxFacets.find((f) => f.id === activeFacet)?.label ?? activeFacet
    : "";
  /* What the rail actually cards: the live subagents, plus the one the reader
     pinned by opening it, if the scan has since retired it. Without this a
     subagent finishing pulls its transcript out from under whoever is reading
     it — the cards are derived from the live set, and a Task run can end
     mid-paragraph. The pin is dropped by the card's ✕ (and by switching
     sessions, which resets the whole aux state). */
  const railAgents = useMemo((): SessionInfo[] => {
    const live = liveSubagents;
    const pinnedId = aux.pinnedAgent;
    if (!pinnedId || live.some((s) => s.id === pinnedId)) return live;
    const pinned = sessions.find((s) => s.id === pinnedId);
    return pinned ? [pinned, ...live].sort(byCreation) : live;
  }, [aux.pinnedAgent, liveSubagents, sessions]);
  const railCards = railAgents.length + aux.docs.length + explains.length;
  const inSubtask = !!task && !!liveSession && !task.hops.some((h) => h.id === liveSession.id);
  const taskStepsPlan = (() => {
    if (!task || taskPlans.length === 0) return null;
    const want = liveSession?.taskPlan?.planId;
    return taskPlans.find((p) => p.id === want) ?? taskPlans[0];
  })();
  const taskSteps = taskStepsPlan?.items ?? null;
  const taskArtifacts = useTaskArtifacts(task);
  const reviewDocs = useMemo(
    () =>
      collectReviewDocs(
        dockCards.flatMap((d) => (d.kind === "fleet-ask" ? [d.request] : [])),
        decisionRecords.flatMap((r) => (r.kind === "fleet-ask" ? [r] : [])),
      ),
    [dockCards, decisionRecords],
  );
  /* One rail: the task's sub-tasks, steps and material, and this session's
     subagents, opened docs and side questions. It follows its content by
     default — present when any section has something in it, zero width when
     none does — until the reader says otherwise with the toolbar switch. The
     session internals are not rail content at all: they live behind the ···
     menu's developer view. The switch owns *this* layer, not the drawer: the drawer is a
     place you go look one thing up, and it is reached by naming that thing
     (the ··· menu's facets, or a rail row). A switch that opened the drawer had
     to invent which facet to show, which is how pressing it on a fresh session
     landed on Skills — an answer to a question nobody asked. */
  const watchCount = liveSession?.watches?.length ?? 0;
  const waiterCount = new Set((liveSession?.waitedBy ?? []).map((e) => e.sessionId)).size;
  const railHasContent =
    railCards > 0 ||
    watchCount + waiterCount > 0 ||
    (liveSession != null &&
      taskRailHasContent(task, liveSession.id, taskSteps, taskArtifacts, reviewDocs));
  const railOpen = railOverride ?? railHasContent;
  /* Width of the expanded doc card, and the grip that changes it. Owned here
     rather than in the rail because the conversation needs the same number: it
     holds a band of exactly this width clear (`--rail-band` below), which is
     what stops the card from covering the prose it was opened from. */
  const docExpanded = railOpen && aux.expanded != null;
  const uiViewMode = useUIStore((s) => s.viewMode);
  const { width: docCardW, paneW, onGripDown } = useDocCardWidth(messagesPaneRef, docExpanded);
  /* When the pane cannot hold both the reader and a readable transcript, the
     window's own chrome yields instead — nav sidebar first, session list after
     — and comes back when the reader closes. See useChromeYield. */
  useChromeYield({
    active: docExpanded,
    view: uiViewMode,
    proseW: paneW > 0 ? paneW - docCardW - 26 : 0,
    enabled: chromeAdaptive,
  });
  /* The rail yields too: while a reader is open and either it or the
     conversation beside it is cramped, the rail column folds away so the pane
     can widen both. It is only hidden, not unmounted — the reader is a rail card
     portaled out, and unmounting the rail would close it. Latched until the
     reader closes: folding widens the card, and re-testing against that width
     would just open the rail again. The toolbar switch brings it back
     ("declined"), and then it stays put for this reader. */
  const [railYield, setRailYield] = useState<"none" | "folded" | "declined">("none");
  useEffect(() => {
    if (!docExpanded) {
      setRailYield("none");
      return;
    }
    if (railYield !== "none" || paneW <= 0 || docCardW <= 0) return;
    if (docCardW < READER_MIN_PX || paneW - docCardW - 26 < PROSE_MIN_PX) setRailYield("folded");
  }, [docExpanded, railYield, paneW, docCardW]);
  const railFolded = railOpen && railYield === "folded";
  const railShown = railOpen && !railFolded;
  const toggleRail = useStableCallback(() => {
    if (railFolded) {
      setRailYield("declined");
      return;
    }
    // Showing the rail by hand also brings back a reader that hiding it closed;
    // folding the rail again right then would make the switch look dead.
    if (!railOpen && aux.expanded != null) setRailYield("declined");
    setRailOverride((prev) => !(prev ?? railHasContent));
  });
  /* Can the drawer be seated *beside* the rail at this width? The design has it
     stop at the rail's left edge, so the card you clicked to open it stays
     readable — but that only works while the row is wide enough to hold both.
     It usually is not: the pane is 50vw, so the row has to reach ~820px (i.e. a
     ~1640px window) before DRAWER_W + the rail's band both fit. Below that the
     drawer used to keep its 560px and its `right` offset and simply overflowed
     the pane's left edge, where `.root`'s `overflow: hidden` cut it off — at
     1280px that clipped 173px including its own title. So when it does not fit,
     it gives up the side-by-side and slides in over the rail instead, which is
     also what you expect a drawer entering from the right to do. */
  const railCovered = railShown && auxOpen && bodyRowW > 0 && bodyRowW < railFitW;

  /* A click outside the open reader collapses it, which also brings back the
     chrome it made yield (the session list most of all). */
  const collapseReader = useCallback(() => setAux(collapseDoc), []);
  useReaderOutsideDismiss(docExpanded, readerHost, collapseReader);

  /*
   * Escape closes the drawer, then collapses the expanded rail card.
   *
   * These were the two surfaces on this page that swallowed the key — every
   * modal here answers it (the reader, the lightbox, the handoff chain) and
   * the drawer, which has a scrim and therefore reads as a modal, did not.
   *
   * Bubble phase, and deliberately last in line. The modals listen in capture
   * and stop the event, so a key spent closing one never reaches here;
   * ContextMenu does the same. The selection toolbar is the exception — it
   * answers Escape on *keyup*, which cannot be ordered against a keydown — so
   * a live selection is checked for directly: if the toolbar is up, the press
   * is its.
   */
  useEffect(() => {
    if (!activeFacet && aux.expanded == null) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || e.defaultPrevented) return;
      const sel = window.getSelection();
      const hasSelection = !!sel && !sel.isCollapsed;
      setAux((st) => {
        const target = escapeTarget(st, hasSelection);
        if (target === "drawer") return closeAux(st);
        if (target === "card") return collapseDoc(st);
        return st;
      });
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [activeFacet, aux.expanded]);

  /** The session's technical facts — model, effort, context, cost, tokens,
   *  compactions, slug. `all` shows the numbers that otherwise wait behind
   *  the ··· toggle or the menu's developer view. */
  const factChips = (liveSession: SessionInfo, all: boolean) => (
    <>
      {liveSession.model && (
        <span
          className={styles.meta_chip}
          title={t("card.tip_model", { model: liveSession.model })}
        >
          {formatModel(liveSession.model)}
        </span>
      )}
      {/* Reasoning effort — same lightbulb the cards use, but WITHOUT
          their `medium` cut. On a dense board a chip on every card says
          nothing; the detail header is the one place you come to ask
          what this session is actually running at, so `medium` is an
          answer there. */}
      {effortChipLabel(liveSession) && (
        <span
          className={styles.meta_chip}
          title={effortTitle(t, liveSession)}
        >
          <svg viewBox="0 0 8 11" width="9" height="9" fill="currentColor" aria-hidden>
            <path d="M4 0.5 C1.2 0.5 0.5 2.8 0.5 4.5 C0.5 6.3 1.8 7.4 2.3 8 L2.3 9.3 L5.7 9.3 L5.7 8 C6.2 7.4 7.5 6.3 7.5 4.5 C7.5 2.8 6.8 0.5 4 0.5Z" />
          </svg>
          {effortChipLabel(liveSession)}
        </span>
      )}
      {/* Context stays out of the fold once it crosses the warn line.
          Below it, it is a figure; above it, it is an alarm — the
          session is about to compact — and an alarm you have to click
          to see is not an alarm. */}
      {liveSession.contextPercent != null &&
        (all || liveSession.contextPercent >= 0.8) && (
        <span
          className={`${styles.meta_chip} ${liveSession.contextPercent >= 0.8 ? styles.meta_chip_warn : ""}`}
          title={t("card.tip_context", { percent: Math.round(liveSession.contextPercent * 100) })}
        >
          ctx {Math.round(liveSession.contextPercent * 100)}%
        </span>
      )}
      {all && (liveSession.totalCostUsd ?? 0) >= 0.005 && (
        <span className={styles.meta_chip} title={t("card.tip_cost")}>
          ${liveSession.totalCostUsd.toFixed(2)}
        </span>
      )}
      {all && (
        <span className={styles.meta_chip} title={t("tokens_out")}>
          {liveSession.totalOutputTokens.toLocaleString()} tok
        </span>
      )}
      {all && liveSession.reasoningOutputTokens > 0 && (
        <span
          className={styles.meta_chip}
          title={t("reasoning_tokens_tip", {
            tokens: liveSession.reasoningOutputTokens.toLocaleString(),
            percent: reasoningPercent.toFixed(1),
          })}
        >
          {t("reasoning_tokens_chip", {
            tokens: liveSession.reasoningOutputTokens.toLocaleString(),
            percent: reasoningPercent.toFixed(1),
          })}
        </span>
      )}
      {all && (liveSession.compactCount ?? 0) > 0 && (
        <span
          className={styles.meta_chip}
          title={t("card.tip_compact", {
            count: liveSession.compactCount ?? 0,
            pre: (liveSession.compactPreTokens ?? 0).toLocaleString(),
            post: (liveSession.compactPostTokens ?? 0).toLocaleString(),
            cost: (liveSession.compactCostUsd ?? 0).toFixed(2),
          })}
        >
          ⊞ {liveSession.compactCount}× ~${(liveSession.compactCostUsd ?? 0).toFixed(2)}
        </span>
      )}
      {liveSession.slug && (
        <span className={styles.slug} title={t("card.tip_slug", { slug: liveSession.slug })}>
          {liveSession.slug}
        </span>
      )}
    </>
  );

  /* Task page facts. Elapsed time and spend are the task's, not the open
     session's: a sub-task is read inside its task, and the header names the
     task's clock. A finished task's clock stops at its last activity. */
  const taskSum = task
    ? task.tip.taskSummary ?? task.hops.find((h) => h.taskSummary)?.taskSummary ?? null
    : null;
  const taskSpan = task
    ? (task.state === "done" || task.state === "review"
        ? task.lastActivityMs
        : Date.now()) - (taskSum?.startedAtMs ?? task.startedAtMs)
    : 0;
  const taskCost = task
    ? taskSum?.costUsd ?? task.hops.reduce((n, h) => n + (h.totalCostUsd ?? 0), 0)
    : 0;

  return (
    // Both link capabilities cover the whole component, so the reader modal and
    // every tool-block renderer inherit them too — and both now land in the
    // auxiliary column, which every instance of this component has.
    <WikiLinksProvider value={wikiLinks}>
      <WebLinkProvider value={openWebInAux}>
      <IngestOpenProvider value={ingestOpen}>
      <div
        className={`${styles.root} ${liveSession ? styles.open : ""} ${inline ? styles.inline : ""} ${auxOpen ? styles.aux_open : ""} ${railShown ? styles.rail_open : ""} ${railCovered ? styles.rail_covered : ""} ${docCardW > 0 ? styles.reader_open : ""}`}
        /* Standalone only: the pane grows by what the reader needs, so the room
           the auto-collapsed chrome gave up lands here rather than in the list
           beside it. Inline hosts own their own width. */
        style={
          !inline && docCardW > 0
            ? ({ "--reader-grow": `${docCardW + 26}px` } as React.CSSProperties)
            : undefined
        }
      >
        {liveSession && (
          <>
          {/* The gutter around the two slabs is now what reaches the window's
              top edge, so it carries its own drag region — same reason the hero
              and the aux tab strip do (Tauri's shim reads e.target, not an
              ancestor). The resize handle inside it is a child without the
              attribute, so col-resize dragging still wins there. */}
          <div
            ref={bodyRowRef}
            className={styles.body_row}
            data-tauri-drag-region
            /* The band the transcript, the composer and the drawer all hold
               clear on the right. It is the rail's own width until a doc card
               expands, and that card's width while it is open. */
            style={
              docCardW > 0
                ? ({ "--rail-band": `${docCardW}px` } as React.CSSProperties)
                : undefined
            }
          >
            {/* Not visible and not in flow — see the `.fit_probe` rule and the
                measurement above. */}
            <div ref={fitProbeRef} className={styles.fit_probe} aria-hidden />
            <div className={styles.main_col}>
              {/* Hero banner. The session's identity and the controls that act
                  on it, as one surface rather than a title row with a tab strip
                  bolted under it — there are no tabs on this side any more, so
                  nothing here should look like one. The AI title leads (it is
                  what identifies the session); everything you only ever copy
                  (session id, transcript path, workspace path) lives behind the
                  ⋯ menu; the handoff and watch chips ride the identity row, and
                  the plan row rides the bottom edge, where they stay put
                  instead of scrolling away with the conversation. */}
              {/* data-tauri-drag-region on every container of this banner: it
                  now owns the window's top-right corner, and a frameless window
                  can only be dragged by an element that carries the attribute
                  itself (Tauri's shim reads e.target, not an ancestor). The
                  fixed <WindowsFrameOverlay> strip above is pointer-events:none,
                  so it does not cover this corner on macOS — every other surface
                  reaching the window top (sidebar header, PageShell banner)
                  carries its own region for the same reason. Buttons and chips
                  are separate targets, so their clicks are unaffected. */}
              <div className={styles.hero} data-tauri-drag-region>
                <div className={styles.hero_top} data-tauri-drag-region>
                  <div className={styles.hero_ident} data-tauri-drag-region>
                    <div
                      className={styles.header_title}
                      title={preferredTitle || liveSession.workspacePath}
                      data-tauri-drag-region
                    >
                      {inSubtask && task && (
                        <span className={styles.title_parent}>{task.title} › </span>
                      )}
                      {preferredTitle || liveSession.workspaceName}
                    </div>
                  <div className={styles.meta_row} data-tauri-drag-region>
                    {task ? (
                      <>
                        {liveSession.incognito && <IncognitoBadge />}
                        <span className={styles.workspace_chip} title={task.projectPath}>
                          {task.projectName}
                        </span>
                        <span className={styles.meta_chip} title={t("card.tip_cost")}>
                          {t("home.elapsed", { span: formatSpan(taskSpan, t) })}
                          {taskCost >= 0.005 && ` · $${taskCost.toFixed(2)}`}
                        </span>
                        <OutOfCreditsNotice session={liveSession} inline />
                        {/* The developer view (··· menu): the open session's
                            internals. Its chips carry ctx themselves. */}
                        {metricsOpen && (
                          <>
                            {factChips(liveSession, true)}
                            <AgentScopeSwitcher tabs={tabs} current={liveSession} onOpen={open} />
                            {liveSession.handoff && <HandoffChainRow session={liveSession} inline />}
                          </>
                        )}
                        {!metricsOpen && liveSession.contextPercent != null && liveSession.contextPercent >= 0.8 && (
                          <span
                            className={`${styles.meta_chip} ${styles.meta_chip_warn}`}
                            title={t("card.tip_context", { percent: Math.round(liveSession.contextPercent * 100) })}
                          >
                            ctx {Math.round(liveSession.contextPercent * 100)}%
                          </span>
                        )}
                        <ScheduleProvenanceChip session={liveSession} />
                      </>
                    ) : (
                    <>
                    {liveSession.incognito && <IncognitoBadge />}
                    {/* Only when the title line isn't already the workspace name. */}
                    {preferredTitle && preferredTitle !== liveSession.workspaceName && (
                      <span
                        className={styles.workspace_chip}
                        title={liveSession.workspacePath}
                      >
                        {liveSession.workspaceName}
                      </span>
                    )}
                    {/* Agent scope: which member of the session family every facet is
                        scoped to. A dropdown (not the old in-row segmented strip) so a
                        growing subagent list never crowds the view tabs. */}
                    <AgentScopeSwitcher tabs={tabs} current={liveSession} onOpen={open} />
                    {/* An exhausted account leaves no status behind, so the
                        detail header would otherwise show an ordinary idle
                        session whose only trace of the failure is one red row
                        far up the transcript — and this is the page you are on
                        when you go looking. Same chip and same one-click
                        continue as the board card. */}
                    <OutOfCreditsNotice session={liveSession} inline />
                    {factChips(liveSession, metricsOpen)}
                    <ScheduleProvenanceChip session={liveSession} />
                    {/* Relay position is a chip like any other fact about this
                        session, so it rides the identity row. It stays after the
                        metrics chips: it is unconditional (not behind the ···
                        toggle) and would otherwise split the identity run. Live
                        watches sit in the right rail instead — a long note
                        crowded this row off the window. */}
                    {liveSession.handoff && <HandoffChainRow session={liveSession} inline />}
                    {/* Reveals the numeric chips above. Sits last so the identity run
                        reads uninterrupted and the control lands at the row's end. */}
                    <button
                      type="button"
                      className={`${styles.metrics_toggle} ${metricsOpen ? styles.metrics_toggle_open : ""}`}
                      onClick={() => setMetricsOpen((v) => !v)}
                      title={t("detail.metrics") || "Session metrics"}
                      aria-expanded={metricsOpen}
                    >
                      {metricsOpen ? "×" : "···"}
                    </button>
                    </>
                    )}
                  </div>
                  {task && (
                    <TaskProfileBar
                      sessionId={task.tip.id}
                      profile={taskSum?.profile}
                      splitFrom={taskSum?.splitFrom}
                      stageGoal={taskSum?.stageGoal}
                    />
                  )}
                  </div>
                  {/* Toolbar. The rail's switch leads it — this is the control
                      for the column beside the conversation, and nothing else.
                      The drawer has no switch on purpose: you open it by naming
                      what you want in it (the ··· menu below, or a rail card),
                      and it closes with its own ✕. No Stop here: the composer's
                      StopControl already carries it while a turn runs, and the
                      task list's context menu covers an idle process. */}
                  <div className={styles.hero_tools} data-tauri-drag-region>
                    <button
                      type="button"
                      className={`${styles.hero_tool} ${railShown ? styles.hero_tool_on : ""}`}
                      onClick={toggleRail}
                      data-reader-keep
                      aria-pressed={railShown}
                      title={railShown ? t("detail.rail_hide", "收起辅助栏") : t("detail.rail_show", "展开辅助栏")}
                      aria-label={railShown ? t("detail.rail_hide", "收起辅助栏") : t("detail.rail_show", "展开辅助栏")}
                    >
                      <PanelRight size={14} strokeWidth={1.8} />
                    </button>
                    <SessionHeaderMenu
                      sessionId={liveSession.id}
                      jsonlPath={liveSession.jsonlPath}
                      workspacePath={liveSession.workspacePath}
                      facets={auxFacets}
                      activeFacet={activeFacet}
                      onPickFacet={openFacet}
                      devView={{ on: metricsOpen, onToggle: () => setMetricsOpen((v) => !v) }}
                    />
                    {!inline && (
                      <button
                        className={styles.close_btn}
                        onClick={close}
                        title={t("common.close") || "Close"}
                      >
                        ✕
                      </button>
                    )}
                  </div>
                </div>
                {/* Pinned plan.
                    Cursor keeps plans as first-class objects in its sidebar, Jules
                    gives the plan its own card above the activity feed, Devin has a
                    Progress tab — the shape they converge on is that the plan does
                    not scroll away with the work. Fleet already had this row on the
                    session cards and the data on SessionInfo; it was only missing
                    where you actually read the run. Clicking opens the Tasks tab,
                    the same destination as from a card. */}
                {liveSession.taskPlan && !task && (
                  <PlanProgressRow
                    plan={liveSession.taskPlan}
                    variant="header"
                    onOpen={() => setAux((st) => showFacet(st, "tasks"))}
                  />
                )}
              </div>

              <div className={styles.messages_pane} ref={messagesPaneRef}>
                {/* Over a selection of agent prose: ask about it in a fork of
                    the session. The answer lands as a card in the rail. */}
                <SelectionToolbar
                  pane={messagesPaneRef}
                  scroller={scrollRef}
                  enabled={Boolean(liveSession?.id && liveSession?.jsonlPath)}
                  busy={explainBusy}
                  onAsk={askExplain}
                />
                {syncingLatest && (
                  <div className={styles.syncing_latest} role="status" aria-live="polite">
                    <Spinner size={12} />
                    {t("detail.syncing_latest", "正在同步最新消息…")}
                  </div>
                )}
                <div
                  ref={scrollRef}
                  className={styles.scroll_area}
                  style={{ paddingBottom: dockHeight }}
                >
                  {/* The "load earlier" control lives inside MessageList, which
                      owns the render window this button used to duplicate. */}
                  <AgentNavProvider nav={agentNav}>
                    <MessageList
                      messages={prevLegs.messages}
                      isLoading={isLoading}
                      stalled={loadStalled}
                      loadError={loadError}
                      onRetry={retryLoad}
                      searchQuery={searchQuery}
                      status={liveSession?.status ?? null}
                      liveThinking={shownLiveThinking}
                      decisionRecords={decisionRecords}
                      decisionRecordsLoading={decisionsReadFor !== liveSession?.id}
                      onLoadEarlier={prevLegs.loadEarlier}
                      fullyLoaded={prevLegs.fullyLoaded}
                      isLoadingEarlier={prevLegs.isLoadingEarlier}
                      prevLeg={prevLegs.offer}
                      readOnlyPrefix={prevLegs.readOnlyPrefix}
                      toolResultPaths={prevLegs.toolResultPaths}
                      successor={successorOffer}
                      paths={pathLinks}
                      // Use the live-refreshed session (same source every other
                      // jsonlPath consumer here uses); `session` is the possibly-
                      // stale object the drawer was opened with, whose jsonlPath
                      // can be absent for sessions opened from a partial shape.
                      jsonlPath={liveSession?.jsonlPath ?? session?.jsonlPath}
                      // Identity behind a failed-turn card's buttons. Same
                      // live-refreshed session the rest of this pane reads.
                      apiErrorCtx={apiErrorCtx}
                    />
                  </AgentNavProvider>
                  {/* The cards this task waits on sit at the end of the
                      transcript, in its flow: scrolling up reads history the
                      way it does without a card. As a floating overlay a long
                      card covered nearly the whole pane. */}
                  {dockCards.length > 0 && (
                    <div className={`${styles.resume_dock} ${styles.inline_dock}`}>
                      <DecisionDock
                        cards={dockCards}
                        projectName={projectName}
                        // The crumb names the task, not the open sub-task.
                        taskTitle={inSubtask && task ? task.title : preferredTitle}
                        keyboard={!paused}
                        inline
                      />
                    </div>
                  )}
                </div>

                {/* Composer + follow control, floating over the bottom of the
                    transcript instead of sitting in a separate docked bar below
                    it: same reading column as the messages, and the conversation
                    scrolls under it behind a fade. The scroller reserves this
                    element's measured height as bottom padding.

                    Resume/enqueue: when the turn has ended submit resumes; while
                    the turn is still running it queues a follow-up (delivered
                    when the turn ends). One of canResume / canEnqueue holds. */}
                {(composerShown || !isFollowing) && (
                  <div ref={dockRef} className={styles.dock_layer}>
                    {!isFollowing && (
                      <button className={styles.follow_pill} onClick={scrollToBottom}>
                        ↓ {t("detail.scroll_to_latest")}
                      </button>
                    )}
                    {composerShown && liveSession && (
                      <div className={styles.resume_dock}>
                        <ResumeComposer
                          sessionId={liveSession.id}
                          workspacePath={liveSession.workspacePath}
                          agentSource={liveSession.agentSource}
                          session={liveSession}
                          onResumed={handleResumed}
                          mode={canEnqueue ? "enqueue" : "resume"}
                          pendingMessages={liveSession.pendingMessages ?? []}
                        />
                      </div>
                    )}
                  </div>
                )}

                {/* An expanded rail row's reader — inside the messages pane on
                    purpose, so it floats over the transcript's right side
                    (below the hero, directly left of the rail) rather than
                    standing beside it as another column. The transcript keeps
                    the full pane, which is what keeps its scrollbar on the
                    pane's right edge. */}
                <div ref={setReaderHost} className={styles.reader_host} />
              </div>
            </div>

            {railOpen && (
              <ReaderHostContext.Provider value={readerHost}>
              <TaskRail
                row={task}
                openSessionId={liveSession.id}
                steps={taskSteps}
                stepsPlanId={taskStepsPlan?.id ?? null}
                artifacts={taskArtifacts}
                reviewDocs={reviewDocs}
                className={`${styles.task_rail} ${railFolded ? styles.task_rail_folded : ""}`}
                onOpenSession={(id) => onOpenSession?.(id)}
                waiting={
                  watchCount + waiterCount > 0 ? (
                    <>
                      {watchCount > 0 && <WatchStatusRow session={liveSession} stacked />}
                      {waiterCount > 0 && <WaitedByRow session={liveSession} stacked />}
                    </>
                  ) : undefined
                }
                waitingCount={watchCount + waiterCount}
                empty={!railHasContent}
                ambient={
                    <SessionAuxRail
                      agents={railAgents}
                      docs={aux.docs}
                      explains={explains}
                      expandedId={aux.expanded}
                      workspacePath={workspacePath ?? ""}
                      onOpenAgent={open}
                      onToggleAgent={pickAgent}
                      onCloseAgent={dropAgent}
                      onToggleDoc={pickDoc}
                      onCloseDoc={dropDoc}
                      onCloseOtherDocs={dropOtherDocs}
                      onCloseAllDocs={dropAllDocs}
                      onHideRail={toggleRail}
                      onOpenWiki={(slug) => openAuxDoc("wiki", slug)}
                      onToggleExplain={pickExplain}
                      onCloseExplain={dropExplain}
                      onLocateExplain={locateExplain}
                      onFollowUpExplain={followUpExplain}
                      paths={pathLinks}
                      onGripDown={onGripDown}
                    />
                }
              />
              </ReaderHostContext.Provider>
            )}

            {auxOpen && (
              <SessionAuxPanel title={drawerTitle} onClose={closeAuxPanel}>
                {/* The facet panel forwards only the records; whether they have
                    been read yet rides this context to DecisionHistory. */}
                {activeFacet && (
                  <DecisionRecordsLoadedContext.Provider
                    value={decisionsReadFor === liveSession.id}
                  >
                    <SessionFacetPanel
                      facet={activeFacet}
                      session={liveSession}
                      decisionRecords={decisionRecords}
                      taskPlans={taskPlans}
                      taskPlansLoaded={taskPlansLoaded}
                      bgTasks={bgTasks}
                      workflowTrees={workflowTrees}
                      sessions={sessions}
                      onOpenAgent={openAgentSession}
                      library={{
                        explains: allExplains,
                        explainsLoaded,
                        hiddenExplains,
                        docs: docHistory,
                        subagents: allSubagents,
                        onOpenExplain: reopenExplain,
                        onOpenDoc: reopenDoc,
                        onForgetDoc: forgetDoc,
                        onForgetAllDocs: forgetAllDocs,
                        onOpenAgentSession: reopenAgent,
                      }}
                    />
                  </DecisionRecordsLoadedContext.Provider>
                )}
              </SessionAuxPanel>
            )}
          </div>
        </>
      )}
      {/* Portalled to <body> on purpose: a fixed overlay inside the pane would
          still be a layout mutation on the element under investigation. */}
      {snapshots.length > 0 &&
        createPortal(
          <div className={styles.snapshot_overlay}>
            <div className={styles.snapshot_head}>
              <span>scroll snapshots · {snapshots.length} · copied to clipboard</span>
              <button type="button" onClick={() => setSnapshots([])}>
                clear
              </button>
            </div>
            <pre className={styles.snapshot_body}>{snapshots.join("\n\n")}</pre>
          </div>,
          document.body,
        )}
      </div>
      </IngestOpenProvider>
      </WebLinkProvider>
    </WikiLinksProvider>
  );
}
