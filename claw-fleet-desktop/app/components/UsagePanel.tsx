import { invoke } from "@tauri-apps/api/core";
import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import { ClaudeIcon, CodexIcon, DshIcon, FoxyIcon, GeminiIcon } from "./SessionCard";
import styles from "./UsagePanel.module.css";
import stat from "./SidebarStat.module.css";
import {
  useUsageStore,
  type UsageStats,
  type CodexRateLimitWindow,
  type DshProviderBalance,
  type AgyUsageBar,
} from "../usageStore";
import type { SourceInfo } from "../modelChoices";
import { codexRateLimitBars, type TFunc } from "../codexUsage";
import { useUsageRing } from "../hooks/useUsageRing";
import { UsageHistoryModal } from "./UsageHistoryModal";
import { CodexUsageHistoryModal } from "./CodexUsageHistoryModal";
import { Presence, useExiting } from "./Presence";
import { SkeletonCard, SkeletonNumber, Spinner } from "./loading";
import { useDelayedFlag } from "../hooks/useDelayedFlag";

function formatResetIn(resets_at: string, t: TFunc): string {
  const diff = new Date(resets_at).getTime() - Date.now();
  if (diff <= 0) return t("account.resets_soon");
  const h = Math.floor(diff / 3600000);
  const d = Math.floor(h / 24);
  if (d >= 1) return t("account.resets_days", { n: d });
  if (h >= 1) return t("account.resets_hours", { n: h });
  const m = Math.floor(diff / 60000);
  return t("account.resets_mins", { n: m });
}

function formatLastUpdated(ts: number | null, t: TFunc): string {
  if (!ts) return "";
  const diff = Date.now() - ts;
  if (diff < 5000) return t("account.updated_just_now");
  const m = Math.floor(diff / 60000);
  if (m < 1) return t("account.updated_s_ago", { n: Math.floor(diff / 1000) });
  return t("account.updated", { n: m });
}

// ── Generic usage bar (Claude-style: utilization 0–1) ────────────────────────

function fillClass(pct: number): string {
  if (pct >= 85) return styles.bar_fill_critical;
  if (pct >= 60) return styles.bar_fill_warn;
  return styles.bar_fill;
}

function UsageBar({ label, stats }: { label: string; stats: UsageStats | null }) {
  const { t } = useTranslation();
  if (!stats) return null;
  const pct = Math.round(stats.utilization * 100);
  const prev =
    stats.prev_utilization !== null && stats.prev_utilization !== undefined
      ? Math.round(stats.prev_utilization * 100)
      : null;

  let trend: "faster" | "slower" | "similar" | null = null;
  if (prev !== null) {
    const diff = pct - prev;
    if (diff > 5) trend = "faster";
    else if (diff < -5) trend = "slower";
    else trend = "similar";
  }

  return (
    <div className={styles.usage_item}>
      <div className={styles.usage_header}>
        <span className={styles.usage_label}>{label}</span>
        <span className={styles.usage_pct} title={t("account.tooltip_current")}>
          {pct}%
        </span>
      </div>
      <div className={styles.bar_track}>
        <div className={fillClass(pct)} style={{ width: `${Math.min(pct, 100)}%` }} />
        {prev !== null && (
          <div className={styles.bar_prev_marker} style={{ left: `${Math.min(prev, 100)}%` }} />
        )}
      </div>
      <div className={styles.usage_footer}>
        <span className={styles.usage_reset}>
          {t("account.resets_in", { t: formatResetIn(stats.resets_at, t) })}
        </span>
        {prev !== null && trend !== null && (
          <span
            className={`${styles.usage_prev} ${styles[`trend_${trend}`]}`}
            title={t("account.tooltip_prev", { n: prev, trend: t(`account.trend_${trend}`) })}
          >
            {trend === "faster" ? "\u2191" : trend === "slower" ? "\u2193" : "\u2248"} {prev}%
          </span>
        )}
      </div>
    </div>
  );
}


// ── Codex rate-limit window bar ──────────────────────────────────────────────

