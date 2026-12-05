/**
 * When a locally-echoed send has landed in the real transcript.
 *
 * A submit paints the user's text as a bubble immediately, because the agent
 * takes seconds to cold-start and write the record. The echo is retired once its
 * text shows up as a real user row — so "which rows count as the user speaking"
 * decides whether the send stays visible or disappears.
 */

import type { RawMessage } from "./types";
import { stripRefsBlock } from "../../shared-ts/sessionMentions";
import { splitContextFiles } from "./userAttachments";

/**
 * The text an echo is matched on. Core appends a `<fleet-referenced-sessions>`
 * summary to a prompt that `@`-mentions a session, so the landed row carries a
 * block the echoed (as-typed) text never had; both sides compare without it.
 *
 * The trailing `Context files:` block is dropped too: dsh (and codex) lift
 * attached images out of it into image parts before delivery, so the landed
 * row's text no longer carries the paths the echo was sent with, and an echo
 * of a message with a screenshot never retired.
 */
function echoKey(text: string): string {
  return splitContextFiles(stripRefsBlock(text).trim()).body.trim();
}

/** Only the text blocks of a row: an image block is not something the echo
 *  ever typed, so its `[image]` placeholder must stay out of the key. */
function textOf(m: RawMessage): string {
  const content = m.message?.content;
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return content
    .filter((b): b is { type: "text"; text: string } => b.type === "text")
    .map((b) => b.text)
    .join("\n\n");
}

/**
 * Trimmed text of every transcript row that renders as the *user's own bubble*.
 *
 * `isMeta` rows are excluded. They are harness injections that happen to be
 * stored as user records — dsh writes its agent-instructions, its runtime
 * snapshot and every Fleet guidance block as `user/message`, codex has its own
 * preamble — and the list folds a run of them into one collapsed "System Context" card
 * rather than a bubble. Treating one as "the prompt landed" retires the echo
 * against a row the reader cannot see, and the send vanishes from the
 * conversation with nothing left in its place.
 */
export function landedUserTexts(messages: RawMessage[]): Set<string> {
  const set = new Set<string>();
  for (const m of messages) {
    if (m.type === "user" && !m.isMeta) set.add(echoKey(textOf(m)));
  }
  return set;
}

/**
 * Has the CLI written anything of its own conversation yet — a user bubble or
 * an assistant row?
 *
 * This is what retires the launch-prompt echo. Matching on user rows alone is
 * not enough: the detail pane loads only the tail of the transcript, and a long
 * single-turn session (common with codex) has its one user row far above that
 * window. With no user row in view the echo counted as "not landed yet" and was
 * appended at the bottom, stamped with the current time, 35 minutes in. Any
 * assistant row proves the prompt was delivered long ago.
 */
export function transcriptStarted(messages: RawMessage[]): boolean {
  return messages.some(
    (m) => m.type === "assistant" || (m.type === "user" && !m.isMeta),
  );
}

/**
 * Whether a send earns an immediate bubble.
 *
 * A resume does: the agent is cold-starting and will not write the record for
 * seconds. An enqueue does too — but only when it was *injected* into the live
 * turn, because the receiving CLI does not write its record until it absorbs
 * the message at its next tool boundary, which on a long tool call is minutes
 * away. A genuinely queued message has not been delivered at all, and its
 * honest affordance is the "queued" chip, not a bubble.
 */
export function shouldEchoSend(
  mode: "resume" | "enqueue",
  delivery?: "injected" | "queued",
): boolean {
  return mode === "resume" || delivery === "injected";
}

/** Whether one echoed text is still waiting for its real transcript row. */
export function stillPending(text: string, landed: Set<string>): boolean {
  return !landed.has(echoKey(text));
}

/**
 * Drop `fleetPending` rows that a real bubble with the same text follows.
 *
 * On a full read core never emits both, but the live tail follows the file
 * incrementally: the chunk that carried the unread `enqueue` is already on
 * screen as a pending bubble when the absorbed copy arrives in a later chunk.
 * Without this the message would show twice, once still claiming to be unread.
 */
export function settlePending(messages: RawMessage[], alive = true): RawMessage[] {
  if (!messages.some((m) => m.fleetPending)) return messages;
  const laterReal = new Set<string>();
  const keep: boolean[] = new Array(messages.length).fill(true);
  for (let i = messages.length - 1; i >= 0; i--) {
    const m = messages[i];
    if (m.type !== "user" || m.isMeta) continue;
    const text = echoKey(textOf(m));
    if (m.fleetPending) keep[i] = !laterReal.has(text);
    else laterReal.add(text);
  }
  const kept = messages.filter((_, i) => keep[i]);
  // The CLI drains its queue at the latest when the turn ends, so an entry
  // still outstanding once the process is gone was never read — it died with
  // the message in its queue. Say that instead of "waiting".
  return alive
    ? kept
    : kept.map((m) => (m.fleetPending ? { ...m, fleetPendingStale: true } : m));
}
