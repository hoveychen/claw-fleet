import { describe, expect, it } from "vitest";

import { activeShares, creatorOf, liveItemCount, shareLinkHref, type ShareLink } from "./artifactShare";

function link(over: Partial<ShareLink> = {}): ShareLink {
  return {
    token: "tok",
    artifactId: "a1",
    artifactIds: ["a1"],
    title: "t",
    items: [{ artifactId: "a1", title: "t", name: "t.pdf", sizeBytes: 1, missing: false }],
    creator: { kind: "ui" },
    createdMs: 1_000,
    expiresMs: null,
    revoked: false,
    path: "/share/tok",
    url: null,
    ...over,
  };
}

describe("shareLinkHref", () => {
  it("prefers the server's absolute url", () => {
    expect(shareLinkHref(link({ url: "https://fleet.example.com/share/tok" }), "http://localhost:5173")).toBe(
      "https://fleet.example.com/share/tok",
    );
  });

  it("falls back to this origin plus the path", () => {
    expect(shareLinkHref(link(), "http://127.0.0.1:7777")).toBe("http://127.0.0.1:7777/share/tok");
  });

  it("does not double or drop the slash between origin and path", () => {
    expect(shareLinkHref(link(), "http://h/")).toBe("http://h/share/tok");
    expect(shareLinkHref(link({ path: "share/tok" }), "http://h")).toBe("http://h/share/tok");
  });
});

describe("activeShares", () => {
  it("drops revoked and expired links, keeps never-expiring ones", () => {
    const now = 10_000;
    const kept = activeShares(
      [
        link({ token: "never" }),
        link({ token: "future", expiresMs: now + 1 }),
        link({ token: "past", expiresMs: now }),
        link({ token: "revoked", revoked: true }),
      ],
      now,
    );
    expect(kept.map((l) => l.token)).toEqual(["never", "future"]);
  });
});

describe("creatorOf", () => {
  it("labels agents by a short session id and everyone else by kind", () => {
    expect(creatorOf(link({ creator: { kind: "agent", sessionId: "0123456789abcdef" } }))).toEqual({
      kind: "agent",
      session: "01234567",
    });
    expect(creatorOf(link({ creator: { kind: "agent" } }))).toEqual({ kind: "agent", session: null });
    expect(creatorOf(link({ creator: { kind: "cli" } }))).toEqual({ kind: "cli", session: null });
  });

  it("treats a record without a creator as made in the UI", () => {
    expect(creatorOf({ creator: undefined as never })).toEqual({ kind: "ui", session: null });
  });
});

describe("liveItemCount", () => {
  it("counts only items that still exist", () => {
    const items = [
      { artifactId: "a", title: "", name: "a", sizeBytes: 1, missing: false },
      { artifactId: "b", title: "", name: "", sizeBytes: 0, missing: true },
    ];
    expect(liveItemCount(link({ items, artifactIds: ["a", "b"] }))).toBe(1);
  });
});