// Codex reports each rate-limit window's real length via `windowDurationMins`
// (unlike Claude's fixed 5h + 7d pools). So the label must be *derived* from
// that duration, not from the primary/secondary slot — a Team plan, for
// example, returns a single 7-day window in the `primary` slot, and hardcoding
// "Session (5h)" there produced the self-contradicting "Session (5h) (7d)".
function CodexWindowBar({ label, window }: { label: string; window: CodexRateLimitWindow }) {
  const { t } = useTranslation();
  const pct = window.usedPercent;
  const resetIso = window.resetsAt
    ? new Date(window.resetsAt * 1000).toISOString()
    : null;

  return (
    <div className={styles.usage_item}>
      <div className={styles.usage_header}>
        <span className={styles.usage_label}>
          {label}
        </span>
        <span className={styles.usage_pct}>{pct}%</span>
      </div>
      <div className={styles.bar_track}>
        <div className={fillClass(pct)} style={{ width: `${Math.min(pct, 100)}%` }} />
      </div>
      {resetIso && (
        <div className={styles.usage_footer}>
          <span className={styles.usage_reset}>
            {t("account.resets_in", { t: formatResetIn(resetIso, t) })}
          </span>
        </div>
      )}
    </div>
  );
}

// ── dsh money row ────────────────────────────────────────────────────────────

/** Render an amount in the currency the provider reported it in.
 *
 *  The currency is carried per row rather than assumed, because the two
 *  providers behind a dsh install do not agree: DeepSeek settles a top-up in
 *  CNY, OpenRouter in USD. Printing one of them with the other's sign is the
 *  kind of confident-wrong number this panel exists to avoid, so an unknown
 *  code is prefixed verbatim instead of being guessed at. */
function formatMoney(amount: number, currency: string | null | undefined): string {
  const n = amount.toFixed(2);
  if (currency === "CNY") return `¥${n}`;
  if (currency === "USD") return `$${n}`;
  return currency ? `${currency} ${n}` : n;
}

/** One provider's position: a bar only when the provider gave a denominator.
 *
 *  A balance is money left with nothing to divide by — a bar drawn from it
 *  would have to invent a ceiling. OpenRouter's per-key `limit` is a real
 *  denominator, so that row (and only that row) gets the same bar treatment as
 *  the rate-limit sections above. */
function DshBalanceRow({ balance }: { balance: DshProviderBalance }) {
  const { t } = useTranslation();
  const hasLimit =
    balance.limit !== null &&
    balance.limit !== undefined &&
    balance.limit > 0 &&
    balance.used !== null &&
    balance.used !== undefined;
  const pct = hasLimit ? Math.round((balance.used! / balance.limit!) * 100) : null;

  return (
    <div className={styles.usage_item}>
      <div className={styles.usage_header}>
        <span className={styles.usage_label}>{balance.label}</span>
        {balance.balance !== null && balance.balance !== undefined && (
          <span className={styles.usage_pct} title={t("account.dsh_balance_tip")}>
            {formatMoney(balance.balance, balance.currency)}
          </span>
        )}
      </div>
      {pct !== null && (
        <>
          <div className={styles.bar_track}>
            <div className={fillClass(pct)} style={{ width: `${Math.min(pct, 100)}%` }} />
          </div>
          <div className={styles.usage_footer}>
            <span className={styles.usage_reset}>
              {t("account.dsh_key_limit", {
                used: formatMoney(balance.used!, balance.currency),
                limit: formatMoney(balance.limit!, balance.currency),
              })}
            </span>
          </div>
        </>
      )}
      {balance.error && <div className={styles.usage_footer}>
        <span className={styles.usage_reset}>{balance.error}</span>
      </div>}
    </div>
  );
}

// ── Usage-source mark (shared) ───────────────────────────────────────────────

/** Foxy's fox head, shown on a card whose numbers came from the local
 *  foxy-switcher daemon. An icon rather than the old "Foxy Switcher" text
 *  badge: the header is one flex line shared with the plan badge, and two text
 *  badges pushed the provider mark out of the Codex card entirely. The other
 *  source ("anthropic" / "codex-app-server") is the provider itself, which the
 *  header's own mark and title already say — so it renders nothing. */
