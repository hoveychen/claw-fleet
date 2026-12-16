import { invoke } from "@tauri-apps/api/core";
import { Link2 } from "lucide-react";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";

import {
  activeShares,
  SHARE_EXPIRIES,
  shareLinkHref,
  type ShareExpiry,
  type ShareLink,
} from "../artifactShare";
import { CopyButton } from "./CopyButton";
import { Spinner } from "./loading";
import styles from "./ArtifactsView.module.css";

/**
 * Read-only public share links for one artifact — the web build only (the
 * caller gates on `isWebBuild()`).
 *
 * The expiry has no preselected value on purpose: a link that outlives its
 * purpose is the risk here, so the user has to say how long it should live
 * before the create button wakes up.
 */
export function ArtifactShares({
  artifactId,
  onError,
}: {
  artifactId: string;
  onError: (msg: string | null) => void;
}) {
  const { t } = useTranslation();
  const [links, setLinks] = useState<ShareLink[] | null>(null);
  const [expiry, setExpiry] = useState<ShareExpiry | null>(null);
  const [creating, setCreating] = useState(false);
  const [revoking, setRevoking] = useState<string | null>(null);
  // The link just minted, highlighted so "where is my link" has an answer.
  const [fresh, setFresh] = useState<string | null>(null);

  useEffect(() => {
    let alive = true;
    setLinks(null);
    setExpiry(null);
    setFresh(null);
    invoke<ShareLink[] | null>("list_artifact_shares", { id: artifactId })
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

  const create = async () => {
    if (!expiry || creating) return;
    setCreating(true);
    try {
      const link = await invoke<ShareLink>("create_artifact_share", { artifactId, expiry });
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

  const revoke = async (token: string) => {
    if (revoking) return;
    if (!window.confirm(t("artifacts.share_revoke_confirm", "撤销这条分享链接？已拿到链接的人将无法再打开。"))) {
      return;
    }
    setRevoking(token);
    try {
      await invoke("revoke_artifact_share", { token });
      setLinks((prev) => (prev ?? []).filter((l) => l.token !== token));
      onError(null);
    } catch (e) {
      onError(t("artifacts.share_revoke_failed", "撤销分享链接失败：{{error}}", { error: String(e) }));
    } finally {
      setRevoking(null);
    }
  };

  const shown = links === null ? null : activeShares(links, Date.now());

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
        shown.map((link) => {
          const href = shareLinkHref(link, window.location.origin);
          return (
            <div
              key={link.token}
              className={`${styles.version_row} ${fresh === link.token ? styles.version_row_on : ""}`}
            >
              <a className={styles.share_url} href={href} target="_blank" rel="noreferrer" title={href}>
                {href}
              </a>
              <span className={styles.version_size}>
                {link.expiresMs === null
                  ? t("artifacts.share_never_expires", "永不过期")
                  : t("artifacts.share_expires_at", "{{time}} 过期", {
                      time: new Date(link.expiresMs).toLocaleString(),
                    })}
              </span>
              <CopyButton text={href} label={t("artifacts.share_copy", "复制链接")} />
              <button
                type="button"
                className={styles.version_restore}
                disabled={revoking !== null}
                aria-busy={revoking === link.token}
                onClick={() => void revoke(link.token)}
              >
                {revoking === link.token && <Spinner size={12} />}
                {t("artifacts.share_revoke", "撤销")}
              </button>
            </div>
          );
        })
      )}

      <div className={styles.share_create} role="radiogroup" aria-label={t("artifacts.share_expiry_label", "有效期")}>
        <span className={styles.share_label}>{t("artifacts.share_expiry_label", "有效期")}</span>
        {SHARE_EXPIRIES.map((value) => (
          <button
            key={value}
            type="button"
            role="radio"
            aria-checked={expiry === value}
            className={`${styles.version_restore} ${expiry === value ? styles.share_choice_on : ""}`}
            onClick={() => setExpiry(value)}
          >
            {expiryLabel(t, value)}
          </button>
        ))}
        <button
          type="button"
          className={styles.action}
          disabled={expiry === null || creating}
          onClick={() => void create()}
        >
          {creating && <Spinner size={12} />}
          {creating
            ? t("artifacts.share_creating", "生成中…")
            : t("artifacts.share_create", "生成链接")}
        </button>
      </div>
    </div>
  );
}

/** Spelled out per value so the locale-key scanner sees every literal key. */
function expiryLabel(t: (key: string, fallback: string) => string, value: ShareExpiry): string {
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
