/**
 * Mock layer using Tauri's official mocks API.
 * Allows the app to run in a plain browser without the Tauri runtime.
 *
 * Activated by importing and calling installMocks() before any app code.
 */

import { mockIPC, mockWindows } from "@tauri-apps/api/mocks";
import { emit } from "@tauri-apps/api/event";
import { localDateKey } from "../localDate";
import { RELAY_URL_GLOBAL } from "../../../shared-ts/relayPresets";
import type { RawMessage, SessionInfo } from "../types";
import type { LiveThinking } from "../generated/types";
import type { PromoScene } from "./promo-scene";
import { DEMO_BOARD, RELAY_CHAINS, RELAY_PATH_TO_ID, RELAY_SESSIONS } from "./demoData";
import { RELAY_SCRIPTS } from "./demoScripts";
import { LIVE_MODE, installLiveProxy, liveInvoke } from "./liveProxy";
import { handleResourceIPC, mockJobRecord } from "./resources";
import {
  mockIngestBatch,
  mockBackfillStart,
  mockBackfillStatus,
  mockBackfillStop,
  mockIngestBatches,
  mockIngestDismiss,
  mockIngestMove,
  mockIngestUndo,
  mockLibraryCreateFolder,
  mockLibraryDeleteFolder,
  mockLibraryDescribeFolder,
  mockLibraryAcceptFolder,
  mockLibraryFolderItems,
  mockLibraryMoveItem,
  mockLibraryOutline,
  mockLibraryRenameFolder,
  mockLibrarySearch,
  mockLibraryTree,
  mockRefilePlan,
  mockRefileStart,
} from "./library";
import {
  MOCK_QA_DELAY_MS,
  MOCK_QA_MARKETPLACES,
  MOCK_QA_PLUGINS,
  mockQaDecisionHistory,
  mockQaElicitationRequest,
  shouldDelayMockQaCommand,
} from "./qa";
import {
  MOCK_SESSIONS,
  MOCK_MESSAGES,
  MOCK_CHAT_WORKSPACE,
  mockBrowseDir,
  mockCreateDir,
  MOCK_ACCOUNT_INFO,
  MOCK_CODEX_USAGE,
  MOCK_MEMORIES,
  MOCK_ARTIFACTS,
  MOCK_ARTIFACT_USAGE,
  MOCK_WIKI_DOCS,
  MOCK_WIKI_BODIES,
  MOCK_EXPLORER_ROOTS,
  MOCK_EXPLORER_TREE,
  MOCK_HTML_FILE,
  MOCK_GIT_STATUS,
  MOCK_SKILLS,
  MOCK_SKILL_FILES,
  MOCK_MEMORY_CONTENT,
  MOCK_TASK_PLANS,
  MOCK_MEMORY_HISTORY,
  MOCK_DSH_MODELS,
  MOCK_MODEL_CATALOG,
  MOCK_SOURCES_CONFIG,
  MOCK_SETUP_STATUS,
  MOCK_HOOKS_PLAN,
  MOCK_DETECTED_TOOLS,
  MOCK_WAITING_ALERTS,
  MOCK_SKILL_HISTORY,
  MOCK_AUDIT_SUMMARY,
  MOCK_AUDIT_RULES,
  MOCK_DAILY_REPORT,
  MOCK_HANDOFF_CHAINS,
  MOCK_HEATMAP_STATS,
  MOCK_DAILY_ATTENTION,
  MOCK_MANAGED_LESSONS,
  MOCK_TIMELINE_REPORTS,
  getMessagesForSession,
} from "./data";

import { installWebsiteFixtures, websiteScene } from "./website";
import { FIXTURE_BLOBS } from "../../../shared-ts/libraryFixtures";
import { setArtifactBlobOverride } from "../artifactAssets";
installWebsiteFixtures();

// ── Dynamic session state (simulates live updates) ──────────────────────────

// Test harnesses can seed `mock-no-sessions` in localStorage before boot to
// simulate a machine that has never run an agent (onboarding ready-card path).
// `?mock&demo` swaps the standard mock board for the promo screencast board:
// real claude-fleet history (translated) + the 5-hop relay. Gated so existing
// screenshot / footage tooling keeps the original board untouched.
const DEMO_MODE = new URLSearchParams(window.location.search).has("demo");

let currentSessions: SessionInfo[] =
  window.localStorage.getItem("mock-no-sessions") !== null
    ? []
    : DEMO_MODE
      ? [...structuredClone(DEMO_BOARD), ...structuredClone(RELAY_SESSIONS)]
      : structuredClone(MOCK_SESSIONS);

/** Nudge token counts and speeds to simulate live activity */
function tickSessions() {
  currentSessions = currentSessions.map((s) => {
    if (s.status === "idle") return s;
    const jitter = (Math.random() - 0.3) * 5;
    const newSpeed = Math.max(0, s.tokenSpeed + jitter);
    const tokensAdded = Math.round(newSpeed * 2);
    const costPerMin = Math.round(newSpeed * 1.2) / 100;
    return {
      ...s,
      tokenSpeed: Math.round(newSpeed * 10) / 10,
      totalOutputTokens: s.totalOutputTokens + tokensAdded,
      costSpeedUsdPerMin: costPerMin,
      totalCostUsd: Math.round(((s.totalCostUsd ?? 0) + (costPerMin * 2) / 60) * 100) / 100,
      lastActivityMs: Date.now() - Math.random() * 5000,
    };
  });
  // Push update via Tauri event system
  emit("sessions-updated", currentSessions);
  // The store only infers scan-ready from a non-empty list; the real backend
  // also sends this one-shot event, so an empty (`mock-no-sessions`) board
  // would otherwise sit on its skeleton forever.
  if (!mockScanReadySent) {
    mockScanReadySent = true;
    emit("scan-ready", true);
  }
}
let mockScanReadySent = false;

// ── IPC handler ─────────────────────────────────────────────────────────────

const delay = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

// `?mock&slow=<ms>` delays every command by that much. The fixtures answer
// instantly, which skips past every skeleton and pending state — this makes
// them visible for screenshots. Plugin commands (the settings store, read one
// key at a time at boot) stay instant, as they are on a real machine.
const SLOW_MS = Number(new URLSearchParams(window.location.search).get("slow") ?? 0);

/** Command-aware canned LLM risk analysis for the guard card (markdown). */
function guardAnalysisFor(command: string): string {
  if (/rm\s+-rf|drop\s+table|truncate/i.test(command)) {
    return [
      "**What it does:** recursively deletes the target path — in this case a production cache directory that other services read from.",
      "",
      "**Risk: HIGH.** The path is not regenerated automatically; the cache warmer runs nightly. Deleting it now means every request until ~02:00 misses cache and hits the primary DB.",
      "",
      "**Recommendation:** block. If the agent needs a clean cache, `redis-cli FLUSHDB` on the staging instance is the safe equivalent.",
    ].join("\n");
  }
  if (/migrate|prisma|alembic/i.test(command)) {
    return [
      "**What it does:** applies all pending migrations to the production database, altering live schema.",
      "",
      "**Risk: MEDIUM.** 2 of 3 pending migrations are additive; one drops `legacy_plan`. Writers still referencing that column would fail mid-deploy.",
      "",
      "**Recommendation:** allow once **after** confirming the 14:00 snapshot completed — the agent's plan already gates the drop behind a feature flag.",
    ].join("\n");
  }
  return [
    "**What it does:** " + command.split("\n")[0] + "",
    "",
    "**Risk: LOW.** No destructive flags detected; the command only touches the workspace sandbox.",
    "",
    "**Recommendation:** safe to allow once.",
  ].join("\n");
}

let spawnCounter = 0;

// The project registry; stateful so archiving round-trips in mock mode.
const mockProjects: { path: string; name: string; createdAtMs: number; archivedAtMs?: number }[] = [
  { path: "/Users/demo/workspace/claw-fleet", name: "claw-fleet", createdAtMs: Date.now() - 30 * 86400 * 1000 },
  { path: "/Users/demo/workspace/api-server", name: "api-server", createdAtMs: Date.now() - 20 * 86400 * 1000 },
  {
    path: "/Users/demo/workspace/old-prototype",
    name: "old-prototype",
    createdAtMs: Date.now() - 90 * 86400 * 1000,
    archivedAtMs: Date.now() - 10 * 86400 * 1000,
  },
];

// Relay host the Mobile panel shows, mutated by set_mobile_relay_config so the
// host dropdown is actually switchable under ?mock.
let mockRelayUrl = RELAY_URL_GLOBAL;

// The ssh host book and the rca workspace registry, in-memory so the whole
// flow (add a host, browse it, register a workspace, badge the session) is
// exercisable in ?mock screenshots.
//
// The registered workspace deliberately matches a path the mock sessions
// already run in, so the session card's remote badge actually appears — a
// fixture registry pointing at a path no session uses renders an empty feature.
let mockSshHosts: {
  id: string;
  label: string;
  host: string;
  port: number;
  username: string;
  identityFile: string | null;
  jumpHost: string | null;
  sshProfile: string | null;
  rcaPath?: string | null;
}[] = [
  {
    id: "gpu-box",
    label: "gpu-box",
    host: "gpu-box",
    port: 22,
    username: "dev",
    identityFile: null,
    jumpHost: null,
    sshProfile: "gpu-box",
    rcaPath: "/home/dev/.fleet/bin/rca",
  },
];

let mockRemoteWorkspaces: {
  path: string;
  hostId?: string;
  pairingCode?: string;
  sshTarget?: string;
  remoteRcaPath?: string;
  label?: string;
}[] = [
  // Host-book entry on a path the mock sessions actually run in, so the session
  // card's remote badge is visible under ?mock.
  { path: "/Users/demo/workspace/billing-service", hostId: "gpu-box", label: "gpu-box" },
  // ssh-transport entry so the environment panel's remote-hosts section
  // renders its probe/install/login affordances under ?mock. Also stands in for
  // the "registered before the host book existed" shape the settings page
  // lists separately.
  { path: "/home/dev/train-rig", sshTarget: "dev@train-rig", label: "train-rig" },
];

