import { describe, expect, it, vi } from "vitest";
import type { TFunction } from "i18next";

import { buildArtifactMenu, type AuxCardTail } from "./auxDocMenu";

const t = ((_key: string, fallback?: string) => fallback ?? _key) as unknown as TFunction;

const tail: AuxCardTail = {
  isExpanded: true,
  onToggle: () => {},
  onClose: () => {},
  onCloseOthers: () => {},
  onCloseAll: () => {},
  onHideRail: () => {},
  otherCount: 0,
};

function build(onShare?: () => void) {
  return buildArtifactMenu({
    doc: { kind: "artifact", ref: "a1", label: "Deck" } as never,
    tail,
    t,
    fail: () => {},
    title: "Deck",
    onExport: () => {},
    onOpenPage: () => {},
    onDelete: () => {},
    onShare,
  });
}

describe("buildArtifactMenu share item", () => {
  it("has no share item when the caller passes no onShare (the desktop build)", () => {
    expect(build().menu.some((i) => i.id === "share")).toBe(false);
  });

  it("offers 'Share link…' right after export when onShare is given (the web build)", () => {
    const onShare = vi.fn();
    const { menu } = build(onShare);
    const ids = menu.map((i) => i.id);
    expect(ids.indexOf("share")).toBe(ids.indexOf("export") + 1);
    const item = menu.find((i) => i.id === "share")!;
    expect(item.label).toBe("分享链接…");
    item.onSelect?.();
    expect(onShare).toHaveBeenCalledOnce();
  });
});
