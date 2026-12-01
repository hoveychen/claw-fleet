import { create } from "zustand";
import { invoke } from "@tauri-apps/api/core";
import { getItem, setItem } from "./storage";

const REFRESH_INTERVAL_MS = 5 * 60 * 1000;
// Claude usage is refreshed every 10s when foxy-switcher is serving it (local
// http, no Anthropic rate-limit risk; foxy itself only updates ~1/min so this
// is really just "reflect foxy's cache promptly"). Anything else (direct
// Anthropic fallback) keeps the conservative 5m interval — 10s polling there
// would hammer the very endpoint foxy was introduced to spare.
const CLAUDE_FOXY_INTERVAL_MS = 10 * 1000;
const AUTO_REFRESH_STORAGE_KEY = "usage-auto-refresh";

export interface UsageStats {
  utilization: number;
  resets_at: string;
  prev_utilization: number | null;
}

/** One per-model weekly-scoped window (from the API's `limits[]`), e.g. Fable.
 *  Replaces the old fixed `seven_day_sonnet` slot. */
export interface ScopedUsage {
  model_label: string;
  utilization: number;
  resets_at: string;
  prev_utilization: number | null;
}

export interface AccountInfoData {
  email: string;
  full_name: string;
  organization_name: string;
  plan: string;
  auth_method: string;
  usage_source: string;
  five_hour: UsageStats | null;
  seven_day: UsageStats | null;
  seven_day_scoped: ScopedUsage[];
}

export interface CodexRateLimitWindow {
  usedPercent: number;
  windowDurationMins?: number | null;
  resetsAt?: number | null;
}

export interface CodexRateLimitBucket {
  limitId?: string | null;
  limitName?: string | null;
  normalModelSlug?: string | null;
  primary?: CodexRateLimitWindow | null;
  secondary?: CodexRateLimitWindow | null;
}

export interface CodexUsageItem {
  limitId?: string | null;
  limitName?: string | null;
  planType?: string | null;
  primary?: CodexRateLimitWindow | null;
  secondary?: CodexRateLimitWindow | null;
  rateLimitBuckets?: CodexRateLimitBucket[];
  credits?: { hasCredits: boolean; unlimited: boolean; balance?: string | null } | null;
  /** Signed-in ChatGPT account, the Codex parallel of AccountInfoData.email.
   *  Absent on API-key auth (no id_token to read it from). */
  email?: string | null;
  /** Where the numbers came from: "foxy-switcher" (read from the local foxy
   *  daemon) or "codex-app-server" (queried from codex itself). The codex
   *  parallel of AccountInfoData.usage_source. Optional so payloads from an
   *  older backend still typecheck. */
  usageSource?: string | null;
}

/** One provider's money position behind a dsh install.
 *
 *  dsh is a bring-your-own-key harness: it publishes no account, quota or
 *  balance API of its own (its `/api` catalog has no `account.*` / `usage.*`),
 *  so the number can only come from whichever provider the user configured a key for.
 *  That makes the shape money-first rather than window-first — `balance` is a
 *  remaining amount with no denominator, and only OpenRouter's per-key ceiling
 *  (`limit`/`used`) is a utilization anything can draw a bar from. */
export interface DshProviderBalance {
  /** dsh's provider id, e.g. "deepseek-official" / "openrouter". */
  provider: string;
  /** Display name for the card row. */
  label: string;
  /** ISO-ish currency code the amounts are in ("CNY", "USD"); null when the
   *  provider only reports a unitless credit count. */
  currency?: string | null;
  /** Money left. Null when the lookup failed — see `error`. */
  balance?: number | null;
  /** Spend ceiling on this key, when the provider enforces one. */
  limit?: number | null;
  /** Spend already counted against `limit`. */
  used?: number | null;
  /** Why this provider has no numbers (unconfigured key, HTTP failure). */
  error?: string | null;
}

/** `get_source_usage { source: "dsh" }`. */
export interface DshUsageItem {
  balances: DshProviderBalance[];
}

/** One quota window of `get_source_usage { source: "agy" }`. */
export interface AgyUsageBar {
  label: string;
  /** 0–1 share of the window already used. */
  utilization: number;
  /** ISO time; null for a window nothing has been charged to yet. */
  resetsAt: string | null;
}

/** `get_source_usage { source: "agy" }` — core's `SourceUsageSummary`, read
 *  from agy's own `/usage` and `/credits` commands. */
export interface AgyUsageItem {
  source: string;
  plan: string | null;
  bars: AgyUsageBar[];
  balances?: { label: string; amount: number; currency: string | null }[];
  email: string | null;
}

export type UsageSourceKey = "claude" | "codex" | "dsh" | "agy";

export interface SourceState<T> {
  data: T | null;
  error: string | null;
  loading: boolean;
  lastUpdated: number | null;
  autoRefresh: boolean;
}

interface UsageStoreState {
  claude: SourceState<AccountInfoData>;
  codex: SourceState<CodexUsageItem>;
  dsh: SourceState<DshUsageItem>;
  agy: SourceState<AgyUsageItem>;
  load: (source: UsageSourceKey) => Promise<void>;
  setAutoRefresh: (source: UsageSourceKey, enabled: boolean) => void;
}

