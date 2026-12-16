/**
 * Read-only public share links (web build only). A link holds one artifact
 * (it opens the file directly) or a package of several (it opens an index
 * page with per-file links and a download-all zip).
 *
 * The shapes mirror the `fleet serve` routes `/artifact_shares`,
 * `/artifact_share_create` and `/artifact_share_revoke`. There are no Tauri
 * commands behind them: a link minted by the desktop's local server would point
 * at a machine nobody outside can reach, so the desktop shows no share action.
 */

/** The expiry choices the server accepts. There is deliberately no default. */
export const SHARE_EXPIRIES = ["1d", "7d", "30d", "never"] as const;
export type ShareExpiry = (typeof SHARE_EXPIRIES)[number];

export interface ShareItem {
  artifactId: string;
  title: string;
  name: string;
  sizeBytes: number;
  /** The artifact was deleted since; the link keeps serving the rest. */
  missing: boolean;
}

/** Who minted a link: the UI, an agent (MCP tool or CLI inside a session), or the CLI by hand. */
export interface ShareCreator {
  kind: "ui" | "agent" | "cli";
  sessionId?: string;
}

export interface ShareLink {
  token: string;
  /** The package, in order. */
  artifactIds: string[];
  /** First item — the single-artifact shape. */
  artifactId: string;
  title: string;
  items: ShareItem[];
  creator: ShareCreator;
  createdMs: number;
  /** Null for a link that never expires. */
  expiresMs: number | null;
  revoked: boolean;
  /** Server-relative, `/share/<token>`. */
  path: string;
  /** Absolute URL, set only when the server knows its public base URL. */
  url: string | null;
}

/**
 * The address to show and copy.
 *
 * The server's absolute `url` wins when it has one (it knows the public base
 * URL behind a proxy, which this page's origin may not be); otherwise the link
 * is on this same origin.
 */
export function shareLinkHref(link: Pick<ShareLink, "url" | "path">, origin: string): string {
  if (link.url) return link.url;
  const base = origin.replace(/\/+$/, "");
  const path = link.path.startsWith("/") ? link.path : `/${link.path}`;
  return base + path;
}

/**
 * Links still worth listing: not revoked and not past their expiry.
 *
 * The server already filters, but a list held on screen ages — a 1-day link
 * opened yesterday should not keep offering a copy button for a dead URL.
 */
export function activeShares(links: ShareLink[], nowMs: number): ShareLink[] {
  return links.filter((l) => !l.revoked && (l.expiresMs === null || l.expiresMs > nowMs));
}

/** Who made a link, as a stable key plus the session id to show for agents. */
export function creatorOf(link: Pick<ShareLink, "creator">): { kind: ShareCreator["kind"]; session: string | null } {
  const kind = link.creator?.kind ?? "ui";
  const sid = link.creator?.sessionId?.trim();
  return { kind, session: kind === "agent" && sid ? sid.slice(0, 8) : null };
}

/** Items still present — the ones the link actually serves. */
export function liveItemCount(link: Pick<ShareLink, "items" | "artifactIds">): number {
  if (!link.items) return link.artifactIds?.length ?? 0;
  return link.items.filter((i) => !i.missing).length;
}
