import { useCallback, useRef } from "react";

/**
 * A callback whose identity never changes and which always runs the latest
 * render's `fn`.
 *
 * Why not `useCallback(fn, deps)`: V8 (and JSC) give every closure created in
 * one call of a component the *same* scope object, holding every variable any
 * of those closures mentions. A memoised callback kept across renders therefore
 * pins the whole scope of the render that created it — including the other
 * memoised callbacks that render held, which were created by earlier renders
 * and pin *their* scopes. Two callbacks whose deps change at different times
 * thread an ever-growing chain of dead render scopes, each carrying the
 * `messages` array it saw (SessionDetail leaked ~1.7MB per session switch that
 * way, see the desktop-memory-2026-12 diagnosis).
 *
 * The wrapper returned here is created inside this hook, so its scope holds
 * only `ref`; the ref holds the current render's `fn` and nothing older.
 * Use it for callbacks whose *behaviour* must follow fresh state but whose
 * *identity* nothing depends on (not as an effect dependency that is meant to
 * re-fire, not as a memo input that is meant to re-render a child).
 */
export function useStableCallback<A extends unknown[], R>(
  fn: (...args: A) => R,
): (...args: A) => R {
  const ref = useRef(fn);
  // Render-synced, like the other mirrors in this codebase: callers may run it
  // from a child's render or layout effect before any parent effect would sync.
  ref.current = fn;
  return useCallback((...args: A) => ref.current(...args), []);
}
