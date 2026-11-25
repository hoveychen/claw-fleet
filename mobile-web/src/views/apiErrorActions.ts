/**
 * What each button on the failed-turn card actually does, as a plain function.
 *
 * Split out of the card so it can be tested without a DOM — mobile-web's suite
 * renders through `renderToStaticMarkup` and has no jsdom, and "which relay
 * method did that button call, with which params" is precisely the part worth
 * pinning: a retry that resumes with a prompt silently replaces the interrupted
 * work, and a resume without an idempotency key can be delivered twice.
 */
import {
  RETRY_LIVE_PROMPT,
  type ErrorAction,
  type SyntheticErrorInfo,
} from "../../../shared-ts/syntheticError";
import { retiredSuccessor } from "../../../shared-ts/retiredSession";
import { t } from "../i18n";
import type { FleetTransport } from "../relay";

export interface ApiErrorSession {
  id: string;
  workspacePath: string;
  agentSource?: string | null;
  /** The session's process is still running (`canEnqueueSession`). A failed
   *  main-thread turn leaves it alive while a background subagent runs, and a
   *  resume is then refused by the drive lease. */
  live?: boolean;
  /** The refusal card that may still rewind-and-rewrite
   *  (`rewritableRefusalUuid` over the transcript); null when none may. */
  rewritableRefusal?: string | null;
}

/** What the card should say afterwards. `null` = nothing to report (the action
 *  opened a picker, or a tab). */
export type ActionOutcome =
  | { kind: "resumed" }
  | { kind: "sentLive" }
  | { kind: "rewritten" }
  | { kind: "loginStarted" }
  | { kind: "failed"; detail: string }
  | null;

export interface ActionEnv {
  info: SyntheticErrorInfo;
  session: ApiErrorSession;
  client: FleetTransport;
  /** Injected so the test does not need a browser. */
  openUrl?: (url: string) => void;
  /** Injected for the same reason; the real one is `crypto`-ish randomness. */
  newKey?: () => string;
  /** Injected for the same reason; the real one is `window.confirm`. */
  confirm?: (message: string) => boolean;
}

function defaultKey(): string {
  return Math.random().toString(36).slice(2) + Date.now().toString(36);
}

/** Resume this session over the relay, optionally with a prompt or a different
 *  model. */
export async function resumeOverRelay(
  env: ActionEnv,
  extra: { prompt?: string; model?: string; rewindFromRefusal?: string } = {},
): Promise<ActionOutcome> {
  const { session, client } = env;
  const send = (more: { allowRetired?: boolean } = {}) =>
    client.request("resume_session", {
      sessionId: session.id,
      workspacePath: session.workspacePath,
      agentSource: session.agentSource ?? "",
      // Relay delivery is best-effort: if the receipt is lost the request can be
      // replayed (or reach a second agent on the same machine). The desktop uses
      // this key to recognise the replay instead of starting a second
      // `claude --resume` against one transcript.
      idempotencyKey: (env.newKey ?? defaultKey)(),
      ...extra,
      ...more,
    });
  try {
    await send();
    return { kind: "resumed" };
  } catch (e) {
    // Taken over by another session: ask before putting a second agent on it.
    const successor = retiredSuccessor(e);
    if (!successor) return { kind: "failed", detail: String(e) };
    const id = successor.slice(0, 8);
    const ask = env.confirm ?? ((m: string) => window.confirm(m));
    if (!ask(retiredResumeQuestion(id))) {
      return { kind: "failed", detail: t("未继续：已被 {0} 接替", id) };
    }
    try {
      await send({ allowRetired: true });
      return { kind: "resumed" };
    } catch (e2) {
      return { kind: "failed", detail: String(e2) };
    }
  }
}

/** Whether a card may offer rewind-and-rewrite: a classifier refusal that is
 *  the newest one with nothing after it, on a stopped Claude Code session. */
export function canRewriteRefusal(info: SyntheticErrorInfo, session: ApiErrorSession | null | undefined): boolean {
  return (
    !!session &&
    !!info.refusalUuid &&
    !session.live &&
    // Only Claude Code can resume from an earlier point of the chain.
    ["", "claude-code", "claude"].includes(session.agentSource ?? "") &&
    session.rewritableRefusal === info.refusalUuid
  );
}

/** Rewind past the flagged turns and send `text` as the rewritten request. */
export async function rewriteRefusal(env: ActionEnv, text: string): Promise<ActionOutcome> {
  const prompt = text.trim();
  if (!prompt || !env.info.refusalUuid) return null;
  const out = await resumeOverRelay(env, { prompt, rewindFromRefusal: env.info.refusalUuid });
  return out?.kind === "resumed" ? { kind: "rewritten" } : out;
}

/** The question asked before resuming a session `id` has taken over. */
export function retiredResumeQuestion(id: string): string {
  return t("这段对话已由 {0} 续接。继续它会让两处同时做同一份工作。仍要继续？", id);
}

/**
 * Run one of the card's actions.
 *
 * `switchModel` is absent on purpose: it opens a picker rather than doing
 * anything, so it stays with the component's state.
 */
export async function runApiErrorAction(
  action: Exclude<ErrorAction, "switchModel">,
  env: ActionEnv,
): Promise<ActionOutcome> {
  switch (action) {
    case "retry":
      if (env.session.live) {
        // A live process cannot be resumed; hand it a "carry on" message the
        // way the composer's enqueue mode does.
        try {
          await env.client.request("enqueue_message", {
            sessionId: env.session.id,
            workspacePath: env.session.workspacePath,
            text: RETRY_LIVE_PROMPT,
            idempotencyKey: (env.newKey ?? defaultKey)(),
          });
          return { kind: "sentLive" };
        } catch (e) {
          return { kind: "failed", detail: String(e) };
        }
      }
      // No prompt — the agent picks up the turn the failure cut off. A prompt
      // here would quietly replace that work with a new instruction.
      return resumeOverRelay(env);
    case "compact":
      return resumeOverRelay(env, { prompt: "/compact" });
    case "openUrl":
      if (env.info.url) (env.openUrl ?? browserOpen)(env.info.url);
      return null;
    case "login":
      try {
        // The OAuth handshake prints a URL and waits for a pasted code, so it
        // needs a pty on the host — the same proc runner the "终端" (Terminal) page
        // drives. The card starts it; the typing happens over there.
        await env.client.request("proc_run", {
          workspacePath: env.session.workspacePath,
          command: "claude auth login",
          cols: 80,
          rows: 24,
        });
        return { kind: "loginStarted" };
      } catch (e) {
        return { kind: "failed", detail: String(e) };
      }
  }
}

function browserOpen(url: string): void {
  window.open(url, "_blank", "noopener");
}
