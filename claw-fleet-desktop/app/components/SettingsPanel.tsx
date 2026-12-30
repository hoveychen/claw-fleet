import { invoke } from "@tauri-apps/api/core";
import { isPermissionGranted, requestPermission } from "@tauri-apps/plugin-notification";
import { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { REPORT_AUTO_POPUP_KEY, useAuditStore, useUIStore, type ViewMode } from "../store";
import { ChevronRight } from "lucide-react";
import { useNavAvailability } from "../hooks/useNavAvailability";
import { useKeepAwake } from "../hooks/useKeepAwake";
import { isRelayTunnel, isWebBuild } from "../hostEnv";
import {
  getItem,
  setItem,
  resolveFeature,
  getFeatureState,
  setFeatureState,
  resolveFeatureState,
  featureDefault,
  getModeSelection,
  setModeSelection,
  modeDefault,
  type FeatureState,
} from "../storage";
import { syncFeatureStates, type FeatureSwitches } from "../featureSync";
import { TriStateToggle } from "./TriStateToggle";
import { playChime, speakText, getVoices, CHIME_PRESETS, type ChimePreset, type TtsVoice } from "../audio";
import { AccountInfo } from "./AccountInfo";
import { EnvironmentPanel } from "./EnvironmentPanel";
import { SETTINGS_OPEN_TAB_KEY } from "../harnessErrors";
import { LanguageSwitcher } from "./LanguageSwitcher";
import { ThemeToggle } from "./ThemeToggle";
import { AgentSourceIcon } from "./SessionCard";
import { UsageTrendPanel } from "./UsageTrendPanel";
import { Skeleton, SkeletonCard, SkeletonList, SkeletonNumber, Spinner } from "./loading";
import { useDelayedFlag } from "../hooks/useDelayedFlag";
import styles from "./SettingsPanel.module.css";
import type {
  PermissionGrant,
  RemoteWorkspace,
  RemoteWorkspacesConfig,
  ResumeTriggersConfig,
} from "../types";
import { sshTargetOf, type HostHealth, type SshHost } from "../sshHosts";


type HookSetupPlan = FeatureSwitches;

interface SourceInfo {
  name: string;
  enabled: boolean;
  available: boolean;
}

interface ClaudeBinary {
  path: string;
  source: string;
  version: string | null;
}

interface LlmModel {
  id: string;
  displayName: string;
  /** Same-tier model name in the other engine (e.g. "Luna" for "Haiku"). */
  alignedDisplay?: string;
}

interface LlmProviderInfo {
  name: string;
  displayName: string;
  available: boolean;
  models: LlmModel[];
  defaultFastModel: string;
  defaultStandardModel: string;
}

interface LlmConfig {
  provider: string;
  fastModel: string;
  standardModel: string;
  dailyReportPreference?: string | null;
  /** Nightly lesson extraction; the host leaves it off until asked. */
  dailyReportLessons?: boolean;
}

type NotificationMode = "all" | "user_action" | "none";
type TtsMode = "chime_and_speech" | "chime_only" | "off";

// Everyday tabs (general / alerts / security / usage), then rows that open the
// pages filed under Settings, then the advanced tabs (environment /
// interaction / model / integration) under a collapsible "Advanced" group.
type SettingsTab = "general" | "alerts" | "security" | "environment" | "interaction" | "model" | "integration" | "usage";
const BASE_TABS: SettingsTab[] = ["general", "alerts", "security", "usage"];
const ADVANCED_TABS: SettingsTab[] = ["environment", "interaction", "model", "integration"];

const tabIcons: Record<SettingsTab, React.ReactNode> = {
  general: (
    <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
      <circle cx="8" cy="8" r="1.5" />
      <path d="M6.7 1.2l-.4 1.6a5 5 0 0 0-1.5.9L3.3 3.2 1.9 5.6l1.2 1.1a5 5 0 0 0 0 1.7l-1.2 1.1 1.4 2.4 1.5-.5a5 5 0 0 0 1.5.9l.4 1.6h2.6l.4-1.6a5 5 0 0 0 1.5-.9l1.5.5 1.4-2.4-1.2-1.1a5 5 0 0 0 0-1.7l1.2-1.1-1.4-2.4-1.5.5a5 5 0 0 0-1.5-.9L9.3 1.2z" />
    </svg>
  ),
  // Alerts = bell (formerly the Notifications icon); the unified "how Fleet
  // alerts me" tab covers system notifications + chime + speech.
  alerts: (
    <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
      <path d="M6 13a2 2 0 0 0 4 0" />
      <path d="M12 7c0-2.76-1.79-5-4-5S4 4.24 4 7c0 3-1.5 4.5-2 5h12c-.5-.5-2-2-2-5z" />
    </svg>
  ),
  // Security = shield: the command guard plus its audit trail and allow rules.
  security: (
    <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
      <path d="M8 1.5l5 2v4c0 3.2-2.1 5.6-5 7-2.9-1.4-5-3.8-5-7v-4z" />
    </svg>
  ),
  // Environment = wrench: install/upgrade/login health for the agent harnesses.
  environment: (
    <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
      <path d="M9.5 3.5a3 3 0 0 1 3.9-.7L11 5.2l1.8 1.8 2.4-2.4a3 3 0 0 1-4.1 3.7L5.5 14a1.4 1.4 0 0 1-2-2l5.7-5.7a3 3 0 0 1 .3-2.8z" />
    </svg>
  ),
  interaction: (
    <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
      <path d="M2 4a1.5 1.5 0 0 1 1.5-1.5h6A1.5 1.5 0 0 1 11 4v3a1.5 1.5 0 0 1-1.5 1.5H6L3.5 10.5V8.5A1.5 1.5 0 0 1 2 7V4z" />
      <path d="M6.5 8.5V9a1.5 1.5 0 0 0 1.5 1.5h2.5L13 12.5v-2A1.5 1.5 0 0 0 14 9V6a1.5 1.5 0 0 0-1.5-1.5H11" />
    </svg>
  ),
  // Model = a chip glyph for the LLM provider/model picker.
  model: (
    <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
      <rect x="4.5" y="4.5" width="7" height="7" rx="1" />
      <path d="M6.5 1.5v2M9.5 1.5v2M6.5 12.5v2M9.5 12.5v2M1.5 6.5h2M1.5 9.5h2M12.5 6.5h2M12.5 9.5h2" />
    </svg>
  ),
  // Integration = link (formerly Connection); covers hooks, binary, sources.
  integration: (
    <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
      <path d="M6 10l4-4" />
      <path d="M9.5 3.5l1-1a2.12 2.12 0 0 1 3 3l-1 1M6.5 12.5l-1 1a2.12 2.12 0 0 1-3-3l1-1" />
    </svg>
  ),
  usage: (
    <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
      <path d="M2 14V3" />
      <path d="M2 14h12" />
      <path d="M5 11l2.5-3L10 10l3-4" />
    </svg>
  ),
};

/** A labelled on/off row in the house style (label, dim description, slider). */
function ToggleRow({ label, desc, checked, onChange, loading, unknown }: {
  label: string;
  desc: string;
  checked: boolean;
  onChange: (checked: boolean) => void;
  /** Backend value not loaded yet: show a placeholder, not the default. */
  loading?: boolean;
  /** The read failed (e.g. denied over the relay tunnel): say so rather than
   *  drawing the placeholder default as if it were the host's value. */
  unknown?: boolean;
}) {
  return (
    <div className={styles.row}>
      <div>
        <span className={styles.row_label}>{label}</span>
        <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)", display: "block", marginTop: 2 }}>
          {desc}
        </span>
      </div>
      {loading ? (
        <ToggleSkeleton />
      ) : unknown ? (
        <UnknownValue />
      ) : (
        <label className={styles.toggle}>
          <input type="checkbox" checked={checked} onChange={(e) => onChange(e.target.checked)} />
          <span className={styles.toggle_slider} />
        </label>
      )}
    </div>
  );
}

/** Stand-in for a value the host could not be asked for. Never a default. */
export function UnknownValue() {
  const { t } = useTranslation();
  return (
    <span
      className={styles.unknown_value}
      data-testid="settings-unknown"
      title={t("settings.value_unknown_hint")}
    >
      {t("settings.value_unknown")}
    </span>
  );
}

/** Whole-tab notice for a page whose state lives only in the host app. */
function RelayTabUnavailable() {
  const { t } = useTranslation();
  return (
    <div className={styles.section}>
      <div className={styles.row} data-testid="settings-relay-tab-unavailable">
        <span className={styles.row_label} style={{ fontSize: 12, color: "var(--color-text-dim)" }}>
          {t("settings.relay_tab_unavailable")}
        </span>
      </div>
    </div>
  );
}

/** Placeholder the size of the on/off slider (36x20). */
function ToggleSkeleton() {
  return <SkeletonNumber width={36} height={20} />;
}

/** Placeholder the size of a TriStateToggle (three segments). */
function TriStateSkeleton() {
  return <SkeletonNumber width={132} height={24} />;
}

/** Pages filed under Settings rather than on the rail, listed in the menu
 *  below the everyday tabs: each row closes the overlay and opens its page. */
function MenuPageLinks({ onClose }: { onClose: () => void }) {
  const { t } = useTranslation();
  const avail = useNavAvailability();
  const open = (view: ViewMode) => {
    onClose();
    useUIStore.getState().setViewMode(view);
  };
  const rows: { key: string; label: string; dot?: boolean; onClick: () => void }[] = [
    { key: "skills", label: t("settings.page_skills", "插件与技能"), onClick: () => open("skills") },
    ...(avail.mobile
      ? [{ key: "mobile", label: t("settings.page_devices", "设备"), onClick: () => open("mobile") }]
      : []),
    {
      key: "memory",
      label: t("settings.page_global_memory", "全局记忆"),
      onClick: () => open("memory"),
    },
  ];
  return (
    <>
      {rows.map((r) => (
        <button key={r.key} type="button" className={`${styles.menu_item} ${styles.menu_link}`} onClick={r.onClick}>
          <span className={styles.menu_link_label}>
            {r.label}
            {r.dot && <span className={styles.page_link_dot} />}
          </span>
          <ChevronRight size={13} strokeWidth={1.75} className={styles.page_link_chevron} />
        </button>
      ))}
    </>
  );
}

/** Security tab: the command guard's switches, then its audit trail and the
 *  always-allow rules, which keep their full page (审计 › 记录 / 规则). */
function SecurityLinks({ onClose }: { onClose: () => void }) {
  const { t } = useTranslation();
  const unreadCritical = useAuditStore((s) => s.unreadCriticalCount);
  const open = (tab: "events" | "rules") => {
    onClose();
    const s = useUIStore.getState();
    // The allow rules sit in a collapsed footer under the rules tab; the link
    // names them, so it opens that footer too.
    s.updateMainViewState("audit", tab === "rules" ? { tab, allowRulesExpanded: true } : { tab });
    s.setViewMode("audit");
  };
  return (
    <div className={styles.section}>
      <div className={styles.section_title}>{t("settings.security_pages", "记录与规则")}</div>
      <button type="button" className={`${styles.row} ${styles.page_link}`} onClick={() => open("events")}>
        <span className={styles.row_label}>
          {t("settings.security_events", "审计记录")}
          {unreadCritical > 0 && <span className={styles.page_link_dot} />}
        </span>
        <ChevronRight size={14} strokeWidth={1.75} className={styles.page_link_chevron} />
      </button>
      <button type="button" className={`${styles.row} ${styles.page_link}`} onClick={() => open("rules")}>
        <span className={styles.row_label}>{t("settings.security_rules", "始终允许规则")}</span>
        <ChevronRight size={14} strokeWidth={1.75} className={styles.page_link_chevron} />
      </button>
    </div>
  );
}

/**
 * Tools the user answered "always allow" for on a permission-prompt card
 * (`permission_grants` in claw-fleet-core), each with a revoke button. Global:
 * one list for every session Fleet launches.
 */
