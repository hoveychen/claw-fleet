/**
 * The phone's failed-turn card.
 *
 * The classification is `shared-ts/syntheticError`, shared with the desktop and
 * tested there; what is phone-specific is the transport. So the buttons' actual
 * effects are tested through `apiErrorActions` (a plain function — this suite
 * has no DOM), and the card itself is checked as markup: which buttons it draws,
 * and that it draws none when there is nothing behind them.
 */
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

import { RETRY_LIVE_PROMPT, classifySyntheticError } from "../../../shared-ts/syntheticError";
import { ApiErrorCard } from "./ApiErrorCard";
import { rewriteRefusal, runApiErrorAction, resumeOverRelay, type ActionEnv } from "./apiErrorActions";

const SESSION = { id: "s-1", workspacePath: "/repo", agentSource: "claude-code" };

const info = (error: string, text: string, extra?: Record<string, unknown>) =>
  classifySyntheticError({
    type: "assistant",
    error,
    isApiErrorMessage: true,
    ...extra,
    message: { model: "<synthetic>", content: [{ type: "text", text }] },
  })!;

const AUTH = info("authentication_failed", "Failed to authenticate: OAuth session expired");
const SERVER = info("server_error", "API Error: 529 Overloaded");

function env(request: ReturnType<typeof vi.fn>, i = SERVER): ActionEnv {
  return {
    info: i,
    session: SESSION,
    client: { request } as unknown as ActionEnv["client"],
    newKey: () => "key-1",
    openUrl: vi.fn(),
  };
}

describe("apiErrorActions", () => {
  it("retries by resuming this session, with a key and without a prompt", async () => {
    const request = vi.fn(async (_method: string, _params: Record<string, unknown>) => ({}));
    expect(await runApiErrorAction("retry", env(request))).toEqual({ kind: "resumed" });

    const [method, params] = request.mock.calls[0];
    expect(method).toBe("resume_session");
    expect(params).toMatchObject({
      sessionId: "s-1",
      workspacePath: "/repo",
      agentSource: "claude-code",
      // Relay delivery is best-effort; a lost receipt can replay the request, and
      // this key is how the desktop tells a replay from a second resume.
      idempotencyKey: "key-1",
    });
    // A prompt here would silently replace the interrupted work with a new
    // instruction instead of resuming it.
    expect(params).not.toHaveProperty("prompt");
  });

  it("retries a live session by sending into it, since a resume would be refused", async () => {
    // A failed main-thread turn leaves `claude -p` running while a background
    // subagent works; the drive lease then refuses every resume.
    const request = vi.fn(async (_method: string, _params: Record<string, unknown>) => ({}));
    const live = { ...env(request), session: { ...SESSION, live: true } };
    expect(await runApiErrorAction("retry", live)).toEqual({ kind: "sentLive" });

    const [method, params] = request.mock.calls[0];
    expect(method).toBe("enqueue_message");
    expect(params).toMatchObject({
      sessionId: "s-1",
      workspacePath: "/repo",
      text: RETRY_LIVE_PROMPT,
      idempotencyKey: "key-1",
    });
  });

  it("hides resume-only actions on a live session", () => {
    const html = renderToStaticMarkup(
      <ApiErrorCard
        info={info("invalid_request", "Prompt is too long")}
        session={{ ...SESSION, live: true }}
        client={{ request: vi.fn() } as unknown as ActionEnv["client"]}
      />,
    );
    expect(html).not.toContain('data-action="compact"');
    expect(html).toContain('data-action="retry"');
  });

  it("asks before resuming a session another one took over, and resends only on yes", async () => {
    const refusal = new Error("retired: session s-1 was taken over by 1234567890ab");
    const request = vi.fn(async (_m: string, p: Record<string, unknown>) => {
      if (!p.allowRetired) throw refusal;
      return {};
    });
    const asked: string[] = [];
    const no = await resumeOverRelay({ ...env(request), confirm: (m) => (asked.push(m), false) });
    expect(no).toMatchObject({ kind: "failed" });
    expect(asked[0]).toContain("12345678");
    expect(request).toHaveBeenCalledTimes(1);

    const yes = await resumeOverRelay({ ...env(request), confirm: () => true });
    expect(yes).toEqual({ kind: "resumed" });
    expect(request.mock.calls[2][1]).toMatchObject({ sessionId: "s-1", allowRetired: true });
  });

  it("sends /compact for an over-long context", async () => {
    const request = vi.fn(async (_method: string, _params: Record<string, unknown>) => ({}));
    await runApiErrorAction("compact", env(request, info("invalid_request", "Prompt is too long")));
    expect(request.mock.calls[0][1]).toMatchObject({ prompt: "/compact" });
  });

  it("resumes on the picked model when the quota belonged to the model", async () => {
    const request = vi.fn(async (_method: string, _params: Record<string, unknown>) => ({}));
    await resumeOverRelay(env(request), { model: "claude-sonnet-5" });
    expect(request.mock.calls[0][1]).toMatchObject({ model: "claude-sonnet-5" });
  });

  it("starts the OAuth handshake in a pty on the host", async () => {
    const request = vi.fn(async (_method: string, _params: Record<string, unknown>) => ({}));
    expect(await runApiErrorAction("login", env(request, AUTH))).toEqual({ kind: "loginStarted" });
    expect(request.mock.calls[0][0]).toBe("proc_run");
    expect(request.mock.calls[0][1]).toMatchObject({
      command: "claude auth login",
      workspacePath: "/repo",
    });
  });

  it("returns the failure instead of swallowing it", async () => {
    const request = vi.fn(async (_method: string, _params: Record<string, unknown>) => {
      throw new Error("workspace gone");
    });
    // The resume never started a process, so the card is the last surface that
    // can say why.
    expect(await runApiErrorAction("retry", env(request))).toMatchObject({
      kind: "failed",
      detail: expect.stringContaining("workspace gone"),
    });
  });
});

