import { describe, expect, it } from "vitest";

import { activeShares, shareLinkHref, type ShareLink } from "./artifactShare";

function link(over: Partial<ShareLink> = {}): ShareLink {
  return {
    token: "tok",
    artifactId: "a1",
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
