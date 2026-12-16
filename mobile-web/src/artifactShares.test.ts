import { describe, expect, it, vi } from "vitest";

import { createShare, listShares, resolveShareUrl, revokeShare } from "./artifactShares";
import type { FleetTransport } from "./transport";

describe("resolveShareUrl", () => {
  it("prefers the host-provided public url", () => {
    expect(
      resolveShareUrl({ path: "/share/abc", url: "https://fleet.example.com/share/abc" }, "http://10.0.0.2:7777"),
    ).toEqual({ kind: "url", url: "https://fleet.example.com/share/abc" });
  });

  it("joins the http origin and path when the host has no public url", () => {
    expect(resolveShareUrl({ path: "/share/abc", url: null }, "https://box.example.com/")).toEqual({
      kind: "url",
      url: "https://box.example.com/share/abc",
    });
  });

  it("adds a missing leading slash to the path", () => {
    expect(resolveShareUrl({ path: "share/abc", url: null }, "http://host:1")).toEqual({
      kind: "url",
      url: "http://host:1/share/abc",
    });
  });

  it("falls back to the bare path over the relay", () => {
    expect(resolveShareUrl({ path: "/share/abc", url: null }, null)).toEqual({
      kind: "path",
      path: "/share/abc",
    });
    expect(resolveShareUrl({ path: "/share/abc", url: null }, undefined)).toEqual({
      kind: "path",
      path: "/share/abc",
    });
  });

  it("does not treat a non-absolute origin as a base", () => {
    expect(resolveShareUrl({ path: "/share/abc", url: null }, "")).toEqual({ kind: "path", path: "/share/abc" });
    expect(resolveShareUrl({ path: "/share/abc", url: null }, "relay.example.com")).toEqual({
      kind: "path",
      path: "/share/abc",
    });
  });
});

describe("share relay calls", () => {
  function fakeClient(reply: unknown) {
    const request = vi.fn().mockResolvedValue(reply);
    return { client: { request } as unknown as FleetTransport, request };
  }

  it("lists by artifact id", async () => {
    const { client, request } = fakeClient([]);
    await listShares(client, "a1");
    expect(request).toHaveBeenCalledWith("artifact_shares", { id: "a1" });
  });

  it("creates with the chosen expiry", async () => {
    const { client, request } = fakeClient({ token: "t" });
    await createShare(client, "a1", "7d");
    expect(request).toHaveBeenCalledWith("artifact_share_create", { artifactId: "a1", expiry: "7d" });
  });

  it("revokes by token", async () => {
    const { client, request } = fakeClient({});
    await revokeShare(client, "t");
    expect(request).toHaveBeenCalledWith("artifact_share_revoke", { token: "t" });
  });
});