// ── Environment wizard demo state (see the stateful cases in handleIPC) ──────
const ENV_SOURCES = ["claude-code", "codex", "dsh", "agy"] as const;
type EnvSource = (typeof ENV_SOURCES)[number];
// agy runs locally only (rca hosts get no agy card), so the remote list stays at three.
const ENV_REMOTE_SOURCES = ["claude-code", "codex", "dsh"] as const;
type EnvRemoteSource = (typeof ENV_REMOTE_SOURCES)[number];
interface MockHarness {
  installed: boolean;
  path: string | null;
  version: string | null;
  channel: string | null;
  loggedIn: boolean | null;
  authDetail: string | null;
  outdated?: boolean;
  minVersion?: string | null;
}
const mockHarness: Record<EnvSource, MockHarness> = {
  "claude-code": { installed: true, path: "/Users/mock/.local/bin/claude", version: "2.1.246", channel: "native-installer", loggedIn: false, authDetail: null },
  codex: { installed: true, path: "/Users/mock/.codex/packages/standalone/current/bin/codex", version: "0.148.0", channel: "standalone", loggedIn: false, authDetail: null },
  // Installed but below the 0.1.5 floor, resolved out of an npx cache —
  // the two dsh states the panel gained badges for, both walkable under
  // ?mock so the upgrade guidance can be eye-checked without touching a
  // real install. `update_harness` below bumps it to 0.1.5 and clears the
  // flag, so the whole remediation is demoable.
  dsh: {
    installed: true,
    path: "/Users/mock/.npm/_npx/deadbeef00000001/node_modules/.bin/dsh",
    version: "0.1.1",
    channel: "npx-cache",
    loggedIn: null,
    authDetail: null,
    outdated: true,
    minVersion: "0.1.5",
  },
  agy: {
    installed: true,
    path: "/opt/homebrew/bin/agy",
    version: "1.5.12",
    channel: "homebrew",
    loggedIn: null,
    authDetail: null,
  },
};
const mockRemoteHarness: Record<EnvRemoteSource, MockHarness> = {
  "claude-code": { installed: true, path: "/home/dev/.local/bin/claude", version: "2.1.246", channel: null, loggedIn: null, authDetail: null },
  codex: { installed: true, path: "/home/dev/.local/bin/codex", version: "0.148.0", channel: null, loggedIn: false, authDetail: null },
  dsh: { installed: false, path: null, version: null, channel: null, loggedIn: null, authDetail: null },
};
let mockClaudeLogin: { ticks: number; submitted: boolean } | null = null;
let mockCodexLogin: { ticks: number } | null = null;
let mockRemoteCodexLogin: { ticks: number } | null = null;
const mockDshConfigured = new Set<string>();
async function emitInstallLines(source: string, lines: string[]) {
  for (const line of lines) {
    emit("harness-install-progress", { source, line });
    await delay(220);
  }
}

