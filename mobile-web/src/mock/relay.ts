// `?mock` — drive the phone UI with fixtures instead of a relay.
//
// Everything the phone shows arrives through exactly one object: the
// `RelayClient` App constructs once a pairing secret exists. So the whole mock
// is a subclass that answers locally instead of over a WebSocket — no relay, no
// desktop, no pairing. Same trick as the desktop app's `?mock` (its
// app/mock/tauri-mock.ts intercepts `invoke`), and it exists for the same
// reason: a headless browser can then screenshot the real views.
//
// Not shipped behind a build flag on purpose: the switch is a query param, so
// the deployed bundle can be inspected the same way in any browser. Nothing is
// mocked unless `?mock` is in the URL.
import { RelayClient, type RelayHandlers } from "../relay";
import type { DecisionKind, PlanNode, ProcRecord } from "../types";
import type { ExplainRecord, ExplainRequest } from "../generated/types";
import type { ShareLink } from "../artifactShares";
import {
  MOCK_ARTIFACTS,
  MOCK_ATTACHMENT_BYTES,
  MOCK_ATTACHMENT_STORE_DIR,
  MOCK_CHAT_WORKSPACE,
  MOCK_DAILY_ATTENTION,
  mockBrowseDir,
  mockCreateDir,
  MOCK_DECISION_HISTORY,
  MOCK_ELICITATION,
  MOCK_FLEET_ASK,
  MOCK_GUARD,
  MOCK_GUARD_ANALYSIS,
  MOCK_HANDOFF_CHAIN,
  MOCK_MESSAGES,
  MOCK_PERMISSION_PROMPT,
  MOCK_REPO_DETAIL,
  MOCK_REPOS,
  MOCK_DSH_SESSION_COST,
  MOCK_DSH_TOKEN_BREAKDOWN,
  MOCK_SESSIONS,
  MOCK_PLAN_FOREST,
  MOCK_TERMINAL_SCREEN,
  MOCK_TODAY_USAGE,
  MOCK_TOOL_DETAILS,
  MOCK_WIKI_DOCS,
  MOCK_WIKI_ENTRY_B64,
} from "./data";

import {
  mockArtifactRecord,
  mockFolderItems,
  mockTaskItems,
  mockLibraryBlob,
  mockLibraryOutline,
  mockLibrarySearch,
  mockLibraryThumb,
  mockLibraryTree,
  mockWikiDoc,
} from "./library";

import scenes from "../../../scripts/site/fixtures/scenes.json";
import { localizeMock } from "./demoLocale";
import {
  mockJobRecord,
  mockResourceCancel,
  mockResourceHistory,
  mockResourceLeaseRelease,
  mockResourceMove,
  mockResourceSnapshot,
} from "./resources";
import type { HistoryQuery, MoveTarget } from "../generated/types";