function UsageSourceMark({ source }: { source: string | null | undefined }) {
  const { t } = useTranslation();
  if (source !== "foxy-switcher") return null;
  return (
    <span
      className={styles.source_icon}
      title={`${t("account.usage_source")}: ${t("account.usage_source_foxy")}`}
    >
      <FoxyIcon />
    </span>
  );
}

// ── Section skeleton (shared) ────────────────────────────────────────────────

/** Placeholder for a section's bars before its first response. The store
 *  bootstraps every source on import, so "no data and no error" is exactly
 *  the window before the first answer — never "no usage". Sized like two
 *  usage bars so the card does not jump when they land. */
function UsageSectionSkeleton() {
  return <SkeletonCard height={64} />;
}

// ── Section footer (shared) ──────────────────────────────────────────────────

function SectionFooter({
  lastUpdated,
  loading,
  autoRefresh,
  onAutoRefreshChange,
  onRefresh,
  hideAutoToggle,
}: {
  lastUpdated: number | null;
  loading: boolean;
  autoRefresh?: boolean;
  onAutoRefreshChange?: (v: boolean) => void;
  onRefresh: () => void;
  // When true the per-section auto-refresh checkbox is omitted; the section's
  // cadence is managed elsewhere (currently only Claude, where the store
  // adapts the interval to usage_source \u2014 see armClaudeTimer in usageStore).
  hideAutoToggle?: boolean;
}) {
  const { t } = useTranslation();
  // Gated so a sub-200ms refresh never flashes the spinner.
  const showSpinner = useDelayedFlag(loading);
  return (
    <div className={styles.tool_footer}>
      {lastUpdated && !loading && (
        <span className={styles.last_updated}>{formatLastUpdated(lastUpdated, t)}</span>
      )}
      <div className={styles.footer_actions}>
        {!hideAutoToggle && onAutoRefreshChange && (
          <label className={styles.auto_toggle}>
            <input
              type="checkbox"
              checked={autoRefresh ?? false}
              onChange={(e) => onAutoRefreshChange(e.target.checked)}
            />
            {t("account.auto_5m")}
          </label>
        )}
        <button className={styles.refresh} onClick={onRefresh} disabled={loading} title={t("account.refresh_now")}>
          {showSpinner ? <Spinner size={10} /> : "\u21BB"}
        </button>
      </div>
    </div>
  );
}

// ── Claude Code section ──────────────────────────────────────────────────────

function ClaudeUsageSection() {
  const { t } = useTranslation();
  const { data: info, error, loading, lastUpdated } = useUsageStore((s) => s.claude);
  const load = useUsageStore((s) => s.load);
  const [, setTick] = useState(0);
  const [historyOpen, setHistoryOpen] = useState(false);

  useEffect(() => {
    const timer = setInterval(() => setTick((n) => n + 1), 30_000);
    return () => clearInterval(timer);
  }, []);

  const refresh = () => { load("claude"); };

  const scoped = info?.seven_day_scoped ?? [];
  const hasUsage = info && (info.five_hour || info.seven_day || scoped.length > 0);

  return (
    <div className={styles.tool_section}>
      <div className={styles.tool_header}>
        <ClaudeIcon />
        <span className={styles.tool_name}>Claude Code</span>
        {info?.plan && (
          <span className={styles.plan_badge} title={info.plan}>{info.plan}</span>
        )}
        <UsageSourceMark source={info?.usage_source} />
      </div>
      {info?.email && (
        <div className={styles.account_line} title={t("account.email")}>
          {info.email}
        </div>
      )}
      {!info && !error && <UsageSectionSkeleton />}
      {error && (
        <div className={styles.error}>
          <p>{error}</p>
          <button className={styles.retry} onClick={refresh}>{t("account.retry")}</button>
        </div>
      )}
      {hasUsage && (
        <div className={styles.bars}>
          <UsageBar label={t("account.five_hour")} stats={info.five_hour} />
          <UsageBar label={t("account.seven_day")} stats={info.seven_day} />
          {scoped.map((sc) => (
            <UsageBar
              key={sc.model_label}
              label={t("account.seven_day_scoped", { model: sc.model_label })}
              stats={sc}
            />
          ))}
        </div>
      )}
      {info && !hasUsage && (
        <p className={styles.dim}>{t("account.no_usage_data", "暂无用量数据")}</p>
      )}
      {hasUsage && (
        <button
          className={styles.history_btn}
          onClick={() => setHistoryOpen(true)}
          title={t("account.occupancy_subtitle")}
        >
          {t("account.occupancy_history")}
        </button>
      )}
      <Presence when={Boolean(historyOpen)}>{historyOpen && <UsageHistoryModal onClose={() => setHistoryOpen(false)} />}</Presence>
      <SectionFooter
        lastUpdated={lastUpdated}
        loading={loading}
        onRefresh={refresh}
        hideAutoToggle
      />
    </div>
  );
}

