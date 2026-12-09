// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it } from "vitest";
import { useStableCallback } from "./useStableCallback";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let root: Root | null = null;
const seen: Array<(x: number) => string> = [];

function Probe({ label }: { label: string }) {
  seen.push(useStableCallback((x: number) => `${label}:${x}`));
  return null;
}

afterEach(() => {
  act(() => root?.unmount());
  root = null;
  seen.length = 0;
});

describe("useStableCallback", () => {
  it("keeps one identity across renders and always runs the latest closure", () => {
    root = createRoot(document.createElement("div"));
    act(() => root!.render(<Probe label="a" />));
    act(() => root!.render(<Probe label="b" />));
    act(() => root!.render(<Probe label="c" />));
    expect(seen).toHaveLength(3);
    expect(new Set(seen).size).toBe(1);
    // The callback handed out on the first render sees the third render's state.
    expect(seen[0](7)).toBe("c:7");
  });
});
