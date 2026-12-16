// Read-only public share links — one artifact or a titled package of several —
// over the relay methods
// `artifact_shares` / `artifact_share_create` / `artifact_share_revoke`
// (see claw-fleet-core/src/mobile_relay.rs).
//
// The host answers with a `path` ("/share/<token>") always and a full `url`
// only when it has FLEET_PUBLIC_BASE_URL configured. A phone on the relay does
// not know the Fleet server's public origin, so `resolveShareUrl` is the one
// place that decides what can honestly be shown as a link.

import { t } from "./i18n";
import type { FleetTransport } from "./transport";

/** How long a new link stays valid. There is deliberately no default: the
 *  sheet makes the user pick one before it will create anything. */
export type ShareExpiry = "1d" | "7d" | "30d" | "never";

export const SHARE_EXPIRIES: readonly ShareExpiry[] = ["1d", "7d", "30d", "never"];

/** Who minted a link. `agent` carries the session it ran in when known. */
export interface ShareCreator {
  kind: "ui" | "agent" | "cli";
  sessionId?: string;
}

/** One file in a share; `missing` once the artifact was deleted. */
export interface ShareItem {
  artifactId: string;
  title: string;
  name: string;
  sizeBytes: number;
  missing: boolean;
}

/** Mirrors the host's ShareLink (camelCase over the wire). */
export interface ShareLink {
  token: string;
  /** The package, in order. */
  artifactIds: string[];
  /** First item; kept by the host for single-artifact clients. */
  artifactId: string;
  title: string;
  items: ShareItem[];
  createdMs: number;
  /** Null = never expires. */
  expiresMs: number | null;
  revoked: boolean;
  creator: ShareCreator;
  /** Always "/share/<token>", relative to the Fleet server's origin. */
  path: string;
  /** Full public URL, only when the host knows its public base URL. */
  url: string | null;
}

/** Active links, newest first (the host filters and sorts). With an
 *  `artifactId`, only the links whose package contains it; without, all. */
export function listShares(client: FleetTransport, artifactId?: string): Promise<ShareLink[]> {
  return client.request<ShareLink[]>("artifact_shares", artifactId ? { id: artifactId } : {});
}

/** A blank or whitespace title is left out, so the host picks its default. */
export function createShare(
  client: FleetTransport,
  artifactIds: string[],
  title: string | null | undefined,
  expiry: ShareExpiry,
): Promise<ShareLink> {
  const trimmed = (title ?? "").trim();
  return client.request<ShareLink>("artifact_share_create", {
    artifactIds,
    ...(trimmed ? { title: trimmed } : {}),
    expiry,
  });
}

/** What the host names a package created without a title (mirrors
 *  `artifact_share::create`): the first item's title, plus "+N" for the rest.
 *  Used as the title input's placeholder, so leaving it blank is honest. */
export function defaultShareTitle(titles: string[]): string {
  const first = titles[0] ?? "";
  return titles.length > 1 ? `${first} +${titles.length - 1}` : first;
}

/** Who made the link, as the list labels it. */
export function shareCreatorLabel(creator: ShareCreator | null | undefined): string {
  switch (creator?.kind) {
    case "agent": {
      const sid = (creator.sessionId ?? "").trim();
      return sid ? t("Agent {0}", sid.slice(0, 8)) : t("Agent");
    }
    case "cli":
      return t("命令行");
    default:
      // `ui`, and anything from a host newer than this client.
      return t("我");
  }
}

/** "N 个文件": the package size, counting deleted items as gone. */
export function shareItemCountText(link: Pick<ShareLink, "items" | "artifactIds">): string {
  const items = link.items ?? [];
  const total = items.length || (link.artifactIds ?? []).length;
  const missing = items.filter((i) => i.missing).length;
  return missing > 0 ? t("{0} 个文件（{1} 个已删除）", total, missing) : t("{0} 个文件", total);
}

/** The heading for a link: its title, else the first item's, else the token. */
export function shareDisplayTitle(link: Pick<ShareLink, "title" | "items" | "token">): string {
  return link.title.trim() || link.items?.[0]?.title || link.items?.[0]?.name || link.token.slice(0, 8);
}

export async function revokeShare(client: FleetTransport, token: string): Promise<void> {
  await client.request<unknown>("artifact_share_revoke", { token });
}

/**
 * What to show and copy for one link.
 *
 * - `url`: an absolute link that will open as-is.
 * - `path`: only the server-relative path is known; the UI must say the user
 *   has to prefix the host's public address, rather than offer a broken link.
 *
 * Order: the host's own `url` wins (it is the configured public origin). Else,
 * when the transport talks plain HTTP to the Fleet server (webui same-origin or
 * an HTTP direct device), that origin is where `/share/<token>` is served.
 * Over the relay there is no such origin, so the bare path it is.
 */
export type ResolvedShare = { kind: "url"; url: string } | { kind: "path"; path: string };

export function resolveShareUrl(
  link: Pick<ShareLink, "path" | "url">,
  httpOrigin: string | null | undefined,
): ResolvedShare {
  if (link.url) return { kind: "url", url: link.url };
  const base = (httpOrigin ?? "").trim().replace(/\/+$/, "");
  if (/^https?:\/\//i.test(base)) {
    const path = link.path.startsWith("/") ? link.path : `/${link.path}`;
    return { kind: "url", url: `${base}${path}` };
  }
  return { kind: "path", path: link.path };
}