async function handleIPC(
  cmd: string,
  args: Record<string, unknown> = {},
  qaMode = false,
): Promise<unknown> {
  switch (cmd) {
    // The desktop's resync for its `sessions-frame` push. Mock pushes plain
    // `sessions-updated` lists, so any seq will do.
    case "sessions_snapshot":
      return { kind: "full", seq: 1, sessions: currentSessions };
    case "list_sessions":
      return currentSessions;
    case "get_messages": {
      const jsonlPath = args.jsonlPath as string;
      const relayId = RELAY_PATH_TO_ID[jsonlPath];
      // Relay hero session: hand back only the opening prompt; the rest streams
      // in via `session-tail` once `start_watching_session` starts the driver.
      if (relayId && RELAY_SCRIPTS[relayId]) return RELAY_SCRIPTS[relayId].slice(0, 1);
      const session = currentSessions.find((s) => s.jsonlPath === jsonlPath);
      return getMessagesForSession(session?.id ?? "");
    }
    case "get_messages_tail": {
      const jsonlPath = args.jsonlPath as string;
      const tail = (args.tail as number) ?? 500;
      const relayId = RELAY_PATH_TO_ID[jsonlPath];
      if (relayId && RELAY_SCRIPTS[relayId]) return RELAY_SCRIPTS[relayId].slice(0, 1);
      const session = currentSessions.find((s) => s.jsonlPath === jsonlPath);
      const all = getMessagesForSession(session?.id ?? "");
      return all.slice(Math.max(0, all.length - tail));
    }
    // Relay streaming engine hooks (promo-mock-demo).
    case "read_live_thinking": {
      const sid = args.sessionId as string;
      return relayStream && relayStream.sessionId === sid ? relayStream.liveThinking : null;
    }
    case "start_watching_session": {
      const jsonlPath = args.jsonlPath as string;
      const relayId = RELAY_PATH_TO_ID[jsonlPath];
      if (relayId) startRelayStream(relayId);
      return null;
    }
    case "stop_watching_session":
      stopRelayStream(true);
      return null;
    case "get_tool_result_full": {
      // Pairs with the trimmed image Read in mock data (tool-img-trimmed):
      // return the untrimmed payload the way the Rust extractor would.
      if (args.toolUseId === "tool-img-trimmed") {
        return {
          content: [
            {
              type: "image",
              source: {
                type: "base64",
                media_type: "image/png",
                data: "iVBORw0KGgoAAAANSUhEUgAAADAAAAAwCAIAAADYYG7QAAAAQklEQVR4nO3OQQ0AIAwAsUlEIhKRgAuOR5MK6Kx9vjL5QEhISKgeCAkJCdUDISEhoXogJCQkVA+EhISE6oGQkNBjF+yE4PHth+9DAAAAAElFTkSuQmCC",
              },
            },
          ],
          toolUseResult: null,
        };
      }
      throw new Error(`tool_use_id ${args.toolUseId as string} not found`);
    }

    case "start_watching_session":
    case "stop_watching_session":
    case "set_locale":
    case "set_source_enabled":
    case "interrupt_session":
    case "kill_session":
    case "show_main_window":
    case "respond_to_guard":
    case "respond_to_elicitation":
    case "set_keep_awake":
      return null;

    // Keep-awake (coffee) toggle — pretend the platform supports it so the
    // sidebar footer button renders under ?mock.
    case "keep_awake_supported":
      return true;
    case "get_keep_awake":
      return false;

    case "accept_tasks": {
      // Mirror core `task_model::accept_tasks`: every hop of each named task
      // (same taskId, or the session itself) is marked completed.
      const ids = new Set((args.sessionIds as string[]) ?? []);
      const tasks = new Set(
        currentSessions.filter((s) => ids.has(s.id)).map((s) => s.taskId ?? s.id),
      );
      currentSessions = currentSessions.map((s) =>
        tasks.has(s.taskId ?? s.id) && !s.parentTaskId
          ? { ...s, taskOutcome: "completed", userMark: "done" }
          : s,
      );
      emit("sessions-updated", currentSessions);
      return tasks.size;
    }

    case "set_task_profile": {
      // Mirror core `task_profile::set_by_boss` on the task's summary.
      const sid = String(args.sessionId ?? "");
      const taskId = currentSessions.find((s) => s.id === sid)?.taskId ?? sid;
      let profile = null as null | { type: string; goal?: string | null; setBy: string };
      currentSessions = currentSessions.map((s) => {
        if (s.taskId !== taskId || !s.taskSummary) return s;
        const prev = s.taskSummary.profile;
        if (args.goal && prev?.goal && args.goal !== prev.goal && !args.goalReason) {
          throw new Error("the goal is already set — pass a reason to change it");
        }
        profile = {
          type: (args.taskType as string) ?? prev?.type ?? "general",
          goal: (args.goal as string) ?? prev?.goal ?? null,
          setBy: "boss",
        };
        return { ...s, taskSummary: { ...s.taskSummary, profile } } as typeof s;
      });
      emit("sessions-updated", currentSessions);
      return { taskId, goalHistory: [], updated: Date.now(), ...(profile ?? { type: "general", setBy: "boss" }) };
    }

    case "list_subtask_recovery":
      return mockSubtaskRecovery(args.sessionId as string);

    case "resume_subtasks": {
      // Mirror core `subtask_recovery::resume_children`: one outcome per id,
      // refusing anything that is not recoverable.
      const byId = new Map(
        mockSubtaskRecovery(String(args.sessionId ?? "")).map((s) => [s.sessionId, s]),
      );
      const all = new Map(
        currentSessions
          .filter((s) => s.parentTaskId)
          .flatMap((s) => mockSubtaskRecovery(s.parentTaskId!))
          .map((s) => [s.sessionId, s]),
      );
      return ((args.sessionIds as string[]) ?? []).map((id) => {
        const st = byId.get(id) ?? all.get(id);
        return st?.class === "recoverable"
          ? { sessionId: id, ok: true, message: `ok: resumed ${id.slice(0, 8)}; it was: ${st.detail}` }
          : {
              sessionId: id,
              ok: false,
              message: `refused to resume ${id.slice(0, 8)}: its last turn ended cleanly — it already handed back its result`,
            };
      });
    }

    case "reopen_tasks": {
      // Mirror core `task_model::reopen_tasks`: clear the outcome and the done
      // mark on every hop of each named task.
      const ids = new Set((args.sessionIds as string[]) ?? []);
      const tasks = new Set(
        currentSessions.filter((s) => ids.has(s.id)).map((s) => s.taskId ?? s.id),
      );
      currentSessions = currentSessions.map((s) =>
        tasks.has(s.taskId ?? s.id) && !s.parentTaskId
          ? { ...s, taskOutcome: null, userMark: s.userMark === "done" ? null : s.userMark }
          : s,
      );
      emit("sessions-updated", currentSessions);
      return tasks.size;
    }

    case "set_session_title": {
      // Mirror the desktop restamp: set/clear titleOverride, re-emit so the row
      // re-renders with the new (or reverted) title.
      const sessionId = args.sessionId as string;
      const rawTitle = args.title as string | null | undefined;
      const title = rawTitle?.trim() || null;
      currentSessions = currentSessions.map((s) =>
        s.id === sessionId ? { ...s, titleOverride: title } : s,
      );
      emit("sessions-updated", currentSessions);
      return null;
    }

    // ── Environment wizard (stateful demo) ──────────────────────────────────
    // Every wizard flow is walkable under ?mock: install streams progress
    // lines, logins advance a tiny state machine, update bumps a version —
    // so screenshots/demos can show real interaction states, not just badges.
    case "harness_statuses":
      return ENV_SOURCES.map((src) => ({ source: src, ...mockHarness[src] }));
    case "install_harness": {
      const src = args.source as EnvSource;
      await emitInstallLines(src, [
        `$ curl -fsSL https://install.example/${src} | sh`,
        "downloading…",
        "unpacking…",
        "linking binaries…",
      ]);
      const fresh: Record<EnvSource, Partial<MockHarness>> = {
        "claude-code": { installed: true, version: "2.1.246", channel: "native-installer", path: "/Users/mock/.local/bin/claude" },
        codex: { installed: true, version: "0.148.0", channel: "standalone", path: "/Users/mock/.codex/packages/standalone/current/bin/codex" },
        dsh: { installed: true, version: "0.1.1-rc.2", channel: "npm-global", path: "/opt/homebrew/bin/dsh" },
        agy: { installed: true, version: "1.5.12", channel: "homebrew", path: "/opt/homebrew/bin/agy" },
      };
      Object.assign(mockHarness[src], fresh[src]);
      await emitInstallLines(src, [`installed: ${src} ${mockHarness[src].version}`]);
      return { source: src, ...mockHarness[src] };
    }
    case "install_node_runtime":
      await emitInstallLines("node", [
        "resolving the current Node.js LTS release…",
        "installing Node.js v24.20.0 into ~/.fleet/node",
        "npm 11.19.0 ready",
      ]);
      return "/Users/mock/.fleet/node/bin/npm";
    case "update_harness": {
      const src = args.source as EnvSource;
      const before = mockHarness[src].version;
      await emitInstallLines(src, [`$ ${src} update`, "checking for updates…"]);
      if (src === "claude-code") mockHarness[src].version = "2.1.250";
      if (src === "dsh") {
        mockHarness[src].version = "0.1.5";
        mockHarness[src].outdated = false;
        mockHarness[src].channel = "npm-global";
        mockHarness[src].path = "/Users/mock/.npm-global/bin/dsh";
      }
      const after = mockHarness[src].version;
      await emitInstallLines(src, [before === after ? `already up to date (${after})` : `updated ${before} → ${after}`]);
      return { source: src, before, after, status: { source: src, ...mockHarness[src] } };
    }
    case "harness_login_context":
      return { alive: false, managesClaude: false, managesCodex: false };

    // claude login: start → poll(url) → poll(awaiting code) → submit → saved.
    case "claude_login_start":
      mockClaudeLogin = { ticks: 0, submitted: false };
      return "mock-claude-login";
    case "claude_login_poll": {
      const st = mockClaudeLogin ?? { ticks: 0, submitted: false };
      st.ticks += 1;
      mockClaudeLogin = st;
      const tokenSaved = st.submitted;
      if (tokenSaved) {
        mockHarness["claude-code"].loggedIn = true;
        mockHarness["claude-code"].authDetail = "fleet-token";
      }
      return {
        parse: {
          authUrl: "https://claude.com/cai/oauth/authorize?code=true&client_id=mock",
          awaitingCode: st.ticks >= 2 && !tokenSaved,
          token: tokenSaved ? "sk-ant-oat01-mock" : null,
        },
        running: !tokenSaved,
        tokenSaved,
      };
    }
    case "claude_login_submit_code":
      if (mockClaudeLogin) mockClaudeLogin.submitted = true;
      return null;
    case "claude_login_cancel":
    case "codex_login_cancel":
      mockClaudeLogin = null;
      mockCodexLogin = null;
      return null;

    // codex login: browser closes the loop by itself after a few polls.
    case "codex_login_start":
      mockCodexLogin = { ticks: 0 };
      return "mock-codex-login";
    case "codex_login_poll": {
      const st = mockCodexLogin ?? { ticks: 0 };
      st.ticks += 1;
      mockCodexLogin = st;
      const done = st.ticks >= 3;
      if (done) {
        mockHarness.codex.loggedIn = true;
        mockHarness.codex.authDetail = "chatgpt";
      }
      return {
        parse: {
          authUrl: "https://auth.openai.com/oauth/authorize?client_id=mock&state=x",
          success: done,
          portBusy: false,
        },
        running: !done,
        loggedIn: done,
      };
    }

    // Remote host (rca workspace) flows.
    case "remote_workspace_harness_statuses":
      return ENV_REMOTE_SOURCES.map((src) => ({ source: src, ...mockRemoteHarness[src] }));
    case "install_harness_remote": {
      const src = args.source as EnvRemoteSource;
      const key = `remote:${args.path as string}:${src}`;
      await emitInstallLines(key, ["$ ssh dev@train-rig <official installer>", "downloading…", "remote install verified."]);
      Object.assign(mockRemoteHarness[src], { installed: true, version: src === "dsh" ? "0.1.1-rc.2" : "0.148.0", path: `/home/dev/.local/bin/${src}` });
      return ENV_REMOTE_SOURCES.map((s2) => ({ source: s2, ...mockRemoteHarness[s2] }));
    }
    case "remote_codex_login_start":
      mockRemoteCodexLogin = { ticks: 0 };
      return "mock-remote-codex-login";
    case "remote_codex_login_poll": {
      const st = mockRemoteCodexLogin ?? { ticks: 0 };
      st.ticks += 1;
      mockRemoteCodexLogin = st;
      const done = st.ticks >= 4;
      if (done) mockRemoteHarness.codex.loggedIn = true;
      return {
        parse: { verifyUrl: "https://chatgpt.com/device", userCode: "ABCD-1234", success: done },
        running: !done,
        loggedIn: done,
      };
    }

    case "dsh_credential_refs":
      return ["OPENROUTER_API_KEY", "DEEPSEEK_API_KEY"];
    case "dsh_credentials_describe":
      return {
        credentials: Object.fromEntries(
          (args.refs as string[]).map((r) => [r, { configured: mockDshConfigured.has(r), writable: true }]),
        ),
      };
    case "dsh_credentials_set":
      mockDshConfigured.add(args.reference as string);
      return null;

    case "list_skills":
      return MOCK_SKILLS;
    case "skill_sync_inventory":
      return MOCK_SKILLS.map((skill) => ({
        slug: skill.name,
        state: "unmanaged",
        compatibility: "both",
        warnings: [],
        canonicalPath: null,
        claudePath: skill.path,
        codexPath: null,
        agyPath: null,
        claudeManaged: false,
        codexManaged: false,
        agyManaged: false,
      }));
    case "skill_sync_apply":
    case "skill_sync_adopt":
      return { items: [], actions: [], conflicts: [] };
    case "skill_sync_unlink":
      return { slug: args.slug, target: args.target, action: "unlinked", path: "" };
    case "get_skill_autosync":
      return false;
    case "set_skill_autosync":
      return null;
    // The pure-chat workspace. Returning it (rather than falling through to
    // `default: return null`) is what makes the launchpad's chat filter and the
    // new-session form's pinned chat entry appear in mock mode.
    case "chat_workspace":
      return MOCK_CHAT_WORKSPACE;

    // Launcher's remote directory picker. Under `?mock&remote` this stands in
    // for the probe host's filesystem.
    case "browse_dir":
      return mockBrowseDir((args as { path?: string | null })?.path);
    case "create_dir":
      return mockCreateDir(
        (args as { path?: string | null })?.path,
        String((args as { name?: string })?.name ?? ""),
      );

    case "list_skill_files":
      return MOCK_SKILL_FILES;
    case "get_skill_content":
      return "# muveectl\n\nmock 模式下的占位正文。";

    // File explorer (Repos view + the scratchpad tab).
    //
    // `list_browse_paths` MUST return a list: the Projects page spreads it into
    // its rows, so `default: return null` would throw inside a render. One
    // hand-added directory keeps that row kind (listed first, removable) on
    // screen under ?mock.
    case "list_browse_paths":
      return ["/Users/demo/scratch/notes"];
    case "list_explorer_roots":
      return MOCK_EXPLORER_ROOTS;
    case "list_explorer_dir":
      return MOCK_EXPLORER_TREE[(args.relPath as string) ?? ""] ?? [];
    // The "仓库" (Repos) page's fallback when a clicked path reveals nothing. Mock mode
    // has no filesystem to search, so nothing matches — which exercises the
    // "no such file" notice rather than pretending to rescue the click.
    case "find_explorer_path":
      return [];
    // Mock has no file bytes; an empty blob exercises the preview's empty path.
    case "read_explorer_bytes":
      return { base64: "", mime: "application/octet-stream", sizeBytes: 0 };
    // OS-level action: must not try to reach a host app in a screenshot harness.
    case "open_explorer_file":
      return null;
    // Files page search box: every mock tree level flattened, filtered by
    // case-insensitive name substring (all whitespace-separated terms).
    case "search_explorer_files": {
      const terms = ((args.query as string) ?? "").toLowerCase().split(/\s+/).filter(Boolean);
      if (terms.length === 0) return [];
      return Object.values(MOCK_EXPLORER_TREE)
        .flat()
        .filter((e) => terms.every((t) => e.name.toLowerCase().includes(t)));
    }
    case "read_explorer_file": {
      const rel = (args.relPath as string) ?? "";
      // Real HTML (with inline styles + a script) so the iframe preview branch
      // has something to actually render in ?mock.
      if (rel.endsWith(".html") || rel.endsWith(".htm")) {
        return { kind: "text", content: MOCK_HTML_FILE, truncated: false, sizeBytes: MOCK_HTML_FILE.length };
      }
      return { kind: "text", content: "mock 模式下的占位文件内容。\n", truncated: false, sizeBytes: 42 };
    }
    // A path clicked in agent prose that belongs to no workspace (`/tmp/…`).
    case "read_external_file": {
      const path = (args.path as string) ?? "";
      if (/\.(png|jpe?g|gif|webp|svg)$/i.test(path)) {
        return { kind: "image", base64: btoa(MOCK_CHART_SVG), mime: "image/svg+xml", sizeBytes: MOCK_CHART_SVG.length };
      }
      const content = `# ${path}\n\nmock 模式下的工作区外文件内容。\n`;
      return { kind: "text", content, truncated: false, sizeBytes: content.length };
    }
    // A `reviewDocs` folder: the same small listing whatever the path, so a
    // sub-folder clicked inside it opens too.
    case "list_external_dir": {
      const dir = ((args.path as string) ?? "").replace(/\/+$/, "");
      const entries = [
        { name: "raw", isDir: true, sizeBytes: 0 },
        { name: "latency-p99.svg", isDir: false, sizeBytes: 18_204 },
        { name: "summary.md", isDir: false, sizeBytes: 2_310 },
        { name: "throughput.png", isDir: false, sizeBytes: 96_512 },
      ].map((e) => ({ ...e, path: `${dir}/${e.name}`, modifiedMs: Date.now() - 3_600_000 }));
      return { path: dir, entries, truncated: false };
    }
    // ?mock has no filesystem to stat, so every reading "exists": answer with
    // the workspace join, which is what the chip would have used anyway. The
    // interesting case (a reading that misses) needs real files — see the
    // core tests.
    case "resolve_prose_path": {
      const raw = (args.path as string) ?? "";
      const ws = (args.workspace as string) ?? "";
      const abs = raw.startsWith("/") ? raw : `${ws}/${raw}`;
      return { resolved: abs, tried: [abs] };
    }
    case "git_status":
      return MOCK_GIT_STATUS;

    // A web tab asks the host whether the site allows framing. Answered from a
    // hardcoded list rather than the network, but kept true to it: github really
    // does send `X-Frame-Options: deny`, so a tab pointed at it shows the
    // refusal card here exactly as it would in the app.
    case "probe_url_embeddable": {
      const url = (args.url as string) ?? "";
      const blocked = ["github.com", "google.com", "x.com"].some((h) => url.includes(h));
      return blocked
        ? { embeddable: false, reason: "X-Frame-Options: deny", status: 200 }
        : { embeddable: true, reason: null, status: 200 };
    }

    // Wiki / Plugins. These MUST return a list rather than falling through to
    // `default: return null` — both views do `setState(await invoke(...))` and
    // then filter the result, so a null blanks the whole app.
    case "list_artifacts":
      return MOCK_ARTIFACTS;
    // Looked up by the transcript's ingest card, which knows only the id the
    // `artifact add` confirmation carried.
    case "get_artifact":
      return MOCK_ARTIFACTS.find((x) => x.id === args.id) ?? null;
    case "artifact_usage":
      return MOCK_ARTIFACT_USAGE;
    // The two OS-level actions (`reveal_artifact` / `open_artifact_external`)
    // fall through to `default: return null` on purpose: mock reads as the
    // desktop, so both buttons are on screen exactly as they are in the real
    // app, and clicking one in a screenshot harness must not try to reach a
    // file manager that isn't there.
    case "update_artifact": {
      const a = MOCK_ARTIFACTS.find((x) => x.id === args.id);
      if (!a) return null;
      if (args.title !== undefined && args.title !== null) a.title = args.title as string;
      if (args.note !== undefined && args.note !== null) a.note = args.note as string;
      if (args.starred !== undefined && args.starred !== null) a.starred = args.starred as boolean;
      return a;
    }
    case "library_tree":
      return args.outline ? mockLibraryOutline(args) : mockLibraryTree();
    case "library_folder_items":
      return mockLibraryFolderItems(args);
    case "library_search":
      return mockLibrarySearch(args);
    case "library_export": {
      const spec = args.spec as { items?: string[] } | undefined;
      const n = spec?.items?.length ?? 12;
      return { filename: "export.zip", itemCount: n, fileCount: n + 2, totalBytes: n * 180_000, skipped: [] };
    }
    case "library_create_folder":
      return mockLibraryCreateFolder(args);
    case "library_describe_folder":
      return mockLibraryDescribeFolder(args);
    case "library_accept_folder":
      return mockLibraryAcceptFolder(args);
    case "library_delete_folder":
      return mockLibraryDeleteFolder(args);
    case "library_rename_folder":
      return mockLibraryRenameFolder(args);
    case "library_move_item":
      return mockLibraryMoveItem(args);
    case "library_ingest_batches":
      return mockIngestBatches(args);
    case "library_ingest_batch":
      return mockIngestBatch(args);
    case "library_ingest_undo":
      return mockIngestUndo(args);
    case "library_ingest_move":
      return mockIngestMove(args);
    case "library_ingest_dismiss":
      return mockIngestDismiss(args);
    case "library_backfill_status":
      return mockBackfillStatus();
    case "library_backfill_start":
      return mockBackfillStart();
    case "library_backfill_stop":
      return mockBackfillStop();
    case "library_refile_plan":
      return mockRefilePlan(args);
    case "library_refile_start":
      return mockRefileStart(args);
    case "list_wiki_docs":
      return MOCK_WIKI_DOCS;
    case "search_wiki_docs":
      return [];
    // The reader's publish dialog reads the returned doc's slug back into its
    // confirmation, so this must be a WikiDoc rather than the `default: null`.
    case "publish_wiki_text": {
      const slug = (args.slug as string) ?? "notes/mock";
      const now = Date.now();
      const existing = MOCK_WIKI_DOCS.find((d) => d.slug === slug);
      const versions = [
        { id: `v${(existing?.versions.length ?? 0) + 1}`, publishedMs: now, sizeBytes: ((args.text as string) ?? "").length, fileCount: 1, sourcePath: "<text>" },
        ...(existing?.versions ?? []),
      ];
      return {
        slug,
        title: ((args.title as string) || existing?.title || slug.split("/").pop()) ?? slug,
        kind: "markdown",
        entry: existing?.entry ?? `${slug.split("/").pop()}.md`,
        workspacePath: (args.workspacePath as string) ?? "/Users/demo/workspace/claw-fleet",
        workspaceName: "claw-fleet",
        createdMs: existing?.createdMs ?? now,
        updatedMs: now,
        currentVersion: versions[0].id,
        versions,
      };
    }
    // Printing is a host-side panel with nothing to mock; resolving is enough
    // for the reader to treat the click as handled.
    case "print_webview":
    case "print_wiki_doc":
      return null;
    case "get_wiki_file_text":
      return MOCK_WIKI_BODIES[(args.slug as string) ?? ""]
        ?? "# Not published\n\nThis document has no mock body.";
    case "list_plugins":
      return qaMode ? MOCK_QA_PLUGINS : [];
    case "list_marketplaces":
      return qaMode ? MOCK_QA_MARKETPLACES : [];
    // Workspace procs (commands panel + terminal page). These used to answer
    // with an empty list, which left the terminal page drawing a bare black
    // rectangle under ?mock — indistinguishable from a layout bug. Mock now
    // serves a scripted pty instead; see MOCK_PTY_SCRIPT. The point of running
    // ?mock is to see and screenshot every page, but there's no real shell to run
    // here (the pty is the MOCK_PTY_SCRIPT script), so hiding the terminal page
    // just removes one page from the mockable UI — it doesn't gain security.
    case "host_features":
      return { terminal: true };
    case "list_workspace_procs":
      // Version 0 never matches a `since`, so every poll gets the full list.
      return { version: 0, procs: listMockProcs() };
    case "clear_workspace_procs":
      return clearMockProcs(args.id as string | null, args.workspacePath as string | null);
    case "run_workspace_proc":
      return spawnMockProc(args.workspacePath as string, (args.command as string) ?? "");
    case "read_workspace_proc_output":
      return readMockProcOutput(args.id as string, args.offset as number | null);
    // Keystrokes and resizes go nowhere: the scripted output is fixed, and
    // echoing input would imply a shell that isn't there.
    case "write_workspace_proc_input":
    case "resize_workspace_proc":
      return null;
    case "kill_workspace_proc":
      return killMockProc(args.id as string);
    case "get_workspace_proc":
      return mockJobRecord(String(args.id));
    case "resource_snapshot":
    case "resource_move":
    case "resource_cancel":
    case "resource_set_capacity":
    case "resource_kick":
    case "resource_remove":
    case "resource_history":
      return handleResourceIPC(cmd, args);
    case "search_sessions": {
      // Real-shaped FTS over the mock transcripts: match any message whose
      // JSON carries the query, so the search → open-with-query → fold
      // auto-expand path is exercisable in mock mode.
      const q = String(args.query ?? "").toLowerCase();
      if (q.length < 2) return [];
      const hits: unknown[] = [];
      for (const [sid, msgs] of Object.entries(MOCK_MESSAGES)) {
        const hit = msgs.some((m) => JSON.stringify(m.message?.content ?? "").toLowerCase().includes(q));
        if (!hit) continue;
        const sess = MOCK_SESSIONS.find((s) => s.id === sid);
        if (!sess) continue;
        hits.push({ sessionId: sid, jsonlPath: sess.jsonlPath, snippet: q, rank: hits.length });
      }
      return hits;
    }
    case "resume_fleet_session":
    case "resume_rate_limited_session": {
      // Mirror the real backends: a user-initiated resume drops the
      // remote-disconnect verdict (all three of them do — desktop, fleet serve,
      // mobile). Without this the demo's reopen button is a button that visibly
      // does nothing, which is exactly the shape of "looks finished, isn't".
      // `outOfCredits` clears the same way for the same reason, and in the real
      // backend for a stronger one: it is re-derived from the rollout every scan,
      // and a newer turn start makes `codex_out_of_credits` return None.
      const sessionId = args.sessionId as string;
      currentSessions = currentSessions.map((s) =>
        s.id === sessionId && (s.remoteDisconnect || s.outOfCredits)
          ? {
              ...s,
              remoteDisconnect: null,
              outOfCredits: null,
              status: "active" as const,
            }
          : s,
      );
      emit("sessions-updated", currentSessions);
      return null;
    }
    case "get_workflow_trees":
      return [];
    // Selection explain: the mock answers the canned question with a settled
    // record so the rail card renders without a host to fork on.
    case "list_explanations":
      return [];
    case "get_explanation":
      return null;
    case "dismiss_explanation":
      return null;
    case "explain_selection": {
      const req = args.request as {
        sessionId: string;
        quote: string;
        preset: string;
        question?: string;
        anchor?: unknown;
        thread?: string[];
      };
      const now = Date.now();
      return {
        id: `mock-explain-${now}`,
        sessionId: req.sessionId,
        source: "claude-code",
        createdMs: now,
        updatedMs: now,
        preset: req.preset,
        quote: req.quote,
        question: req.question ?? "这段话是什么意思？",
        anchor: req.anchor,
        thread: req.thread ?? [],
        status: "done",
        text: "（mock）这句话说的是 fork 出的子会话复用了原会话的全部前缀，所以请求命中提示词缓存，只为新增的问题付费。",
        model: "claude-fable-5-1",
        inputTokens: 1200,
        outputTokens: 80,
        cacheReadTokens: 58000,
        cacheCreationTokens: 0,
        costUsd: 0.07,
        durationMs: 8200,
      };
    }
    case "list_session_decisions":
      return qaMode
        ? mockQaDecisionHistory(String(args.sessionId ?? ""))
        : [];
    case "get_task_plans":
      return MOCK_TASK_PLANS;
    case "get_platform":
      return "macos";
    case "get_waiting_alerts":
      return MOCK_WAITING_ALERTS;
    case "get_account_info":
      return MOCK_ACCOUNT_INFO;
    case "get_usage_history":
    case "get_codex_usage_history":
      return [];
    case "get_source_account": {
      return null;
    }
    case "get_source_usage": {
      const source = args.source as string;
      if (source === "codex") return MOCK_CODEX_USAGE;
      if (source === "agy")
        return {
          source: "agy",
          plan: null,
          email: "dev@example.com",
          bars: [
            { label: "Gemini · 7d", utilization: 0.31, resetsAt: new Date(Date.now() + 6 * 86400_000).toISOString() },
            { label: "Gemini · 5h", utilization: 0.72, resetsAt: new Date(Date.now() + 3 * 3600_000).toISOString() },
            { label: "Claude/GPT · 7d", utilization: 0, resetsAt: null },
            { label: "Claude/GPT · 5h", utilization: 0, resetsAt: null },
          ],
          balances: [{ label: "G1 credits", amount: 0, currency: null }],
        };
      return null;
    }
    case "list_loops":
      return [
        {
          id: "a1b2c3d4",
          workspacePath: "/Users/dev/workspace/netferry",
          prompt: "检查 CI 是否有夜间构建失败，有的话汇总失败的 job 和错误摘要。",
          title: "夜间 CI 失败巡检",
          intervalSecs: 86400,
          nextFireAt: Date.now() + 5 * 3600 * 1000,
          iterationsDone: 3,
          model: "claude-opus-4-8",
          agentSource: "claude",
        },
        // A temp-dir routine: never a project, so only the projects page's
        // "All routines" overview lists it.
        {
          id: "e5f6a7b8",
          workspacePath: "/private/tmp/fleet-scratch",
          prompt: "每小时抓一次汇率并追加到 rates.csv。",
          title: "汇率记录",
          intervalSecs: 3600,
          nextFireAt: Date.now() + 25 * 60 * 1000,
          iterationsDone: 12,
          agentSource: "claude",
        },
      ];
    case "list_schedules":
      return [
        {
          id: "9f8e7d6c",
          workspacePath: "/Users/demo/workspace/claw-fleet",
          prompt: "5 天后回来检查 fleet schedule 上线后的真实使用情况，看有没有 stranded 的计时器需要处理。",
          title: "复查 schedule 上线后的计时器",
          fireAt: Date.now() + 3 * 86400 * 1000 + 4 * 3600 * 1000,
          status: "pending",
          model: "claude-opus-4-8",
          agentSource: "claude",
        },
        {
          id: "1a2b3c4d",
          workspacePath: "/Users/demo/workspace/claw-fleet",
          // Deliberately untitled: exercises the pre-title fallback where the
          // clamped prompt is the row headline.
          prompt: "发布后巡检：确认 npm 包已可安装并跑通 smoke。",
          fireAt: Date.now() - 2 * 3600 * 1000,
          status: "fired",
          firedAt: Date.now() - 2 * 3600 * 1000,
          firedSessionId: "sess-abc123",
          agentSource: "codex",
        },
      ];
    case "list_projects":
      return mockProjects.map((p) => ({ ...p }));
    case "set_project_archived": {
      const path = String(args?.path ?? "");
      const archivedAtMs = args?.archived ? Date.now() : undefined;
      const hit = mockProjects.find((p) => p.path === path);
      if (hit) hit.archivedAtMs = archivedAtMs;
      else mockProjects.push({ path, name: path.split("/").pop() ?? path, createdAtMs: Date.now(), archivedAtMs });
      return mockProjects.map((p) => ({ ...p }));
    }
    case "create_routine": {
      const spec = (args?.spec ?? {}) as Record<string, unknown>;
      return spec.interval
        ? { kind: "loop", record: { id: "mock-loop", ...spec, intervalSecs: 3600, nextFireAt: Date.now() + 3600 * 1000, iterationsDone: 0 } }
        : { kind: "schedule", record: { id: "mock-sched", ...spec, status: "pending" } };
    }
    case "cancel_loop":
    case "cancel_schedule":
      return null;
    case "update_schedule": {
      // Echo back a plausibly-updated record so the edit form's round-trip works
      // in mock mode (real backend re-arms the timer; the mock just reflects).
      const u = (args?.update ?? {}) as Record<string, unknown>;
      return {
        id: u.id ?? "9f8e7d6c",
        workspacePath: "/Users/demo/workspace/claw-fleet",
        prompt: u.prompt ?? "",
        title: u.title || undefined,
        fireAt: u.fireAt ?? Date.now() + 3600 * 1000,
        status: "pending",
        model: u.model || undefined,
        effort: u.effort || undefined,
        agentSource: u.agentSource || undefined,
      };
    }
    case "update_loop": {
      // Echo back a plausibly-updated loop so the edit form round-trips in mock mode.
      const u = (args?.update ?? {}) as Record<string, unknown>;
      return {
        id: u.id ?? "1a2b3c4d",
        workspacePath: "/Users/demo/workspace/claw-fleet",
        prompt: u.prompt ?? "",
        title: u.title || undefined,
        intervalSecs: 86400,
        nextFireAt: Date.now() + 86400 * 1000,
        iterationsDone: 0,
        model: u.model || undefined,
        effort: u.effort || undefined,
        agentSource: u.agentSource || undefined,
      };
    }
    case "list_memories":
      return qaMode
        ? MOCK_MEMORIES.map((workspace) => ({
            ...workspace,
            source: "claude-code",
          }))
        : MOCK_MEMORIES;
    case "get_memory_content":
      return MOCK_MEMORY_CONTENT;
    case "get_memory_history":
      return MOCK_MEMORY_HISTORY;
    case "get_sources_config":
      return MOCK_SOURCES_CONFIG;

    // dsh's model catalogue. Small on purpose: one 2-model provider listed
    // inline plus one big provider that folds by vendor, so a screenshot shows
    // both menu levels. The real list is the host's whole provider space (278
    // models across 43 vendors when this was written).
    case "dsh_models":
      return MOCK_DSH_MODELS;

    // Fleet's own model catalog (models.toml). Mirrors the real payload's
    // shape closely enough that the pickers render their true content in
    // screenshots — including the per-model effort ladders, which differ
    // *inside* a harness (gpt-5.5 stops at xhigh; the deepseek route has no
    // `medium` at all). A flat placeholder ladder here would hide exactly the
    // bug this catalog exists to prevent.
    case "model_catalog":
      return MOCK_MODEL_CATALOG;

    // Codex profile-v2 files on the host. Two entries so the model picker
    // shows the third-party half in screenshots; the real list comes from
    // `<CODEX_HOME>/*.config.toml`.
    case "list_codex_profiles":
      return [
        {
          name: "deepseek-flash",
          model: "deepseek/deepseek-v4-flash",
          model_provider: "openrouter",
          reasoning_effort: "low",
        },
        {
          name: "deepseek-pro",
          model: "deepseek/deepseek-v4-pro",
          model_provider: "openrouter",
          reasoning_effort: null,
        },
      ];

    // The settings panel dereferences these on render (`llmProviders.find`),
    // so the default `return null` crashed the whole settings page in mock
    // mode. Minimal truthy shapes keep it renderable for screenshots.
    case "get_auto_resume_config":
      return { enabled: true, maxWaitHours: 12, retryServerErrors: true, maxServerErrorRetries: 3 };

    case "get_plan_revive_config":
      return { enabled: true };

    case "get_resume_triggers_config":
      return { finishContinue: true, codexStallWatchdog: true, planGate: true, handoffSuccessor: true };

    case "list_llm_providers":
      return [
        {
          name: "claude",
          displayName: "Claude Code",
          available: true,
          models: [],
          defaultFastModel: "haiku",
          defaultStandardModel: "sonnet",
        },
      ];
    case "get_llm_config":
      return {
        provider: "claude",
        fastModel: "haiku",
        standardModel: "sonnet",
        dailyReportPreference: "claude",
        dailyReportLessons: false,
      };

    case "list_remote_workspaces":
      return { workspaces: mockRemoteWorkspaces };
    case "upsert_remote_workspace": {
      const entry = args.entry as { path: string; hostId?: string; label?: string };
      // Mirrors the real `upsert`: an entry needs a transport, and since the
      // pairing-code path was removed that means a host.
      if (!entry.hostId) {
        throw new Error(
          "rca:no-transport: this remote workspace has no host to run on — register it again from the new-session composer",
        );
      }
      mockRemoteWorkspaces = [
        ...mockRemoteWorkspaces.filter((w) => w.path !== entry.path),
        entry,
      ];
      return { workspaces: mockRemoteWorkspaces };
    }
    case "remove_remote_workspace": {
      mockRemoteWorkspaces = mockRemoteWorkspaces.filter(
        (w) => w.path !== (args.path as string),
      );
      return { workspaces: mockRemoteWorkspaces };
    }
    case "update_rca_remote": {
      // No-op in mock: the entry already exists; just return the registry.
      return { workspaces: mockRemoteWorkspaces };
    }
    case "list_ssh_hosts":
      return mockSshHosts;
    case "upsert_ssh_host": {
      const host = args.host as { id: string };
      mockSshHosts = [...mockSshHosts.filter((h) => h.id !== host.id), host as never];
      return mockSshHosts;
    }
    case "remove_ssh_host": {
      mockSshHosts = mockSshHosts.filter((h) => h.id !== (args.id as string));
      return mockSshHosts;
    }
    case "install_rca_on_host": {
      const conn = args.conn as { id?: string; label?: string; sshProfile?: string | null; username?: string; host?: string };
      const id = conn.id && conn.id !== "manual" ? conn.id : `ssh-${conn.username ?? "user"}-${conn.host ?? "host"}`;
      mockSshHosts = [
        ...mockSshHosts.filter((h) => h.id !== id),
        {
          id,
          label: conn.label || conn.sshProfile || `${conn.username ?? "user"}@${conn.host ?? "host"}`,
          host: conn.host ?? "host",
          port: 22,
          username: conn.username ?? "user",
          identityFile: null,
          jumpHost: conn.sshProfile ? null : null,
          sshProfile: conn.sshProfile ?? null,
          rcaPath: "/home/user/.fleet/bin/rca",
        },
      ];
      return mockSshHosts;
    }
    case "remote_host_health":
      return {
        sshOk: true,
        home: "/home/dev",
        rcaPath: "/home/dev/.fleet/bin/rca",
        rcaVersion: "rca v0.2.0",
        stdioOk: true,
      };
    case "remote_browse_dir": {
      const at = ((args.path as string | null) ?? "/home/dev").replace(/\/+$/, "") || "/";
      const kids = at === "/home/dev" ? ["projects", "scratch"] : ["src", "tests"];
      return {
        path: at,
        parent: at === "/" ? null : at.slice(0, at.lastIndexOf("/")) || "/",
        entries: kids.map((n) => ({ name: n, path: `${at}/${n}`, isGitRepo: n === "projects" })),
        truncated: false,
        roots: ["/home/dev"],
      };
    }
    case "remote_create_dir": {
      const parent = ((args.path as string | null) ?? "/home/dev").replace(/\/+$/, "");
      const made = `${parent}/${args.name as string}`;
      return { path: made, parent, entries: [], truncated: false, roots: ["/home/dev"] };
    }

    case "install_rca_remote": {
      const conn = args.conn as { sshProfile?: string | null; username?: string; host?: string };
      const path = args.path as string;
      const label = (args.label as string | null) ?? undefined;
      const sshTarget = conn.sshProfile || `${conn.username ?? "user"}@${conn.host ?? "host"}`;
      mockRemoteWorkspaces = [
        ...mockRemoteWorkspaces.filter((w) => w.path !== path),
        { path, sshTarget, remoteRcaPath: "/home/user/.fleet/bin/rca", label },
      ];
      return { workspaces: mockRemoteWorkspaces };
    }
    case "check_setup_status": {
      // Harness override: seed `mock-setup-status` with a JSON object to merge
      // over the default (e.g. {"cli_installed":false}) for onboarding-branch
      // screenshots. `mock-setup-delay` (ms) delays the response to exercise
      // the diagnostics-timeout fallback.
      const override = window.localStorage.getItem("mock-setup-status");
      const result = override
        ? { ...MOCK_SETUP_STATUS, ...JSON.parse(override) }
        : MOCK_SETUP_STATUS;
      const delayMs = Number(window.localStorage.getItem("mock-setup-delay") ?? 0);
      return delayMs > 0
        ? new Promise((resolve) => setTimeout(() => resolve(result), delayMs))
        : result;
    }
    case "get_hooks_setup_plan":
      return MOCK_HOOKS_PLAN;
    case "restart_app":
      window.location.reload();
      return null;
    case "get_skill_history": {
      const jp = args.jsonlPath as string;
      const sess = currentSessions.find((s) => s.jsonlPath === jp);
      return MOCK_SKILL_HISTORY[sess?.id ?? ""] ?? [];
    }
    case "get_audit_events":
      return MOCK_AUDIT_SUMMARY;
    case "get_audit_rules":
      return MOCK_AUDIT_RULES;
    case "list_permission_grants":
      return [
        { toolName: "mcp__sharp-search__fetch", grantedAt: "2026-12-04T10:20:00Z" },
      ];
    case "list_guard_allow_rules":
      return [
        { id: "allow-1", prefix: "git push origin", sourceTag: "git_push", createdAt: "2026-10-12T09:14:00Z", approvedBy: "desktop" },
        { id: "allow-2", prefix: "pnpm publish --dry-run", sourceTag: null, createdAt: "2026-10-15T21:02:00Z", approvedBy: "mobile" },
      ];
    case "detect_ai_tools":
      return MOCK_DETECTED_TOOLS;
    case "get_log_path":
      return "/tmp/claw-fleet.log";
    case "list_ssh_profiles":
      return ["personal-server", "work-devbox", "staging-bastion"];
    case "pick_file":
      return null;
    case "install_fleet_cli":
      return "/usr/local/bin/fleet";
    case "save_skill_file":
      return "/Users/demo/.claude/skills/fleet.md";
    case "install_fleet_skill":
      return { success: true, path: "/Users/demo/.claude/skills/fleet.md" };
    // ── Daily Report ──
    case "get_daily_report": {
      const date = args.date as string;
      return MOCK_TIMELINE_REPORTS.get(date) ?? null;
    }
    case "list_daily_report_stats":
      return MOCK_HEATMAP_STATS;
    case "generate_daily_report":
      return MOCK_DAILY_REPORT;
    case "get_daily_attention":
      return MOCK_DAILY_ATTENTION;
    case "append_lesson_to_claude_md":
      return null;
    case "list_managed_lessons":
      return MOCK_MANAGED_LESSONS;
    case "remove_managed_lesson":
      return null;

    case "generate_mascot_quips":
      return {
        busy: [
          "All agents are running smoothly!",
          "Token throughput looking great today.",
        ],
        idle: [
          "Your fleet is in good shape, captain!",
          "Nice work on that last task!",
        ],
      };

    // ── Today's cumulative spend (sidebar badge) ──
    case "today_usage":
      return {
        date: localDateKey(),
        outputTokens: 1_284_500,
        costUsd: 23.87,
        agentCostUsd: 23.87,
        fleetCostUsd: 0,
        sessionCount: 37,
      };

    // ── Per-model receipt behind the sidebar badge ──
    // Multi-day ranges: fold today's lines into a synthetic daily series so
    // the analytics panel's trend chart has something to draw.
    case "usage_range_breakdown": {
      const fromMs = (args.fromMs as number) ?? 0;
      const toMs = (args.toMs as number) ?? Date.now();
      const dayMs = 86_400_000;
      const n = Math.min(90, Math.max(1, Math.round((toMs - fromMs) / dayMs)));
      // Fixed workspace shares of the spend; a workspace filter scales every
      // figure down to that workspace's share.
      const wsShares: Array<[string, string, number]> = [
        ["/Users/demo/workspace/claude-fleet", "claude-fleet", 0.58],
        ["/Users/demo/workspace/netferry", "netferry", 0.27],
        ["/Users/demo/workspace/maliang", "maliang", 0.15],
      ];
      const wsFilter = (args.workspace as string | null | undefined) ?? null;
      const wsShare = wsFilter ? (wsShares.find(([p]) => p === wsFilter)?.[2] ?? 0) : 1;
      const daily = Array.from({ length: n }, (_, i) => {
        const d = new Date(toMs - (n - 1 - i) * dayMs);
        const k = (0.35 + 0.65 * Math.abs(Math.sin(i * 1.7 + 0.4))) * wsShare;
        return {
          date: localDateKey(d),
          inputTokens: Math.round(280_600 * k),
          cacheCreationTokens: Math.round(512_000 * k),
          cacheReadTokens: Math.round(10_180_000 * k),
          outputTokens: Math.round(420_800 * k),
          costUsd: 22.5245 * k,
        };
      });
      const scale = daily.reduce((a, d) => a + d.costUsd, 0) / 22.5245;
      const today = (await handleIPC("today_usage_breakdown", {})) as {
        lines: Array<Record<string, number | string | boolean>>;
      };
      const lines = today.lines.map((l) => {
        const out: Record<string, number | string | boolean> = { ...l };
        for (const [key, v] of Object.entries(l)) {
          if (typeof v === "number" && (/Tokens$/.test(key) || key === "costUsd")) {
            out[key] = key === "costUsd" ? v * scale : Math.round(v * scale);
          }
        }
        return out;
      });
      const total = (f: keyof (typeof daily)[number]) =>
        daily.reduce((a, d) => a + (d[f] as number), 0);
      return {
        fromDate: daily[0].date,
        toDate: daily[n - 1].date,
        lines,
        daily,
        totalInputTokens: total("inputTokens"),
        totalCacheCreationTokens: total("cacheCreationTokens"),
        totalCacheReadTokens: total("cacheReadTokens"),
        totalOutputTokens: total("outputTokens"),
        totalCostUsd: total("costUsd"),
        agentCostUsd: total("costUsd"),
        fleetCostUsd: 0,
        hasCodexApproximation: false,
        workspace: wsFilter,
        // Always every workspace, unscaled by the filter (as the backend does).
        byWorkspace: wsShares.map(([path, name, share]) => {
          const f = wsShare > 0 ? share / wsShare : 0;
          return {
            workspacePath: path,
            workspaceName: name,
            inputTokens: Math.round(total("inputTokens") * f),
            cacheCreationTokens: Math.round(total("cacheCreationTokens") * f),
            cacheReadTokens: Math.round(total("cacheReadTokens") * f),
            outputTokens: Math.round(total("outputTokens") * f),
            costUsd: total("costUsd") * f,
          };
        }),
      };
    }
    case "today_usage_breakdown":
      return {
        date: localDateKey(),
        lines: [
          {
            model: "claude-opus-4-8",
            source: "claude-code",
            inputTokens: 184_200,
            // Claude Code opts into the 1-hour cache TTL, so a realistic line
            // carries its writes in the 1h bucket. costUsd is the exact sum of
            // the rows below — the receipt's reconciliation invariant.
            cacheCreationTokens: 0,
            cacheCreation1hTokens: 512_000,
            cacheReadTokens: 8_940_000,
            outputTokens: 342_500,
            inputPrice: 5.0,
            outputPrice: 25.0,
            cacheWritePrice: 6.25,
            cacheWrite1hPrice: 10.0,
            cacheReadPrice: 0.5,
            costUsd: 19.0735,
          },
          {
            model: "gpt-5.6-sol",
            source: "codex",
            inputTokens: 96_400,
            cacheCreationTokens: 0,
            cacheCreation1hTokens: 0,
            cacheReadTokens: 1_240_000,
            outputTokens: 78_300,
            inputPrice: 5.0,
            outputPrice: 30.0,
            cacheWritePrice: 6.25,
            cacheWrite1hPrice: 6.25,
            cacheReadPrice: 0.5,
            costUsd: 3.451,
          },
        ],
        totalInputTokens: 280_600,
        totalCacheCreationTokens: 512_000,
        totalCacheReadTokens: 10_180_000,
        totalOutputTokens: 420_800,
        totalCostUsd: 22.5245,
        agentCostUsd: 22.5245,
        fleetCostUsd: 0,
      };

    // ── Guard LLM analysis (feeds the "Analyzing command…" beat) ──
    case "get_guard_context":
      return "The agent just finished the migration plan review and asked to apply it. Last assistant message: \"All 3 migrations reviewed; the drop is gated behind usage_billing_v2. Requesting approval to deploy.\"";
    case "analyze_guard_command":
      return delay(1400).then(() => guardAnalysisFor((args.command as string) ?? ""));

    // ── Handoff chains ("接力" (Relay) chip + expanded panel) ──
    case "get_handoff_chain": {
      const sid = args.sessionId as string;
      const sess = currentSessions.find((s) => s.id === sid);
      const chainId = sess?.handoff?.chainId;
      return (chainId && (RELAY_CHAINS[chainId] || MOCK_HANDOFF_CHAINS[chainId])) || null;
    }

    // ── Mobile relay (Mobile 板块; demo values) ──
    // The relay URL echoes what was set and starts at the real global host, so
    // the host dropdown demos its actual states instead of always reading as
    // "custom".
    case "get_mobile_relay_config":
      return { enabled: true, relayUrl: mockRelayUrl, secret: "demo-pairing-secret" };
    case "set_mobile_relay_config": {
      const cfg = args.cfg as { relayUrl?: string } | undefined;
      if (cfg?.relayUrl) mockRelayUrl = cfg.relayUrl;
      return { enabled: true, relayUrl: mockRelayUrl, secret: "demo-pairing-secret" };
    }
    case "rotate_mobile_relay_secret":
      return { enabled: true, relayUrl: mockRelayUrl, secret: "demo-pairing-secret" };
    case "mobile_relay_status":
      return {
        enabled: true,
        connected: true,
        clients: 2,
        relayUrl: mockRelayUrl,
        secretSet: true,
        devices: [
          { clientId: "dev-iphone", label: "iPhone 15 Pro", platform: "ios", pushSubscribed: true, connectedAtMs: Date.now() - 3_600_000, lastSeenMs: Date.now() - 4_000, appCommit: "abc1234" },
          { clientId: "dev-android", label: "Pixel 9", platform: "android", pushSubscribed: true, connectedAtMs: Date.now() - 7_200_000, lastSeenMs: Date.now() - 65_000, appCommit: "0000000" },
        ],
      };
    // Desktop build commit; the iPhone above matches (fresh) and the Pixel does
    // not (stale) so the mock exercises both banner states.
    case "desktop_build_commit":
      return "abc1234";
    case "mobile_relay_pairing_url":
      return "https://relay.example.com/#k=0123456789abcdef0123456789abcdef&lang=zh";
    case "mobile_relay_qr_svg":
      return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 29 29" shape-rendering="crispEdges"><rect width="29" height="29" fill="#fff"/><path fill="#000" d="M2 2h7v7H2zM20 2h7v7h-7zM2 20h7v7H2zM4 4h3v3H4zM22 4h3v3h-4zM4 22h3v3H4zM11 2h2v2h-2zM15 2h2v3h-2zM11 6h3v2h-3zM16 6h2v2h-2zM11 10h2v3h-2zM15 11h3v2h-3zM20 11h3v2h-3zM25 11h2v3h-2zM2 11h3v2H2zM6 12h3v2H6zM11 15h2v3h-2zM14 16h3v2h-3zM19 15h2v3h-2zM23 16h2v2h-2zM26 16h1v3h-1zM11 20h3v2h-3zM16 21h2v3h-2zM20 20h3v2h-3zM24 21h3v2h-3zM11 24h2v3h-2zM14 25h3v2h-3zM20 24h2v3h-2zM23 25h3v2h-3z"/></svg>`;

    // ── Dispatch (New Session form) — spawn a fake session onto the board ──
    case "spawn_new_claude_session": {
      spawnCounter += 1;
      const ws = (args.workspacePath as string) ?? "/Users/demo/workspace/new-task";
      const name = ws.split("/").filter(Boolean).pop() ?? "new-task";
      const id = `sess-spawned-${spawnCounter}`;
      const prompt = (args.prompt as string) ?? "";
      const spawned: SessionInfo = {
        ...structuredClone(MOCK_SESSIONS[0]),
        id,
        workspacePath: ws,
        workspaceName: name,
        isSubagent: false,
        parentSessionId: null,
        agentType: null,
        agentDescription: null,
        slug: null,
        aiTitle: prompt.split("\n")[0].slice(0, 72) || "New dispatched task",
        status: "thinking",
        tokenSpeed: 6 + Math.random() * 8,
        agentTokenSpeed: 0,
        totalOutputTokens: 0,
        lastMessagePreview: "Reading the workspace and drafting a plan...",
        lastActivityMs: Date.now(),
        agentLastActivityMs: Date.now(),
        runningSubagentCount: 0,
        createdAtMs: Date.now(),
        jsonlPath: `/Users/demo/.claude/projects/${name}/${id}.jsonl`,
        incognito: args.incognito === true,
        contextPercent: 0.01,
        handoff: null,
      };
      currentSessions = [spawned, ...currentSessions];
      emit("sessions-updated", currentSessions);
      return { pid: 90000 + spawnCounter, sessionId: id };
    }

    // Window plugin
    case "plugin:window|set_theme":
    case "plugin:window|set_title":
      return null;

    // Store plugin — must match expected return types. Backed by
    // localStorage so demo-mode preferences survive reloads and test
    // harnesses can pre-seed keys (e.g. skip onboarding) before boot.
    case "plugin:store|load":
      return 1; // Resource ID (numeric)
    case "plugin:store|get": {
      const v = window.localStorage.getItem(`mock-store:${args.key as string}`);
      return [v, v !== null]; // [value, exists] tuple
    }
    case "plugin:store|set":
      window.localStorage.setItem(`mock-store:${args.key as string}`, String(args.value));
      return null;
    case "plugin:store|delete":
      window.localStorage.removeItem(`mock-store:${args.key as string}`);
      return null;
    case "plugin:store|save":
    case "plugin:store|clear":
    case "plugin:store|reset":
      return null;
    case "plugin:store|entries":
      return [];
    case "plugin:store|keys":
      return [];
    case "plugin:store|values":
      return [];
    case "plugin:store|length":
      return 0;
    case "plugin:store|has":
      return false;

    // Resource cleanup
    case "plugin:resources|close":
      return null;

    default:
      console.warn(`[mock] Unhandled invoke: ${cmd}`, args);
      return null;
  }
}

