// Bottom sheet for an artifact's read-only public share links: create one with
// an expiry the user must pick (no preselected default), and copy or revoke
// the active ones. Data comes from artifactShares.ts.

import { useCallback, useEffect, useState } from "react";
import { X } from "lucide-react";
import { t } from "../i18n";
import { useConfirm } from "../confirmDialog";
import { useHistoryLayer } from "../useNavStack";
import type { FleetTransport } from "../transport";
import {
  SHARE_EXPIRIES,
  createShare,
  listShares,
  resolveShareUrl,
  revokeShare,
  type ShareExpiry,
  type ShareLink,
} from "../artifactShares";
import { CopyButton } from "./CopyButton";
import styles from "./ArtifactShareSheet.module.css";

function expiryLabel(e: ShareExpiry): string {
  switch (e) {
    case "1d":
      return t("1 天");
    case "7d":
      return t("7 天");
    case "30d":
      return t("30 天");
    case "never":
      return t("永不过期");
  }
}

function expiresText(link: ShareLink): string {
  return link.expiresMs == null
    ? t("永不过期")
    : t("到期：{0}", new Date(link.expiresMs).toLocaleString());
}

function errText(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

/** One link: the address (or bare path plus a hint), copy, and revoke. */
function ShareRow({
  link,
  httpOrigin,
  onRevoke,
  revoking,
}: {
  link: ShareLink;
  httpOrigin: string | null | undefined;
  onRevoke?: () => void;
  revoking?: boolean;
}) {
  const resolved = resolveShareUrl(link, httpOrigin);
  const text = resolved.kind === "url" ? resolved.url : resolved.path;
  return (
    <div className={styles.link}>
      <div className={styles.linkLine}>
        <span className={styles.linkText}>{text}</span>
        <CopyButton text={text} className={styles.copy} />
      </div>
      {resolved.kind === "path" && (
        <div className={styles.hint}>
          {t("主机未配置公网地址（FLEET_PUBLIC_BASE_URL），请在路径前加上主机的公网地址")}
        </div>
      )}
      <div className={styles.linkMeta}>
        <span>{expiresText(link)}</span>
        {onRevoke && (
          <button className={styles.revoke} onClick={onRevoke} disabled={revoking}>
            {revoking ? t("撤销中…") : t("撤销链接")}
          </button>
        )}
      </div>
    </div>
  );
}

export function ArtifactShareSheet({
  artifactId,
  client,
  onClose,
}: {
  artifactId: string;
  client: FleetTransport | null;
  onClose: () => void;
}) {
  const confirm = useConfirm();
  // Hardware back closes the sheet before it closes the preview under it.
  useHistoryLayer(onClose);

  const [links, setLinks] = useState<ShareLink[] | null>(null);
  const [expiry, setExpiry] = useState<ShareExpiry | null>(null);
  const [creating, setCreating] = useState(false);
  const [created, setCreated] = useState<ShareLink | null>(null);
  const [revoking, setRevoking] = useState<string | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const httpOrigin = client?.httpOrigin;

  useEffect(() => {
    if (!client) return;
    let alive = true;
    listShares(client, artifactId)
      .then((ls) => alive && setLinks(ls))
      .catch((e) => {
        if (!alive) return;
        setLinks([]);
        setErr(errText(e));
      });
    return () => {
      alive = false;
    };
  }, [client, artifactId]);

  const create = useCallback(async () => {
    if (!client || !expiry) return;
    setCreating(true);
    setErr(null);
    try {
      const link = await createShare(client, artifactId, expiry);
      setCreated(link);
      setLinks((prev) => [link, ...(prev ?? []).filter((l) => l.token !== link.token)]);
      // Picking again is required for the next link, like the first time.
      setExpiry(null);
    } catch (e) {
      setErr(errText(e));
    } finally {
      setCreating(false);
    }
  }, [client, artifactId, expiry]);

  const revoke = useCallback(
    async (token: string) => {
      if (!client) return;
      if (!(await confirm(t("撤销后这个链接立刻失效，确定？")))) return;
      setRevoking(token);
      setErr(null);
      try {
        await revokeShare(client, token);
        setLinks((prev) => (prev ?? []).filter((l) => l.token !== token));
        setCreated((c) => (c?.token === token ? null : c));
      } catch (e) {
        setErr(errText(e));
      } finally {
        setRevoking(null);
      }
    },
    [client, confirm],
  );

  // The just-created link is shown on its own above the list; don't repeat it.
  const others = (links ?? []).filter((l) => l.token !== created?.token);

  return (
    <div className={styles.backdrop} onClick={onClose}>
      <div
        className={styles.sheet}
        role="dialog"
        aria-modal="true"
        aria-label={t("分享链接")}
        onClick={(e) => e.stopPropagation()}
      >
        <div className={styles.head}>
          <span className={styles.title}>{t("分享链接")}</span>
          <button className={styles.close} onClick={onClose} aria-label={t("关闭")}>
            <X size={18} />
          </button>
        </div>
        <div className={styles.sub}>{t("拿到链接的人无需登录即可只读查看这份产出。")}</div>

        <div className={styles.label}>{t("有效期")}</div>
        <div className={styles.expiries} role="radiogroup" aria-label={t("有效期")}>
          {SHARE_EXPIRIES.map((e) => (
            <button
              key={e}
              role="radio"
              aria-checked={expiry === e}
              className={`${styles.chip} ${expiry === e ? styles.chipOn : ""}`}
              onClick={() => setExpiry(e)}
            >
              {expiryLabel(e)}
            </button>
          ))}
        </div>
        <button
          className={styles.create}
          disabled={!client || !expiry || creating}
          onClick={() => void create()}
        >
          {creating ? t("创建中…") : expiry ? t("创建链接") : t("先选有效期")}
        </button>

        {err && <div className={styles.error}>{err}</div>}

        {created && (
          <ShareRow
            link={created}
            httpOrigin={httpOrigin}
            onRevoke={() => void revoke(created.token)}
            revoking={revoking === created.token}
          />
        )}

        <div className={styles.label}>{t("已有链接")}</div>
        <div className={styles.list}>
          {links == null ? (
            <div className={styles.empty}>{t("加载中…")}</div>
          ) : others.length === 0 ? (
            <div className={styles.empty}>{created ? t("没有其他链接") : t("还没有分享链接")}</div>
          ) : (
            others.map((l) => (
              <ShareRow
                key={l.token}
                link={l}
                httpOrigin={httpOrigin}
                onRevoke={() => void revoke(l.token)}
                revoking={revoking === l.token}
              />
            ))
          )}
        </div>
      </div>
    </div>
  );
}
