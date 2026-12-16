import { describe, expect, it, vi } from "vitest";

import {
  createShare,
  defaultShareTitle,
  listShares,
  resolveShareUrl,
  revokeShare,
  shareCreatorLabel,
  shareDisplayTitle,
  shareItemCountText,
  type ShareItem,
} from "./artifactShares";
import { getLang } from "./i18n";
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

  it("lists every link without an id", async () => {
    const { client, request } = fakeClient([]);
    await listShares(client);
    expect(request).toHaveBeenCalledWith("artifact_shares", {});
    await listShares(client, "");
    expect(request).toHaveBeenLastCalledWith("artifact_shares", {});
  });

  it("creates a package with the chosen expiry and title", async () => {
    const { client, request } = fakeClient({ token: "t" });
    await createShare(client, ["a1", "a2"], "  Q3 pack ", "7d");
    expect(request).toHaveBeenCalledWith("artifact_share_create", {
      artifactIds: ["a1", "a2"],
      title: "Q3 pack",
      expiry: "7d",
    });
  });

  it("leaves a blank title out so the host names the package", async () => {
    const { client, request } = fakeClient({ token: "t" });
    await createShare(client, ["a1"], "   ", "never");
    expect(request).toHaveBeenCalledWith("artifact_share_create", { artifactIds: ["a1"], expiry: "never" });
    await createShare(client, ["a1"], null, "1d");
    expect(request).toHaveBeenLastCalledWith("artifact_share_create", { artifactIds: ["a1"], expiry: "1d" });
  });

  it("revokes by token", async () => {
    const { client, request } = fakeClient({});
    await revokeShare(client, "t");
    expect(request).toHaveBeenCalledWith("artifact_share_revoke", { token: "t" });
  });
});

function item(title: string, missing = false): ShareItem {
  return { artifactId: title, title, name: `${title}.bin`, sizeBytes: 1, missing };
}

describe("share package helpers", () => {
  // The labels go through t(); assert on the Chinese source in zh and on the
  // English dictionary entry otherwise, whichever the test env starts in.
  const zh = getLang() === "zh";

  it("labels the creator", () => {
    expect(shareCreatorLabel({ kind: "ui" })).toBe(zh ? "我" : "Me");
    expect(shareCreatorLabel({ kind: "cli" })).toBe(zh ? "命令行" : "CLI");
    expect(shareCreatorLabel({ kind: "agent", sessionId: "0123456789abcdef" })).toBe("Agent 01234567");
    expect(shareCreatorLabel({ kind: "agent" })).toBe("Agent");
    expect(shareCreatorLabel(undefined)).toBe(zh ? "我" : "Me");
  });

  it("counts items and calls out deleted ones", () => {
    expect(shareItemCountText({ items: [item("a"), item("b")], artifactIds: ["a", "b"] })).toBe(
      zh ? "2 个文件" : "2 file(s)",
    );
    expect(shareItemCountText({ items: [item("a"), item("b", true)], artifactIds: ["a", "b"] })).toBe(
      zh ? "2 个文件（1 个已删除）" : "2 file(s) (1 deleted)",
    );
    // An older host without `items` still has the id list.
    expect(shareItemCountText({ items: [], artifactIds: ["a", "b", "c"] })).toBe(zh ? "3 个文件" : "3 file(s)");
  });

  it("mirrors the host's default package title", () => {
    expect(defaultShareTitle(["Q3"])).toBe("Q3");
    expect(defaultShareTitle(["Q3", "Q4", "Q1"])).toBe("Q3 +2");
    expect(defaultShareTitle([])).toBe("");
  });

  it("falls back from title to the first item to the token", () => {
    expect(shareDisplayTitle({ title: "Pack", items: [item("a")], token: "tok123456789" })).toBe("Pack");
    expect(shareDisplayTitle({ title: " ", items: [item("a")], token: "tok123456789" })).toBe("a");
    expect(shareDisplayTitle({ title: "", items: [], token: "tok123456789" })).toBe("tok12345");
  });
});