// ── Mock workspace procs ─────────────────────────────────────────────────────
//
// A scripted pty: one shell that already "ran" a couple of commands, so the terminal
// page has a real xterm with real bytes in it. Output is handed out by offset
// exactly like the backend does, which is what makes ProcTerminal's incremental
// read loop behave the same here as against a live host.

interface MockProc {
  id: string;
  workspacePath: string;
  command: string;
  status: "starting" | "running" | "exited";
  childPid: number | null;
  hostPid: number | null;
  hostStartTime: number | null;
  exitCode: number | null;
  startedMs: number;
  finishedMs: number | null;
  cols: number;
  rows: number;
}

/** ANSI-coloured prompt lines — the point is to prove the terminal renders
 *  escape sequences, not just plain text. */
const MOCK_PTY_SCRIPT =
  "\x1b[1;32m➜\x1b[0m  \x1b[1;36mclaw-fleet\x1b[0m git:(\x1b[31mmain\x1b[0m) pnpm build\r\n" +
  "\r\n> claw-fleet-desktop@0.0.0 build\r\n> tsc && vite build\r\n\r\n" +
  "\x1b[32mvite v7.3.1\x1b[0m building for production...\r\n" +
  "✓ 2418 modules transformed.\r\n" +
  "dist/index.html                   0.71 kB │ gzip:  0.40 kB\r\n" +
  "dist/assets/App-DJyZ5EeI.js     768.00 kB │ gzip: 212.84 kB\r\n" +
  "\x1b[32m✓ built in 10.45s\x1b[0m\r\n\r\n" +
  "\x1b[1;32m➜\x1b[0m  \x1b[1;36mclaw-fleet\x1b[0m git:(\x1b[31mmain\x1b[0m) ";

