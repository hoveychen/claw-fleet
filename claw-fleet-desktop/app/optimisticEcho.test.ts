import { describe, it, expect } from "vitest";
import {
  landedUserTexts,
  settlePending,
  shouldEchoSend,
  stillPending,
  transcriptStarted,
} from "./optimisticEcho";
import type { RawMessage } from "./types";

function user(text: string, isMeta?: boolean): RawMessage {
  return {
    type: "user",
    timestamp: "2026-09-07T01:30:00.000Z",
    message: { role: "user", content: [{ type: "text", text }] },
    ...(isMeta ? { isMeta: true } : {}),
  } as RawMessage;
}

describe("shouldEchoSend", () => {
  it("echoes a resume and an injected enqueue, but not a queued one", () => {
    expect(shouldEchoSend("resume")).toBe(true);
    expect(shouldEchoSend("enqueue", "injected")).toBe(true);
    // Not delivered yet — the pending chip is the honest affordance.
    expect(shouldEchoSend("enqueue", "queued")).toBe(false);
    // A backend too old to report which path it took: keep the old behaviour.
    expect(shouldEchoSend("enqueue")).toBe(false);
  });
});

describe("transcriptStarted", () => {
  const assistant = {
    type: "assistant",
    timestamp: "2026-09-07T01:31:00.000Z",
    message: { role: "assistant", content: [{ type: "text", text: "working" }] },
  } as RawMessage;

  it("is false for an empty transcript or harness preamble only", () => {
    expect(transcriptStarted([])).toBe(false);
    expect(transcriptStarted([user("<fleet_recent_sessions>…", true)])).toBe(false);
  });

  it("is true once a real user row lands", () => {
    expect(transcriptStarted([user("修一下花费明细")])).toBe(true);
  });

  it("is true for a tail window holding only assistant rows", () => {
    // A long single-turn session: its one user row sits above the loaded tail.
    expect(transcriptStarted([assistant, assistant])).toBe(true);
  });
});

describe("landedUserTexts", () => {
  it("counts a real user bubble as landed", () => {
    const landed = landedUserTexts([user("修一下花费明细")]);
    expect(stillPending("修一下花费明细", landed)).toBe(false);
  });

  // Core inlines a summary block for `@`-mentioned sessions; the echo holds the
  // text as typed. Without stripping it on the landed side the echo never retires.
  it("matches a landed prompt that gained a mention summary block", () => {
    const typed = "看 [@a](fleet-session:a)\n\nContext files:\n- /p.png";
    const landed = landedUserTexts([
      user(
        "看 [@a](fleet-session:a)\n\n<fleet-referenced-sessions>\n## a\n</fleet-referenced-sessions>\n\nContext files:\n- /p.png",
      ),
    ]);
    expect(stillPending(typed, landed)).toBe(false);
  });

  // dsh lifts an attached screenshot out of the `Context files:` block into an
  // image part, so the landed row holds the prose plus an image block and no
  // paths. Matching on the full sent text kept the echo stuck at the bottom.
  it("matches a dsh row whose attached image was lifted into an image part", () => {
    const typed = "我什么都看不到？\n\nContext files:\n- /Users/x/.fleet/user-attachments/k/paste.png";
    const landed = landedUserTexts([
      {
        type: "user",
        timestamp: "2026-10-30T15:23:00.000Z",
        message: {
          role: "user",
          content: [
            { type: "text", text: "我什么都看不到？" },
            { type: "image", source: { type: "path", media_type: "image/png", path: "/p.png" } },
          ],
        },
      } as RawMessage,
    ]);
    expect(stillPending(typed, landed)).toBe(false);
  });

  it("ignores leading and trailing whitespace on both sides", () => {
    const landed = landedUserTexts([user("  继续  ")]);
    expect(stillPending("继续\n", landed)).toBe(false);
  });

  // dsh stores its agent-instructions, its runtime snapshot and every Fleet
  // guidance block as `user/message` records; core flags them `isMeta` and the
  // list folds them into one system-context card. Counting one as the user's
  // prompt retired the echo against a row nobody can see, and the submitted
  // message disappeared from the conversation with nothing left in its place.
  it("does not count a folded meta row as the user's prompt", () => {
    const landed = landedUserTexts([user("修一下花费明细", true)]);
    expect(stillPending("修一下花费明细", landed)).toBe(true);
  });

  it("counts a mid-turn injected message once its rewritten row lands", () => {
    // Core rewrites the CLI's `queued_command` attachment row into this plain
    // user record (see `queued_command.rs`), which is what retires the echo.
    const landed = landedUserTexts([
      { ...user("改成蓝色"), fleetMidTurn: true } as RawMessage,
    ]);
    expect(stillPending("改成蓝色", landed)).toBe(false);
  });

  it("ignores assistant rows", () => {
    const assistant: RawMessage = {
      type: "assistant",
      timestamp: "2026-09-07T01:30:01.000Z",
      message: { role: "assistant", content: [{ type: "text", text: "继续" }] },
    } as RawMessage;
    expect(stillPending("继续", landedUserTexts([assistant]))).toBe(true);
  });
});

describe("settlePending", () => {
  const pending = (text: string) => ({ ...user(text), fleetPending: true }) as RawMessage;

  it("keeps an unread injected message on screen", () => {
    const msgs = [user("先跑测试"), pending("这么久的么？")];
    expect(settlePending(msgs)).toEqual(msgs);
  });

  // The live tail appends chunks: the unread `enqueue` arrived first, the
  // absorbed copy later. Showing both would duplicate the message.
  it("drops the pending row once the absorbed copy follows it", () => {
    const absorbed = { ...user("这么久的么？"), fleetMidTurn: true } as RawMessage;
    expect(settlePending([pending("这么久的么？"), absorbed])).toEqual([absorbed]);
  });

  it("marks a still-unread message stale once the session is gone", () => {
    const [row] = settlePending([pending("这么久的么？")], false);
    expect(row.fleetPendingStale).toBe(true);
    expect(settlePending([pending("x")], true)[0].fleetPendingStale).toBeUndefined();
  });

  it("is not settled by an earlier bubble with the same text", () => {
    const msgs = [user("继续"), pending("继续")];
    expect(settlePending(msgs)).toEqual(msgs);
  });
});
