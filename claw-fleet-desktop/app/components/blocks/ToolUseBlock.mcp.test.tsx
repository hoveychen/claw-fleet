// @vitest-environment jsdom
import { describe, expect, it } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";
import "../../i18n";
import { ToolUseBlock } from "./ToolUseBlock";

const row = (name: string, input: Record<string, unknown>, rail: boolean) => {
  const el = document.createElement("div");
  el.innerHTML = renderToStaticMarkup(
    <ToolUseBlock block={{ type: "tool_use", id: "t1", name, input }} rail={rail} />,
  );
  return el.querySelector("button")!.textContent;
};

describe("collapsed row of a third-party MCP call", () => {
  it("names the tool in the rail when there are no arguments", () => {
    expect(row("mcp__gongsi__list_accounts", {}, true)).toBe("gongsi·list_accounts");
  });

  it("shows name and arguments in the rail, even for a recognised key", () => {
    expect(row("mcp__sharp-search__search", { query: "abc", limit: 5 }, true)).toBe(
      "sharp-search·searchquery: abc · limit: 5",
    );
  });

  it("shrinks nested arguments to their shape", () => {
    expect(row("mcp__x__y", { rows: [1, 2], opts: { a: 1 } }, true)).toBe("x·yrows: [2] · opts: {…}");
  });

  it("does not repeat the name or print {} outside the rail", () => {
    const text = row("mcp__gongsi__list_accounts", {}, false)!;
    expect(text).not.toContain("{}");
    expect(text.match(/list_accounts/g)).toHaveLength(1);
  });

  it("names any built-in called without arguments", () => {
    expect(row("CronList", {}, true)).toBe("CronList");
  });

  it("leaves built-in rows with arguments alone", () => {
    expect(row("Grep", { pattern: "foo" }, true)).toBe("foo");
  });
});