let mockProcSeq = 0;
const mockProcs: MockProc[] = [
  {
    id: "mock-proc-shell",
    workspacePath: "/Users/demo/workspace/claw-fleet",
    // Matches what core's default_shell_command() produces, so procLabel()
    // renders it as "shell" here just like it does against a real host.
    command: 'exec "/bin/zsh" -i',
    status: "running",
    childPid: 40311,
    hostPid: 40310,
    hostStartTime: null,
    exitCode: null,
    startedMs: Date.now() - 90_000,
    finishedMs: null,
    cols: 120,
    rows: 32,
  },
];

function listMockProcs(): MockProc[] {
  return [...mockProcs];
}

function spawnMockProc(workspacePath: string, command: string): MockProc {
  const proc: MockProc = {
    id: `mock-proc-${++mockProcSeq}`,
    workspacePath,
    command: command.trim() === "" ? 'exec "/bin/zsh" -i' : command,
    status: "running",
    childPid: 40400 + mockProcSeq,
    hostPid: 40400 + mockProcSeq,
    hostStartTime: null,
    exitCode: null,
    startedMs: Date.now(),
    finishedMs: null,
    cols: 120,
    rows: 32,
  };
  mockProcs.unshift(proc);
  return proc;
}

/** The script as UTF-8 bytes, which is what the real backend hands out.
 *
 *  Offsets are byte offsets there, and `➜` is three bytes — slicing the JS
 *  string instead would drift from the real contract. It would also crash:
 *  `btoa` throws InvalidCharacterError on any code point above 255, and
 *  ProcTerminal treats a rejected read as "proc cleared", stops polling, and
 *  leaves a permanently blank terminal with no error anywhere. */
