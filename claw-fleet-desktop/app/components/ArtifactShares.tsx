import { invoke } from "@tauri-apps/api/core";
import { Link2, X } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";

import {
  activeShares,
  creatorOf,
  liveItemCount,
  SHARE_EXPIRIES,
  shareLinkHref,
  type ShareExpiry,
  type ShareLink,
} from "../artifactShare";
import { CopyButton } from "./CopyButton";
import { Spinner } from "./loading";
import styles from "./ArtifactsView.module.css";
import dialogStyles from "./ArtifactShareDialog.module.css";

type T = ReturnType<typeof useTranslation>["t"];

/**
 * Read-only public share links — the web build only (callers gate on
 * `isWebBuild()`). A link holds one artifact or a package of several; agents
 * can mint them too (`fleet__artifact action=share`), so every row says who
 * made it.
 *
 * The expiry never has a preselected value: a link that outlives its purpose
 * is the risk here, so the user has to say how long it should live before the
 * create button wakes up.
 */

function createShare(artifactIds: string[], title: string | null, expiry: ShareExpiry) {
  return invoke<ShareLink>("create_artifact_share", { artifactIds, title, expiry });
}

/** Revoke with a confirm; resolves true when the link is gone. */
async function confirmAndRevoke(t: T, token: string): Promise<boolean> {
  if (!window.confirm(t("artifacts.share_revoke_confirm", "撤销这条分享链接？已拿到链接的人将无法再打开。"))) {
    return false;
  }
  await invoke("revoke_artifact_share", { token });
  return true;
}

/** Spelled out per value so the locale-key scanner sees every literal key. */
function expiryLabel(t: T, value: ShareExpiry): string {
  switch (value) {
    case "1d":
      return t("artifacts.share_expiry_1d", "1 天");
    case "7d":
      return t("artifacts.share_expiry_7d", "7 天");
    case "30d":
      return t("artifacts.share_expiry_30d", "30 天");
    case "never":
      return t("artifacts.share_expiry_never", "永久");
  }
}

function creatorLabel(t: T, link: ShareLink): string {
  const c = creatorOf(link);
  switch (c.kind) {
    case "agent":
      return c.session
        ? t("artifacts.share_by_agent_session", "Agent {{session}} 创建", { session: c.session })
        : t("artifacts.share_by_agent", "Agent 创建");
    case "cli":
      return t("artifacts.share_by_cli", "命令行创建");
    default:
      return t("artifacts.share_by_you", "你创建");
  }
}

function expiresText(t: T, link: ShareLink): string {
  return link.expiresMs === null
    ? t("artifacts.share_never_expires", "永不过期")
    : t("artifacts.share_expires_at", "{{time}} 过期", { time: new Date(link.expiresMs).toLocaleString() });
}

/** One link: title, file count, creator, expiry, the address, copy, revoke. */
export function ShareLinkRow({
  link,
  fresh,
  revoking,
  disabled,
  onRevoke,
}: {
  link: ShareLink;
  fresh?: boolean;
  revoking?: boolean;
  disabled?: boolean;
  onRevoke: () => void;
}) {
  const { t } = useTranslation();
  const href = shareLinkHref(link, window.location.origin);
  return (
    <div className={`${styles.share_row} ${fresh ? styles.version_row_on : ""}`}>
      <div className={styles.share_row_head}>
        <span className={styles.share_row_title} title={link.title}>
          {link.title || t("artifacts.share_untitled", "未命名分享")}
        </span>
        <span className={styles.version_size}>
          {t("artifacts.share_item_count", "{{count}} 个文件", { count: liveItemCount(link) })}
          {" · "}
          {creatorLabel(t, link)}
          {" · "}
          {expiresText(t, link)}
        </span>
      </div>
      <div className={styles.share_row_link}>
        <a className={styles.share_url} href={href} target="_blank" rel="noreferrer" title={href}>
          {href}
        </a>
        <CopyButton text={href} label={t("artifacts.share_copy", "复制链接")} />
        <button
          type="button"
          className={styles.version_restore}
          disabled={disabled}
          aria-busy={revoking}
          onClick={onRevoke}
        >
          {revoking && <Spinner size={12} />}
          {t("artifacts.share_revoke", "撤销")}
        </button>
      </div>
    </div>
  );
}

/** The required expiry chips. */
function ExpiryPicker({ value, onChange }: { value: ShareExpiry | null; onChange: (v: ShareExpiry) => void }) {
  const { t } = useTranslation();
  return (
    <>
      <span className={styles.share_label}>{t("artifacts.share_expiry_label", "有效期")}</span>
      {SHARE_EXPIRIES.map((v) => (
        <button
          key={v}
          type="button"
          role="radio"
          aria-checked={value === v}
          className={`${styles.version_restore} ${value === v ? styles.share_choice_on : ""}`}
          onClick={() => onChange(v)}
        >
          {expiryLabel(t, v)}
        </button>
      ))}
    </>
  );
}