function PermissionGrantsSection({ readOnly }: { readOnly: boolean }) {
  const { t, i18n } = useTranslation();
  const [grants, setGrants] = useState<PermissionGrant[] | null>(null);
  // Tool names whose `remove_permission_grant` call is in flight.
  const [removing, setRemoving] = useState<ReadonlySet<string>>(new Set());

  useEffect(() => {
    let cancelled = false;
    invoke<PermissionGrant[] | null>("list_permission_grants")
      .then((data) => {
        if (!cancelled) setGrants(data ?? []);
      })
      .catch((e) => {
        console.error("list_permission_grants failed:", e);
        if (!cancelled) setGrants([]);
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const handleRemove = async (toolName: string) => {
    if (removing.has(toolName)) return;
    setRemoving((prev) => new Set(prev).add(toolName));
    try {
      await invoke("remove_permission_grant", { toolName });
      setGrants((prev) => (prev ?? []).filter((g) => g.toolName !== toolName));
    } catch (e) {
      console.error("remove_permission_grant failed:", e);
    } finally {
      setRemoving((prev) => {
        const next = new Set(prev);
        next.delete(toolName);
        return next;
      });
    }
  };

  const formatGranted = (iso: string): string => {
    const d = new Date(iso);
    return Number.isNaN(d.getTime()) ? iso : d.toLocaleString(i18n.language);
  };

  return (
    <div className={styles.section}>
      <div className={styles.section_title}>
        {t("settings.permission_grants_title", "始终允许的工具")}
      </div>
      <div className={styles.row}>
        <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
          {t("settings.permission_grants_desc")}
        </span>
      </div>
      {grants === null ? (
        <SkeletonList rows={2} meta={false} rowHeight={32} />
      ) : grants.length === 0 ? (
        <div className={styles.row}>
          <span className={styles.row_hint}>{t("settings.permission_grants_empty")}</span>
        </div>
      ) : (
        grants.map((g) => (
          <div key={g.toolName} className={styles.row}>
            <span className={styles.row_label}>
              <code>{g.toolName}</code>
              {g.grantedAt && <div className={styles.row_hint}>{formatGranted(g.grantedAt)}</div>}
            </span>
            <button
              type="button"
              className={styles.inline_btn}
              style={{ fontSize: 12, padding: "4px 14px" }}
              disabled={readOnly || removing.has(g.toolName)}
              onClick={() => handleRemove(g.toolName)}
            >
              {removing.has(g.toolName) && <Spinner size={12} />}
              {t("settings.permission_grants_remove", "删除")}
            </button>
          </div>
        ))
      )}
    </div>
  );
}

export function SettingsPanel({ onClose }: { onClose: () => void }) {
  const { t } = useTranslation();
  const [activeTab, setActiveTab] = useState<SettingsTab>("general");
  // Opened from a relay origin: reads are tunnelled to the host, writes are
  // not (403), so the panel shows the host's values read-only instead of
  // controls that flip locally and silently fail to save.
  const relayReadOnly = isRelayTunnel();
  // Advanced group starts expanded only when an advanced tab is somehow the
  // initial tab; otherwise everyday users see just the 3 base tabs.
  const [showAdvanced, setShowAdvanced] = useState(false);

  // Esc closes the overlay. The panel used to be its own window, where the OS
  // gave the user a close affordance (⌘W / the title-bar button); as an overlay
  // it has to supply one itself, and click-outside alone is not enough.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.stopPropagation();
        onClose();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);

  // Tab deep-link (e.g. a spawn error's "open the environment panel" button):
  // the caller stashes the tab under SETTINGS_OPEN_TAB_KEY right before opening
  // the overlay, and this panel consumes it on mount. Consumed = removed, so it
  // never persists into an unrelated later open. No `storage` listener: the
  // panel now mounts fresh on every open inside the one window, and a same-window
  // write never fires that event anyway.
  useEffect(() => {
    const tab = window.localStorage.getItem(SETTINGS_OPEN_TAB_KEY);
    if (!tab) return;
    window.localStorage.removeItem(SETTINGS_OPEN_TAB_KEY);
    if (([...BASE_TABS, ...ADVANCED_TABS] as string[]).includes(tab)) {
      setActiveTab(tab as SettingsTab);
      if ((ADVANCED_TABS as string[]).includes(tab)) setShowAdvanced(true);
    }
  }, []);

  // ── App version ──────────────────────────────────────────────────────────
  // A compile-time constant of the running app, not backend data. The browser
  // build answers `"web"` (see `webTransport.ts`), which is not a version — the
  // row hides itself rather than printing it.
  const [appVersion, setAppVersion] = useState("");
  // The git commit the binary was built from, shown under the version so a bug
  // report can name the exact build. `"unknown"` (no commit source at build
  // time) and `"web"` are not commits — both leave the line off.
  const [buildCommit, setBuildCommit] = useState("");
  const [versionLoaded, setVersionLoaded] = useState(false);

  useEffect(() => {
    invoke<string>("get_app_version")
      .then((v) => setAppVersion(v === "web" ? "" : v))
      .catch(() => {})
      .finally(() => setVersionLoaded(true));
    invoke<string>("desktop_build_commit")
      .then((c) => setBuildCommit(c === "unknown" || c === "web" ? "" : c.slice(0, 7)))
      .catch(() => {});
  }, []);

  // ── Sources state ────────────────────────────────────────────────────────
  const [sources, setSources] = useState<SourceInfo[]>([]);
  const [sourcesNeedRestart, setSourcesNeedRestart] = useState(false);
  const [sourcesLoaded, setSourcesLoaded] = useState(false);
  const [sourcesFailed, setSourcesFailed] = useState(false);
  // Source whose enable switch is being written (the checkbox only moves once
  // the backend accepts it, so the row spins meanwhile).
  const [pendingSource, setPendingSource] = useState<string | null>(null);

  useEffect(() => {
    invoke<SourceInfo[]>("get_sources_config")
      .then(setSources)
      .catch(() => setSourcesFailed(true))
      .finally(() => setSourcesLoaded(true));
  }, []);

  const handleToggleSource = useCallback(async (name: string, enabled: boolean) => {
    setPendingSource(name);
    try {
      await invoke("set_source_enabled", { name, enabled });
      setSources((prev) => prev.map((s) => (s.name === name ? { ...s, enabled } : s)));
      setSourcesNeedRestart(true);
    } catch {
      // ignore
    } finally {
      setPendingSource(null);
    }
  }, []);

  // ── Claude binary picker ────────────────────────────────────────────────
  const [claudeBinaries, setClaudeBinaries] = useState<ClaudeBinary[]>([]);
  const [claudeBinaryOverride, setClaudeBinaryOverrideState] = useState<string>("");
  const [claudeBinaryNeedRestart, setClaudeBinaryNeedRestart] = useState(false);
  // The raw path picker stays collapsed unless the user already has a manual
  // override set — auto-detect covers everyone else.
  // Over the relay the disclosure button is disabled with the rest of the
  // panel, so the picker starts open to keep the value visible.
  const [showBinaryPicker, setShowBinaryPicker] = useState(relayReadOnly);
  const [binariesLoading, setBinariesLoading] = useState(true);
  const [binaryOverrideFailed, setBinaryOverrideFailed] = useState(false);

  useEffect(() => {
    invoke<ClaudeBinary[]>("list_claude_binaries")
      .then(setClaudeBinaries)
      .catch(() => {})
      .finally(() => setBinariesLoading(false));
    invoke<string | null>("get_claude_binary_override")
      .then((p) => {
        setClaudeBinaryOverrideState(p ?? "");
        if (p) setShowBinaryPicker(true);
      })
      .catch(() => setBinaryOverrideFailed(true));
  }, []);

  const handleClaudeBinaryChange = useCallback(async (value: string) => {
    setClaudeBinaryOverrideState(value);
    try {
      await invoke("set_claude_binary_override", {
        path: value === "" ? null : value,
      });
      setClaudeBinaryNeedRestart(true);
    } catch {
      // ignore
    }
  }, []);

  // ── Remote hosts (rca executors) ─────────────────────────────────────────
  //
  // One list of hosts, each carrying its capabilities, with the workspaces
  // registered on it nested underneath. Previously this was a flat list of
  // workspace paths plus two parallel registration forms — and, because both
  // forms bound the same `rwPath` / `rwLabel` state, typing into one silently
  // filled the other.
  const [sshHosts, setSshHosts] = useState<SshHost[]>([]);
  const [remoteWorkspaces, setRemoteWorkspaces] = useState<RemoteWorkspace[]>([]);
  const [rwError, setRwError] = useState("");
  // stdio-over-ssh auto-installer wizard. The ssh-target picker merges three
  // sources: ~/.ssh/config Host aliases, hosts already in the book, and a manual
  // `user@host` entry — all resolved to an SshHost for install_rca_remote.
  const [rwSshProfiles, setRwSshProfiles] = useState<string[]>([]);
  const [rwConnId, setRwConnId] = useState(""); // "saved:<id>" | "profile:<alias>" | "__manual__"
  const [rwManualTarget, setRwManualTarget] = useState(""); // user@host when __manual__
  const [rwInstalling, setRwInstalling] = useState(false);
  const [rwInstallSteps, setRwInstallSteps] = useState<string[]>([]);
  // First-load flags for the host book / workspace registry and ssh profiles,
  // so an empty list is never shown before the backend has answered.
  const [rwHostsLoaded, setRwHostsLoaded] = useState(false);
  const [rwWorkspacesLoaded, setRwWorkspacesLoaded] = useState(false);
  const [rwProfilesLoaded, setRwProfilesLoaded] = useState(false);
  // Either list could not be read (denied over the relay tunnel): "no hosts"
  // would be a claim about the host book we cannot make.
  const [rwListFailed, setRwListFailed] = useState(false);
  // Key ("host:<id>" / "ws:<path>") of a remove in flight.
  const [rwRemoving, setRwRemoving] = useState<string | null>(null);

  useEffect(() => {
    let unlisten: (() => void) | undefined;
    (async () => {
      const { listen } = await import("@tauri-apps/api/event");
      unlisten = await listen<{ step: string; done: boolean }>("rca-install-progress", (e) => {
        setRwInstallSteps((prev) => [...prev, e.payload.step]);
      });
    })();
    return () => unlisten?.();
  }, []);

  useEffect(() => {
    invoke<RemoteWorkspacesConfig>("list_remote_workspaces")
      .then((cfg) => setRemoteWorkspaces(cfg.workspaces ?? []))
      .catch(() => setRwListFailed(true))
      .finally(() => setRwWorkspacesLoaded(true));
    // The host book a session resolves a workspace's `hostId` against; it also
    // feeds the add-a-host picker below.
    invoke<SshHost[]>("list_ssh_hosts")
      .then((hosts) => setSshHosts(hosts ?? []))
      .catch(() => setRwListFailed(true))
      .finally(() => setRwHostsLoaded(true));
    invoke<string[]>("list_ssh_profiles")
      .then((profiles) => setRwSshProfiles(profiles ?? []))
      .catch(() => {})
      .finally(() => setRwProfilesLoaded(true));
  }, []);

  // Resolve the picker selection to the SshHost install_rca_remote needs.
  const resolveInstallConn = useCallback((): SshHost | null => {
    if (rwConnId.startsWith("saved:")) {
      return sshHosts.find((c) => c.id === rwConnId.slice("saved:".length)) ?? null;
    }
    if (rwConnId.startsWith("profile:")) {
      const alias = rwConnId.slice("profile:".length);
      return {
        id: rwConnId, label: alias, host: "", port: 22, username: "",
        identityFile: null, jumpHost: null, sshProfile: alias,
      };
    }
    if (rwConnId === "__manual__") {
      const t = rwManualTarget.trim();
      const at = t.indexOf("@");
      if (at <= 0 || at === t.length - 1) return null; // require user@host
      return {
        id: "manual", label: t, host: t.slice(at + 1), port: 22, username: t.slice(0, at),
        identityFile: null, jumpHost: null, sshProfile: null,
      };
    }
    return null;
  }, [rwConnId, rwManualTarget, sshHosts]);

  // Provision the picked host as an rca executor. No workspace path: setting up
  // a host and choosing a directory on it are two decisions, and fusing them
  // used to make the hardest field (an absolute path that must exist
  // identically on both machines) a prerequisite for the easy one.
  const handleInstallRca = useCallback(async () => {
    const conn = resolveInstallConn();
    if (!conn) return;
    setRwInstalling(true);
    setRwError("");
    setRwInstallSteps([]);
    try {
      setSshHosts(await invoke<SshHost[]>("install_rca_on_host", { conn }));
      setRwConnId("");
      setRwManualTarget("");
    } catch (e) {
      setRwError(String(e));
    } finally {
      setRwInstalling(false);
    }
  }, [resolveInstallConn]);

  const handleRemoveRemoteWorkspace = useCallback(async (path: string) => {
    setRwError("");
    setRwRemoving(`ws:${path}`);
    try {
      const cfg = await invoke<RemoteWorkspacesConfig>("remove_remote_workspace", { path });
      setRemoteWorkspaces(cfg.workspaces ?? []);
    } catch (e) {
      setRwError(String(e));
    } finally {
      setRwRemoving(null);
    }
  }, []);

  // Removing a host that still has workspaces would leave them resolving a
  // `hostId` that is gone — which fails loudly at spawn, but only then. Say so
  // up front instead.
  const handleRemoveHost = useCallback(async (host: SshHost) => {
    setRwError("");
    const orphans = remoteWorkspaces.filter((w) => w.hostId === host.id);
    if (orphans.length > 0) {
      setRwError(
        t("settings.remote_host_remove_blocked", {
          count: orphans.length,
          paths: orphans.map((w) => w.path).join(", "),
        }),
      );
      return;
    }
    setRwRemoving(`host:${host.id}`);
    try {
      setSshHosts(await invoke<SshHost[]>("remove_ssh_host", { id: host.id }));
    } catch (e) {
      setRwError(String(e));
    } finally {
      setRwRemoving(null);
    }
  }, [remoteWorkspaces, t]);

  const [rwUpdating, setRwUpdating] = useState<string | null>(null);
  const handleUpdateRca = useCallback(async (path: string) => {
    setRwError("");
    setRwInstallSteps([]);
    setRwUpdating(path);
    try {
      const cfg = await invoke<RemoteWorkspacesConfig>("update_rca_remote", { path });
      setRemoteWorkspaces(cfg.workspaces ?? []);
      setSshHosts(await invoke<SshHost[]>("list_ssh_hosts"));
    } catch (e) {
      setRwError(String(e));
    } finally {
      setRwUpdating(null);
    }
  }, []);

  // Whether a host is actually usable, on demand. Until this runs, a row can
  // only report what was true at install time — which is why a dead host used
  // to be discoverable only by starting a session and watching it fail.
  const [rwHealth, setRwHealth] = useState<Record<string, HostHealth | "probing">>({});
  // Keyed by an arbitrary id rather than a host, because legacy workspaces have
  // an ssh target but no host record — and they are exactly the entries most
  // likely to be dead, so they need the probe most.
  const probeHealth = useCallback(async (key: string, target: string) => {
    if (!target) return;
    setRwHealth((prev) => ({ ...prev, [key]: "probing" }));
    try {
      const health = await invoke<HostHealth>("remote_host_health", { sshTarget: target });
      setRwHealth((prev) => ({ ...prev, [key]: health }));
    } catch (e) {
      setRwHealth((prev) => ({
        ...prev,
        [key]: { sshOk: false, stdioOk: false, error: String(e) },
      }));
    }
  }, []);

  const handleTestHost = useCallback(
    (host: SshHost) => probeHealth(host.id, sshTargetOf(host)),
    [probeHealth],
  );

  // ── Hooks state ──────────────────────────────────────────────────────────
  const [hooksPlan, setHooksPlan] = useState<HookSetupPlan | null>(null);
  // The first `get_hooks_setup_plan` settled. Until then the feature tristates
  // below hold only the localStorage copy and may flip when the backend prefs
  // land, so their controls render as skeletons.
  const [prefsSettled, setPrefsSettled] = useState(false);
  // The plan read failed: the tristates hold only this browser's localStorage
  // copy, which says nothing about the host.
  const [prefsFailed, setPrefsFailed] = useState(false);
  const prefsKnown = prefsSettled && !prefsFailed;

  // ── Guard state ────────────────────────────────────────────────────────
  const [guardState, setGuardState] = useState<FeatureState>(
    () => getFeatureState("guard-enabled"),
  );
  const guardEnabled = resolveFeatureState(guardState, "guard-enabled");
  const [guardLlmState, setGuardLlmState] = useState<FeatureState>(
    () => getFeatureState("guard-llm-analysis"),
  );

  const handleToggleGuard = useCallback(async (state: FeatureState) => {
    setGuardState(state);
    setFeatureState("guard-enabled", state);
    const enabled = resolveFeatureState(state, "guard-enabled");
    try {
      if (enabled) {
        await invoke("apply_guard_hook");
      } else {
        await invoke("remove_guard_hook");
      }
      // Refresh hooks plan to reflect guard_installed state.
      invoke<HookSetupPlan>("get_hooks_setup_plan").then(setHooksPlan).catch(() => {});
    } catch (e) {
      console.error("guard hook toggle failed:", e);
    }
  }, []);

  const handleToggleGuardLlm = useCallback((state: FeatureState) => {
    setGuardLlmState(state);
    setFeatureState("guard-llm-analysis", state);
  }, []);

  // ── Elicitation state ─────────────────────────────────────────────────
  const [elicitationState, setElicitationState] = useState<FeatureState>(
    () => getFeatureState("elicitation-enabled"),
  );
  const elicitationEnabled = resolveFeatureState(elicitationState, "elicitation-enabled");

  // ── Interaction mode state (default on) ───────────────────────────────
  const [interactionModeState, setInteractionModeState] = useState<FeatureState>(
    () => getFeatureState("interaction-mode-enabled"),
  );

  // Mirror the Claude-side concept toggles onto codex's ~/.codex/AGENTS.md.
  // A single concept toggle drives BOTH carriers: after the Claude apply/remove
  // lands, this reads the resulting Claude sentinel state and reconciles the
  // matching codex blocks. Idempotent and order-independent, so it's safe to
  // call after every concept toggle and on startup.
  const reconcileCodexGuidance = useCallback(() => {
    return invoke("reconcile_codex_guidance").catch((e: unknown) =>
      console.error("reconcile codex guidance:", e),
    );
  }, []);

  const handleToggleInteractionMode = useCallback(async (state: FeatureState) => {
    setInteractionModeState(state);
    setFeatureState("interaction-mode-enabled", state);
    const enabled = resolveFeatureState(state, "interaction-mode-enabled");
    try {
      if (enabled) {
        await invoke("apply_interaction_mode");
      } else {
        await invoke("remove_interaction_mode");
      }
      await reconcileCodexGuidance();
      invoke<HookSetupPlan>("get_hooks_setup_plan").then(setHooksPlan).catch(() => {});
    } catch (e) {
      console.error("interaction mode toggle failed:", e);
    }
  }, [reconcileCodexGuidance]);

  // ── PRD discipline mode state (default on) ────────────────────────────
  const [prdModeState, setPrdModeState] = useState<FeatureState>(
    () => getFeatureState("prd-mode-enabled"),
  );

  const handleTogglePrdMode = useCallback(async (state: FeatureState) => {
    setPrdModeState(state);
    setFeatureState("prd-mode-enabled", state);
    const enabled = resolveFeatureState(state, "prd-mode-enabled");
    try {
      if (enabled) {
        await invoke("apply_prd_mode");
      } else {
        await invoke("remove_prd_mode");
      }
      await reconcileCodexGuidance();
      invoke<HookSetupPlan>("get_hooks_setup_plan").then(setHooksPlan).catch(() => {});
    } catch (e) {
      console.error("prd mode toggle failed:", e);
    }
  }, [reconcileCodexGuidance]);

  // ── Recent-sessions block state (default on) ───────────────────────────
  const [recentSessionsState, setRecentSessionsState] = useState<FeatureState>(
    () => getFeatureState("recent-sessions-enabled"),
  );

  const handleToggleRecentSessions = useCallback(async (state: FeatureState) => {
    setRecentSessionsState(state);
    setFeatureState("recent-sessions-enabled", state);
    const enabled = resolveFeatureState(state, "recent-sessions-enabled");
    try {
      if (enabled) {
        await invoke("apply_recent_sessions");
      } else {
        await invoke("remove_recent_sessions");
      }
      invoke<HookSetupPlan>("get_hooks_setup_plan").then(setHooksPlan).catch(() => {});
    } catch (e) {
      console.error("recent sessions toggle failed:", e);
    }
  }, []);

  // ── Session-notes summary state (default on) ───────────────────────────
  const [notesHintState, setNotesHintState] = useState<FeatureState>(
    () => getFeatureState("notes-hint-enabled"),
  );

  const handleToggleNotesHint = useCallback(async (state: FeatureState) => {
    setNotesHintState(state);
    setFeatureState("notes-hint-enabled", state);
    const enabled = resolveFeatureState(state, "notes-hint-enabled");
    try {
      if (enabled) {
        await invoke("apply_notes_hint");
      } else {
        await invoke("remove_notes_hint");
      }
      invoke<HookSetupPlan>("get_hooks_setup_plan").then(setHooksPlan).catch(() => {});
    } catch (e) {
      console.error("notes hint toggle failed:", e);
    }
  }, []);

  // ── Daily-report lessons injection state (default on) ──────────────────
  const [lessonsState, setLessonsState] = useState<FeatureState>(
    () => getFeatureState("lessons-enabled"),
  );

  const handleToggleLessons = useCallback(async (state: FeatureState) => {
    setLessonsState(state);
    setFeatureState("lessons-enabled", state);
    const enabled = resolveFeatureState(state, "lessons-enabled");
    try {
      if (enabled) {
        await invoke("apply_lessons");
      } else {
        await invoke("remove_lessons");
      }
      // Codex and dsh carry the lessons in AGENTS.md.
      await reconcileCodexGuidance();
      invoke<HookSetupPlan>("get_hooks_setup_plan").then(setHooksPlan).catch(() => {});
    } catch (e) {
      console.error("lessons toggle failed:", e);
    }
  }, [reconcileCodexGuidance]);

  // ── Wiki guidance state (default on) ───────────────────────────────────
  const [wikiGuidanceState, setWikiGuidanceState] = useState<FeatureState>(
    () => getFeatureState("wiki-guidance-enabled"),
  );

  const handleToggleWikiGuidance = useCallback(async (state: FeatureState) => {
    setWikiGuidanceState(state);
    setFeatureState("wiki-guidance-enabled", state);
    const enabled = resolveFeatureState(state, "wiki-guidance-enabled");
    try {
      if (enabled) {
        await invoke("apply_wiki_guidance");
      } else {
        await invoke("remove_wiki_guidance");
      }
      await reconcileCodexGuidance();
      invoke<HookSetupPlan>("get_hooks_setup_plan").then(setHooksPlan).catch(() => {});
    } catch (e) {
      console.error("wiki guidance toggle failed:", e);
    }
  }, [reconcileCodexGuidance]);

  // ── Model guidance state (default on) ──────────────────────────────────
  const [modelGuidanceState, setModelGuidanceState] = useState<FeatureState>(
    () => getFeatureState("model-guidance-enabled"),
  );

  const handleToggleModelGuidance = useCallback(async (state: FeatureState) => {
    setModelGuidanceState(state);
    setFeatureState("model-guidance-enabled", state);
    const enabled = resolveFeatureState(state, "model-guidance-enabled");
    try {
      if (enabled) {
        await invoke("apply_model_guidance");
      } else {
        await invoke("remove_model_guidance");
      }
      await reconcileCodexGuidance();
      invoke<HookSetupPlan>("get_hooks_setup_plan").then(setHooksPlan).catch(() => {});
    } catch (e) {
      console.error("model guidance toggle failed:", e);
    }
  }, [reconcileCodexGuidance]);

  // ── Session-title guidance state (default on) ──────────────────────────
  const [sessionTitleGuidanceState, setSessionTitleGuidanceState] = useState<FeatureState>(
    () => getFeatureState("session-title-guidance-enabled"),
  );

  const handleToggleSessionTitleGuidance = useCallback(async (state: FeatureState) => {
    setSessionTitleGuidanceState(state);
    setFeatureState("session-title-guidance-enabled", state);
    const enabled = resolveFeatureState(state, "session-title-guidance-enabled");
    try {
      if (enabled) {
        await invoke("apply_session_title_guidance");
      } else {
        await invoke("remove_session_title_guidance");
      }
      invoke<HookSetupPlan>("get_hooks_setup_plan").then(setHooksPlan).catch(() => {});
    } catch (e) {
      console.error("session title guidance toggle failed:", e);
    }
  }, []);

  const handleToggleElicitation = useCallback(async (state: FeatureState) => {
    setElicitationState(state);
    setFeatureState("elicitation-enabled", state);
    const enabled = resolveFeatureState(state, "elicitation-enabled");
    try {
      if (enabled) {
        await invoke("apply_elicitation_hook");
      } else {
        await invoke("remove_elicitation_hook");
        // Interaction mode depends on elicitation; disable it together — and
        // mirror the removal onto codex so its interaction block goes too. Force
        // an explicit "off" (not "default") so it can't silently follow a
        // default-on back to enabled while elicitation is gone.
        if (resolveFeature("interaction-mode-enabled")) {
          setInteractionModeState("off");
          setFeatureState("interaction-mode-enabled", "off");
          await invoke("remove_interaction_mode").catch(() => {});
          await reconcileCodexGuidance();
        }
      }
      invoke<HookSetupPlan>("get_hooks_setup_plan").then(setHooksPlan).catch(() => {});
    } catch (e) {
      console.error("elicitation hook toggle failed:", e);
    }
  }, [reconcileCodexGuidance]);

  // ── Plan approval state (default on) ──────────────────────────────────
  const [planApprovalState, setPlanApprovalState] = useState<FeatureState>(
    () => getFeatureState("plan-approval-enabled"),
  );

  const handleTogglePlanApproval = useCallback(async (state: FeatureState) => {
    setPlanApprovalState(state);
    setFeatureState("plan-approval-enabled", state);
    const enabled = resolveFeatureState(state, "plan-approval-enabled");
    try {
      if (enabled) {
        await invoke("apply_plan_approval_hook");
      } else {
        await invoke("remove_plan_approval_hook");
      }
      invoke<HookSetupPlan>("get_hooks_setup_plan").then(setHooksPlan).catch(() => {});
    } catch (e) {
      console.error("plan-approval hook toggle failed:", e);
    }
  }, []);

  // The switches live in the backend's control-plane prefs; the tristates
  // above are only this panel's copy, so realign them once the prefs load.
  useEffect(() => {
    invoke<HookSetupPlan>("get_hooks_setup_plan")
      .then((plan) => {
        setHooksPlan(plan);
        const states = syncFeatureStates(plan);
        setGuardState(states["guard-enabled"]);
        setElicitationState(states["elicitation-enabled"]);
        setPlanApprovalState(states["plan-approval-enabled"]);
        setInteractionModeState(states["interaction-mode-enabled"]);
        setPrdModeState(states["prd-mode-enabled"]);
        setWikiGuidanceState(states["wiki-guidance-enabled"]);
        setModelGuidanceState(states["model-guidance-enabled"]);
        setSessionTitleGuidanceState(states["session-title-guidance-enabled"]);
        setRecentSessionsState(states["recent-sessions-enabled"]);
        setNotesHintState(states["notes-hint-enabled"]);
        setLessonsState(states["lessons-enabled"]);
      })
      .catch(() => setPrefsFailed(true))
      .finally(() => setPrefsSettled(true));
  }, []);

  // ── Decision panel timeouts (cross-process, persists to ~/.fleet) ─────
  interface DecisionPanelConfig {
    wait_seconds: number;
    poll_ms: number;
    heartbeat_window_seconds: number;
    /** Guard holds risky commands for approval; off = audit-only. */
    guard_confirm?: boolean;
  }
  const [timeouts, setTimeouts] = useState<DecisionPanelConfig | null>(null);
  // Edit-then-commit-on-blur pattern: free typing during editing, persist
  // (and clamp via Rust) only when the input loses focus. Avoids saving
  // mid-keystroke values like "6" while the user is heading toward "600".
  const [timeoutsDraft, setTimeoutsDraft] = useState<{
    wait_seconds: string;
    poll_ms: string;
    heartbeat_window_seconds: string;
  } | null>(null);
  const [timeoutsSettled, setTimeoutsSettled] = useState(false);

  useEffect(() => {
    invoke<DecisionPanelConfig>("get_decision_panel_config")
      .then((cfg) => {
        setTimeouts(cfg);
        setTimeoutsDraft({
          wait_seconds: String(cfg.wait_seconds),
          poll_ms: String(cfg.poll_ms),
          heartbeat_window_seconds: String(cfg.heartbeat_window_seconds),
        });
      })
      .catch(() => {})
      .finally(() => setTimeoutsSettled(true));
  }, []);

  const commitTimeoutField = useCallback(
    async (field: "wait_seconds" | "poll_ms" | "heartbeat_window_seconds") => {
      if (!timeouts || !timeoutsDraft) return;
      const raw = timeoutsDraft[field];
      const parsed = parseInt(raw, 10);
      if (!Number.isFinite(parsed)) {
        // Bad input — revert to last good value.
        setTimeoutsDraft({
          wait_seconds: String(timeouts.wait_seconds),
          poll_ms: String(timeouts.poll_ms),
          heartbeat_window_seconds: String(timeouts.heartbeat_window_seconds),
        });
        return;
      }
      const next = { ...timeouts, [field]: parsed };
      try {
        // Rust clamps to valid range and returns the clamped value; sync
        // both state and draft so the UI shows what's actually on disk.
        const saved = await invoke<DecisionPanelConfig>(
          "set_decision_panel_config",
          { cfg: next },
        );
        setTimeouts(saved);
        setTimeoutsDraft({
          wait_seconds: String(saved.wait_seconds),
          poll_ms: String(saved.poll_ms),
          heartbeat_window_seconds: String(saved.heartbeat_window_seconds),
        });
      } catch (e) {
        console.error("set_decision_panel_config failed:", e);
        setTimeoutsDraft({
          wait_seconds: String(timeouts.wait_seconds),
          poll_ms: String(timeouts.poll_ms),
          heartbeat_window_seconds: String(timeouts.heartbeat_window_seconds),
        });
      }
    },
    [timeouts, timeoutsDraft],
  );

  const handleToggleGuardConfirm = useCallback(
    async (on: boolean) => {
      if (!timeouts) return;
      try {
        const saved = await invoke<DecisionPanelConfig>(
          "set_decision_panel_config",
          { cfg: { ...timeouts, guard_confirm: on } },
        );
        setTimeouts(saved);
      } catch (e) {
        console.error("set_decision_panel_config failed:", e);
      }
    },
    [timeouts],
  );

  // ── QA mode diagnostics ───────────────────────────────────────────────
  type DiagnosticCheck = {
    id: string;
    label: string;
    status: "pass" | "warn" | "fail" | "unknown";
    detail: string;
    fixAction?: "reinstall_interaction_mode" | "enable_elicitation_hook";
  };
  type TestRunResult = {
    kind: string;
    requestId?: string;
    message: string;
    claudeOutput?: string;
  };
  const TEST_WORKSPACE_MARKER = "[QA Diagnostic Test]";

  const [interactionChecks, setInteractionChecks] = useState<DiagnosticCheck[]>([]);
  const [frontendListenerCheck, setFrontendListenerCheck] = useState<{
    status: "pass" | "unknown";
    detail: string;
  }>({ status: "unknown", detail: "" });
  const [testingKind, setTestingKind] = useState<
    null | "frontend" | "e2e" | "cli" | "fleet_ask_e2e" | "fleet_ask_cli"
  >(null);
  const [lastTestResult, setLastTestResult] = useState<TestRunResult | null>(null);
  // Consumer-facing diagnostics: a single status card + one-click fix. The raw
  // per-check detail and the deep test buttons live behind this collapsed
  // expander so a normal user never meets the debug-log surface.
  const [showAdvancedDiagnostics, setShowAdvancedDiagnostics] = useState(false);
  const [fixingAll, setFixingAll] = useState(false);
  // Raw timing parameters are tucked behind this collapsed expander at the
  // bottom of the Interaction tab — most users never need them.
  // Starts open over the relay for the same reason as the binary picker.
  const [showInteractionAdvanced, setShowInteractionAdvanced] = useState(relayReadOnly);
  // `interactionChecks` starts as [] which would read as "no problems": track
  // whether a run has completed (and whether it failed) so the status card
  // shows a skeleton / error instead of a premature green "all OK".
  const [diagnosticsLoaded, setDiagnosticsLoaded] = useState(false);
  const [diagnosticsError, setDiagnosticsError] = useState(false);
  const [diagnosticsRunning, setDiagnosticsRunning] = useState(false);
  const showDiagnosticsSpinner = useDelayedFlag(diagnosticsRunning);

  const refreshInteractionDiagnostics = useCallback(async () => {
    setDiagnosticsRunning(true);
    try {
      const checks = await invoke<DiagnosticCheck[]>("get_interaction_diagnostics");
      setInteractionChecks(checks);
      setDiagnosticsError(false);
    } catch (e) {
      console.error("get_interaction_diagnostics failed:", e);
      setDiagnosticsError(true);
    } finally {
      setDiagnosticsLoaded(true);
      setDiagnosticsRunning(false);
    }
  }, []);

  useEffect(() => {
    if (activeTab !== "interaction") return;
    refreshInteractionDiagnostics();
  }, [activeTab, refreshInteractionDiagnostics]);

  // The frontend listener row can only be verified by observing one of our
  // test cards actually arrive on the elicitation-request channel — there's
  // no backend-side signal for "listener attached". Keep this mounted at all
  // times so a test triggered on one tab still records when the event hits.
  useEffect(() => {
    let unlistenFn: (() => void) | undefined;
    (async () => {
      const { listen } = await import("@tauri-apps/api/event");
      unlistenFn = await listen<{ workspaceName?: string }>(
        "elicitation-request",
        (event) => {
          if (event.payload?.workspaceName === TEST_WORKSPACE_MARKER) {
            setFrontendListenerCheck({
              status: "pass",
              detail: `Last test card received ${new Date().toLocaleTimeString()}`,
            });
          }
        },
      );
    })();
    return () => unlistenFn?.();
  }, []);

  const runDiagnosticTest = useCallback(
    async (kind: "frontend" | "e2e" | "cli" | "fleet_ask_e2e" | "fleet_ask_cli") => {
      setTestingKind(kind);
      setLastTestResult(null);
      const cmd =
        kind === "frontend"
          ? "test_decision_frontend_only"
          : kind === "e2e"
            ? "test_decision_end_to_end"
            : kind === "cli"
              ? "test_decision_via_claude_cli"
              : kind === "fleet_ask_e2e"
                ? "test_fleet_ask_end_to_end"
                : "test_fleet_ask_via_claude_cli";
      try {
        const r = await invoke<TestRunResult>(cmd);
        setLastTestResult(r);
      } catch (e: unknown) {
        setLastTestResult({
          kind,
          message: typeof e === "string" ? e : String(e),
        });
      } finally {
        setTestingKind(null);
      }
    },
    [],
  );

  const handleInteractionFix = useCallback(
    async (
      action: NonNullable<DiagnosticCheck["fixAction"]>,
    ) => {
      try {
        if (action === "reinstall_interaction_mode") {
          await invoke("apply_interaction_mode");
        } else {
          await invoke("apply_elicitation_hook");
        }
        await refreshInteractionDiagnostics();
      } catch (e) {
        console.error("fix failed:", e);
      }
    },
    [refreshInteractionDiagnostics],
  );

  // Run every distinct fix action across all currently-failing checks, then
  // re-check.
  const handleFixAll = useCallback(async () => {
    setFixingAll(true);
    try {
      const actions = Array.from(
        new Set(
          interactionChecks
            .filter((c) => c.status === "fail" || c.status === "warn")
            .map((c) => c.fixAction)
            .filter((a): a is NonNullable<DiagnosticCheck["fixAction"]> => !!a),
        ),
      );
      for (const action of actions) {
        if (action === "reinstall_interaction_mode") {
          await invoke("apply_interaction_mode");
        } else if (action === "enable_elicitation_hook") {
          await invoke("apply_elicitation_hook");
        }
      }
      await refreshInteractionDiagnostics();
    } catch (e) {
      console.error("fix-all failed:", e);
    } finally {
      setFixingAll(false);
    }
  }, [interactionChecks, refreshInteractionDiagnostics]);

  const statusIcon = (s: DiagnosticCheck["status"]) =>
    s === "pass" ? "✅" : s === "warn" ? "⚠️" : s === "fail" ? "❌" : "❓";

  // ── Notifications state (tristate: concrete mode or "default") ──────────
  const [notifSelection, setNotifSelection] = useState<NotificationMode | "default">(
    () => getModeSelection("notification-mode") as NotificationMode | "default",
  );
  const notifMode: NotificationMode =
    notifSelection === "default"
      ? (modeDefault("notification-mode") as NotificationMode)
      : notifSelection;
  const [notifPermission, setNotifPermission] = useState<boolean | null>(null);
  // Settles even when the permission query fails, so the row never sits on a
  // placeholder forever.
  const [notifPermissionChecked, setNotifPermissionChecked] = useState(false);

  useEffect(() => {
    isPermissionGranted()
      .then(setNotifPermission)
      .catch(() => {})
      .finally(() => setNotifPermissionChecked(true));
  }, []);

  const handleNotifModeChange = useCallback((sel: NotificationMode | "default") => {
    setNotifSelection(sel);
    setModeSelection("notification-mode", sel);
    const effective =
      sel === "default" ? (modeDefault("notification-mode") as NotificationMode) : sel;
    invoke("set_notification_mode", { mode: effective }).catch(() => {});
  }, []);

  const handleRequestPermission = useCallback(async () => {
    const result = await requestPermission();
    if (result === "granted") {
      setNotifPermission(true);
    } else {
      // Permission denied — open system settings
      invoke("open_notification_settings").catch(() => {});
    }
  }, []);

  // ── TTS state (tristate: concrete mode or "default") ────────────────────
  const [ttsSelection, setTtsSelection] = useState<TtsMode | "default">(
    () => getModeSelection("tts-mode") as TtsMode | "default",
  );
  const ttsMode: TtsMode =
    ttsSelection === "default" ? (modeDefault("tts-mode") as TtsMode) : ttsSelection;

  const handleTtsModeChange = useCallback((sel: TtsMode | "default") => {
    setTtsSelection(sel);
    setModeSelection("tts-mode", sel);
  }, []);

  // ── Master mute ───────────────────────────────────────────────────────
  // `tts-muted` is read by both the front-end decision-panel queue
  // (audio.ts playDecisionAlert/playAlertSound) and the Rust notification
  // TTS path (gui.rs play_tts_for_notification). It used to have no settings
  // UI at all — which is why "I turned sound off but the decision panel still
  // spoke" happened. This is the single master switch.
  const [ttsMutedState, setTtsMutedState] = useState<FeatureState>(
    () => getFeatureState("tts-muted"),
  );

  const handleTtsMutedChange = useCallback((state: FeatureState) => {
    setTtsMutedState(state);
    setFeatureState("tts-muted", state);
  }, []);

  // ── Chime preset state (tristate: concrete preset or "default") ─────────
  const [chimeSelection, setChimeSelection] = useState<ChimePreset | "default">(
    () => getModeSelection("chime-sound") as ChimePreset | "default",
  );
  const chimePreset: ChimePreset =
    chimeSelection === "default" ? (modeDefault("chime-sound") as ChimePreset) : chimeSelection;

  const handleChimeChange = useCallback((sel: ChimePreset | "default") => {
    setChimeSelection(sel);
    setModeSelection("chime-sound", sel);
    const effective =
      sel === "default" ? (modeDefault("chime-sound") as ChimePreset) : sel;
    playChime(effective);
  }, []);

  // ── TTS voice state ───────────────────────────────────────────────────
  const [ttsVoice, setTtsVoice] = useState(() => getItem("tts-voice") || "");
  const [voices, setVoices] = useState<TtsVoice[]>([]);
  const [voicesLoaded, setVoicesLoaded] = useState(false);

  useEffect(() => {
    getVoices()
      .then(setVoices)
      .catch(() => {})
      .finally(() => setVoicesLoaded(true));
  }, []);

  const handleVoiceChange = useCallback((uri: string) => {
    setTtsVoice(uri);
    setItem("tts-voice", uri);
  }, []);

  // Sync notification mode to backend on mount
  useEffect(() => {
    // Over the relay this browser's own selection must not be pushed to the
    // host (and the write is denied anyway).
    if (relayReadOnly) return;
    invoke("set_notification_mode", { mode: notifMode }).catch(() => {});
  }, []); // eslint-disable-line react-hooks/exhaustive-deps

  // ── User title state ───────────────────────────────────────────────────
  const [userTitle, setUserTitle] = useState(() => getItem("user-title") || "");

  const handleUserTitleChange = useCallback((title: string) => {
    setUserTitle(title);
    setItem("user-title", title);
    invoke("set_user_title", { title }).catch(() => {});
  }, []);

  // ── Auto update check state ────────────────────────────────────────────
  const [autoUpdateCheckState, setAutoUpdateCheckState] = useState<FeatureState>(
    () => getFeatureState("auto-update-check"),
  );

  const handleToggleAutoUpdateCheck = useCallback((state: FeatureState) => {
    setAutoUpdateCheckState(state);
    setFeatureState("auto-update-check", state);
  }, []);

  // ── Daily-report auto-popup state ──────────────────────────────────────
  const [reportAutoPopupState, setReportAutoPopupState] = useState<FeatureState>(
    () => getFeatureState(REPORT_AUTO_POPUP_KEY),
  );

  const handleToggleReportAutoPopup = useCallback((state: FeatureState) => {
    setReportAutoPopupState(state);
    setFeatureState(REPORT_AUTO_POPUP_KEY, state);
  }, []);

  const lobsterFleet = useUIStore((s) => s.lobsterFleetEnabled);
  const setLobsterFleet = useUIStore((s) => s.setLobsterFleetEnabled);
  const simplifiedMode = useUIStore((s) => s.simplifiedMode);
  const setSimplifiedMode = useUIStore((s) => s.setSimplifiedMode);

  // ── LLM provider state ──────────────────────────────────────────────────
  const [llmProviders, setLlmProviders] = useState<LlmProviderInfo[]>([]);
  const [llmConfig, setLlmConfigState] = useState<LlmConfig>(() => ({
    provider: getItem("llm-provider") || "claude",
    fastModel: getItem("llm-model-fast") || "haiku",
    standardModel: getItem("llm-model-standard") || "sonnet",
    dailyReportPreference: getItem("llm-daily-report-preference") || "claude",
  }));

  // Both the provider list and the stored config must be in before the
  // selects mean anything; until then they render as skeletons rather than the
  // localStorage guess.
  const [llmProvidersLoaded, setLlmProvidersLoaded] = useState(false);
  const [llmConfigLoaded, setLlmConfigLoaded] = useState(false);
  const [llmFailed, setLlmFailed] = useState(false);
  const llmSettled = llmProvidersLoaded && llmConfigLoaded;
  const llmLoaded = llmSettled && !llmFailed;

  useEffect(() => {
    invoke<LlmProviderInfo[]>("list_llm_providers")
      .then(setLlmProviders)
      .catch(() => setLlmFailed(true))
      .finally(() => setLlmProvidersLoaded(true));
    invoke<LlmConfig>("get_llm_config").then((cfg) => {
      setLlmConfigState(cfg);
      setItem("llm-provider", cfg.provider);
      setItem("llm-model-fast", cfg.fastModel);
      setItem("llm-model-standard", cfg.standardModel);
      setItem("llm-daily-report-preference", cfg.dailyReportPreference || cfg.provider || "claude");
    }).catch(() => setLlmFailed(true))
      .finally(() => setLlmConfigLoaded(true));
  }, []);

  const handleLlmConfigChange = useCallback((patch: Partial<LlmConfig>) => {
    setLlmConfigState((prev) => {
      const next = { ...prev, ...patch };
      // When provider changes, reset models to that provider's defaults
      if (patch.provider && patch.provider !== prev.provider) {
        const info = llmProviders.find((p) => p.name === patch.provider);
        if (info) {
          next.fastModel = info.defaultFastModel;
          next.standardModel = info.defaultStandardModel;
        }
      }
      setItem("llm-provider", next.provider);
      setItem("llm-model-fast", next.fastModel);
      setItem("llm-model-standard", next.standardModel);
      setItem("llm-daily-report-preference", next.dailyReportPreference || next.provider || "claude");
      invoke("set_llm_config", { config: next }).catch(() => {});
      return next;
    });
  }, [llmProviders]);

  const currentProviderInfo = llmProviders.find((p) => p.name === llmConfig.provider);

  // Map an LLM-engine name to its agent-source name and test whether that
  // harness is enabled AND installed here. dsh is now a third engine, so the
  // "prefer A / fall back to B" dial is meaningful whenever two of the three
  // (claude, codex, dsh) can actually run.
  const llmEngineUsable = useCallback((name: string) => {
    const sourceName = name === "claude" ? "claude-code" : name;
    return sources.some((source) => source.name === sourceName && source.enabled && source.available);
  }, [sources]);
  const dualReportProvidersEnabled =
    llmProviders.filter((p) => p.name !== "none" && p.available && llmEngineUsable(p.name)).length >= 2;

  // The cross-engine tier sibling (e.g. "Haiku / Luna") only exists between
  // claude and codex — dsh models carry no `alignedDisplay` — so it stays gated
  // on that pair rather than on the ≥2-engine report dial.
  const claudeCodexPairActive = llmEngineUsable("claude") && llmEngineUsable("codex");
  const modelOptionLabel = useCallback((m: LlmModel) => (
    claudeCodexPairActive && m.alignedDisplay
      ? `${m.displayName} / ${m.alignedDisplay}`
      : m.displayName
  ), [claudeCodexPairActive]);

  // ── Auto-resume config ──────────────────────────────────────────────────
  // Mirrors `auto_resume::AutoResumeConfig`; every field is kept so a save
  // round-trips the ones this panel does not edit (maxServerErrorRetries).
  type AutoResumeConfig = {
    enabled: boolean;
    maxWaitHours: number;
    retryServerErrors: boolean;
    maxServerErrorRetries: number;
  };
  const [autoResume, setAutoResume] = useState<AutoResumeConfig>({
    enabled: true,
    maxWaitHours: 12,
    retryServerErrors: true,
    maxServerErrorRetries: 3,
  });

  // The defaults above are placeholders for the save round-trip, not values
  // to show: the switches render as skeletons until the real config arrives.
  const [autoResumeLoaded, setAutoResumeLoaded] = useState(false);
  const [autoResumeFailed, setAutoResumeFailed] = useState(false);

  useEffect(() => {
    invoke<AutoResumeConfig>("get_auto_resume_config")
      .then(setAutoResume)
      .catch(() => setAutoResumeFailed(true))
      .finally(() => setAutoResumeLoaded(true));
  }, []);

  const handleAutoResumeChange = useCallback(
    (patch: Partial<AutoResumeConfig>) => {
      setAutoResume((prev) => {
        const next = { ...prev, ...patch };
        invoke("set_auto_resume_config", { config: next }).catch(() => {});
        return next;
      });
    },
    [],
  );

  // ── Plan reviver ────────────────────────────────────────────────────────
  const [planRevive, setPlanRevive] = useState(true);
  const [planReviveLoaded, setPlanReviveLoaded] = useState(false);
  const [planReviveFailed, setPlanReviveFailed] = useState(false);

  useEffect(() => {
    invoke<{ enabled: boolean }>("get_plan_revive_config")
      .then((c) => setPlanRevive(c.enabled))
      .catch(() => setPlanReviveFailed(true))
      .finally(() => setPlanReviveLoaded(true));
  }, []);

  const handlePlanReviveChange = useCallback((enabled: boolean) => {
    setPlanRevive(enabled);
    invoke("set_plan_revive_config", { config: { enabled } }).catch(() => {});
  }, []);

  // ── Remaining continuation switches (`resume_triggers`) ─────────────────
  const [triggers, setTriggers] = useState<ResumeTriggersConfig>({
    finishContinue: true,
    codexStallWatchdog: true,
    planGate: true,
    handoffSuccessor: true,
  });

  const [triggersLoaded, setTriggersLoaded] = useState(false);
  const [triggersFailed, setTriggersFailed] = useState(false);

  useEffect(() => {
    invoke<ResumeTriggersConfig>("get_resume_triggers_config")
      .then(setTriggers)
      .catch(() => setTriggersFailed(true))
      .finally(() => setTriggersLoaded(true));
  }, []);

  const handleTriggersChange = useCallback((patch: Partial<ResumeTriggersConfig>) => {
    setTriggers((prev) => {
      const next = { ...prev, ...patch };
      invoke("set_resume_triggers_config", { config: next }).catch(() => {});
      return next;
    });
  }, []);

  // ── Keep-awake (caffeinate -i equivalent) ───────────────────────────────
  const { enabled: keepAwake, supported: keepAwakeSupported, setKeepAwake } = useKeepAwake();

  const unreadCritical = useAuditStore((s) => s.unreadCriticalCount);
  const tabLabels: Record<SettingsTab, string> = {
    general: t("settings.tab_general"),
    alerts: t("settings.tab_alerts"),
    security: t("settings.tab_security", "安全"),
    environment: t("settings.tab_environment"),
    interaction: t("settings.tab_interaction"),
    model: t("settings.tab_model"),
    integration: t("settings.tab_integration"),
    usage: t("settings.usage"),
  };
  const renderTabButton = (key: SettingsTab) => (
    <button
      key={key}
      className={`${styles.menu_item} ${activeTab === key ? styles.menu_item_active : ""}`}
      onClick={() => setActiveTab(key)}
    >
      {tabIcons[key]}
      {tabLabels[key]}
      {/* Unread critical audit events live under Security; the dot marks the
          tab so the path to them can be followed from the menu. */}
      {key === "security" && unreadCritical > 0 && <span className={styles.page_link_dot} />}
    </button>
  );

  return (
    <div className={styles.overlay} onClick={onClose}>
      <div className={styles.panel} onClick={(e) => e.stopPropagation()}>
        {/* Header */}
        <div className={styles.header}>
          <h2 className={styles.title}>{t("settings.title")}</h2>
          <button className={styles.close_btn} onClick={onClose}>
            {t("settings.close")}
          </button>
        </div>

        <div className={styles.body}>
          {/* ── Left: menu — everyday tabs, then a collapsible Advanced group ── */}
          <nav className={styles.menu}>
            {BASE_TABS.map(renderTabButton)}
            <MenuPageLinks onClose={onClose} />

            <button
              type="button"
              className={styles.menu_group_header}
              onClick={() => setShowAdvanced((v) => !v)}
            >
              <span aria-hidden>{showAdvanced ? "▾" : "▸"}</span>
              {t("settings.group_advanced")}
            </button>
            {showAdvanced && ADVANCED_TABS.map(renderTabButton)}
          </nav>

          {/* ── Right: content ── */}
          <div className={styles.content}>
            {relayReadOnly && (
              <div className={styles.readonly_banner} data-testid="settings-relay-readonly">
                {t("settings.relay_readonly_banner")}
              </div>
            )}
            {/* Over the relay every control below is disabled natively (the
                host refuses the writes); elsewhere the fieldset is inert. */}
            <fieldset className={styles.readonly_fieldset} disabled={relayReadOnly}>
            {/* ── General ── */}
            {activeTab === "general" && (
              <div className={styles.section}>
                <div className={styles.section_title}>{t("settings.general")}</div>
                {!versionLoaded && (
                  <div className={styles.row}>
                    <span className={styles.row_label}>{t("settings.app_version")}</span>
                    <SkeletonNumber width={56} />
                  </div>
                )}
                {appVersion && (
                  <div className={styles.row}>
                    <span className={styles.row_label}>{t("settings.app_version")}</span>
                    <div style={{ textAlign: "right" }}>
                      <span
                        className={styles.row_label}
                        style={{ color: "var(--color-text-dim)", fontVariantNumeric: "tabular-nums" }}
                        data-testid="settings-app-version"
                      >
                        v{appVersion}
                      </span>
                      {buildCommit && (
                        <span
                          className={styles.row_label}
                          style={{
                            fontSize: 11,
                            color: "var(--color-text-dim)",
                            display: "block",
                            marginTop: 2,
                            fontFamily: "var(--font-mono)",
                          }}
                          data-testid="settings-build-commit"
                        >
                          {buildCommit}
                        </span>
                      )}
                    </div>
                  </div>
                )}
                <div className={styles.row}>
                  <span className={styles.row_label}>{t("settings.language")}</span>
                  <LanguageSwitcher />
                </div>
                <div className={styles.row}>
                  <div>
                    <span className={styles.row_label}>{t("settings.auto_update_check")}</span>
                    <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)", display: "block", marginTop: 2 }}>
                      {t("settings.auto_update_check_desc")}
                    </span>
                  </div>
                  {relayReadOnly ? (
                    <UnknownValue />
                  ) : (
                    <TriStateToggle
                      value={autoUpdateCheckState}
                      defaultOn={featureDefault("auto-update-check")}
                      onChange={handleToggleAutoUpdateCheck}
                    />
                  )}
                </div>

                <div className={styles.row}>
                  <div>
                    <span className={styles.row_label}>{t("settings.report_auto_popup")}</span>
                    <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)", display: "block", marginTop: 2 }}>
                      {t("settings.report_auto_popup_desc")}
                    </span>
                  </div>
                  {relayReadOnly ? (
                    <UnknownValue />
                  ) : (
                    <TriStateToggle
                      value={reportAutoPopupState}
                      defaultOn={featureDefault(REPORT_AUTO_POPUP_KEY)}
                      onChange={handleToggleReportAutoPopup}
                    />
                  )}
                </div>

                <ToggleRow
                  label={t("settings.simplified_mode")}
                  desc={t("settings.simplified_mode_desc")}
                  checked={simplifiedMode}
                  onChange={setSimplifiedMode}
                />

                <ToggleRow
                  label={t("settings.lobster_fleet")}
                  desc={t("settings.lobster_fleet_desc")}
                  checked={lobsterFleet}
                  onChange={setLobsterFleet}
                />
                {/* The lobster fleet is an easter egg: no nav entry, its only
                    door is here, under its own switch. */}
                {lobsterFleet && (
                  <button
                    type="button"
                    className={`${styles.row} ${styles.page_link}`}
                    onClick={() => {
                      onClose();
                      useUIStore.getState().setViewMode("lobsters");
                    }}
                  >
                    <span className={styles.row_label}>{t("settings.lobster_fleet_open", "打开龙虾舰队")}</span>
                    <ChevronRight size={14} strokeWidth={1.75} className={styles.page_link_chevron} />
                  </button>
                )}

                {keepAwakeSupported && (
                  <div className={styles.row}>
                    <div>
                      <span className={styles.row_label}>{t("settings.keep_awake")}</span>
                      <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)", display: "block", marginTop: 2 }}>
                        {t("settings.keep_awake_desc")}
                      </span>
                    </div>
                    <label className={styles.toggle}>
                      <input
                        type="checkbox"
                        checked={keepAwake}
                        onChange={(e) => setKeepAwake(e.target.checked)}
                      />
                      <span className={styles.toggle_slider} />
                    </label>
                  </div>
                )}

                {/* Every automatic continuation, one switch each. */}
                <div className={styles.section_title} style={{ marginTop: 18 }}>{t("settings.auto_continue")}</div>
                <ToggleRow
                  label={t("settings.auto_resume")}
                  desc={t("settings.auto_resume_desc")}
                  checked={autoResume.enabled}
                  onChange={(v) => handleAutoResumeChange({ enabled: v })}
                  loading={!autoResumeLoaded}
                  unknown={autoResumeFailed}
                />
                {autoResume.enabled && !autoResumeFailed && (
                  <div className={styles.row}>
                    <div>
                      <span className={styles.row_label}>{t("settings.auto_resume_max_wait")}</span>
                      <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)", display: "block", marginTop: 2 }}>
                        {t("settings.auto_resume_max_wait_desc")}
                      </span>
                    </div>
                    {autoResumeLoaded ? (
                      <input
                        type="number"
                        min={1}
                        max={168}
                        value={autoResume.maxWaitHours}
                        onChange={(e) => {
                          const n = parseInt(e.target.value, 10);
                          if (!isNaN(n) && n > 0) handleAutoResumeChange({ maxWaitHours: n });
                        }}
                        style={{ width: 72 }}
                      />
                    ) : (
                      <SkeletonNumber width={72} height={24} />
                    )}
                  </div>
                )}
                <ToggleRow
                  label={t("settings.retry_server_errors")}
                  desc={t("settings.retry_server_errors_desc")}
                  checked={autoResume.retryServerErrors}
                  onChange={(v) => handleAutoResumeChange({ retryServerErrors: v })}
                  loading={!autoResumeLoaded}
                  unknown={autoResumeFailed}
                />
                <ToggleRow
                  label={t("settings.plan_revive")}
                  desc={t("settings.plan_revive_desc")}
                  checked={planRevive}
                  onChange={handlePlanReviveChange}
                  loading={!planReviveLoaded}
                  unknown={planReviveFailed}
                />
                <ToggleRow
                  label={t("settings.finish_continue")}
                  desc={t("settings.finish_continue_desc")}
                  checked={triggers.finishContinue}
                  onChange={(v) => handleTriggersChange({ finishContinue: v })}
                  loading={!triggersLoaded}
                  unknown={triggersFailed}
                />
                <ToggleRow
                  label={t("settings.plan_gate")}
                  desc={t("settings.plan_gate_desc")}
                  checked={triggers.planGate}
                  onChange={(v) => handleTriggersChange({ planGate: v })}
                  loading={!triggersLoaded}
                  unknown={triggersFailed}
                />
                <ToggleRow
                  label={t("settings.handoff_successor")}
                  desc={t("settings.handoff_successor_desc")}
                  checked={triggers.handoffSuccessor}
                  onChange={(v) => handleTriggersChange({ handoffSuccessor: v })}
                  loading={!triggersLoaded}
                  unknown={triggersFailed}
                />
                <ToggleRow
                  label={t("settings.codex_stall_watchdog")}
                  desc={t("settings.codex_stall_watchdog_desc")}
                  checked={triggers.codexStallWatchdog}
                  onChange={(v) => handleTriggersChange({ codexStallWatchdog: v })}
                  loading={!triggersLoaded}
                  unknown={triggersFailed}
                />

              </div>
            )}

            {/* ── Model (advanced) — LLM provider & models ── */}
            {activeTab === "model" && (
              <div className={styles.section}>
                <div className={styles.section_title}>
                  {t("settings.llm_provider")}
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label}>{t("settings.llm_provider_select")}</span>
                  {llmLoaded ? (
                    <select
                      className={styles.select}
                      style={{ flex: "none", width: 180 }}
                      value={llmConfig.provider}
                      onChange={(e) => handleLlmConfigChange({ provider: e.target.value })}
                    >
                      {llmProviders.map((p) => (
                        <option key={p.name} value={p.name} disabled={!p.available}>
                          {p.displayName}{!p.available ? ` (${t("settings.source_not_detected")})` : ""}
                        </option>
                      ))}
                    </select>
                  ) : llmSettled ? (
                    <UnknownValue />
                  ) : (
                    <SkeletonNumber width={180} height={26} />
                  )}
                </div>
                {!llmSettled && (
                  // Fast / standard model rows, as they will land.
                  <>
                    {[t("settings.llm_fast_model"), t("settings.llm_standard_model")].map((label) => (
                      <div className={styles.row} key={label}>
                        <span className={styles.row_label}>{label}</span>
                        <SkeletonNumber width={180} height={26} />
                      </div>
                    ))}
                  </>
                )}
                {llmLoaded && llmConfig.provider !== "none" && dualReportProvidersEnabled && (
                  <div className={styles.row}>
                    <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                      {t("settings.llm_provider_routing_desc")}
                    </span>
                  </div>
                )}
                {llmLoaded && llmConfig.provider === "none" && (
                  <div className={styles.row}>
                    <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-warning, #e8a838)" }}>
                      {t("settings.llm_disabled_warning")}
                    </span>
                  </div>
                )}
                {llmLoaded && llmConfig.provider !== "none" && dualReportProvidersEnabled && (
                  <div className={styles.row}>
                    <div>
                      <span className={styles.row_label}>{t("settings.llm_daily_report_preference")}</span>
                      <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)", display: "block", marginTop: 2 }}>
                        {t("settings.llm_daily_report_preference_desc")}
                      </span>
                    </div>
                    <select className={styles.select} style={{ flex: "none", width: 180 }}
                      value={llmConfig.dailyReportPreference || llmConfig.provider || "claude"}
                      onChange={(e) => handleLlmConfigChange({ dailyReportPreference: e.target.value })}>
                      {llmProviders.filter((p) => p.name !== "none").map((p) => (
                        <option key={p.name} value={p.name} disabled={!p.available}>
                          {p.displayName}{!p.available ? ` (${t("settings.source_not_detected")})` : ""}
                        </option>
                      ))}
                    </select>
                  </div>
                )}
                {llmLoaded && llmConfig.provider !== "none" && (
                  <ToggleRow
                    label={t("settings.llm_daily_report_lessons")}
                    desc={t("settings.llm_daily_report_lessons_desc")}
                    checked={llmConfig.dailyReportLessons ?? false}
                    onChange={(checked) => handleLlmConfigChange({ dailyReportLessons: checked })}
                  />
                )}
                {llmLoaded && currentProviderInfo && currentProviderInfo.models.length > 0 && (
                  <>
                    <div className={styles.row}>
                      <div>
                        <span className={styles.row_label}>{t("settings.llm_fast_model")}</span>
                        <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)", display: "block", marginTop: 2 }}>
                          {t("settings.llm_fast_model_desc")}
                        </span>
                      </div>
                      <select
                        className={styles.select}
                        style={{ flex: "none", width: 180 }}
                        value={llmConfig.fastModel}
                        onChange={(e) => handleLlmConfigChange({ fastModel: e.target.value })}
                      >
                        {currentProviderInfo.models.map((m) => (
                          <option key={m.id} value={m.id}>{modelOptionLabel(m)}</option>
                        ))}
                      </select>
                    </div>
                    <div className={styles.row}>
                      <div>
                        <span className={styles.row_label}>{t("settings.llm_standard_model")}</span>
                        <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)", display: "block", marginTop: 2 }}>
                          {t("settings.llm_standard_model_desc")}
                        </span>
                      </div>
                      <select
                        className={styles.select}
                        style={{ flex: "none", width: 180 }}
                        value={llmConfig.standardModel}
                        onChange={(e) => handleLlmConfigChange({ standardModel: e.target.value })}
                      >
                        {currentProviderInfo.models.map((m) => (
                          <option key={m.id} value={m.id}>{modelOptionLabel(m)}</option>
                        ))}
                      </select>
                    </div>
                  </>
                )}
                {llmLoaded && llmConfig.provider !== "none" && claudeCodexPairActive && (
                  <div className={styles.row}>
                    <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                      {t("settings.llm_model_alignment_desc")}
                    </span>
                  </div>
                )}
              </div>
            )}

            {/* ── Security: guard switches + audit trail / allow rules ── */}
            {activeTab === "security" && (
              <>
              {/* ── Guard ── */}
              <div className={styles.section}>
                <div className={styles.section_title}>{t("settings.interaction_group_safety")}</div>
                <div className={styles.row}>
                  <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                    {t("settings.guard_desc")}
                  </span>
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label}>{t("settings.guard_enabled")}</span>
                  {prefsKnown ? (
                    <TriStateToggle
                      value={guardState}
                      defaultOn={featureDefault("guard-enabled")}
                      onChange={handleToggleGuard}
                    />
                  ) : prefsSettled ? (
                    <UnknownValue />
                  ) : (
                    <TriStateSkeleton />
                  )}
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label}>{t("settings.guard_llm_analysis")}</span>
                  {/* Kept in the host app's own localStorage, which the
                      tunnel cannot read: this browser's copy is not it. */}
                  {relayReadOnly ? (
                    <UnknownValue />
                  ) : (
                    <TriStateToggle
                      value={guardLlmState}
                      defaultOn={featureDefault("guard-llm-analysis")}
                      disabled={!guardEnabled}
                      onChange={handleToggleGuardLlm}
                    />
                  )}
                </div>
                {(guardEnabled || (prefsSettled && !prefsKnown)) && (
                  <ToggleRow
                    label={t("settings.guard_confirm")}
                    desc={t("settings.guard_confirm_desc")}
                    checked={timeouts?.guard_confirm ?? false}
                    onChange={handleToggleGuardConfirm}
                    loading={!timeoutsSettled}
                    unknown={!timeouts}
                  />
                )}
              </div>
              </>
            )}

            {/* ── Appearance (merged into General) ── */}
            {activeTab === "general" && (
              <div className={styles.section}>
                <div className={styles.section_title}>{t("settings.appearance")}</div>
                <div className={styles.row}>
                  <span className={styles.row_label}>{t("settings.theme")}</span>
                  <ThemeToggle />
                </div>
              </div>
            )}

            {/* ── Profile (merged into General) ── */}
            {activeTab === "general" && (
              <div className={styles.section}>
                <div className={styles.section_title}>{t("settings.profile")}</div>
                <div className={styles.row}>
                  <div>
                    <span className={styles.row_label}>{t("settings.user_title")}</span>
                    <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)", display: "block", marginTop: 2 }}>
                      {t("settings.user_title_desc")}
                    </span>
                  </div>
                  {relayReadOnly ? (
                    <UnknownValue />
                  ) : (
                    <input
                      type="text"
                      className={styles.select}
                      value={userTitle}
                      placeholder={t("settings.user_title_placeholder")}
                      onChange={(e) => handleUserTitleChange(e.target.value)}
                      style={{ width: 120, textAlign: "center" }}
                    />
                  )}
                </div>
                <div className={styles.section_title} style={{ marginTop: 18 }}>{t("account.panel_title")}</div>
                <div className={styles.account_embed}>
                  <AccountInfo embedded />
                </div>
              </div>
            )}

            {/* ── Environment (advanced): harness install/upgrade/login health ── */}
            {/* Its probe route spawns subprocesses on the host and stays off
                the relay tunnel, so there is nothing true to show here. */}
            {activeTab === "environment" && relayReadOnly && <RelayTabUnavailable />}
            {activeTab === "environment" && !relayReadOnly && (
              <div className={styles.section}>
                <EnvironmentPanel />
              </div>
            )}

            {/* ── Integration (advanced): hooks + Claude binary + sources ── */}
            {activeTab === "integration" && (
              <div className={styles.section}>
                <div className={styles.section_title}>{t("settings.hooks")}</div>
                <div className={styles.row}>
                  <span className={styles.row_label}>{t("settings.hooks_desc")}</span>
                </div>
                <div className={styles.row}>
                  {/* No plan yet → no verdict: a skeleton while loading, and
                      nothing (rather than a false "installed") if it failed. */}
                  {!hooksPlan ? (
                    !prefsSettled ? <SkeletonNumber width={120} height={12} /> : <UnknownValue />
                  ) : hooksPlan.hooksGloballyDisabled ? (
                    <span className={styles.hooks_warn}>
                      {t("onboarding.hooks_setup.disabled_warning")}
                    </span>
                  ) : (
                    <span className={styles.hooks_ok}>{t("hooks.installed")}</span>
                  )}
                </div>

                <div className={styles.section_title} style={{ marginTop: 18 }}>{t("settings.claude_binary")}</div>
                <div className={styles.row}>
                  <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                    {t("settings.claude_binary_desc")}
                  </span>
                </div>
                <div className={styles.row}>
                  <button
                    type="button"
                    onClick={() => setShowBinaryPicker((v) => !v)}
                    style={{
                      background: "none",
                      border: "none",
                      padding: 0,
                      cursor: "pointer",
                      fontSize: 12,
                      color: "var(--color-text-dim)",
                      display: "flex",
                      alignItems: "center",
                      gap: 4,
                    }}
                  >
                    <span aria-hidden>{showBinaryPicker ? "▾" : "▸"}</span>
                    {t("settings.claude_binary_advanced_toggle")}
                  </button>
                </div>
                {showBinaryPicker && (
                  <>
                    <div className={styles.row}>
                      <span className={styles.row_label}>{t("settings.claude_binary_picker")}</span>
                      {binariesLoading && (
                        <Spinner size={12} className={styles.inline_spinner} />
                      )}
                      {binaryOverrideFailed ? (
                        <UnknownValue />
                      ) : (
                      <select
                        className={styles.select}
                        value={claudeBinaryOverride}
                        onChange={(e) => handleClaudeBinaryChange(e.target.value)}
                      >
                        <option value="">{t("settings.claude_binary_auto")}</option>
                        {claudeBinaries.map((b) => (
                          <option key={b.path} value={b.path}>
                            {t(`settings.claude_binary_source.${b.source}`)}
                            {b.version ? ` ${b.version}` : ""}
                            {" — "}{b.path}
                          </option>
                        ))}
                      </select>
                      )}
                    </div>
                    {claudeBinaryOverride && !claudeBinaries.some((b) => b.path === claudeBinaryOverride) && (
                      <div className={styles.row}>
                        <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                          {t("settings.claude_binary_custom_path", { path: claudeBinaryOverride })}
                        </span>
                      </div>
                    )}
                  </>
                )}
                {claudeBinaryNeedRestart && (
                  <div className={styles.sources_restart_row}>
                    <span className={styles.sources_restart_hint}>{t("settings.sources_restart")}</span>
                    <button
                      className={styles.sources_restart_btn}
                      onClick={() => invoke("restart_app")}
                    >
                      {t("settings.sources_restart_btn")}
                    </button>
                  </div>
                )}

                <div className={styles.section_title} style={{ marginTop: 18 }}>{t("settings.sources")}</div>
                <div className={styles.row}>
                  <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                    {t("settings.sources_desc")}
                  </span>
                </div>
                {!sourcesLoaded && <SkeletonList rows={3} avatar meta={false} rowHeight={32} />}
                {sourcesFailed && (
                  <div className={styles.row}>
                    <span className={styles.row_label}>{t("settings.sources")}</span>
                    <UnknownValue />
                  </div>
                )}
                {sources.map((source) => (
                  <div className={styles.row} key={source.name}>
                    <div className={styles.source_row}>
                      <AgentSourceIcon source={source.name} />
                      <span className={styles.row_label}>
                        {t(`settings.source_name.${source.name}`)}
                      </span>
                      {!source.available && (
                        <span className={styles.source_unavailable}>
                          {t("settings.source_not_detected")}
                        </span>
                      )}
                    </div>
                    <div className={styles.toggle_with_spinner}>
                      {pendingSource === source.name && <Spinner size={12} />}
                      <label className={styles.toggle}>
                        <input
                          type="checkbox"
                          checked={source.enabled}
                          disabled={pendingSource !== null}
                          onChange={(e) => handleToggleSource(source.name, e.target.checked)}
                        />
                        <span className={styles.toggle_slider} />
                      </label>
                    </div>
                  </div>
                ))}
                {sourcesNeedRestart && (
                  <div className={styles.sources_restart_row}>
                    <span className={styles.sources_restart_hint}>{t("settings.sources_restart")}</span>
                    <button
                      className={styles.sources_restart_btn}
                      onClick={() => invoke("restart_app")}
                    >
                      {t("settings.sources_restart_btn")}
                    </button>
                  </div>
                )}

                {/* rca remote hosts. The DEV gate that used to wrap this
                    section is gone: the composer-side "pick a host, browse it,
                    register" flow it was waiting on has shipped (as of 2026-09-02,
                    docs/rca-ux-review.md 6.6). */}
                <div className={styles.section_title} style={{ marginTop: 18 }}>{t("settings.remote_hosts")}</div>
                <div className={styles.row}>
                  <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                    {t("settings.remote_hosts_desc")}
                  </span>
                </div>
                {!(rwHostsLoaded && rwWorkspacesLoaded) ? (
                  <SkeletonList rows={2} rowHeight={44} />
                ) : rwListFailed ? (
                  <div className={styles.row}>
                    <span className={styles.row_label}>{t("settings.remote_hosts")}</span>
                    <UnknownValue />
                  </div>
                ) : sshHosts.length === 0 && (
                  <div className={styles.row}>
                    <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                      {t("settings.remote_host_empty")}
                    </span>
                  </div>
                )}
                {sshHosts.map((h) => {
                  const target = sshTargetOf(h);
                  const health = rwHealth[h.id];
                  const spaces = remoteWorkspaces.filter((w) => w.hostId === h.id);
                  return (
                    <div key={h.id} style={{ borderTop: "1px solid var(--color-border)", paddingTop: 6, marginTop: 6 }}>
                      <div className={styles.row}>
                        <span className={styles.row_label} style={{ minWidth: 0 }}>
                          {h.label || target}
                          <span style={{ display: "block", fontSize: 10, color: "var(--color-text-dim)", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap", maxWidth: 360, fontFamily: "var(--font-mono, monospace)" }}>
                            {target}
                          </span>
                          <span style={{ display: "block", fontSize: 10, marginTop: 2 }}>
                            {h.rcaPath
                              ? <span style={{ color: "var(--color-text-dim)" }}>{t("settings.remote_host_cap_rca")}</span>
                              : <span style={{ color: "var(--color-text-dim)" }}>{t("settings.remote_host_cap_none")}</span>}
                            {health === "probing" && <span style={{ marginLeft: 8 }}>{t("settings.remote_host_testing")}</span>}
                            {health && health !== "probing" && (
                              <span style={{ marginLeft: 8, color: health.sshOk && health.stdioOk ? "var(--color-ok, inherit)" : "var(--color-danger, inherit)" }}>
                                {health.sshOk && health.stdioOk
                                  ? t("settings.remote_host_ready", { version: health.rcaVersion ?? "rca" })
                                  : (health.error ?? t("settings.remote_host_unreachable"))}
                              </span>
                            )}
                          </span>
                        </span>
                        <button
                          className={styles.sources_restart_btn}
                          onClick={() => handleTestHost(h)}
                          disabled={health === "probing" || !target}
                        >
                          {health === "probing" && <Spinner size={12} />}
                          {t("settings.remote_host_test")}
                        </button>
                        <button
                          className={styles.sources_restart_btn}
                          onClick={() => handleRemoveHost(h)}
                          disabled={rwRemoving !== null}
                        >
                          {rwRemoving === `host:${h.id}` && <Spinner size={12} />}
                          {t("settings.remote_ws_remove")}
                        </button>
                      </div>
                      {spaces.map((w) => (
                        <div className={styles.row} key={w.path} style={{ paddingLeft: 14 }}>
                          <span className={styles.row_label} style={{ minWidth: 0, fontSize: 11, fontFamily: "var(--font-mono, monospace)" }}>
                            {w.path}
                          </span>
                          <button
                            className={styles.sources_restart_btn}
                            onClick={() => handleUpdateRca(w.path)}
                            disabled={rwUpdating !== null}
                          >
                            {rwUpdating === w.path && <Spinner size={12} />}
                            {rwUpdating === w.path
                              ? t("settings.remote_ws_installing")
                              : t("settings.remote_ws_update_btn")}
                          </button>
                          <button
                            className={styles.sources_restart_btn}
                            onClick={() => handleRemoveRemoteWorkspace(w.path)}
                            disabled={rwRemoving !== null}
                          >
                            {rwRemoving === `ws:${w.path}` && <Spinner size={12} />}
                            {t("settings.remote_ws_remove")}
                          </button>
                        </div>
                      ))}
                    </div>
                  );
                })}

                {/* Workspaces whose entry predates the host book: they carry a
                    baked-in ssh target rather than a host id, so no row above
                    owns them. Shown so they are still removable. */}
                {remoteWorkspaces.filter((w) => !w.hostId).length > 0 && (
                  <>
                    <div className={styles.section_title} style={{ marginTop: 12 }}>
                      {t("settings.remote_ws_unattached_title")}
                    </div>
                    {remoteWorkspaces.filter((w) => !w.hostId).map((w) => (
                      <div className={styles.row} key={w.path}>
                        <span className={styles.row_label} style={{ minWidth: 0 }}>
                          <span style={{ fontFamily: "var(--font-mono, monospace)", fontSize: 11 }}>{w.path}</span>
                          <span style={{ display: "block", fontSize: 10, color: "var(--color-text-dim)" }}>
                            {w.sshTarget ?? w.pairingCode}
                          </span>
                          {(() => {
                            const h = rwHealth[`ws:${w.path}`];
                            if (!h || h === "probing") return null;
                            return (
                              <span style={{ display: "block", fontSize: 10, color: h.sshOk && h.stdioOk ? "var(--color-ok, inherit)" : "var(--color-danger, inherit)" }}>
                                {h.sshOk && h.stdioOk
                                  ? t("settings.remote_host_ready", { version: h.rcaVersion ?? "rca" })
                                  : (h.error ?? t("settings.remote_host_unreachable"))}
                              </span>
                            );
                          })()}
                        </span>
                        {w.sshTarget && (
                          <>
                            <button
                              className={styles.sources_restart_btn}
                              onClick={() => void probeHealth(`ws:${w.path}`, w.sshTarget!)}
                              disabled={rwHealth[`ws:${w.path}`] === "probing"}
                            >
                              {rwHealth[`ws:${w.path}`] === "probing" && <Spinner size={12} />}
                              {rwHealth[`ws:${w.path}`] === "probing"
                                ? t("settings.remote_host_testing")
                                : t("settings.remote_host_test")}
                            </button>
                            <button
                              className={styles.sources_restart_btn}
                              onClick={() => handleUpdateRca(w.path)}
                              disabled={rwUpdating !== null}
                            >
                              {rwUpdating === w.path && <Spinner size={12} />}
                              {rwUpdating === w.path
                                ? t("settings.remote_ws_installing")
                                : t("settings.remote_ws_update_btn")}
                            </button>
                          </>
                        )}
                        <button
                          className={styles.sources_restart_btn}
                          onClick={() => handleRemoveRemoteWorkspace(w.path)}
                          disabled={rwRemoving !== null}
                        >
                          {rwRemoving === `ws:${w.path}` && <Spinner size={12} />}
                          {t("settings.remote_ws_remove")}
                        </button>
                      </div>
                    ))}
                  </>
                )}

                {/* Adding a host installs software on it: not offered over the relay. */}
                {!relayReadOnly && (
                <>
                {/* Add a host: pick an ssh target, install rca. No workspace
                    path — that is the composer's job. */}
                <div className={styles.section_title} style={{ marginTop: 12 }}>
                  {t("settings.remote_host_add_title")}
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                    {t("settings.remote_host_add_desc")}
                  </span>
                </div>
                <div className={styles.row} style={{ flexWrap: "wrap", gap: 6 }}>
                  <select
                    className={styles.select}
                    style={{ flex: "1 1 180px" }}
                    value={rwConnId}
                    onChange={(e) => setRwConnId(e.target.value)}
                  >
                    <option value="">{t("settings.remote_ws_pick_conn")}</option>
                    {rwSshProfiles.length > 0 && (
                      <optgroup label={t("settings.remote_ws_src_ssh_config")}>
                        {rwSshProfiles.map((alias) => (
                          <option key={`profile:${alias}`} value={`profile:${alias}`}>{alias}</option>
                        ))}
                      </optgroup>
                    )}
                    {sshHosts.length > 0 && (
                      <optgroup label={t("settings.remote_ws_src_saved")}>
                        {sshHosts.map((c) => (
                          <option key={`saved:${c.id}`} value={`saved:${c.id}`}>
                            {c.label || c.sshProfile || `${c.username}@${c.host}`}
                          </option>
                        ))}
                      </optgroup>
                    )}
                    <option value="__manual__">{t("settings.remote_ws_src_manual")}</option>
                  </select>
                  {/* Saved hosts / ssh profiles still loading into the picker. */}
                  {!(rwHostsLoaded && rwProfilesLoaded) && (
                    <Spinner size={12} className={styles.inline_spinner} />
                  )}
                  {rwConnId === "__manual__" && (
                    <input
                      className={styles.select}
                      style={{ flex: "1 1 160px" }}
                      value={rwManualTarget}
                      onChange={(e) => setRwManualTarget(e.target.value)}
                      placeholder="user@host"
                      spellCheck={false}
                    />
                  )}
                  <button
                    className={styles.sources_restart_btn}
                    onClick={handleInstallRca}
                    disabled={rwInstalling || !resolveInstallConn()}
                  >
                    {rwInstalling && <Spinner size={12} />}
                    {rwInstalling
                      ? t("settings.remote_ws_installing")
                      : t("settings.remote_host_install_btn")}
                  </button>
                </div>
                {rwHostsLoaded && rwProfilesLoaded && sshHosts.length === 0 && rwSshProfiles.length === 0 && (
                  <div className={styles.row}>
                    <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                      {t("settings.remote_ws_no_conns")}
                    </span>
                  </div>
                )}
                {rwInstallSteps.length > 0 && (
                  <div className={styles.row} style={{ flexDirection: "column", alignItems: "flex-start", gap: 2 }}>
                    {rwInstallSteps.map((s, i) => (
                      <span
                        key={i}
                        style={{ fontSize: 11, color: "var(--color-text-dim)", fontFamily: "var(--font-mono, monospace)" }}
                      >
                        {i === rwInstallSteps.length - 1 && rwInstalling ? "▸ " : "✓ "}
                        {s}
                      </span>
                    ))}
                  </div>
                )}
                </>
                )}
                {rwError && (
                  <p className={styles.hooks_error}>{rwError}</p>
                )}
              </div>
            )}

            {/* ── Interaction ── */}
            {activeTab === "interaction" && (
              <>
              {/* ── Group: how decisions reach you ── */}
              <div className={styles.section}>
                <div className={styles.section_title}>{t("settings.interaction_group_decision")}</div>

                <div className={styles.section_title} style={{ marginTop: 18 }}>{t("settings.elicitation")}</div>
                <div className={styles.row}>
                  <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                    {t("settings.elicitation_desc")}
                  </span>
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label}>{t("settings.elicitation_enabled")}</span>
                  {prefsKnown ? (
                    <TriStateToggle
                      value={elicitationState}
                      defaultOn={featureDefault("elicitation-enabled")}
                      onChange={handleToggleElicitation}
                    />
                  ) : prefsSettled ? (
                    <UnknownValue />
                  ) : (
                    <TriStateSkeleton />
                  )}
                </div>

                <div className={styles.section_title} style={{ marginTop: 18 }}>{t("settings.plan_approval")}</div>
                <div className={styles.row}>
                  <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                    {t("settings.plan_approval_desc")}
                  </span>
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label}>{t("settings.plan_approval_enabled")}</span>
                  {prefsKnown ? (
                    <TriStateToggle
                      value={planApprovalState}
                      defaultOn={featureDefault("plan-approval-enabled")}
                      onChange={handleTogglePlanApproval}
                    />
                  ) : prefsSettled ? (
                    <UnknownValue />
                  ) : (
                    <TriStateSkeleton />
                  )}
                </div>

                <div className={styles.section_title} style={{ marginTop: 18 }}>{t("settings.interaction_mode")}</div>
                <div className={styles.row}>
                  <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                    {t("settings.interaction_mode_desc")}
                  </span>
                </div>
                <div className={styles.row}>
                  <div>
                    <span className={styles.row_label}>{t("settings.interaction_mode_enabled")}</span>
                    {prefsKnown && !elicitationEnabled && (
                      <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)", display: "block", marginTop: 2 }}>
                        {t("settings.interaction_mode_requires_elicitation")}
                      </span>
                    )}
                  </div>
                  {prefsKnown ? (
                    <TriStateToggle
                      value={interactionModeState}
                      defaultOn={featureDefault("interaction-mode-enabled")}
                      disabled={!elicitationEnabled}
                      onChange={handleToggleInteractionMode}
                    />
                  ) : prefsSettled ? (
                    <UnknownValue />
                  ) : (
                    <TriStateSkeleton />
                  )}
                </div>
              </div>

              {/* ── Diagnostics ── */}
              <div className={styles.section}>
                <div className={styles.section_title}>
                  {t("settings.interaction_diagnostics")}
                </div>
                <div className={styles.row}>
                  <span
                    className={styles.row_label}
                    style={{ fontSize: 11, color: "var(--color-text-dim)" }}
                  >
                    {t("settings.interaction_diagnostics_desc")}
                  </span>
                </div>

                {!diagnosticsLoaded ? (
                  // Sized like the status card so it does not jump on landing.
                  <SkeletonCard height={98} />
                ) : diagnosticsError && interactionChecks.length === 0 ? (
                  <div className={styles.row}>
                    <span className={styles.hooks_error} style={{ margin: 0 }}>
                      {t("settings.interaction_diagnostics_load_failed", "诊断检查失败")}
                    </span>
                    <button
                      type="button"
                      onClick={refreshInteractionDiagnostics}
                      disabled={diagnosticsRunning}
                      className={styles.inline_btn}
                      style={{ fontSize: 12, padding: "4px 14px" }}
                    >
                      {showDiagnosticsSpinner && <Spinner size={12} />}
                      {t("settings.interaction_diagnostics_refresh")}
                    </button>
                  </div>
                ) : (() => {
                  const problems = interactionChecks.filter(
                    (c) => c.status === "fail" || c.status === "warn",
                  );
                  const fixable = problems.filter((c) => c.fixAction);
                  const ok = problems.length === 0;
                  return (
                    <div
                      className={styles.row}
                      style={{
                        flexDirection: "column",
                        alignItems: "stretch",
                        gap: 10,
                        padding: "14px 16px",
                        borderRadius: 10,
                        border: `1px solid ${ok ? "var(--color-success-border, rgba(52,199,89,0.35))" : "var(--color-warning-border, rgba(255,159,10,0.4))"}`,
                        background: ok
                          ? "var(--color-success-bg, rgba(52,199,89,0.08))"
                          : "var(--color-warning-bg, rgba(255,159,10,0.08))",
                      }}
                    >
                      <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
                        <span style={{ fontSize: 22 }} aria-hidden>
                          {ok ? "✅" : "⚠️"}
                        </span>
                        <div style={{ display: "flex", flexDirection: "column", gap: 2 }}>
                          <span style={{ fontSize: 14, fontWeight: 600, color: "var(--color-text)" }}>
                            {ok
                              ? t("settings.interaction_diagnostics_status_ok_title")
                              : t("settings.interaction_diagnostics_status_problem_title", {
                                  count: problems.length,
                                })}
                          </span>
                          <span style={{ fontSize: 12, color: "var(--color-text-dim)" }}>
                            {ok
                              ? t("settings.interaction_diagnostics_status_ok_desc")
                              : t("settings.interaction_diagnostics_status_problem_desc")}
                          </span>
                        </div>
                      </div>

                      {!ok && (
                        <ul
                          style={{
                            margin: 0,
                            paddingLeft: 44,
                            display: "flex",
                            flexDirection: "column",
                            gap: 4,
                          }}
                        >
                          {problems.map((c) => (
                            <li key={c.id} style={{ fontSize: 12, color: "var(--color-text)" }}>
                              {t(`settings.interaction_diagnostics_problem_${c.id}`, {
                                defaultValue: c.label,
                              })}
                              {!c.fixAction && (
                                <span style={{ fontSize: 11, color: "var(--color-text-dim)", marginLeft: 6 }}>
                                  {t("settings.interaction_diagnostics_problem_manual")}
                                </span>
                              )}
                            </li>
                          ))}
                        </ul>
                      )}

                      <div style={{ display: "flex", gap: 8, marginLeft: 32 }}>
                        {!ok && fixable.length > 0 && (
                          <button
                            type="button"
                            onClick={handleFixAll}
                            disabled={fixingAll}
                            className={`${styles.hooks_install_btn} ${styles.inline_btn}`}
                            style={{ fontSize: 12, padding: "4px 14px" }}
                          >
                            {fixingAll && <Spinner size={12} />}
                            {fixingAll
                              ? t("settings.interaction_diagnostics_fixing")
                              : t("settings.interaction_diagnostics_fix_all")}
                          </button>
                        )}
                        <button
                          type="button"
                          onClick={refreshInteractionDiagnostics}
                          disabled={fixingAll || diagnosticsRunning}
                          className={styles.inline_btn}
                          style={{ fontSize: 12, padding: "4px 14px" }}
                        >
                          {showDiagnosticsSpinner && <Spinner size={12} />}
                          {t("settings.interaction_diagnostics_refresh")}
                        </button>
                      </div>
                    </div>
                  );
                })()}

                <div className={styles.row} style={{ marginTop: 4 }}>
                  <button
                    type="button"
                    onClick={() => setShowAdvancedDiagnostics((v) => !v)}
                    style={{
                      background: "none",
                      border: "none",
                      padding: 0,
                      cursor: "pointer",
                      fontSize: 12,
                      color: "var(--color-text-dim)",
                      display: "flex",
                      alignItems: "center",
                      gap: 4,
                    }}
                  >
                    <span aria-hidden>{showAdvancedDiagnostics ? "▾" : "▸"}</span>
                    {t("settings.interaction_diagnostics_advanced")}
                  </button>
                </div>

                {showAdvancedDiagnostics && (
                <>
                {[
                  ...interactionChecks,
                  {
                    id: "frontend_listener",
                    label: "Frontend listener",
                    status: frontendListenerCheck.status,
                    detail:
                      frontendListenerCheck.status === "pass"
                        ? frontendListenerCheck.detail
                        : t("settings.interaction_diagnostics_frontend_unknown"),
                  } as DiagnosticCheck,
                ].map((c) => (
                  <div key={c.id} className={styles.row} style={{ alignItems: "flex-start" }}>
                    <div style={{ flex: 1, minWidth: 0 }}>
                      <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
                        <span aria-hidden>{statusIcon(c.status)}</span>
                        <span className={styles.row_label}>
                          {t(
                            `settings.interaction_diagnostics_check_${c.id}`,
                            { defaultValue: c.label },
                          )}
                        </span>
                      </div>
                      <div
                        style={{
                          fontSize: 11,
                          color: "var(--color-text-dim)",
                          marginTop: 2,
                          marginLeft: 22,
                          wordBreak: "break-word",
                        }}
                      >
                        {c.detail}
                      </div>
                    </div>
                    {c.fixAction && (
                      <button
                        type="button"
                        onClick={() => handleInteractionFix(c.fixAction!)}
                        style={{ fontSize: 12, padding: "2px 10px", whiteSpace: "nowrap" }}
                      >
                        {t("settings.interaction_diagnostics_fix")}
                      </button>
                    )}
                  </div>
                ))}

                <div
                  className={styles.row}
                  style={{ flexDirection: "column", alignItems: "stretch", gap: 8 }}
                >
                  {[
                    { kind: "frontend" as const, label: "interaction_diagnostics_test_frontend", hint: "interaction_diagnostics_test_frontend_hint" },
                    { kind: "e2e" as const, label: "interaction_diagnostics_test_e2e", hint: "interaction_diagnostics_test_e2e_hint" },
                    { kind: "cli" as const, label: "interaction_diagnostics_test_claude_cli", hint: "interaction_diagnostics_test_claude_cli_hint" },
                    { kind: "fleet_ask_e2e" as const, label: "interaction_diagnostics_test_fleet_ask_e2e", hint: "interaction_diagnostics_test_fleet_ask_e2e_hint" },
                    { kind: "fleet_ask_cli" as const, label: "interaction_diagnostics_test_fleet_ask_cli", hint: "interaction_diagnostics_test_fleet_ask_cli_hint" },
                  ].map((b) => (
                    <div key={b.kind} style={{ display: "flex", alignItems: "flex-start", gap: 8 }}>
                      <button
                        type="button"
                        onClick={() => runDiagnosticTest(b.kind)}
                        disabled={testingKind !== null}
                        className={styles.inline_btn}
                        style={{ minWidth: 180, padding: "4px 10px", fontSize: 12 }}
                      >
                        {testingKind === b.kind && <Spinner size={12} />}
                        {testingKind === b.kind
                          ? t("settings.interaction_diagnostics_test_running")
                          : t(`settings.${b.label}`)}
                      </button>
                      <span
                        style={{ fontSize: 11, color: "var(--color-text-dim)", flex: 1 }}
                      >
                        {t(`settings.${b.hint}`)}
                      </span>
                    </div>
                  ))}
                </div>

                {lastTestResult && (
                  <div
                    className={styles.row}
                    style={{ flexDirection: "column", alignItems: "stretch", gap: 4 }}
                  >
                    <div style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                      <b>{t("settings.interaction_diagnostics_last_test")}:</b>{" "}
                      {lastTestResult.message}
                    </div>
                    {lastTestResult.claudeOutput && (
                      <pre
                        style={{
                          margin: 0,
                          padding: 8,
                          maxHeight: 200,
                          overflow: "auto",
                          fontSize: 10,
                          background: "var(--color-bg-elevated, rgba(0,0,0,0.04))",
                          borderRadius: 4,
                          whiteSpace: "pre-wrap",
                          wordBreak: "break-word",
                        }}
                      >
                        {lastTestResult.claudeOutput}
                      </pre>
                    )}
                  </div>
                )}
                </>
                )}

              </div>

              {/* ── Group: work discipline ── */}
              <div className={styles.section}>
                <div className={styles.section_title}>{t("settings.interaction_group_discipline")}</div>
                <div className={styles.row}>
                  <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                    {t("settings.prd_mode_desc")}
                  </span>
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label}>{t("settings.prd_mode_enabled")}</span>
                  {prefsKnown ? (
                    <TriStateToggle
                      value={prdModeState}
                      defaultOn={featureDefault("prd-mode-enabled")}
                      onChange={handleTogglePrdMode}
                    />
                  ) : prefsSettled ? (
                    <UnknownValue />
                  ) : (
                    <TriStateSkeleton />
                  )}
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                    {t("settings.recent_sessions_desc")}
                  </span>
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label}>{t("settings.recent_sessions_enabled")}</span>
                  {prefsKnown ? (
                    <TriStateToggle
                      value={recentSessionsState}
                      defaultOn={featureDefault("recent-sessions-enabled")}
                      onChange={handleToggleRecentSessions}
                    />
                  ) : prefsSettled ? (
                    <UnknownValue />
                  ) : (
                    <TriStateSkeleton />
                  )}
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                    {t("settings.notes_hint_desc")}
                  </span>
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label}>{t("settings.notes_hint_enabled")}</span>
                  {prefsKnown ? (
                    <TriStateToggle
                      value={notesHintState}
                      defaultOn={featureDefault("notes-hint-enabled")}
                      onChange={handleToggleNotesHint}
                    />
                  ) : prefsSettled ? (
                    <UnknownValue />
                  ) : (
                    <TriStateSkeleton />
                  )}
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                    {t("settings.lessons_desc")}
                  </span>
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label}>{t("settings.lessons_enabled")}</span>
                  {prefsKnown ? (
                    <TriStateToggle
                      value={lessonsState}
                      defaultOn={featureDefault("lessons-enabled")}
                      onChange={handleToggleLessons}
                    />
                  ) : prefsSettled ? (
                    <UnknownValue />
                  ) : (
                    <TriStateSkeleton />
                  )}
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                    {t("settings.wiki_guidance_desc")}
                  </span>
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label}>{t("settings.wiki_guidance_enabled")}</span>
                  {prefsKnown ? (
                    <TriStateToggle
                      value={wikiGuidanceState}
                      defaultOn={featureDefault("wiki-guidance-enabled")}
                      onChange={handleToggleWikiGuidance}
                    />
                  ) : prefsSettled ? (
                    <UnknownValue />
                  ) : (
                    <TriStateSkeleton />
                  )}
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                    {t("settings.model_guidance_desc")}
                  </span>
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label}>{t("settings.model_guidance_enabled")}</span>
                  {prefsKnown ? (
                    <TriStateToggle
                      value={modelGuidanceState}
                      defaultOn={featureDefault("model-guidance-enabled")}
                      onChange={handleToggleModelGuidance}
                    />
                  ) : prefsSettled ? (
                    <UnknownValue />
                  ) : (
                    <TriStateSkeleton />
                  )}
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                    {t("settings.session_title_guidance_desc")}
                  </span>
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label}>{t("settings.session_title_guidance_enabled")}</span>
                  {prefsKnown ? (
                    <TriStateToggle
                      value={sessionTitleGuidanceState}
                      defaultOn={featureDefault("session-title-guidance-enabled")}
                      onChange={handleToggleSessionTitleGuidance}
                    />
                  ) : prefsSettled ? (
                    <UnknownValue />
                  ) : (
                    <TriStateSkeleton />
                  )}
                </div>
                <div className={styles.row}>
                  <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                    {t("settings.codex_mirror_note")}
                  </span>
                </div>

              </div>

              {/* ── Advanced timing parameters (collapsed) ── */}
              <div className={styles.section}>
                <div className={styles.row} style={{ marginTop: 0 }}>
                  <button
                    type="button"
                    onClick={() => setShowInteractionAdvanced((v) => !v)}
                    style={{
                      background: "none",
                      border: "none",
                      padding: 0,
                      cursor: "pointer",
                      fontSize: 12,
                      color: "var(--color-text-dim)",
                      display: "flex",
                      alignItems: "center",
                      gap: 4,
                    }}
                  >
                    <span aria-hidden>{showInteractionAdvanced ? "▾" : "▸"}</span>
                    {t("settings.interaction_advanced_toggle")}
                  </button>
                </div>
                {showInteractionAdvanced && (
                  <>
                    <div className={styles.section_title} style={{ marginTop: 12 }}>{t("settings.timeouts_section_title")}</div>
                    <div className={styles.row}>
                      <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)" }}>
                        {t("settings.timeouts_desc")}
                      </span>
                    </div>
                    {!timeoutsDraft && !timeoutsSettled && (
                      <>
                        {[
                          t("settings.timeouts_wait"),
                          t("settings.timeouts_poll"),
                          t("settings.timeouts_heartbeat"),
                        ].map((label) => (
                          <div className={styles.row} key={label}>
                            <span className={styles.row_label}>{label}</span>
                            <SkeletonNumber width={90} height={24} />
                          </div>
                        ))}
                      </>
                    )}
                    {!timeoutsDraft && timeoutsSettled && (
                      <>
                        {[
                          t("settings.timeouts_wait"),
                          t("settings.timeouts_poll"),
                          t("settings.timeouts_heartbeat"),
                        ].map((label) => (
                          <div className={styles.row} key={label}>
                            <span className={styles.row_label}>{label}</span>
                            <UnknownValue />
                          </div>
                        ))}
                      </>
                    )}
                    {timeoutsDraft && (
                      <>
                        <div className={styles.row}>
                          <span className={styles.row_label}>
                            {t("settings.timeouts_wait")}
                            <span style={{ fontSize: 11, color: "var(--color-text-dim)", marginLeft: 6 }}>
                              {t("settings.timeouts_unit_seconds")} · 60–3600
                            </span>
                          </span>
                          <input
                            type="number"
                            min={60}
                            max={3600}
                            value={timeoutsDraft.wait_seconds}
                            onChange={(e) =>
                              setTimeoutsDraft((d) => (d ? { ...d, wait_seconds: e.target.value } : d))
                            }
                            onBlur={() => commitTimeoutField("wait_seconds")}
                            style={{
                              width: 90,
                              padding: "4px 6px",
                              background: "var(--color-bg-field)",
                              border: "1px solid var(--color-border, #333)",
                              borderRadius: 4,
                              color: "var(--color-text, #eee)",
                              fontFamily: "monospace",
                              fontSize: 12,
                              textAlign: "right",
                            }}
                          />
                        </div>
                        <div className={styles.row}>
                          <span className={styles.row_label}>
                            {t("settings.timeouts_poll")}
                            <span style={{ fontSize: 11, color: "var(--color-text-dim)", marginLeft: 6 }}>
                              {t("settings.timeouts_unit_ms")} · 50–1000
                            </span>
                          </span>
                          <input
                            type="number"
                            min={50}
                            max={1000}
                            value={timeoutsDraft.poll_ms}
                            onChange={(e) =>
                              setTimeoutsDraft((d) => (d ? { ...d, poll_ms: e.target.value } : d))
                            }
                            onBlur={() => commitTimeoutField("poll_ms")}
                            style={{
                              width: 90,
                              padding: "4px 6px",
                              background: "var(--color-bg-field)",
                              border: "1px solid var(--color-border, #333)",
                              borderRadius: 4,
                              color: "var(--color-text, #eee)",
                              fontFamily: "monospace",
                              fontSize: 12,
                              textAlign: "right",
                            }}
                          />
                        </div>
                        <div className={styles.row}>
                          <span className={styles.row_label}>
                            {t("settings.timeouts_heartbeat")}
                            <span style={{ fontSize: 11, color: "var(--color-text-dim)", marginLeft: 6 }}>
                              {t("settings.timeouts_unit_seconds")} · 5–60
                            </span>
                          </span>
                          <input
                            type="number"
                            min={5}
                            max={60}
                            value={timeoutsDraft.heartbeat_window_seconds}
                            onChange={(e) =>
                              setTimeoutsDraft((d) =>
                                d ? { ...d, heartbeat_window_seconds: e.target.value } : d,
                              )
                            }
                            onBlur={() => commitTimeoutField("heartbeat_window_seconds")}
                            style={{
                              width: 90,
                              padding: "4px 6px",
                              background: "var(--color-bg-field)",
                              border: "1px solid var(--color-border, #333)",
                              borderRadius: 4,
                              color: "var(--color-text, #eee)",
                              fontFamily: "monospace",
                              fontSize: 12,
                              textAlign: "right",
                            }}
                          />
                        </div>
                      </>
                    )}
                  </>
                )}
              </div>
              </>
            )}

            {/* ── Alerts — unified: master mute → system notifications →
                 sound/speech. Replaces the old separate Notifications + Sound
                 tabs. ── */}
            {/* Alert preferences live in the host app's localStorage, out of
                the tunnel's reach. */}
            {activeTab === "alerts" && relayReadOnly && <RelayTabUnavailable />}
            {activeTab === "alerts" && !relayReadOnly && (
              <div className={styles.section}>
                {/* Master mute — the single switch that silences EVERYTHING.
                    Writes tts-muted, which both the front-end decision queue
                    and the Rust notification TTS honour. */}
                <div className={styles.section_title}>{t("settings.alerts_master")}</div>
                <div className={styles.row}>
                  <div>
                    <span className={styles.row_label}>{t("settings.mute_all")}</span>
                    <span className={styles.row_label} style={{ fontSize: 11, color: "var(--color-text-dim)", display: "block", marginTop: 2 }}>
                      {t("settings.mute_all_desc")}
                    </span>
                  </div>
                  <TriStateToggle
                    value={ttsMutedState}
                    defaultOn={featureDefault("tts-muted")}
                    onChange={handleTtsMutedChange}
                  />
                </div>

                {/* System notifications.
                    Every part of this is desktop-only, and the browser build
                    used to render all of it anyway:
                      - the mode radios are pushed to the host with
                        `set_notification_mode`, a no-op in a tab, and nothing
                        on this side reads the stored value;
                      - the permission row asks the Tauri notification plugin,
                        whose browser stand-ins answer "not granted" then
                        "denied", so it permanently reads "Closed" behind a
                        button that could only reach another no-op
                        (`open_notification_settings`).
                    And there is no sender to enable in the first place: OS
                    notifications come from Rust (`send_os_notification`), which
                    fires on the machine the desktop app runs on — for a tab
                    pointed at fleet-cloud that is a container, not the user's
                    Mac. Wiring the browser's own `Notification` API would be a
                    feature, not a gate; until it exists, say so. */}
                {isWebBuild() ? (
                  <>
                    <div className={styles.section_title} style={{ marginTop: 18 }}>
                      {t("settings.notification_mode")}
                    </div>
                    <span
                      className={styles.row_label}
                      style={{ fontSize: 11, color: "var(--color-text-dim)", display: "block", marginTop: 2 }}
                    >
                      {t("settings.notification_web_unavailable")}
                    </span>
                  </>
                ) : (
                <>
                <div className={styles.section_title} style={{ marginTop: 18 }}>{t("settings.notification_mode")}</div>
                {(["all", "user_action", "none"] as const).map((mode) => (
                  <label className={styles.radio_row} key={mode}>
                    <input
                      type="radio"
                      name="notif-mode"
                      checked={notifSelection === mode}
                      onChange={() => handleNotifModeChange(mode)}
                      className={styles.radio_input}
                    />
                    <div className={styles.radio_label}>
                      <span className={styles.radio_title}>
                        {t(`settings.notify_${mode}`)}
                      </span>
                      <span className={styles.radio_desc}>
                        {t(`settings.notify_${mode}_desc`)}
                      </span>
                    </div>
                  </label>
                ))}
                <label className={styles.radio_row} key="default">
                  <input
                    type="radio"
                    name="notif-mode"
                    checked={notifSelection === "default"}
                    onChange={() => handleNotifModeChange("default")}
                    className={styles.radio_input}
                  />
                  <div className={styles.radio_label}>
                    <span className={styles.radio_title}>{t("settings.mode_default_title")}</span>
                    <span className={styles.radio_desc}>
                      {t("settings.mode_default_desc", {
                        value: t(`settings.notify_${modeDefault("notification-mode")}`),
                      })}
                    </span>
                  </div>
                </label>

                <div className={styles.section_title} style={{ marginTop: 18 }}>
                  {t("settings.notification_permission")}
                </div>
                <div className={styles.row}>
                  {notifPermission === true && (
                    <span className={styles.hooks_ok}>
                      {t("settings.notification_granted")}
                    </span>
                  )}
                  {notifPermission === false && (
                    <div className={styles.notif_denied_row}>
                      <span className={styles.notif_denied_text}>
                        {t("settings.notification_denied")}
                      </span>
                      <button
                        className={styles.hooks_install_btn}
                        onClick={handleRequestPermission}
                      >
                        {t("settings.notification_open_settings")}
                      </button>
                    </div>
                  )}
                  {notifPermission === null && !notifPermissionChecked && (
                    <SkeletonNumber width={80} height={12} />
                  )}
                </div>
                </>
                )}
              </div>
            )}

            {/* ── Sound / speech — merged into Alerts ── */}
            {activeTab === "alerts" && !relayReadOnly && (
              <div className={styles.section}>
                <div className={styles.section_title}>{t("settings.tts")}</div>
                {(["chime_and_speech", "chime_only", "off"] as const).map((mode) => (
                  <label className={styles.radio_row} key={mode}>
                    <input
                      type="radio"
                      name="tts-mode"
                      checked={ttsSelection === mode}
                      onChange={() => handleTtsModeChange(mode)}
                      className={styles.radio_input}
                    />
                    <div className={styles.radio_label}>
                      <span className={styles.radio_title}>
                        {t(`settings.tts_${mode}`)}
                      </span>
                      <span className={styles.radio_desc}>
                        {t(`settings.tts_${mode}_desc`)}
                      </span>
                    </div>
                  </label>
                ))}
                <label className={styles.radio_row} key="default">
                  <input
                    type="radio"
                    name="tts-mode"
                    checked={ttsSelection === "default"}
                    onChange={() => handleTtsModeChange("default")}
                    className={styles.radio_input}
                  />
                  <div className={styles.radio_label}>
                    <span className={styles.radio_title}>{t("settings.mode_default_title")}</span>
                    <span className={styles.radio_desc}>
                      {t("settings.mode_default_desc", {
                        value: t(`settings.tts_${modeDefault("tts-mode")}`),
                      })}
                    </span>
                  </div>
                </label>

                {ttsMode !== "off" && (
                  <>
                    <div className={styles.section_title} style={{ marginTop: 18 }}>
                      {t("settings.chime_sound")}
                    </div>
                    <div className={styles.row}>
                      <select
                        className={styles.select}
                        value={chimeSelection}
                        onChange={(e) => handleChimeChange(e.target.value as ChimePreset | "default")}
                      >
                        <option value="default">
                          {t("settings.mode_default_option", {
                            value: t(`settings.chime_${modeDefault("chime-sound")}`),
                          })}
                        </option>
                        {CHIME_PRESETS.map((p) => (
                          <option key={p} value={p}>{t(`settings.chime_${p}`)}</option>
                        ))}
                      </select>
                      <button
                        className={styles.preview_btn}
                        onClick={() => playChime(chimePreset)}
                      >
                        {t("settings.preview")}
                      </button>
                    </div>
                  </>
                )}

                {ttsMode === "chime_and_speech" && !voicesLoaded && (
                  <>
                    <div className={styles.section_title} style={{ marginTop: 18 }}>
                      {t("settings.tts_voice")}
                    </div>
                    <div className={styles.row}>
                      <Skeleton height={26} />
                    </div>
                  </>
                )}
                {ttsMode === "chime_and_speech" && voices.length > 0 && (
                  <>
                    <div className={styles.section_title} style={{ marginTop: 18 }}>
                      {t("settings.tts_voice")}
                    </div>
                    <div className={styles.row}>
                      <select
                        className={styles.select}
                        value={ttsVoice}
                        onChange={(e) => handleVoiceChange(e.target.value)}
                      >
                        <option value="">{t("settings.tts_voice_default")}</option>
                        {voices.map((v) => (
                          <option key={v.name} value={v.name}>
                            {v.display_name} ({v.gender}, {v.lang})
                          </option>
                        ))}
                      </select>
                      <button
                        className={styles.preview_btn}
                        onClick={() => speakText(t("settings.tts_preview_text"), ttsVoice || undefined)}
                      >
                        {t("settings.preview")}
                      </button>
                    </div>
                  </>
                )}
              </div>
            )}

            </fieldset>

            {/* Navigation and read-only views stay usable over the relay. */}
            {activeTab === "security" && <SecurityLinks onClose={onClose} />}
            {activeTab === "security" && <PermissionGrantsSection readOnly={relayReadOnly} />}

            {/* ── Usage ── */}
            {activeTab === "usage" && (
              <div className={styles.section}>
                <div className={styles.section_title}>{t("settings.usage")}</div>
                <div className={styles.row_hint} style={{ marginBottom: 10 }}>
                  {t("settings.usage_desc")}
                </div>
                <UsageTrendPanel />
              </div>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