/** Host continuation switches (`resume_settings`); `set_resume_settings` merges into it. */
let mockResumeSettings: Record<string, unknown> = {
  autoResume: { enabled: true, maxWaitHours: 12, retryServerErrors: true, maxServerErrorRetries: 3 },
  planRevive: { enabled: true },
  triggers: { finishContinue: true, codexStallWatchdog: true, planGate: true, handoffSuccessor: true },
};
const websiteLang = new URLSearchParams(location.search).get("website");
const websiteScene = websiteLang === "zh" || websiteLang === "en" ? scenes[websiteLang] : null;
if (websiteScene) {
  const seed = MOCK_SESSIONS[0];
  const paths = ['ember-coffee','customer-research','home-studio','balcony-garden','city-walks','app-workshop'];
  // Same task shapes as the desktop website fixture (app/mock/website.ts):
  // Ember waits on its sub-tasks, one of which raised the pinned card.
  const statusOf = (i: number): (typeof MOCK_SESSIONS)[number]["status"] =>
    i === 0 || i === 3 ? "watching" : i <= 2 ? (i === 1 ? "thinking" : "executing") : "idle";
  MOCK_SESSIONS.splice(0, MOCK_SESSIONS.length, ...websiteScene.tasks.map(([title, preview], i) => ({
    ...structuredClone(seed), id: `website-${i}`, aiTitle: title, slug: null, isSubagent: false,
    workspaceName: websiteScene.projects[i % 6], workspacePath: `/Users/demo/workspace/${paths[i % 6]}`,
    lastMessagePreview: preview, status: statusOf(i), procAlive: i === 1 || i === 2,
    entrypoint: "fleet", fleetSpawned: true, taskId: `website-${i}`, parentTaskId: null,
    taskOutcome: i >= 6 ? ("completed" as const) : null, handoff: null,
    agentSource: (["claude-code", "codex", "dsh"] as const)[i % 3], lastActivityMs: Date.now() - (i + 1) * 60000,
  })), ...websiteScene.coordinator.subtasks.map(([title, preview], k) => ({
    ...structuredClone(seed), id: `website-sub-${k}`, aiTitle: title, slug: null, isSubagent: false,
    workspaceName: websiteScene.projects[0], workspacePath: `/Users/demo/workspace/${paths[0]}`,
    lastMessagePreview: preview, status: (["waitingInput", "executing", "idle"] as const)[k], procAlive: k < 2,
    entrypoint: "fleet", fleetSpawned: true, taskId: `website-sub-${k}`, parentTaskId: "website-0",
    taskOutcome: null, handoff: null,
    agentSource: (["dsh", "codex", "claude-code"] as const)[k], lastActivityMs: Date.now() - (k + 1) * 4 * 60000,
  })));
  // Each session gets its own transcript, so a card's "your last message" is
  // what was actually asked of that sub-task, not the seed's.
  for (const s of MOCK_SESSIONS) {
    const k = s.id.startsWith("website-sub-") ? Number(s.id.slice(12)) : -1;
    s.jsonlPath = `/Users/demo/${s.id}.jsonl`;
    const ask = s.id === "website-0" ? websiteScene.brief : k >= 0 ? websiteScene.coordinator.briefs[k] : s.aiTitle ?? "";
    MOCK_MESSAGES[s.jsonlPath] = [
      {type: "user", uuid: `site-user-${s.id}`, timestamp: new Date().toISOString(), message: {role: "user", content: ask}},
      {type: "assistant", uuid: `site-answer-${s.id}`, timestamp: new Date().toISOString(), message: {role: "assistant", content: [{type: "text", text: s.lastMessagePreview ?? ""}]}},
    ];
  }
  Object.assign(MOCK_FLEET_ASK, {
    sessionId: "website-sub-0", workspaceName: websiteScene.projects[0], aiTitle: websiteScene.decision,
    task: {taskId: "website-0", taskTitle: websiteScene.tasks[0][0], subtaskId: "website-sub-0", subtaskTitle: websiteScene.coordinator.subtasks[0][0]},
    questions: [{question: websiteScene.decision + "\n\n" + websiteScene.context, header: websiteScene.projects[0], multiSelect: false,
      options: websiteScene.options.map((label, i) => ({label, description: websiteScene.descriptions[i]}))}],
  });
}

// Logic moved to ../mockMode (zero-dependency); re-export here keeps existing imports working.
export { isMockMode } from "../mockMode";

/** What the canned side question asks when the preset carries no text, and
 *  what the demo fork answers with — the same copy the desktop mock uses. */
const MOCK_EXPLAIN_QUESTION: Record<string, string> = {
  explain: "这段话是什么意思？",
  translate: "把这段话翻译成中文。",
  rationale: "为什么这么判断？有什么取舍？",
  steelman: "给出另一边最有力的论证。",
  flip_conditions: "什么证据出现时结论会翻转？",
};
const MOCK_EXPLAIN_ANSWER =
  "这句话说的是 fork 出的子会话复用了原会话的全部前缀，所以请求命中提示词缓存，只为新增的问题付费。换句话说，追问的成本取决于原会话有多「热」：刚跑完的会话几乎全部命中，放了一天的会话则要重新写入缓存。";

// `?mock&slow=<ms>` delays the first frame and every request by that much, so
// skeletons and pending states can be screenshotted (fixtures answer instantly).
const MOCK_SLOW_MS = Number(new URLSearchParams(window.location.search).get("slow") ?? 0);