const MOCK_PTY_BYTES = new TextEncoder().encode(MOCK_PTY_SCRIPT);

function readMockProcOutput(id: string, offset: number | null) {
  const record = mockProcs.find((p) => p.id === id) ?? mockProcs[0];
  const slice = MOCK_PTY_BYTES.subarray(Math.min(offset ?? 0, MOCK_PTY_BYTES.length));
  let bin = "";
  for (const b of slice) bin += String.fromCharCode(b);
  return {
    dataB64: btoa(bin),
    nextOffset: MOCK_PTY_BYTES.length,
    record,
  };
}

function killMockProc(id: string): null {
  const proc = mockProcs.find((p) => p.id === id);
  if (proc) {
    proc.status = "exited";
    proc.exitCode = 143;
    proc.finishedMs = Date.now();
  }
  return null;
}

function clearMockProcs(id: string | null, workspacePath: string | null): null {
  const drop = (p: MockProc) =>
    id ? p.id === id : p.status === "exited" && (!workspacePath || p.workspacePath === workspacePath);
  for (let i = mockProcs.length - 1; i >= 0; i -= 1) {
    if (drop(mockProcs[i])) mockProcs.splice(i, 1);
  }
  return null;
}

// ── Screenplay driver (for video recording pipeline) ────────────────────────