/** Load links (one artifact's, or all) and revoke them in place. */
function useShareList(artifactId: string | null, onError: (msg: string | null) => void) {
  const { t } = useTranslation();
  const [links, setLinks] = useState<ShareLink[] | null>(null);
  const [revoking, setRevoking] = useState<string | null>(null);

  useEffect(() => {
    let alive = true;
    setLinks(null);
    invoke<ShareLink[] | null>("list_artifact_shares", artifactId ? { id: artifactId } : {})
      .then((list) => {
        if (alive) setLinks(list ?? []);
      })
      .catch((e) => {
        if (!alive) return;
        setLinks([]);
        onError(t("artifacts.share_load_failed", "读取分享链接失败：{{error}}", { error: String(e) }));
      });
    return () => {
      alive = false;
    };
    // `onError` is a fresh closure every parent render; refetching on it would loop.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [artifactId]);

  const revoke = useCallback(
    async (token: string) => {
      if (revoking) return;
      setRevoking(token);
      try {
        if (await confirmAndRevoke(t, token)) {
          setLinks((prev) => (prev ?? []).filter((l) => l.token !== token));
          onError(null);
        }
      } catch (e) {
        onError(t("artifacts.share_revoke_failed", "撤销分享链接失败：{{error}}", { error: String(e) }));
      } finally {
        setRevoking(null);
      }
    },
    [revoking, t, onError],
  );

  const shown = links === null ? null : activeShares(links, Date.now());
  return { shown, setLinks, revoking, revoke };
}

/** The share panel in one artifact's detail pane: links containing it, and a one-file link maker. */
export function ArtifactShares({
  artifactId,
  onError,
}: {
  artifactId: string;
  onError: (msg: string | null) => void;
}) {
  const { t } = useTranslation();
  const { shown, setLinks, revoking, revoke } = useShareList(artifactId, onError);
  const [expiry, setExpiry] = useState<ShareExpiry | null>(null);
  const [creating, setCreating] = useState(false);
  // The link just minted, highlighted so "where is my link" has an answer.
  const [fresh, setFresh] = useState<string | null>(null);

  useEffect(() => {
    setExpiry(null);
    setFresh(null);
  }, [artifactId]);

  const create = async () => {
    if (!expiry || creating) return;
    setCreating(true);
    try {
      const link = await createShare([artifactId], null, expiry);
      setLinks((prev) => [link, ...(prev ?? [])]);
      setFresh(link.token);
      setExpiry(null);
      onError(null);
    } catch (e) {
      onError(t("artifacts.share_create_failed", "生成分享链接失败：{{error}}", { error: String(e) }));
    } finally {
      setCreating(false);
    }
  };

  return (
    <div className={styles.versions}>
      <div className={styles.versions_head}>
        <Link2 size={13} strokeWidth={1.5} />
        <span>{t("artifacts.share_title", "只读分享链接")}</span>
      </div>
      <div className={styles.share_hint}>
        {t("artifacts.share_hint", "拿到链接的任何人都能查看这份产出（只读，无需登录）。")}
      </div>

      {shown === null ? (
        <Spinner size={12} label={t("loading")} />
      ) : shown.length === 0 ? (
        <div className={styles.share_hint}>{t("artifacts.share_empty", "还没有生效中的分享链接。")}</div>
      ) : (
        shown.map((link) => (
          <ShareLinkRow
            key={link.token}
            link={link}
            fresh={fresh === link.token}
            revoking={revoking === link.token}
            disabled={revoking !== null}
            onRevoke={() => void revoke(link.token)}
          />
        ))
      )}

      <div className={styles.share_create} role="radiogroup" aria-label={t("artifacts.share_expiry_label", "有效期")}>
        <ExpiryPicker value={expiry} onChange={setExpiry} />
        <button
          type="button"
          className={styles.action}
          disabled={expiry === null || creating}
          onClick={() => void create()}
        >
          {creating && <Spinner size={12} />}
          {creating ? t("artifacts.share_creating", "生成中…") : t("artifacts.share_create", "生成链接")}
        </button>
      </div>
    </div>
  );
}

function useEscape(onClose: () => void) {
  useEffect(() => {
    const handler = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
  }, [onClose]);
}

function DialogFrame({ title, onClose, children }: { title: string; onClose: () => void; children: React.ReactNode }) {
  const { t } = useTranslation();
  useEscape(onClose);
  return (
    <div className={dialogStyles.overlay} onClick={onClose}>
      <div
        className={dialogStyles.dialog}
        role="dialog"
        aria-modal="true"
        aria-label={title}
        onClick={(e) => e.stopPropagation()}
      >
        <div className={dialogStyles.head}>
          <span className={dialogStyles.title}>{title}</span>
          <button type="button" className={dialogStyles.close} onClick={onClose} aria-label={t("common.close", "关闭")}>
            <X size={14} strokeWidth={1.5} />
          </button>
        </div>
        {children}
      </div>
    </div>
  );
}

/**
 * The one-artifact share panel as a dialog, for surfaces that have no detail
 * pane to host it inline (the Library page's reader and the rail cards, via
 * their ⋯ menu). Same panel, so the two entries cannot drift.
 */
export function ArtifactShareDialog({
  artifactId,
  title,
  onClose,
}: {
  artifactId: string;
  title: string;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const [error, setError] = useState<string | null>(null);
  return (
    <DialogFrame title={t("artifacts.share_dialog_title", "分享「{{title}}」", { title })} onClose={onClose}>
      <ArtifactShares artifactId={artifactId} onError={setError} />
      {error && <div className={styles.error_line}>{error}</div>}
    </DialogFrame>
  );
}

/** "分享所选": one package link for the checked artifacts. */
export function ShareSelectedDialog({
  artifactIds,
  defaultTitle,
  onClose,
}: {
  artifactIds: string[];
  defaultTitle: string;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const [title, setTitle] = useState("");
  const [expiry, setExpiry] = useState<ShareExpiry | null>(null);
  const [creating, setCreating] = useState(false);
  const [created, setCreated] = useState<ShareLink | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [revoking, setRevoking] = useState(false);

  const create = async () => {
    if (!expiry || creating) return;
    setCreating(true);
    setError(null);
    try {
      setCreated(await createShare(artifactIds, title.trim() || null, expiry));
    } catch (e) {
      setError(t("artifacts.share_create_failed", "生成分享链接失败：{{error}}", { error: String(e) }));
    } finally {
      setCreating(false);
    }
  };

  return (
    <DialogFrame
      title={t("artifacts.share_selected_title", "分享 {{count}} 份产出", { count: artifactIds.length })}
      onClose={onClose}
    >
      <div className={styles.share_hint}>
        {t("artifacts.share_package_hint", "生成一个只读链接，拿到链接的人无需登录即可预览和下载这些文件（含一键打包下载）。")}
      </div>
      {created ? (
        <ShareLinkRow
          link={created}
          fresh
          revoking={revoking}
          disabled={revoking}
          onRevoke={() => {
            setRevoking(true);
            confirmAndRevoke(t, created.token)
              .then((gone) => gone && onClose())
              .catch((e) =>
                setError(t("artifacts.share_revoke_failed", "撤销分享链接失败：{{error}}", { error: String(e) })),
              )
              .finally(() => setRevoking(false));
          }}
        />
      ) : (
        <>
          <label className={dialogStyles.field}>
            <span className={styles.share_label}>{t("artifacts.share_package_title", "标题")}</span>
            <input
              className={dialogStyles.input}
              value={title}
              placeholder={defaultTitle}
              maxLength={200}
              onChange={(e) => setTitle(e.target.value)}
            />
          </label>
          <div className={styles.share_create} role="radiogroup" aria-label={t("artifacts.share_expiry_label", "有效期")}>
            <ExpiryPicker value={expiry} onChange={setExpiry} />
          </div>
          <div className={dialogStyles.actions}>
            <button type="button" className={styles.action} onClick={onClose}>
              {t("cancel", "取消")}
            </button>
            <button
              type="button"
              className={styles.action}
              disabled={expiry === null || creating}
              onClick={() => void create()}
            >
              {creating && <Spinner size={12} />}
              {creating ? t("artifacts.share_creating", "生成中…") : t("artifacts.share_create", "生成链接")}
            </button>
          </div>
        </>
      )}
      {error && <div className={styles.error_line}>{error}</div>}
    </DialogFrame>
  );
}

/** Every active link — the user's and the agents' — with revoke. */
export function ShareManagerDialog({ onClose }: { onClose: () => void }) {
  const { t } = useTranslation();
  const [error, setError] = useState<string | null>(null);
  const { shown, revoking, revoke } = useShareList(null, setError);
  return (
    <DialogFrame title={t("artifacts.share_manage_title", "分享链接管理")} onClose={onClose}>
      <div className={styles.share_hint}>
        {t("artifacts.share_manage_hint", "所有生效中的只读分享链接，包括 Agent 创建的。撤销后立即失效。")}
      </div>
      <div className={dialogStyles.list}>
        {shown === null ? (
          <Spinner size={12} label={t("loading")} />
        ) : shown.length === 0 ? (
          <div className={styles.share_hint}>{t("artifacts.share_empty", "还没有生效中的分享链接。")}</div>
        ) : (
          shown.map((link) => (
            <ShareLinkRow
              key={link.token}
              link={link}
              revoking={revoking === link.token}
              disabled={revoking !== null}
              onRevoke={() => void revoke(link.token)}
            />
          ))
        )}
      </div>
      {error && <div className={styles.error_line}>{error}</div>}
    </DialogFrame>
  );
}