export class MockRelayClient extends RelayClient {
  // The base class keeps `handlers` private, so hold our own reference.
  private mockHandlers: RelayHandlers;
  /** Answered card ids — App's periodic pending_snapshot reconcile (every few
   *  seconds while cards are pending) must not resurrect a card just answered. */
  private answered = new Set<string>();
  /** Mock terminal. null = never opened (or cleared) — same as "no process in this workspace" on the real host. */
  private mockProc: ProcRecord | null = null;
  /** 0 = first screen not yet sent. Real offset is byte count; here we just track whether data has been sent. */
  private mockProcOffset = 0;
  /** Side questions asked in this demo run, by id. A fresh ask streams its
   *  canned answer in over a couple of seconds so the pane's growing-text
   *  path is exercised without a host to fork on. */
  private mockExplains = new Map<string, ExplainRecord>();
  private mockShares: ShareLink[] = [];
  private mockSharesSeeded = false;

  private shares(): ShareLink[] {
    if (!this.mockSharesSeeded) {
      this.mockSharesSeeded = true;
      const ids = MOCK_ARTIFACTS.slice(0, 2).map((a) => a.id);
      const link = this.mockShareLink(ids, "", 7, { kind: "agent", sessionId: "7f3a9c21-4b8e-4d2a-9c11-2f6e8a0d5b34" });
      link.createdMs -= 3600_000;
      this.mockShares.push(link);
    }
    return this.mockShares;
  }

  /** A link shaped like the host's, items resolved from the mock artifacts. */
  private mockShareLink(
    ids: string[],
    title: string,
    days: number | null,
    creator: ShareLink["creator"],
  ): ShareLink {
    const createdMs = Date.now();
    const items = ids.map((id) => {
      const a = mockArtifactRecord(id) ?? MOCK_ARTIFACTS.find((x) => x.id === id);
      return a
        ? { artifactId: id, title: a.title, name: a.name, sizeBytes: a.sizeBytes, missing: false }
        : { artifactId: id, title: "", name: "", sizeBytes: 0, missing: true };
    });
    const first = items[0]?.title || items[0]?.name || "";
    const token = `mock${createdMs.toString(36)}${this.mockShares.length}`;
    const path = `/share/${token}`;
    return {
      token,
      artifactIds: ids,
      artifactId: ids[0] ?? "",
      title: title.trim() || (ids.length > 1 ? `${first} +${ids.length - 1}` : first),
      items,
      createdMs,
      expiresMs: days == null ? null : createdMs + days * 86_400_000,
      revoked: false,
      creator,
      path,
      url: this.mockShares.length % 2 === 0 ? `https://fleet.example.com${path}` : null,
    };
  }

  constructor(handlers: RelayHandlers) {
    super("mock-secret", handlers);
    this.mockHandlers = handlers;
  }

  // Gates the today-usage poll and other "is the link up" checks.
  override get isAuthed(): boolean {
    return true;
  }

  /** Come up connected on the next tick rather than synchronously — App wires
   *  `clientRef` right after `connect()`, and `onAgentOnline` reads it. */
  override connect(): void {
    // The session list arrives with the first frame, so `?slow` holds it back too.
    setTimeout(() => {
      this.mockHandlers.onStatus?.(true);
      this.mockHandlers.onSessions?.(localizeMock(MOCK_SESSIONS));
      this.mockHandlers.onSessionsKind?.("full");
      // A healthy round-trip so the header light comes up green in screenshots,
      // segmented so the More page's link-timing row has something to render.
      this.mockHandlers.onRttSample?.({ totalMs: 80, phoneRelayMs: 34, desktopHandleMs: 21 });
      // Last: its handler fetches `pending_snapshot`, which needs the ref set.
      this.mockHandlers.onAgentOnline?.(true);
    }, MOCK_SLOW_MS);
    // A later incremental push, so the More page demonstrates the delta path
    // engaged (incremental ✓) in mock/screenshot mode.
    setTimeout(() => {
      this.mockHandlers.onSessions?.(localizeMock(MOCK_SESSIONS));
      this.mockHandlers.onSessionsKind?.("delta");
    }, 1200);
  }

  override close(): void {}
  override sayGoodbye(): void {}
  override pushSubscribe(): boolean {
    return true;
  }
  override pushUnsubscribe(): boolean {
    return true;
  }