describe("ApiErrorCard (mobile)", () => {
  const client = { request: vi.fn(async () => ({})) } as unknown as Parameters<
    typeof ApiErrorCard
  >[0]["client"];

  it("keeps Claude Code's wording and offers login before retry", () => {
    const html = renderToStaticMarkup(
      <ApiErrorCard info={AUTH} session={SESSION} client={client} />,
    );
    expect(html).toContain("OAuth session expired");
    expect(html.indexOf('data-action="login"')).toBeLessThan(html.indexOf('data-action="retry"'));
  });

  it("draws no buttons when there is no transport or no session behind them", () => {
    const noClient = renderToStaticMarkup(
      <ApiErrorCard info={AUTH} session={SESSION} client={null} />,
    );
    const noSession = renderToStaticMarkup(
      <ApiErrorCard info={AUTH} session={null} client={client} />,
    );
    expect(noClient).not.toContain("data-action");
    expect(noSession).not.toContain("data-action");
    // The classification is still worth showing.
    expect(noClient).toContain("OAuth session expired");
  });

  it("dresses a rate limit as a wait with a countdown, not as a failure", () => {
    const limited = info(
      "rate_limit",
      "You've hit your session limit · resets 3:50am (America/Los_Angeles)",
      { quotaLimits: { resetsAt: Math.floor(Date.now() / 1000) + 125 } },
    );
    const html = renderToStaticMarkup(
      <ApiErrorCard info={limited} session={SESSION} client={client} />,
    );
    expect(html).toContain('data-severity="wait"');
    expect(html).toMatch(/2:0\d/);
  });

  it("offers nothing for safeguards, where no retry would be honest", () => {
    const html = renderToStaticMarkup(
      <ApiErrorCard
        info={info("safeguards", "API Error: safeguards flagged this message")}
        session={SESSION}
        client={client}
      />,
    );
    expect(html).not.toContain("data-action");
  });
});

describe("refusal rewrite (mobile)", () => {
  const REFUSAL = classifySyntheticError({
    type: "assistant",
    uuid: "err-uuid",
    error: "invalid_request",
    isApiErrorMessage: true,
    message: { model: "<synthetic>", stop_reason: "refusal", content: "safeguards flagged this session" },
  })!;
  const client = { request: vi.fn(async () => ({})) } as unknown as Parameters<
    typeof ApiErrorCard
  >[0]["client"];
  const draw = (session: Record<string, unknown>) =>
    renderToStaticMarkup(<ApiErrorCard info={REFUSAL} session={{ ...SESSION, ...session }} client={client} />);

  it("reads a refusal as safeguards rather than an over-long prompt", () => {
    expect(REFUSAL.code).toBe("safeguards");
    expect(draw({})).not.toContain('data-action="compact"');
  });

  it("offers the rewrite box only on the newest refusal of a stopped Claude session", () => {
    expect(draw({ rewritableRefusal: "err-uuid" })).toContain('data-testid="api-error-rewrite"');
    expect(draw({ rewritableRefusal: null })).not.toContain("api-error-rewrite");
    expect(draw({ rewritableRefusal: "err-uuid", live: true })).not.toContain("api-error-rewrite");
    expect(draw({ rewritableRefusal: "err-uuid", agentSource: "codex" })).not.toContain("api-error-rewrite");
  });

  it("resumes with the rewritten prompt and the refusal to rewind from", async () => {
    const request = vi.fn(async (_method: string, _params: Record<string, unknown>) => ({}));
    expect(await rewriteRefusal(env(request, REFUSAL), "  ask it differently ")).toEqual({ kind: "rewritten" });
    const [method, params] = request.mock.calls[0];
    expect(method).toBe("resume_session");
    expect(params).toMatchObject({
      sessionId: "s-1",
      prompt: "ask it differently",
      rewindFromRefusal: "err-uuid",
      idempotencyKey: "key-1",
    });
    // An empty rewrite sends nothing.
    expect(await rewriteRefusal(env(request, REFUSAL), "   ")).toBeNull();
    expect(request).toHaveBeenCalledTimes(1);
  });
});