function installScreenplayDriver() {
  // Listen for session updates from Playwright recorder
  window.addEventListener("screenplay:update-session", ((e: CustomEvent) => {
    const { sessionId, updates } = e.detail as {
      sessionId: string;
      updates: Partial<SessionInfo>;
    };
    currentSessions = currentSessions.map((s) =>
      s.id === sessionId ? { ...s, ...updates } : s
    );
    emit("sessions-updated", currentSessions);
  }) as EventListener);

  // Expose API for Playwright to call directly
  (window as any).__screenplay_updateSession = (
    sessionId: string,
    updates: Partial<SessionInfo>,
  ) => {
    window.dispatchEvent(
      new CustomEvent("screenplay:update-session", {
        detail: { sessionId, updates },
      }),
    );
  };

  // Expose API to replace all sessions at once
  (window as any).__screenplay_setSessions = (sessions: SessionInfo[]) => {
    currentSessions = sessions;
    emit("sessions-updated", currentSessions);
  };

  // Expose API to get current sessions (for debugging)
  (window as any).__screenplay_getSessions = () => currentSessions;

  console.log("[mock] Screenplay driver installed");
}

// ── Relay streaming engine (promo-mock-demo) ────────────────────────────────
// Replays a hero relay session's screenplay when its detail view is opened:
// streams each assistant turn's `thinking` through `read_live_thinking`, then
// appends the completed message via a `session-tail` event — exactly the wire
// the real backend watcher drives. Only one stream runs at a time (the global
// detail store closes the previous session before opening the next).

interface RelayStream {
  sessionId: string;
  script: RawMessage[];
  playhead: number; // next screenplay index to reveal
  liveThinking: LiveThinking | null;
  originalStatus: SessionInfo["status"];
  timer: number | null;
  pendingThinking: string | null; // thinking text mid-stream, null when idle
  thinkingShown: number; // chars of pendingThinking revealed so far
}
let relayStream: RelayStream | null = null;

// Fast-forward pacing: a beat every ~380ms, thinking revealed ~90 chars/beat,
// so a ~10-message hop plays in ~15s — a believable sped-up session.
const RELAY_BEAT_MS = 380;
const RELAY_THINK_CHARS = 90;

function relayFirstThinking(msg: RawMessage): string | null {
  const c = msg.message?.content;
  if (Array.isArray(c)) {
    for (const b of c) {
      if (b && typeof b === "object" && (b as { type?: string }).type === "thinking") {
        return (b as { thinking?: string }).thinking ?? null;
      }
    }
  }
  return null;
}

function stopRelayStream(restoreStatus: boolean) {
  if (!relayStream) return;
  const s = relayStream;
  if (s.timer != null) clearInterval(s.timer);
  if (restoreStatus) {
    currentSessions = currentSessions.map((x) =>
      x.id === s.sessionId ? { ...x, status: s.originalStatus } : x,
    );
    emit("sessions-updated", currentSessions);
  }
  relayStream = null;
}

function startRelayStream(sessionId: string) {
  stopRelayStream(true);
  const script = RELAY_SCRIPTS[sessionId];
  if (!script || script.length === 0) return;
  const sess = currentSessions.find((x) => x.id === sessionId);
  const originalStatus = sess?.status ?? "idle";
  // Flip to a live status so the board card animates and reads as active while
  // the detail streams. The live-thinking poller already arms (procAlive), so
  // this is purely visual; the original status is restored when the stream ends.
  currentSessions = currentSessions.map((x) =>
    x.id === sessionId ? { ...x, status: "streaming", tokenSpeed: 74 } : x,
  );
  emit("sessions-updated", currentSessions);
  relayStream = {
    sessionId,
    script,
    playhead: 1, // index 0 (the opening prompt) is returned by get_messages_tail
    liveThinking: null,
    originalStatus,
    timer: window.setInterval(tickRelayStream, RELAY_BEAT_MS),
    pendingThinking: null,
    thinkingShown: 0,
  };
}

function tickRelayStream() {
  const s = relayStream;
  if (!s) return;

  // Streaming a thinking block token-by-token.
  if (s.pendingThinking != null) {
    s.thinkingShown = Math.min(s.pendingThinking.length, s.thinkingShown + RELAY_THINK_CHARS);
    s.liveThinking = {
      sessionId: s.sessionId,
      thinking: s.pendingThinking.slice(0, s.thinkingShown),
      streaming: true,
      updatedSecsAgo: 0,
    };
    if (s.thinkingShown >= s.pendingThinking.length) {
      // Thinking complete → land the full message, drop the live bubble.
      emit("session-tail", [s.script[s.playhead]]);
      s.playhead += 1;
      s.pendingThinking = null;
      s.thinkingShown = 0;
      s.liveThinking = null;
    }
    return;
  }

  // End of screenplay → restore status, stop.
  if (s.playhead >= s.script.length) {
    stopRelayStream(true);
    return;
  }

  const msg = s.script[s.playhead];
  const thinking = msg.type === "assistant" ? relayFirstThinking(msg) : null;
  if (thinking) {
    s.pendingThinking = thinking;
    s.thinkingShown = Math.min(thinking.length, RELAY_THINK_CHARS);
    s.liveThinking = {
      sessionId: s.sessionId,
      thinking: thinking.slice(0, s.thinkingShown),
      streaming: true,
      updatedSecsAgo: 0,
    };
  } else {
    // Tool-use turn, tool_result, or plain text: land it immediately.
    emit("session-tail", [msg]);
    s.playhead += 1;
    s.liveThinking = null;
  }
}