// ── Codex section ────────────────────────────────────────────────────────────

function CodexUsageSection() {
  const { t } = useTranslation();
  const { data, error, loading, lastUpdated, autoRefresh } = useUsageStore((s) => s.codex);
  const load = useUsageStore((s) => s.load);
  const setAutoRefresh = useUsageStore((s) => s.setAutoRefresh);
  const [, setTick] = useState(0);

  useEffect(() => {
    const timer = setInterval(() => setTick((n) => n + 1), 30_000);
    return () => clearInterval(timer);
  }, []);

  const [historyOpen, setHistoryOpen] = useState(false);

  const refresh = () => { load("codex"); };
  const onAutoRefreshChange = (v: boolean) => setAutoRefresh("codex", v);

  const bars = data ? codexRateLimitBars(data, t) : [];
  const hasBars = bars.length > 0;

  return (
    <div className={styles.tool_section}>
      <div className={styles.tool_header}>
        <CodexIcon />
        <span className={styles.tool_name}>Codex</span>
        {data?.planType && (
          <span className={styles.plan_badge} title={data.planType}>{data.planType}</span>
        )}
        <UsageSourceMark source={data?.usageSource} />
      </div>
      {data?.email && (
        <div className={styles.account_line} title={t("account.email")}>
          {data.email}
        </div>
      )}
      {!data && !error && <UsageSectionSkeleton />}
      {error && (
        <div className={styles.error}>
          <p>{error}</p>
          <button className={styles.retry} onClick={refresh}>{t("account.retry")}</button>
        </div>
      )}
      {hasBars && (
        <div className={styles.bars}>
          {bars.map((bar) => (
            <CodexWindowBar key={bar.key} label={bar.label} window={bar.window} />
          ))}
        </div>
      )}
      {data && !hasBars && (
        <p className={styles.dim}>{t("account.no_usage_data", "暂无用量数据")}</p>
      )}
      {hasBars && (
        <button
          className={styles.history_btn}
          onClick={() => setHistoryOpen(true)}
          title={t("account.occupancy_subtitle_codex")}
        >
          {t("account.occupancy_history")}
        </button>
      )}
      <Presence when={Boolean(historyOpen)}>{historyOpen && <CodexUsageHistoryModal onClose={() => setHistoryOpen(false)} />}</Presence>
      <SectionFooter
        lastUpdated={lastUpdated}
        loading={loading}
        autoRefresh={autoRefresh}
        onAutoRefreshChange={onAutoRefreshChange}
        onRefresh={refresh}
      />
    </div>
  );
}

// ── dsh section ──────────────────────────────────────────────────────────────

/** dsh's card reports **money**, not a rate-limit window.
 *
 *  dsh publishes no quota of its own — it is a bring-your-own-key harness, so
 *  the only truthful number is what the provider behind the key says is left.
 *  That is why this section has no plan badge, no reset countdown and no
 *  occupancy-history button: none of those exist for a prepaid balance. */
