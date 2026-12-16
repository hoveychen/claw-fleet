/**
 * Read-only public share links for one artifact (web build only).
 *
 * The shapes mirror the `fleet serve` routes `/artifact_shares`,
 * `/artifact_share_create` and `/artifact_share_revoke`. There are no Tauri
 * commands behind them: a link minted by the desktop's local server would point
 * at a machine nobody outside can reach, so the desktop shows no share action.
 */

/** The expiry choices the server accepts. There is deliberately no default. */
export const SHARE_EXPIRIES = ["1d", "7d", "30d", "never"] as const;
export type ShareExpiry = (typeof SHARE_EXPIRIES)[number];

export interface ShareLink {
  token: string;
  artifactId: string;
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
