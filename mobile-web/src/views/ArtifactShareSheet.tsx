// Bottom sheets for read-only public share links. A link shares a package of
// one or more artifacts under a title; data comes from artifactShares.ts.
//
// One sheet body, three entry points:
// - `ArtifactShareSheet`: from an artifact's preview — create a link for that
//   one artifact, and list the links that contain it.
// - `SelectionShareSheet`: from the library's multi-select — create one link
//   for the selected artifacts, with an optional title.
// - `ShareManagerSheet`: every active link, whoever made it (agents can mint
//   links too, so each row says who did).
//
// Creating always makes the user pick an expiry: there is no preselected
// default, and the create button stays disabled until one is chosen.

import { useCallback, useEffect, useState } from "react";
import { X } from "lucide-react";
import { t } from "../i18n";
import { useConfirm } from "../confirmDialog";
import { useHistoryLayer } from "../useNavStack";
import type { FleetTransport } from "../transport";
import {
  SHARE_EXPIRIES,
  createShare,
  defaultShareTitle,
  listShares,
  resolveShareUrl,
  revokeShare,
  shareCreatorLabel,
  shareDisplayTitle,
  shareItemCountText,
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

/** One link: title, size, creator and expiry, the address (or bare path plus
 *  a hint) with copy, and revoke. */
export function ShareRow({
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
  const items = link.items ?? [];
  return (
    <div className={styles.link} data-share={link.token}>
      <div className={styles.linkTitle}>{shareDisplayTitle(link)}</div>
      {items.length > 1 && (
        <div className={styles.linkItems}>
          {items.map((i) => (i.missing ? t("{0}（已删除）", i.title || i.name) : i.title || i.name)).join("、")}
        </div>
      )}
      <div className={styles.linkFacts}>
        <span>{shareItemCountText(link)}</span>
        <span className={styles.creator} data-creator={link.creator?.kind ?? "ui"}>
          {shareCreatorLabel(link.creator)}
        </span>
      </div>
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

interface CreateSpec {
  artifactIds: string[];
  /** Shown as the title input's placeholder; undefined = no title input. */
  titlePlaceholder?: string;
  /** One link per opening: the form goes away once it has made one, so a
   *  second tap cannot mint a duplicate package. */
  once?: boolean;
}

/** Which links to list: one artifact's, or every active one. */
type ListSpec = { artifactId: string } | "all";

function ShareSheet({
  client,
  onClose,
  heading,
  sub,
  create,
  list,
  onCreated,
}: {
  client: FleetTransport | null;
  onClose: () => void;
  heading: string;
  sub?: string;
  create?: CreateSpec;
  /** Absent = no list, only what this sheet creates. */
  list?: ListSpec;
  onCreated?: (link: ShareLink) => void;
}) {
  const confirm = useConfirm();
  // Hardware back closes the sheet before whatever sits under it.
  useHistoryLayer(onClose);

  const [links, setLinks] = useState<ShareLink[] | null>(null);
  const [title, setTitle] = useState("");
  const [expiry, setExpiry] = useState<ShareExpiry | null>(null);
  const [creating, setCreating] = useState(false);
  const [created, setCreated] = useState<ShareLink | null>(null);
  const [revoking, setRevoking] = useState<string | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const httpOrigin = client?.httpOrigin;
  const listArtifactId = list && list !== "all" ? list.artifactId : undefined;
  const listing = !!list;

  useEffect(() => {
    if (!client || !listing) return;
    let alive = true;
    listShares(client, listArtifactId)
      .then((ls) => alive && setLinks(ls))
      .catch((e) => {
        if (!alive) return;
        setLinks([]);
        setErr(errText(e));
      });
    return () => {
      alive = false;
    };
  }, [client, listing, listArtifactId]);

  const createIds = create?.artifactIds;
  const doCreate = useCallback(async () => {
    if (!client || !expiry || !createIds?.length) return;
    setCreating(true);
    setErr(null);
    try {
      const link = await createShare(client, createIds, title, expiry);
      setCreated(link);
      setLinks((prev) => (prev ? [link, ...prev.filter((l) => l.token !== link.token)] : prev));
      // Picking again is required for the next link, like the first time.
      setExpiry(null);
      onCreated?.(link);
    } catch (e) {
      setErr(errText(e));
    } finally {
      setCreating(false);
    }
  }, [client, createIds, title, expiry, onCreated]);

  const revoke = useCallback(
    async (token: string) => {
      if (!client) return;
      if (!(await confirm(t("撤销后这个链接立刻失效，确定？")))) return;
      setRevoking(token);
      setErr(null);
      try {
        await revokeShare(client, token);
        setLinks((prev) => (prev ? prev.filter((l) => l.token !== token) : prev));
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
  const row = (l: ShareLink) => (
    <ShareRow
      key={l.token}
      link={l}
      httpOrigin={httpOrigin}
      onRevoke={() => void revoke(l.token)}
      revoking={revoking === l.token}
    />
  );

  return (
    <div className={styles.backdrop} onClick={onClose}>
      <div
        className={styles.sheet}
        role="dialog"
        aria-modal="true"
        aria-label={heading}
        onClick={(e) => e.stopPropagation()}
      >
        <div className={styles.head}>
          <span className={styles.title}>{heading}</span>
          <button className={styles.close} onClick={onClose} aria-label={t("关闭")}>
            <X size={18} />
          </button>
        </div>
        {sub && <div className={styles.sub}>{sub}</div>}

        {create && !(create.once && created) && (
          <>
            {create.titlePlaceholder !== undefined && (
              <>
                <div className={styles.label}>{t("标题")}</div>
                <input
                  className={styles.titleInput}
                  type="text"
                  value={title}
                  placeholder={create.titlePlaceholder}
                  maxLength={200}
                  onChange={(e) => setTitle(e.target.value)}
                />
              </>
            )}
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
              disabled={!client || !expiry || creating || !create.artifactIds.length}
              onClick={() => void doCreate()}
            >
              {creating ? t("创建中…") : expiry ? t("创建链接") : t("先选有效期")}
            </button>
          </>
        )}

        {err && <div className={styles.error}>{err}</div>}

        {created && row(created)}

        {list && (
          <>
            <div className={styles.label}>{create ? t("已有链接") : t("生效中的链接")}</div>
            <div className={styles.list}>
              {links == null ? (
                <div className={styles.empty}>{t("加载中…")}</div>
              ) : others.length === 0 ? (
                <div className={styles.empty}>{created ? t("没有其他链接") : t("还没有分享链接")}</div>
              ) : (
                others.map(row)
              )}
            </div>
          </>
        )}
      </div>
    </div>
  );
}

/** From an artifact's preview: share that one artifact, list its links. */
export function ArtifactShareSheet({
  artifactId,
  client,
  onClose,
}: {
  artifactId: string;
  client: FleetTransport | null;
  onClose: () => void;
}) {
  return (
    <ShareSheet
      client={client}
      onClose={onClose}
      heading={t("分享链接")}
      sub={t("拿到链接的人无需登录即可只读查看这份产出。")}
      create={{ artifactIds: [artifactId] }}
      list={{ artifactId }}
    />
  );
}

/** From the library's multi-select: one link for the selected artifacts. */
export function SelectionShareSheet({
  artifactIds,
  titles,
  client,
  onClose,
  onCreated,
}: {
  artifactIds: string[];
  /** The selected artifacts' titles, in order — for the default title. */
  titles: string[];
  client: FleetTransport | null;
  onClose: () => void;
  onCreated?: (link: ShareLink) => void;
}) {
  return (
    <ShareSheet
      client={client}
      onClose={onClose}
      heading={t("分享所选")}
      sub={t("拿到链接的人无需登录即可只读查看这 {0} 份产出。", artifactIds.length)}
      create={{ artifactIds, titlePlaceholder: defaultShareTitle(titles), once: true }}
      onCreated={onCreated}
    />
  );
}

/** Every active link, with who made it. */
export function ShareManagerSheet({
  client,
  onClose,
}: {
  client: FleetTransport | null;
  onClose: () => void;
}) {
  return (
    <ShareSheet
      client={client}
      onClose={onClose}
      heading={t("我的分享")}
      sub={t("所有还在生效的分享链接，包括 Agent 创建的。")}
      list="all"
    />
  );
}