// ── Install ─────────────────────────────────────────────────────────────────

export function installMocks({ qaMode = false }: { qaMode?: boolean } = {}) {
  // Must call mockWindows first to set up __TAURI_INTERNALS__.metadata
  mockWindows("main");

  // `?mock&live` — data commands go to a real `fleet serve` probe instead of
  // the fixtures; everything else still answers from the mock. See liveProxy.ts.
  if (LIVE_MODE) installLiveProxy();
  else setArtifactBlobOverride((id) => FIXTURE_BLOBS[id] ?? null);

  // Install IPC handler with event mocking enabled
  mockIPC(async (cmd, args) => {
    if (qaMode && shouldDelayMockQaCommand(cmd)) {
      await delay(MOCK_QA_DELAY_MS);
    }
    if (SLOW_MS > 0 && !cmd.startsWith("plugin:")) await delay(SLOW_MS);
    const a =(args ?? {}) as Record<string, unknown>;
    if (LIVE_MODE) {
      const live = await liveInvoke(cmd, a);
      if (live.handled) return live.value;
    }
    return handleIPC(cmd, a, qaMode);
  }, {
    shouldMockEvents: true,
  });

  // Start ticking sessions every 2s. In live mode the board comes from the
  // probe poller, so the fixture ticker would fight it.
  if (!LIVE_MODE && !websiteScene) setInterval(tickSessions, 2000);

  // Install screenplay driver for video pipeline
  installScreenplayDriver();

  // Decision-panel drivers — let developers trigger guard / elicitation
  // decisions from the DevTools console to exercise the full-screen takeover.
  (window as any).__mock_guard = (overrides: Record<string, unknown> = {}) => {
    const id = `mock-guard-${Date.now()}`;
    emit("guard-request", {
      id,
      sessionId: "sess-fleet-main",
      workspaceName: "claw-fleet",
      aiTitle: "Trying to rm -rf the universe",
      toolName: "Bash",
      command: "rm -rf /",
      commandSummary: "Delete root filesystem",
      riskTags: ["destructive", "filesystem"],
      timestamp: new Date().toISOString(),
      ...overrides,
    });
    return id;
  };
  // v2 fleet__ask card: rich HTML preview + dynamic form fields + options.
  (window as any).__mock_fleet_ask = (overrides: Record<string, unknown> = {}) => {
    const id = `mock-ask-${Date.now()}`;
    if (websiteScene) overrides = {
      sessionId: "website-sub-0", workspaceName: websiteScene.projects[0], aiTitle: websiteScene.decision,
      task: {taskId: "website-0", taskTitle: websiteScene.tasks[0][0], subtaskId: "website-sub-0", subtaskTitle: websiteScene.coordinator.subtasks[0][0]},
      reviewDocs: [{kind: "file", ref: "/Users/demo/launch/creative-brief.md", title: websiteScene.reviewTitle}],
      questions: [{question: websiteScene.decision + "\n\n" + websiteScene.context, header: websiteScene.projects[0], multiSelect: false,
        options: websiteScene.options.map((label, i) => ({label, description: websiteScene!.descriptions[i]}))}],
      ...overrides,
    };
    emit("fleet-ask-request", {
      id,
      sessionId: "sess-billing-3",
      workspaceName: "billing-service",
      aiTitle: "Cutover plan ready — pick the rollout window",
      timestamp: new Date().toISOString(),
      reviewDocs: [
        { kind: "file", ref: "/Users/demo/billing-service/docs/cutover-plan.md", title: "cutover-plan.md" },
        { kind: "wiki", ref: "billing/rollback-runbook", title: "Rollback runbook" },
        { kind: "dir", ref: "/Users/demo/billing-service/out/bench", title: "Benchmark outputs" },
        { kind: "file", ref: "/Users/demo/billing-service/out/bench/latency-p99.svg", title: "p99 latency chart" },
        { kind: "url", ref: "https://status.example.com/billing", title: "Status page" },
        { kind: "artifact", ref: "20260826-173311", title: "架构评审" },
      ],
      questions: [
        {
          question: "Backfill is validated (2.1M rows, 0 drift). Review the cutover impact below, leave a note for the status page, and pick the window.",
          header: "Cutover",
          multiSelect: false,
          html: `<div style="font-family:-apple-system,Segoe UI,sans-serif;font-size:13px;color:#1f2023">
  <table style="border-collapse:collapse;width:100%">
    <tr style="text-align:left;border-bottom:2px solid #e7e4dd"><th style="padding:6px 8px">table</th><th style="padding:6px 8px">rows</th><th style="padding:6px 8px">est. lock</th></tr>
    <tr style="border-bottom:1px solid #e7e4dd"><td style="padding:6px 8px;font-family:monospace">usage_events</td><td style="padding:6px 8px">2.1M</td><td style="padding:6px 8px">~40s</td></tr>
    <tr style="border-bottom:1px solid #e7e4dd"><td style="padding:6px 8px;font-family:monospace">invoices</td><td style="padding:6px 8px">380K</td><td style="padding:6px 8px">~6s</td></tr>
    <tr><td style="padding:6px 8px;font-family:monospace">plans</td><td style="padding:6px 8px">1.2K</td><td style="padding:6px 8px">&lt;1s</td></tr>
  </table>
  <p style="margin:10px 0 0;color:#b45309">⚠ dual-write stays on for 48h — rollback is a flag flip, not a restore.</p>
</div>`,
          formFields: [
            { name: "status_note", kind: "textarea", label: "Status-page note", placeholder: "What customers will see during the window", required: false },
            { name: "bake_hours", kind: "range", label: "Dual-write bake time (hours)", min: 12, max: 72, step: 12, default: 48 },
          ],
          options: [
            { label: "Tonight 02:00 UTC", description: "Lowest traffic; on-call is already scheduled." },
            { label: "Saturday 06:00 UTC", description: "More slack, but pushes the release train by 2 days." },
          ],
        },
      ],
      ...overrides,
    });
    return id;
  };
  // Native Claude Code permission prompt routed via fleet__permission_prompt.
  // Pass overrides to exercise each tool shape, e.g.
  //   __mock_permission_prompt({ toolName: "Read", toolInput: { file_path: "/a/b/c.ts" } })
  (window as any).__mock_permission_prompt = (overrides: Record<string, unknown> = {}) => {
    const id = `mock-perm-${Date.now()}`;
    emit("permission-prompt-request", {
      id,
      sessionId: "sess-fleet-main",
      workspaceName: "claw-fleet",
      aiTitle: "Needs approval to touch the filesystem",
      timestamp: new Date().toISOString(),
      toolName: "Edit",
      toolInput: {
        file_path: "/Users/demo/workspace/claw-fleet/claw-fleet-desktop/src/gui/mod.rs",
        old_string: "let x = 1;",
        new_string: "let x = 2;",
      },
      ...overrides,
    });
    return id;
  };
  (window as any).__mock_elicitation = (overrides: Record<string, unknown> = {}) => {
    const id = `mock-elic-${Date.now()}`;
    emit("elicitation-request", {
      id,
      sessionId: "sess-fleet-main",
      workspaceName: "claw-fleet",
      aiTitle: "Which approach should I take?",
      timestamp: new Date().toISOString(),
      questions: [
        {
          question: "要走哪条路？",
          header: "路线",
          multiSelect: false,
          options: [
            { label: "快而脏", description: "耦合紧，速度快" },
            { label: "慢而干净", description: "保持边界，重构成本高" },
          ],
        },
      ],
      ...overrides,
    });
    return id;
  };

  (window as any).__mock_qa_elicitation = () => {
    const request = mockQaElicitationRequest();
    emit("elicitation-request", request);
    return request.id;
  };

  console.log("[mock] Tauri mock layer installed — running in demo mode");
  console.log("[mock] Trigger decisions via __mock_guard() / __mock_elicitation() in DevTools");
}

export function triggerMockQaScenario(): void {
  const driver = (window as unknown as { __mock_qa_elicitation?: () => string })
    .__mock_qa_elicitation;
  if (!driver) throw new Error("mock QA driver was not installed");
  driver();
}

/** Fire a promo scene through the event bus installed during this exact boot. */
export function triggerPromoScene(scene: PromoScene): void {
  if (scene === "base") return;
  if (scene === "guard") {
    const id = `promo-guard-${Date.now()}`;
    emit("guard-request", {
      id,
      sessionId: "sess-api-main",
      workspaceName: "api-server",
      aiTitle: "Wants to deploy the database migration",
      toolName: "Bash",
      command: "npx prisma migrate deploy",
      commandSummary: "Apply pending migrations to production",
      riskTags: ["database", "production"],
      timestamp: new Date().toISOString(),
    });
    return;
  }

  const driver = (window as unknown as { __mock_fleet_ask?: () => string }).__mock_fleet_ask;
  if (!driver) throw new Error("promo ask driver was not installed");
  driver();
}

/** Sub-task recovery rows for a coordinator: its first sub-task died mid-turn,
 *  the second failed on auth, the rest finished. Enough to show the rail button
 *  and every kind of row in its confirm list. */
function mockSubtaskRecovery(coordinatorId: string) {
  const coord = currentSessions.find((s) => s.id === coordinatorId);
  const taskId = coord?.taskId ?? coordinatorId;
  const kids = currentSessions.filter((s) => s.parentTaskId === taskId);
  const shapes = [
    { class: "recoverable", phase: "failed", detail: "进程在回合中途退出（网络中断后没有再起来）" },
    { class: "authFailed", phase: "failed", detail: "API Error: 403 Request not allowed" },
  ];
  return kids.map((s, i) => ({
    sessionId: s.id,
    effectiveId: s.id,
    spawnedBy: coordinatorId,
    step: i === 0 ? "P4" : undefined,
    workspace: s.workspacePath,
    source: "claude",
    ...(shapes[i] ?? { class: "done", phase: "done", detail: "最后一回合正常结束" }),
  }));
}

/** A small chart the mock serves for any image path, so an image review doc
 *  visibly renders as a picture in ?mock. */
const MOCK_CHART_SVG = `<svg xmlns="http://www.w3.org/2000/svg" width="480" height="260" viewBox="0 0 480 260">
<rect width="480" height="260" fill="#fbf8f2"/>
<text x="24" y="34" font-family="sans-serif" font-size="16" fill="#3a3530">p99 latency (ms)</text>
<g fill="#c8643b">
<rect x="40" y="150" width="40" height="80"/><rect x="110" y="120" width="40" height="110"/>
<rect x="180" y="90" width="40" height="140"/><rect x="250" y="130" width="40" height="100"/>
<rect x="320" y="70" width="40" height="160"/><rect x="390" y="110" width="40" height="120"/>
</g>
<line x1="30" y1="230" x2="450" y2="230" stroke="#8a8178"/>
</svg>`;