function DshUsageSection() {
  const { t } = useTranslation();
  const { data, error, loading, lastUpdated, autoRefresh } = useUsageStore((s) => s.dsh);
  const load = useUsageStore((s) => s.load);
  const setAutoRefresh = useUsageStore((s) => s.setAutoRefresh);
  const [, setTick] = useState(0);

  useEffect(() => {
    const timer = setInterval(() => setTick((n) => n + 1), 30_000);
    return () => clearInterval(timer);
  }, []);

  const refresh = () => { load("dsh"); };
  const onAutoRefreshChange = (v: boolean) => setAutoRefresh("dsh", v);

  const balances = data?.balances ?? [];

  return (
    <div className={styles.tool_section}>
      <div className={styles.tool_header}>
        <DshIcon />
        <span className={styles.tool_name}>dsh</span>
      </div>
      {!data && !error && <UsageSectionSkeleton />}
      {error && (
        <div className={styles.error}>
          <p>{error}</p>
          <button className={styles.retry} onClick={refresh}>{t("account.retry")}</button>
        </div>
      )}
      {balances.length > 0 && (
        <div className={styles.bars}>
          {balances.map((b) => (
            <DshBalanceRow key={b.provider} balance={b} />
          ))}
        </div>
      )}
      {data && balances.length === 0 && (
        <p className={styles.dim}>{t("account.dsh_no_keys")}</p>
      )}
      <SectionFooter
        lastUpdated={lastUpdated}
        loading={loading}
        autoRefresh={autoRefresh}
        onAutoRefreshChange={onAutoRefreshChange}
        onRefresh={refresh}
      />
    </div>
  );
}

// ── Antigravity (agy) section ───────────────────────────────────────────────

/** One agy quota window. agy reports what is *left*; core turns that into the
 *  used share every other bar shows. A window nothing has been charged to has
 *  no reset time. */
function AgyWindowBar({ bar }: { bar: AgyUsageBar }) {
  const { t } = useTranslation();
  const pct = Math.round(bar.utilization * 100);
  return (
    <div className={styles.usage_item}>
      <div className={styles.usage_header}>
        <span className={styles.usage_label}>{bar.label}</span>
        <span className={styles.usage_pct}>{pct}%</span>
      </div>
      <div className={styles.bar_track}>
        <div className={fillClass(pct)} style={{ width: `${Math.min(pct, 100)}%` }} />
      </div>
      {bar.resetsAt && (
        <div className={styles.usage_footer}>
          <span className={styles.usage_reset}>
            {t("account.resets_in", { t: formatResetIn(bar.resetsAt, t) })}
          </span>
        </div>
      )}
    </div>
  );
}

function AgyUsageSection() {
  const { t } = useTranslation();
  const { data, error, loading, lastUpdated, autoRefresh } = useUsageStore((s) => s.agy);
  const load = useUsageStore((s) => s.load);
  const setAutoRefresh = useUsageStore((s) => s.setAutoRefresh);
  const [, setTick] = useState(0);

  useEffect(() => {
    const timer = setInterval(() => setTick((n) => n + 1), 30_000);
    return () => clearInterval(timer);
  }, []);

  const refresh = () => { load("agy"); };
  const onAutoRefreshChange = (v: boolean) => setAutoRefresh("agy", v);

  const bars = data?.bars ?? [];
  const credits = data?.balances ?? [];

  return (
    <div className={styles.tool_section}>
      <div className={styles.tool_header}>
        <GeminiIcon />
        <span className={styles.tool_name}>Antigravity</span>
      </div>
      {data?.email && (
        <div className={styles.account_line} title={t("account.email")}>
          {data.email}
        </div>
      )}
      {!data && !error && <UsageSectionSkeleton />}
      {error && (
        <div className={styles.error}>
          <p>{error}</p>
          <button className={styles.retry} onClick={refresh}>{t("account.retry")}</button>
        </div>
      )}
      {bars.length > 0 && (
        <div className={styles.bars}>
          {bars.map((b) => (
            <AgyWindowBar key={b.label} bar={b} />
          ))}
        </div>
      )}
      {credits.map((c) => (
        <div key={c.label} className={styles.usage_header}>
          <span className={styles.usage_label}>{c.label}</span>
          <span className={styles.usage_pct}>{c.amount}</span>
        </div>
      ))}
      {data && bars.length === 0 && (
        <p className={styles.dim}>{t("account.no_usage_data", "暂无用量数据")}</p>
      )}
      <SectionFooter
        lastUpdated={lastUpdated}
        loading={loading}
        autoRefresh={autoRefresh}
        onAutoRefreshChange={onAutoRefreshChange}
        onRefresh={refresh}
      />
    </div>
  );
}

