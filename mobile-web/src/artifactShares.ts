// Read-only public share links for one artifact, over the relay methods
// `artifact_shares` / `artifact_share_create` / `artifact_share_revoke`
// (see claw-fleet-core/src/mobile_relay.rs).
//
// The host answers with a `path` ("/share/<token>") always and a full `url`
// only when it has FLEET_PUBLIC_BASE_URL configured. A phone on the relay does
// not know the Fleet server's public origin, so `resolveShareUrl` is the one
// place that decides what can honestly be shown as a link.

import type { FleetTransport } from "./transport";

/** How long a new link stays valid. There is deliberately no default: the
 *  sheet makes the user pick one before it will create anything. */
export type ShareExpiry = "1d" | "7d" | "30d" | "never";

export const SHARE_EXPIRIES: readonly ShareExpiry[] = ["1d", "7d", "30d", "never"];

/** Mirrors the host's ShareLink (camelCase over the wire). */
export interface ShareLink {
  token: string;
  artifactId: string;
  createdMs: number;
  /** Null = never expires. */
  expiresMs: number | null;
  revoked: boolean;
  /** Always "/share/<token>", relative to the Fleet server's origin. */
  path: string;
  /** Full public URL, only when the host knows its public base URL. */
  url: string | null;
}

/** Active links for one artifact, newest first (the host filters and sorts). */
export function listShares(client: FleetTransport, artifactId: string): Promise<ShareLink[]> {
  return client.request<ShareLink[]>("artifact_shares", { id: artifactId });
}

export function createShare(
  client: FleetTransport,
  artifactId: string,
  expiry: ShareExpiry,
): Promise<ShareLink> {
  return client.request<ShareLink>("artifact_share_create", { artifactId, expiry });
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