  /** Answering a card just drops it from the list, like a real resolve event. */
  override answer(kind: DecisionKind, id: string): boolean {
    this.answered.add(id);
    this.mockHandlers.onDecisionResolved?.(kind, id);
    return true;
  }

  override request<T>(method: string, params?: Record<string, unknown>): Promise<T> {
    // Every reply goes out through localizeMock so an English UI gets English
    // fixtures (demoLocale.ts); `serve` may itself return a promise.
    const reply = () => Promise.resolve(this.serve(method, params)).then((v) => localizeMock(v) as T);
    if (MOCK_SLOW_MS > 0) {
      return new Promise((resolve) => setTimeout(() => resolve(reply()), MOCK_SLOW_MS));
    }
    return reply();
  }

  /** Mirrors `mobile_relay.rs::serve_request`. Methods with no fixture return a
   *  benign empty value: every caller already tolerates a failed/empty reply
   *  (that's the desktop-offline path), so an unmocked corner degrades to an
   *  empty panel instead of a crash. */
  private serve(method: string, params?: Record<string, unknown>): unknown {
    switch (method) {
      case "pending_snapshot":
        return {
          // Mirrors mobile_relay::agent_fingerprint — the More page's
          // "Card source" row reads it to tell the desktop apart from a stray
          // agent answering in its place.
          agent: { host: "studio", pid: 4242, home: "/Users/boss", ver: "0.0.0" },
          guard: (websiteScene ? [] : [MOCK_GUARD]).filter((r) => !this.answered.has(r.id)),
          elicitation: (websiteScene ? [] : [MOCK_ELICITATION]).filter((r) => !this.answered.has(r.id)),
          fleetAsk: [MOCK_FLEET_ASK].filter((r) => !this.answered.has(r.id)),
          permissionPrompt: (websiteScene ? [] : [MOCK_PERMISSION_PROMPT]).filter((r) => !this.answered.has(r.id)),
        };
      // Deliberately slow, like the real LLM round-trip — the card shows its
      // "Analyzing…" state first, which is part of what gets screenshotted.
      case "guard_analyze":
        return new Promise((resolve) =>
          setTimeout(() => resolve({ analysis: MOCK_GUARD_ANALYSIS }), 1400),
        );
      case "chat_workspace":
        return { path: MOCK_CHAT_WORKSPACE };
      case "resume_settings":
        return mockResumeSettings;
      case "set_resume_settings":
        mockResumeSettings = { ...mockResumeSettings, ...params };
        return mockResumeSettings;
      case "plan_forest":
        return MOCK_PLAN_FOREST;
      // The session-detail "Plans" tab reads the flat per-session shape; derive
      // it from the same fixture so the two never drift apart.
      case "task_plans": {
        // Flatten the whole forest (not just roots): explore plans hang in child layers, and mapping only roots
        // means explore badges never show on phone. `kind` must come along too — it's the sole data source
        // for the kind badge.
        const flat: PlanNode[] = [];
        const walk = (nodes: PlanNode[]) => {
          for (const n of nodes) {
            flat.push(n);
            walk(n.children);
          }
        };
        walk(MOCK_PLAN_FOREST.roots);
        return flat.map((r) => ({
          id: r.id,
          title: r.title,
          source: r.source,
          kind: r.kind,
          items: r.items,
        }));
      }
      case "session_decisions":
        return MOCK_DECISION_HISTORY;
      case "today_usage":
        return MOCK_TODAY_USAGE;
      case "daily_attention":
        return MOCK_DAILY_ATTENTION;
      case "adopt_lesson":
        return null;
      case "resource_list":
        return mockResourceSnapshot();
      case "proc_get":
        return mockJobRecord(String(params?.id));
      case "resource_move":
        return mockResourceMove(String(params?.id), params?.target as MoveTarget);
      case "resource_cancel":
        return mockResourceCancel(String(params?.id));
      case "resource_lease_release":
        return mockResourceLeaseRelease(String(params?.id));
      case "resource_history":
        return mockResourceHistory((params ?? {}) as HistoryQuery);
      // dsh has no transcript file, so both of these are RPC-only — which is
      // exactly why they needed mocking: without them the dsh Token tab was
      // blank everywhere except against a live relay.
      case "dsh_token_breakdown":
        return MOCK_DSH_TOKEN_BREAKDOWN;
      // Slower than the token counts on purpose: the real one may walk the
      // session's history and ask a provider, and the panel is built to render
      // the counts without waiting for the money.
      case "dsh_session_cost":
        return new Promise((resolve) =>
          setTimeout(() => resolve(MOCK_DSH_SESSION_COST), 900),
        );
      // Selection explain: list / get read the demo store; ask seeds a running
      // record and lets it grow word by word, then settles it with usage the
      // card can label (a warm fork: nearly everything from cache).
      case "session_explain_list":
        return [...this.mockExplains.values()]
          .filter((r) => r.sessionId === String(params?.sessionId ?? ""))
          .sort((a, b) => a.createdMs - b.createdMs);
      case "session_explain": {
        const rec = this.mockExplains.get(String(params?.id ?? ""));
        if (!rec) throw new Error("no such explanation");
        return rec;
      }
      case "session_explain_ask": {
        const req = params as unknown as ExplainRequest;
        const now = Date.now();
        const id = `mock-explain-${now}`;
        const rec: ExplainRecord = {
          id,
          sessionId: req.sessionId,
          source: "claude-code",
          createdMs: now,
          updatedMs: now,
          preset: req.preset,
          quote: req.quote,
          question: req.question ?? MOCK_EXPLAIN_QUESTION[req.preset] ?? "",
          anchor: req.anchor,
          thread: req.thread ?? [],
          status: "running",
          text: "",
          inputTokens: 0,
          outputTokens: 0,
          cacheReadTokens: 0,
          cacheCreationTokens: 0,
          durationMs: 0,
          dismissed: false,
        };
        this.mockExplains.set(id, rec);
        // Localized before it is cut up: the streamed prefixes would not match
        // demoLocale's exact-string map on the way out.
        const answer = localizeMock(MOCK_EXPLAIN_ANSWER);
        const words = answer.match(/[^，。；、！？\s]+[，。；、！？\s]*/g) ?? [answer];
        let n = 0;
        const timer = setInterval(() => {
          const cur = this.mockExplains.get(id);
          if (!cur) {
            clearInterval(timer);
            return;
          }
          n += 1;
          if (n < words.length) {
            this.mockExplains.set(id, { ...cur, text: words.slice(0, n).join(""), updatedMs: Date.now() });
            return;
          }
          clearInterval(timer);
          this.mockExplains.set(id, {
            ...cur,
            text: answer,
            status: "done",
            updatedMs: Date.now(),
            model: "claude-fable-5-1",
            inputTokens: 1200,
            outputTokens: 96,
            cacheReadTokens: 58000,
            cacheCreationTokens: 0,
            costUsd: 0.06,
            durationMs: Date.now() - now,
          });
        }, 160);
        return rec;
      }
      case "tail":
        return MOCK_MESSAGES[String(params?.path ?? "")] ?? [];
      case "tail_delta":
        return { lines: [], newOffset: 0 };
      case "transcript_image": {
        // A visibly sharper stand-in for the low-res mock thumbnail, so the
        // lightbox's preview → full-resolution swap can be seen in mock mode.
        const canvas = document.createElement("canvas");
        canvas.width = 960;
        canvas.height = 600;
        const ctx = canvas.getContext("2d")!;
        const grad = ctx.createLinearGradient(0, 0, 960, 600);
        grad.addColorStop(0, "#3b5bdb");
        grad.addColorStop(1, "#30a46c");
        ctx.fillStyle = grad;
        ctx.fillRect(0, 0, 960, 600);
        ctx.fillStyle = "#fff";
        ctx.font = "bold 72px sans-serif";
        ctx.fillText("HD 960×600", 260, 320);
        return { mime: "image/png", base64: canvas.toDataURL("image/png").split(",")[1] };
      }
      case "tool_detail": {
        const detail = MOCK_TOOL_DETAILS[String(params?.tool_use_id ?? "")];
        if (!detail) throw new Error("tool_use_id not found");
        // `full: true` returns the canned untruncated body (the real relay
        // re-reads the transcript with truncation off).
        if (params?.full && typeof detail === "object" && detail !== null) {
          const { truncated: _truncated, _full, ...rest } = detail as Record<string, unknown>;
          return _full ?? rest;
        }
        if (typeof detail === "object" && detail !== null && "_full" in detail) {
          const { _full, ...rest } = detail as Record<string, unknown>;
          return rest;
        }
        return detail;
      }
      case "live_thinking":
        return null;
      // Only the billing legs sit on a chain; every other session is off-chain
      // (null), which the tab renders as "not on any relay chain".
      case "handoff_chain":
        return String(params?.sessionId ?? "").startsWith("sess-billing-")
          ? MOCK_HANDOFF_CHAIN
          : null;
      case "artifact_list":
        return MOCK_ARTIFACTS;
      // 资料: the desktop mock's library fixtures (see mock/library.ts).
      case "library_tree": {
        const ws = params?.workspace ? String(params.workspace) : undefined;
        return params?.outline
          ? mockLibraryOutline(ws, params?.recent === undefined ? 3 : Number(params.recent))
          : mockLibraryTree(ws);
      }
      case "library_folder_items":
        return mockFolderItems(String(params?.workspacePath ?? ""), String(params?.folder ?? ""));
      case "library_task_items":
        return mockTaskItems(
          String(params?.workspacePath ?? ""),
          Array.isArray(params?.sessionIds) ? params.sessionIds.map(String) : [],
        );
      case "library_search":
        return mockLibrarySearch(String(params?.query ?? ""), params?.workspace ? String(params.workspace) : undefined);
      case "library_thumb":
        return mockLibraryThumb(String(params?.id ?? ""));
      case "wiki_doc": {
        const slug = String(params?.slug ?? "");
        const doc = mockWikiDoc(slug) ?? MOCK_WIKI_DOCS.find((d) => d.slug === slug);
        if (!doc) throw new Error(`no such doc: ${slug}`);
        return doc;
      }
      case "artifact_get": {
        const id = String(params?.id ?? "");
        const a = mockArtifactRecord(id) ?? MOCK_ARTIFACTS.find((x) => x.id === id);
        if (!a) throw new Error(`no such artifact: ${id}`);
        return a;
      }
      // Share links live in memory for the demo. Every other one comes back
      // without a `url`, so both the full-link and the bare-path-plus-hint
      // rendering show up in screenshots. One agent-made package is seeded so
      // the share list's creator label has something to show.
      case "artifact_shares": {
        const id = String(params?.id ?? "");
        const now = Date.now();
        return this.shares()
          .filter((s) => !s.revoked && (s.expiresMs == null || s.expiresMs > now))
          .filter((s) => !id || s.artifactIds.includes(id))
          .sort((a, b) => b.createdMs - a.createdMs);
      }
      case "artifact_share_create": {
        const days: Record<string, number | null> = { "1d": 1, "7d": 7, "30d": 30, never: null };
        const expiry = String(params?.expiry ?? "");
        if (!(expiry in days)) throw new Error(`invalid expiry: ${expiry || "(missing)"}`);
        const ids = Array.isArray(params?.artifactIds)
          ? params.artifactIds.map(String)
          : params?.artifactId
            ? [String(params.artifactId)]
            : [];
        if (ids.length === 0) throw new Error("artifactIds is empty");
        const link = this.mockShareLink(ids, String(params?.title ?? ""), days[expiry], { kind: "ui" });
        this.mockShares.push(link);
        return link;
      }
      case "artifact_share_revoke": {
        const token = String(params?.token ?? "");
        const s = this.shares().find((x) => x.token === token);
        if (s) s.revoked = true;
        return {};
      }
      // A 1x1 red PNG, so the image preview path renders something real rather
      // than an empty <img> that looks the same as a broken blob URL.
      case "artifact_blob": {
        const fixture = mockLibraryBlob(String(params?.id ?? ""));
        if (fixture) {
          const length = atob(fixture.base64).length;
          return { ...fixture, offset: 0, length, totalSize: length };
        }
        // Answers the ranged shape too, so the download path's loop terminates
        // here the same way it does against a real host. Without `totalSize` a
        // client cannot tell a chunk from a whole file, and demo mode would
        // exercise only the legacy branch.
        const base64 =
          "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        const length = atob(base64).length;
        return { filename: "封面.png", mime: "image/png", base64, offset: 0, length, totalSize: length };
      }
      case "wiki_list":
        return MOCK_WIKI_DOCS;
      // The doc reader's body. Version-agnostic on purpose: the fixture has two
      // versions so the selector renders, but both serve the same markdown.
      case "wiki_file":
        return { mime: "text/markdown", base64: MOCK_WIKI_ENTRY_B64 };
      case "wiki_export":
        return {
          filename: "arch-overview.md",
          mime: "text/markdown",
          base64: MOCK_WIKI_ENTRY_B64,
        };
      case "account_usage":
        return { claude: null, claudeError: null, sources: [] };
      case "usage_range_breakdown": {
        const ws = (params?.workspace as string | null | undefined) ?? null;
        const byWorkspace = [
          ["/Users/demo/workspace/claude-fleet", "claude-fleet", 18.42, 41_200_000],
          ["/Users/demo/workspace/netferry", "netferry", 6.1, 12_800_000],
        ].map(([workspacePath, workspaceName, costUsd, tokens]) => ({
          workspacePath,
          workspaceName,
          inputTokens: 0,
          cacheCreationTokens: 0,
          cacheReadTokens: tokens as number,
          outputTokens: 0,
          costUsd,
        }));
        const picked = byWorkspace.find((w) => w.workspacePath === ws);
        const lines = picked
          ? [
              {
                model: "claude-opus-4-8",
                source: "claude-code",
                inputTokens: 0,
                cacheCreationTokens: 0,
                cacheCreation1hTokens: 0,
                cacheReadTokens: picked.cacheReadTokens,
                outputTokens: 0,
                inputPrice: 0,
                outputPrice: 0,
                cacheWritePrice: 0,
                cacheWrite1hPrice: 0,
                cacheReadPrice: 0,
                costUsd: picked.costUsd,
                pricedByProvider: false,
                unpricedCalls: 0,
              },
            ]
          : [];
        return { lines, daily: [], workspace: ws, byWorkspace };
      }
      // Everything under the mock store dir is "still there". Returning a blank
      // list (the old fixture) made the composer's restore-validation prune
      // every chip the moment it was added, so attachments never rendered here.
      case "attachments_exist":
        return {
          existing: ((params?.paths as string[]) ?? []).filter((p) =>
            p.startsWith(MOCK_ATTACHMENT_STORE_DIR),
          ),
        };
      // Land the upload in the store the way the desktop does, so the composer
      // chip that follows is a real store path and resolves to a thumbnail.
      case "upload_attachment":
        return {
          path: `${MOCK_ATTACHMENT_STORE_DIR}/${String(params?.name ?? "attachment.bin")}`,
        };
      // Attachment bytes, with a delay so the tile's loading state is real —
      // the desktop has to read the file and re-encode a thumbnail.
      case "user_attachment":
        return new Promise((resolve) =>
          setTimeout(
            () =>
              resolve({
                mime: params?.full ? "image/png" : "image/jpeg",
                base64: MOCK_ATTACHMENT_BYTES,
              }),
            180,
          ),
        );
      case "browse_dir":
        return mockBrowseDir(params?.path as string | undefined);
      case "create_dir":
        return mockCreateDir(params?.path as string | undefined, String(params?.name ?? ""));
      case "repo_list":
        return MOCK_REPOS;
      case "repo_detail": {
        const detail = MOCK_REPO_DETAIL[String(params?.root ?? "")];
        if (!detail) throw new Error("repo root not found");
        return detail;
      }
      // Sub-task recovery: a coordinator's first sub-task died mid-turn, the
      // second failed on auth, the rest finished.
      case "subtasks_recovery":
        return mockSubtaskRecovery(String(params?.sessionId ?? ""));
      case "subtasks_resume": {
        const known = new Map(
          MOCK_SESSIONS.filter((s) => s.parentTaskId)
            .flatMap((s) => mockSubtaskRecovery(String(s.parentTaskId)))
            .map((s) => [s.sessionId, s]),
        );
        return ((params?.sessionIds as string[]) ?? []).map((id) =>
          known.get(id)?.class === "recoverable"
            ? { sessionId: id, ok: true, message: `ok: resumed ${id.slice(0, 8)}` }
            : { sessionId: id, ok: false, message: `refused to resume ${id.slice(0, 8)}: its last turn ended cleanly` },
        );
      }

      // Write methods: acknowledge without doing anything. The UI's optimistic
      // update is what we're exercising, not the desktop's side of it.
      case "session_mark":
      case "stop":
      case "interrupt":
      case "resume_session":
      case "cancel_pending_message":
      case "spawn_session":
        return { ok: true };

      // Same, but the reply also reports how the follow-up landed — the mock
      // says "straight into the running turn", which is the live path and the
      // one that draws a bubble. Answering a bare `{ok:true}` here would leave
      // the mid-turn echo invisible in demo and screenshot mode.
      case "enqueue_message":
        return { ok: true, delivery: "injected" };

      // Echo the edit back as the stored profile, the shape the host replies with.
      case "task_profile_set": {
        const p = (params ?? {}) as { type?: string; goal?: string };
        const base = MOCK_SESSIONS.find((s) => s.id === "sess-api-main")?.taskSummary?.profile;
        return {
          taskId: "sess-api-main",
          type: p.type ?? base?.type ?? "general",
          goal: p.goal ?? base?.goal ?? null,
          setBy: "boss",
        };
      }

      // ── Terminal ────────────────────────────────────────────────────────────
      // A mock pty: the first proc_output yields one screen of prompt, then no new bytes.
      // Good enough for screenshots and to verify layout (key row, tabs, exit bar) works.
      // Real keypresses do nothing — there's no host behind the mock.
      // Kept on: no host behind the mock (the pty below is scripted); turning it off just loses
      // a page of screenshottable UI without any real security gain.
      case "host_features":
        return { terminal: true };
      case "host_identity":
        return { hostname: "Hoveys-MacBook-Pro", platform: "macos", osVersion: "15.2" };
      case "procs":
        return this.mockProc ? [this.mockProc] : [];
      case "proc_run": {
        this.mockProc = {
          id: "mock-proc",
          workspacePath: String(params?.workspacePath ?? ""),
          command: 'exec "$SHELL" -i',
          status: "running",
          startedMs: Date.now(),
          cols: Number(params?.cols ?? 80),
          rows: Number(params?.rows ?? 24),
        };
        this.mockProcOffset = 0;
        return this.mockProc;
      }
      case "proc_output": {
        if (!this.mockProc) throw new Error("no such proc");
        const first = this.mockProcOffset === 0;
        if (first) this.mockProcOffset = 1;
        const text = first ? MOCK_TERMINAL_SCREEN : "";
        return {
          dataB64: text ? btoa(text) : "",
          nextOffset: this.mockProcOffset,
          record: this.mockProc,
        };
      }
      case "proc_kill":
        if (this.mockProc) this.mockProc = { ...this.mockProc, status: "exited", exitCode: 0 };
        return null;
      case "proc_clear":
        this.mockProc = null;
        return { cleared: 1 };
      case "proc_input":
      case "proc_resize":
        return null;
      // session_search / wiki_search / usage_history / repo_push / repo_pull —
      // no fixture.
      default:
        return [];
    }
  }
}

function mockSubtaskRecovery(coordinatorId: string) {
  const coord = MOCK_SESSIONS.find((s) => s.id === coordinatorId);
  const taskId = coord?.taskId ?? coordinatorId;
  const shapes = [
    { class: "recoverable", phase: "failed", detail: "进程在回合中途退出（网络中断后没有再起来）" },
    { class: "authFailed", phase: "failed", detail: "API Error: 403 Request not allowed" },
  ];
  return MOCK_SESSIONS.filter((s) => s.parentTaskId === taskId).map((s, i) => ({
    sessionId: s.id,
    effectiveId: s.id,
    spawnedBy: coordinatorId,
    step: i === 0 ? "P2" : undefined,
    workspace: s.workspacePath,
    source: "claude",
    ...(shapes[i] ?? { class: "done", phase: "done", detail: "最后一回合正常结束" }),
  }));
}