// ── Rail popover ─────────────────────────────────────────────────────────────

const POPOVER_MARGIN = 8;

/** CSS `bottom` for the rail popover: aligned with the tile's bottom edge,
 *  but never so high that a panel `height` px tall leaves the window's top. */
export function popoverBottom(anchorBottom: number, height: number, viewport: number): number {
  const aligned = viewport - anchorBottom;
  const highestFitting = viewport - POPOVER_MARGIN - height;
  return Math.max(POPOVER_MARGIN, Math.min(aligned, highestFitting));
}

/** The full usage panel, floated beside the rail tile that opened it. Portaled
 *  to the body because the rail clips its overflow. The history modals the
 *  sections open are React children of the panel, so their clicks stop at the
 *  panel instead of reaching the backdrop and closing everything. */
function UsageDetailsPopover({
  anchor,
  onClose,
  children,
}: {
  anchor: DOMRect | null;
  onClose: () => void;
  children: React.ReactNode;
}) {
  const { t } = useTranslation();
  const exiting = useExiting();
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      // Escape closes an open history modal first, not both at once.
      if (document.querySelector("[data-usage-history]")) return;
      onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);
  // The panel's height is only known after its sections mount (and changes as
  // their data loads), so measure it and slide the panel down when bottom-
  // aligning it with the tile would push its top out of the window.
  const panelRef = useRef<HTMLDivElement>(null);
  const [height, setHeight] = useState(0);
  useLayoutEffect(() => {
    const el = panelRef.current;
    if (!el) return;
    setHeight(el.offsetHeight);
    const ro = new ResizeObserver(() => setHeight(el.offsetHeight));
    ro.observe(el);
    return () => ro.disconnect();
  }, []);
  const style: React.CSSProperties = anchor
    ? { left: anchor.right + 8, bottom: popoverBottom(anchor.bottom, height, window.innerHeight) }
    : { left: 72, bottom: 8 };
  return createPortal(
    <div className={styles.popover_backdrop} data-exiting={exiting || undefined} onClick={onClose}>
      <div
        ref={panelRef}
        className={styles.popover}
        style={style}
        role="dialog"
        aria-label={t("account.usage")}
        onClick={(e) => e.stopPropagation()}
      >
        <div className={styles.popover_title}>{t("account.usage")}</div>
        <div className={styles.content}>{children}</div>
      </div>
    </div>,
    document.body,
  );
}

// ── Main panel ───────────────────────────────────────────────────────────────

interface DetectedTools {
  cli: boolean;
  vscode: boolean;
  jetbrains: boolean;
  desktop: boolean;
  codex: boolean;
}

interface SetupStatus {
  detected_tools: DetectedTools;
  [key: string]: unknown;
}