function loadAutoRefreshMap(): Partial<Record<UsageSourceKey, boolean>> {
  const raw = getItem(AUTO_REFRESH_STORAGE_KEY);
  if (!raw) return {};
  try {
    const parsed = JSON.parse(raw);
    return typeof parsed === "object" && parsed !== null ? parsed : {};
  } catch {
    return {};
  }
}

function persistAutoRefresh(source: UsageSourceKey, enabled: boolean): void {
  const map = loadAutoRefreshMap();
  map[source] = enabled;
  setItem(AUTO_REFRESH_STORAGE_KEY, JSON.stringify(map));
}

function initialSource<T>(source: UsageSourceKey): SourceState<T> {
  const persisted = loadAutoRefreshMap();
  // Claude is always auto-refreshed; its interval is computed per-load from
  // usage_source (see armClaudeTimer). The persisted toggle is ignored for
  // claude because the UI no longer exposes the checkbox for that section.
  const autoRefresh = source === "claude" ? true : persisted[source] ?? true;
  return {
    data: null,
    error: null,
    loading: false,
    lastUpdated: null,
    autoRefresh,
  };
}

const timers: Record<UsageSourceKey, ReturnType<typeof setInterval> | null> = {
  claude: null,
  codex: null,
  dsh: null,
  agy: null,
};

const inflight: Record<UsageSourceKey, Promise<void> | null> = {
  claude: null,
  codex: null,
  dsh: null,
  agy: null,
};

async function fetchOne(source: UsageSourceKey): Promise<unknown> {
  if (source === "claude") return invoke("get_account_info");
  return invoke("get_source_usage", { source });
}

// (Re)arm the claude refresh timer using the interval implied by the latest
// usage_source. Called on bootstrap and after every claude load so the
// interval adapts when foxy comes / goes (e.g. user starts or kills the
// daemon mid-session).
function armClaudeTimer(get: () => UsageStoreState): void {
  if (timers.claude) {
    clearInterval(timers.claude);
    timers.claude = null;
  }
  const usageSource = get().claude.data?.usage_source;
  const interval =
    usageSource === "foxy-switcher" ? CLAUDE_FOXY_INTERVAL_MS : REFRESH_INTERVAL_MS;
  timers.claude = setInterval(() => {
    get().load("claude");
  }, interval);
}

export const useUsageStore = create<UsageStoreState>((set, get) => ({
  claude: initialSource<AccountInfoData>("claude"),
  codex: initialSource<CodexUsageItem>("codex"),
  dsh: initialSource<DshUsageItem>("dsh"),
  agy: initialSource<AgyUsageItem>("agy"),

  load: (source) => {
    if (inflight[source]) return inflight[source]!;
    const promise = (async () => {
      set((s) => ({ ...s, [source]: { ...s[source], loading: true, error: null } }) as Partial<UsageStoreState>);
      try {
        const data = await fetchOne(source);
        set((s) => ({
          ...s,
          [source]: { ...s[source], data, loading: false, error: null, lastUpdated: Date.now() },
        }) as Partial<UsageStoreState>);
      } catch (e) {
        set((s) => ({
          ...s,
          [source]: { ...s[source], loading: false, error: String(e) },
        }) as Partial<UsageStoreState>);
      }
      // Claude's refresh cadence depends on whether the just-fetched data
      // came from foxy; re-arm the timer in both the success and the error
      // path so a transient failure can't strand it.
      if (source === "claude") armClaudeTimer(get);
    })();
    inflight[source] = promise;
    promise.finally(() => {
      inflight[source] = null;
    });
    return promise;
  },

  setAutoRefresh: (source, enabled) => {
    // Claude's cadence is managed by armClaudeTimer (always on, adaptive),
    // not by the user-facing checkbox. Ignore any calls targeting claude so
    // a stale persisted-toggle value or accidental UI wiring can't disarm it.
    if (source === "claude") return;

    set((s) => ({
      ...s,
      [source]: { ...s[source], autoRefresh: enabled },
    }) as Partial<UsageStoreState>);
    persistAutoRefresh(source, enabled);

    if (timers[source]) {
      clearInterval(timers[source]!);
      timers[source] = null;
    }
    if (enabled) {
      timers[source] = setInterval(() => {
        get().load(source);
      }, REFRESH_INTERVAL_MS);
    }
  },
}));

// Bootstrap: initial fetch + start auto-refresh timers on first import.
// Respects the per-source toggle persisted in storage.ts (defaults to on).
// Claude is special-cased: its cadence is always on and adapts to
// usage_source (foxy=10s / anthropic=5m) — see armClaudeTimer.
const SOURCES: UsageSourceKey[] = ["claude", "codex", "dsh", "agy"];
for (const src of SOURCES) {
  const store = useUsageStore.getState();
  store.load(src);
  if (src === "claude") {
    // Arm immediately at the default (5m) cadence so we keep polling even if
    // the very first load fails / returns nothing; subsequent successful
    // loads will re-arm at 10s once usage_source resolves to foxy.
    armClaudeTimer(useUsageStore.getState);
  } else {
    store.setAutoRefresh(src, store[src].autoRefresh);
  }
}