export function UsagePanel() {
  const { t } = useTranslation();
  const [hasClaude, setHasClaude] = useState(true);
  const [hasCodex, setHasCodex] = useState(false);
  // dsh is not in `detected_tools` (that struct predates it and describes
  // Claude's install surfaces plus codex). Its own registry entry already
  // answers the question — `available` is gated on the binary existing and
  // `enabled` on the settings toggle — so the section follows the same rule
  // the launcher uses rather than growing a second detection path.
  const [hasDsh, setHasDsh] = useState(false);
  // agy follows the same registry rule as dsh.
  const [hasAgy, setHasAgy] = useState(false);
  // Which sections exist is only known once both probes below answer; until
  // then the details panel shows a placeholder instead of the default set
  // (Claude only), which used to grow Codex / dsh sections in late.
  const [setupResolved, setSetupResolved] = useState(false);
  const [sourcesResolved, setSourcesResolved] = useState(false);
  const ring = useUsageRing();
  const tileRef = useRef<HTMLDivElement>(null);
  const [detailsOpen, setDetailsOpen] = useState(false);
  const [anchor, setAnchor] = useState<DOMRect | null>(null);
  // The ring is null both before the first answer and when the answers carry
  // no usage windows (e.g. API-key auth). Only a source that has never landed
  // data and is fetching right now counts as loading; refreshes on top of an
  // existing answer do not, so the "—" for genuinely-no-data never flickers.
  const claudeFirstLoad = useUsageStore((s) => s.claude.loading && s.claude.lastUpdated === null);
  const codexFirstLoad = useUsageStore((s) => s.codex.loading && s.codex.lastUpdated === null);
  const ringLoading = useDelayedFlag(
    !ring && ((hasClaude && claudeFirstLoad) || ((hasCodex || !setupResolved) && codexFirstLoad)),
  );
  // The sidebar shows only a summary, so load the sources up front
  // rather than waiting for the details popover to mount the sections.
  const loadUsage = useUsageStore((s) => s.load);
  useEffect(() => {
    if (hasClaude) loadUsage("claude");
    if (hasCodex) loadUsage("codex");
    if (hasDsh) loadUsage("dsh");
    if (hasAgy) loadUsage("agy");
  }, [hasClaude, hasCodex, hasDsh, hasAgy, loadUsage]);

  useEffect(() => {
    invoke<SetupStatus>("check_setup_status")
      .then((s) => {
        const tools = s.detected_tools;
        setHasClaude(tools.cli || tools.vscode || tools.jetbrains || tools.desktop);
        setHasCodex(tools.codex);
      })
      .catch(() => {})
      .finally(() => setSetupResolved(true));
    invoke<SourceInfo[]>("get_sources_config")
      .then((sources) => {
        setHasDsh(sources.some((s) => s.name === "dsh" && s.enabled && s.available));
        setHasAgy(sources.some((s) => s.name === "agy" && s.enabled && s.available));
      })
      .catch(() => {})
      .finally(() => setSourcesResolved(true));
  }, []);

  if (!hasClaude && !hasCodex && !hasDsh && !hasAgy) return null;

  const sections =
    !setupResolved || !sourcesResolved ? (
      <SkeletonCard height={110} />
    ) : (
      <>
        {hasClaude && <ClaudeUsageSection />}
        {hasCodex && <CodexUsageSection />}
        {hasDsh && <DshUsageSection />}
        {hasAgy && <AgyUsageSection />}
      </>
    );

  // The sidebar has no room for the sections themselves, so clicking
  // the summary opens the full panel (per-window bars, refresh, history
  // charts) as a popover beside the sidebar.
  const openDetails = () => {
    setAnchor(tileRef.current?.getBoundingClientRect() ?? null);
    setDetailsOpen((v) => !v);
  };
  const popover = (
    <Presence when={detailsOpen}>
      {detailsOpen && (
        <UsageDetailsPopover anchor={anchor} onClose={() => setDetailsOpen(false)}>
          {sections}
        </UsageDetailsPopover>
      )}
    </Presence>
  );
  const tooltip = ring
    ? `${t("account.usage")} — ${ring.topSource} ${Math.round(ring.overall)}%\n${ring.sources
        .map((s) => `${s.name}: ${Math.round(s.percent)}%`)
        .join("\n")}\n${t("account.usage_open_details")}`
    : ringLoading
      ? t("account.loading")
      : t("account.no_usage_data");

  // Sidebar card: the headline percent, then one thin bar per source.
  return (
    <div ref={tileRef} className={styles.rail_anchor}>
      <button
        type="button"
        className={`${stat.card} ${stat.clickable}`}
        title={tooltip}
        onClick={openDetails}
      >
        <span className={stat.caption}>{t("account.usage")}</span>
        <span className={`${stat.value} ${stat.value_accent}`}>
          {ring ? `${Math.round(ring.overall)}%` : ringLoading ? <SkeletonNumber width={28} /> : "—"}
        </span>
        {ring && (
          <span className={stat.sources}>
            {ring.sources.map((src) => (
              <span key={src.name} className={stat.source}>
                <span className={stat.source_head}>
                  <span className={stat.source_name}>{src.name}</span>
                  <span>{Math.round(src.percent)}%</span>
                </span>
                <span className={stat.source_bar}>
                  <span
                    className={stat.source_fill}
                    style={{ width: `${Math.min(100, Math.max(0, src.percent))}%`, display: "block" }}
                  />
                </span>
              </span>
            ))}
          </span>
        )}
      </button>
      {popover}
    </div>
  );
}
