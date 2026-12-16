// @vitest-environment jsdom
// `callProbe` resolves its URL against `window.location.origin`, so the
// composite test needs a DOM. The fs-based scanners work either way.
import { describe, it, expect } from "vitest";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { FORWARDED_SSE_EVENTS, LIVE_ROUTES } from "./liveProxy";

/**
 * Commands the frontend reaches through a variable, not a literal — a ternary
 * (`op === "push" ? "git_push" : "git_pull"`) or a `cmd` parameter threaded
 * into a shared mutation helper. The scanner below only sees literals at the
 * `invoke(` call site, so these are listed here instead. Each is still checked
 * to appear *somewhere* in the app source, so a typo cannot hide in this list.
 */
const DYNAMICALLY_DISPATCHED = [
  "cancel_loop", // ScheduleView: task.kind === "loop" ? … : …
  "cancel_schedule",
  "git_push", // FilesView: op === "push" ? … : …
  "git_pull",
  "install_plugin", // PluginsView: runPluginMutation(cmd, args)
  "uninstall_plugin",
  "set_plugin_enabled",
  "test_decision_end_to_end", // SettingsPanel: kind → cmd chain
  "test_decision_via_claude_cli",
];

/**
 * A typo in a LIVE_ROUTES key is invisible at runtime: the command simply falls
 * through to the fixtures, and the harness quietly reports mock data as if it
 * were real. That is the exact failure this whole harness exists to prevent, so
 * pin every key to a command the frontend actually invokes.
 */
function collectInvokedCommands(dir: string, out = new Set<string>()): Set<string> {
  for (const entry of readdirSync(dir)) {
    if (entry === "node_modules" || entry === "generated") continue;
    // Tests are not call sites — counting them would let a stale LIVE_ROUTES
    // key stay "pinned" by nothing but a test fixture that mentions it.
    if (/\.test\.tsx?$/.test(entry)) continue;
    const p = join(dir, entry);
    if (statSync(p).isDirectory()) {
      collectInvokedCommands(p, out);
    } else if (/\.tsx?$/.test(entry)) {
      const src = readFileSync(p, "utf8");
      // The generic can hold an inline object type (`invoke<{ pid: number }>`),
      // so the parameter list must allow braces — `[^>]*`, not `[^>{}]*`.
      for (const m of src.matchAll(/invoke(?:<[^>]*>)?\(\s*"([a-z0-9_]+)"/g)) {
        out.add(m[1]);
      }
    }
  }
  return out;
}

/** Every string literal in the app source — the typo net for the list above. */
function collectStringLiterals(dir: string, out = new Set<string>()): Set<string> {
  for (const entry of readdirSync(dir)) {
    if (entry === "node_modules" || entry === "generated") continue;
    const p = join(dir, entry);
    if (statSync(p).isDirectory()) {
      collectStringLiterals(p, out);
    } else if (/\.tsx?$/.test(entry)) {
      for (const m of readFileSync(p, "utf8").matchAll(/"([a-z0-9_]+)"/g)) {
        out.add(m[1]);
      }
    }
  }
  return out;
}

/**
 * Routes `hooks_server::serve` answers, resolved through the shared `routes`
 * module. Mirrors the extractor in `claw-fleet-core/tests/backend_drift_guard.rs`
 * (Check B), which does the same job for the Rust client.
 */
function servedRoutes(): { exact: Set<string>; prefixes: string[] } {
  const core = join(__dirname, "..", "..", "..", "claw-fleet-core", "src");
  const consts = new Map<string, string>();
  const routesRs = readFileSync(join(core, "routes.rs"), "utf8");
  for (const m of routesRs.matchAll(/pub const ([A-Z][A-Z0-9_]*): &str = "([^"]*)";/g)) {
    consts.set(m[1], m[2]);
  }
  const dir = join(core, "hooks_server");
  const src = readdirSync(dir)
    .filter((f) => f.endsWith(".rs"))
    .map((f) => readFileSync(join(dir, f), "utf8"))
    .join("\n");

  const exact = new Set<string>();
  const prefixes: string[] = [];
  // `"/path" =>` / `"/path" if …` / `"/path" |` match arms.
  for (const m of src.matchAll(/"(\/[^"]*)"\s*(?:=>|if\b|\|)/g)) {
    exact.add(m[1].split("?")[0]);
  }
  // The same arms after the migration to `routes::CONST`.
  for (const m of src.matchAll(/(?:crate::)?routes::([A-Z][A-Z0-9_]*)\s*(?:=>|if\b|\|)/g)) {
    const p = consts.get(m[1]);
    if (!p) continue;
    if (p.endsWith("/")) prefixes.push(p);
    else exact.add(p);
  }
  for (const m of src.matchAll(/starts_with\(\s*"(\/[^"]*)"/g)) prefixes.push(m[1]);
  for (const m of src.matchAll(/starts_with\(\s*(?:crate::)?routes::([A-Z][A-Z0-9_]*)/g)) {
    const p = consts.get(m[1]);
    if (p) prefixes.push(p);
  }
  return { exact, prefixes };
}

describe("live proxy route table", () => {
  const invoked = collectInvokedCommands(join(__dirname, ".."));

  it("finds the frontend's invoke() call sites at all (guards the scanner)", () => {
    expect(invoked.has("list_sessions")).toBe(true);
    expect(invoked.has("get_messages_tail")).toBe(true);
    expect(invoked.size).toBeGreaterThan(50);
  });

  it("maps only commands the frontend really invokes", () => {
    const known = new Set([...invoked, ...DYNAMICALLY_DISPATCHED]);
    const unknown = Object.keys(LIVE_ROUTES).filter((cmd) => !known.has(cmd));
    expect(unknown).toEqual([]);
  });

  it("the dynamic-dispatch escape hatch holds no typos", () => {
    const literals = collectStringLiterals(join(__dirname, ".."));
    // Each name must still exist verbatim in the source; and none of them may
    // be reachable as a literal `invoke(` (that would mean the list is stale).
    expect(DYNAMICALLY_DISPATCHED.filter((c) => !literals.has(c))).toEqual([]);
    expect(DYNAMICALLY_DISPATCHED.filter((c) => invoked.has(c))).toEqual([]);
  });

  /**
   * A path that no route serves 404s at runtime, and the frontend's own catch
   * turns that into an empty view rather than a visible error — indistinguishable
   * from "the host has no data". Three of these (`/daily_report/stats`,
   * `/mobile_relay/qr`, `/permission_prompt/respond`) were written by hand from
   * the route *name* rather than the const and were all wrong; this test is what
   * caught them.
   */
  it("only calls paths hooks_server actually serves", () => {
    const { exact, prefixes } = servedRoutes();
    expect(exact.size).toBeGreaterThan(80);
    const called = new Set<string>();
    for (const mapper of Object.values(LIVE_ROUTES)) {
      // Args are only read to build query/body strings, so a proxy of `{}` is
      // enough to get at the path (template paths interpolate to `undefined`,
      // which is why the source-prefix ones are matched by prefix below).
      called.add(mapper({}).path);
    }
    const unserved = [...called]
      .filter((p) => !exact.has(p) && !prefixes.some((pre) => p.startsWith(pre)))
      .sort();
    expect(unserved).toEqual([]);
  });

  /**
   * `hooks_server` answers 405 to anything but POST on `routes::POST_ONLY`
   * (side-effect routes kept off GET so a cross-site page cannot fire them),
   * so a mapper still sending GET there breaks that button in the web build.
   */
  it("uses POST for every route hooks_server serves POST-only", () => {
    const routesRs = readFileSync(
      join(__dirname, "..", "..", "..", "claw-fleet-core", "src", "routes.rs"),
      "utf8",
    );
    const consts = new Map<string, string>();
    for (const m of routesRs.matchAll(/pub const ([A-Z][A-Z0-9_]*): &str = "([^"]*)";/g)) {
      consts.set(m[1], m[2]);
    }
    const block = routesRs.match(/pub const POST_ONLY: &\[&str\] = &\[([\s\S]*?)\];/);
    expect(block).not.toBeNull();
    const postOnly = new Set(
      [...block![1].replace(/\/\/.*$/gm, "").matchAll(/([A-Z][A-Z0-9_]*)/g)].map((m) =>
        consts.get(m[1]),
      ),
    );
    expect(postOnly.has("/stop")).toBe(true);
    const wrong = Object.entries(LIVE_ROUTES)
      .map(([cmd, mapper]) => ({ cmd, req: mapper({}) }))
      .filter(({ req }) => postOnly.has(req.path) && req.method !== "POST")
      .map(({ cmd, req }) => `${cmd}: ${req.method} ${req.path}`);
    expect(wrong).toEqual([]);
  });

  /**
   * `wikiFileUrl` builds an `<iframe src>` by hand, so it never passes through
   * `LIVE_ROUTES` and the test above cannot see it. It still needs the server
   * to answer, and specifically at a *prefix*: the published `index.html`
   * reaches its bundle through relative refs, which the browser resolves
   * against the URL's directory. The existing `/wiki_file?slug=` query route
   * cannot serve that shape — one segment carrying the whole doc sends
   * `assets/style.css` somewhere else entirely.
   *
   * Asserted against the served prefix list rather than a substring of the
   * source: `expect(src).toContain("/wiki_asset")` would also pass for a route
   * named `/wiki_assets_typo`.
   */
  it("serves the wiki-asset prefix the web build's iframe src is built from", () => {
    const { prefixes } = servedRoutes();
    expect(prefixes).toContain("/wiki_asset/");
  });

  /**
   * Same story for the decision card's preview iframe: `decisionAssetUrl`
   * builds the `src` by hand, so `LIVE_ROUTES` never sees it, and the served
   * `index.html` reaches the question's images through relative refs
   * (`<img src="chart.png">` — the documented contract for `fleet__ask`'s
   * `images`), which only resolve if the doc keeps its own directory.
   */
  it("serves the decision-asset prefix the web build's card preview is built from", () => {
    const { prefixes } = servedRoutes();
    expect(prefixes).toContain("/decision_asset/");
  });

  it("covers the session-data commands the detail view depends on", () => {
    for (const cmd of [
      "list_sessions",
      "get_messages",
      "get_messages_tail",
      "get_dsh_session_cost",
      "get_dsh_token_breakdown",
      "list_session_decisions",
    ]) {
      expect(Object.keys(LIVE_ROUTES)).toContain(cmd);
    }
  });

  /**
   * Body casing is per-struct, not per-surface. The one-off `struct Req` inside
   * a single `remote.rs` fn declares no `rename_all`, so its fields go out
   * snake_case — while the shared request types in `claw-fleet-core` are
   * camelCase. Sending the wrong one is a 400 with a body nobody reads
   * (`missing field user_title`), which is how the first four of these shipped.
   */
  it("keeps snake_case bodies snake_case", () => {
    expect(LIVE_ROUTES.apply_interaction_mode({}).body).toHaveProperty("user_title");
    expect(LIVE_ROUTES.apply_prd_mode({}).body).toHaveProperty("user_title");
    expect(LIVE_ROUTES.reconcile_codex_guidance({}).body).toHaveProperty("user_title");
    expect(LIVE_ROUTES.install_plugin({ pluginId: "p" }).body).toEqual({ plugin_id: "p" });
    expect(LIVE_ROUTES.uninstall_plugin({ pluginId: "p" }).body).toEqual({ plugin_id: "p" });
    expect(LIVE_ROUTES.set_plugin_enabled({ pluginId: "p", enabled: true }).body).toEqual({
      plugin_id: "p",
      enabled: true,
    });
    expect(LIVE_ROUTES.delete_skill({ skillPath: "/s" }).body).toEqual({ skill_path: "/s" });
  });

  /**
   * The host-settings POSTs pass the config object straight through, so
   * the only thing that can be wrong is which IPC arg it comes from — and the
   * frontend is not consistent: `set_auto_resume_config` sends `{ config }`
   * while `set_decision_panel_config` sends `{ cfg }`. Reading the wrong one posts `undefined`,
   * which serializes to no body at all and 400s on the server.
   */
  it("takes each host-settings body from the arg name the caller uses", () => {
    expect(LIVE_ROUTES.set_auto_resume_config({ config: { enabled: false } }).body).toEqual({
      enabled: false,
    });
    expect(
      LIVE_ROUTES.set_decision_panel_config({ cfg: { wait_seconds: 600 } }).body,
    ).toEqual({ wait_seconds: 600 });
  });

  /**
   * The v3 terminal button ("End Task" / "Abandon Task") is the *only* thing
   * that distinguishes it from a plain dismissal: `cancelled: true` alone is the
   * pre-v3 Cancel. This arm dropped `taskOutcome` from the body until 2026-09-08,
   * so every terminal press in the browser build (fleet-cloud, `fleet webui`)
   * stamped no task outcome, never marked the session Done, and recorded the
   * card as `cancelled`—the verdict was silently lost, with a `{"ok":true}`
   * coming back.
   */
  it("carries the fleet-ask terminal verdict to the server", () => {
    expect(
      LIVE_ROUTES.respond_to_fleet_ask({ id: "c", answers: {}, cancelled: true, taskOutcome: "abandoned" }).body,
    ).toMatchObject({ id: "c", cancelled: true, taskOutcome: "abandoned" });
    // A real answer carries no verdict, and must not invent one.
    expect(
      LIVE_ROUTES.respond_to_fleet_ask({ id: "c", answers: { q: "a" }, cancelled: false }).body,
    ).toMatchObject({ cancelled: false, taskOutcome: undefined });
  });

  it("keeps camelCase bodies camelCase", () => {
    // `SpawnSessionRequest` is `rename_all = "camelCase"`.
    expect(LIVE_ROUTES.spawn_new_claude_session({ workspacePath: "/w" }).body).toMatchObject({
      workspacePath: "/w",
    });
  });

  /**
   * Routes that answer a JSON *envelope* while the command returns one field of
   * it. `RemoteBackend` unwraps these in Rust — e.g. `/chat_workspace` answers
   * `{"path": …}` and `fn chat_workspace` deserializes into a local `Resp` and
   * returns `resp.path` — so a mapper without `pick` hands the caller an object
   * where it declared a string.
   *
   * That is not a cosmetic mismatch. `useChatWorkspace` stores the value and
   * `NewSessionForm` puts it in `setWorkspace`; picking the chat pill then made
   * the whole page go blank, because something downstream does string work on
   * an object and React unmounts the tree mid-render.
   *
   * To re-derive the list after a `remote.rs` change: find every method in
   * `impl Backend for RemoteBackend` that declares a local `#[derive(Deserialize)]`
   * struct and returns one of its fields. As of this test that is
   * `analyze_guard_command`, `chat_workspace`, `get_claude_binary_override`,
   * `get_skill_autosync`, `mobile_relay_qr_svg`, `upload_attachment` — the last
   * two of those are the QR (already picked) and the attachment upload (not
   * routed in the browser build at all), and `get_skill_autosync` has no
   * frontend caller.
   */
  it("unwraps the envelope routes the same field RemoteBackend does", () => {
    expect(LIVE_ROUTES.chat_workspace({}).pick).toBe("path");
    expect(LIVE_ROUTES.get_claude_binary_override({}).pick).toBe("path");
    expect(LIVE_ROUTES.analyze_guard_command({}).pick).toBe("analysis");
    expect(LIVE_ROUTES.mobile_relay_qr_svg({}).pick).toBe("svg");
  });

  /**
   * A pasted screenshot has no path anywhere — not on the host, not in the
   * page. The desktop parks the bytes in `$TMPDIR/fleet-pasted` and lets a
   * second command move them into the store; the browser build has no host
   * temp dir to park in, so the one POST has to land them in the store
   * directly. Hence `from_clipboard=1`, which is what selects the store over
   * the temp dir on the route's side.
   *
   * The bytes go as the raw body, not inside `body`: JSON-encoding a 3 MB
   * screenshot as an array of integers is ~4x the bytes for a route that reads
   * the body verbatim.
   */
  it("posts pasted bytes into the persistent store, not as JSON", () => {
    // The composer sends base64 (the desktop's IPC is JSON); over HTTP it goes
    // back to being bytes.
    const req = LIVE_ROUTES.stage_pasted_attachment({ bytesB64: "AQID", extension: "png" });
    expect(req.method).toBe("POST");
    expect(req.path).toBe("/elicitation/upload");
    expect(req.query?.from_clipboard).toBe("1");
    expect(String(req.query?.name)).toMatch(/\.png$/);
    expect(req.body).toBeUndefined();
    expect([...(req.rawBody as Uint8Array)]).toEqual([1, 2, 3]);
    // The route answers `{"path": …}`; the command returns the bare path.
    expect(req.pick).toBe("path");
  });

  it("builds the tail request the store issues", () => {
    expect(LIVE_ROUTES.get_messages_tail({ jsonlPath: "dsh://s-1", tail: 150 })).toEqual({
      method: "GET",
      path: "/messages",
      query: { path: "dsh://s-1", tail: "150" },
    });
  });
});

/**
 * Query encoding, which is not a detail: `hooks_server::parse_query` splits on
 * `&` / `=` and hands each raw value to `percent_decode_str`. Percent-decoding
 * does not touch `+`, so a value serialized the *form* way — which is what
 * `URLSearchParams` does — arrives with a literal plus where the space was.
 *
 * `RemoteBackend`, the surface this table mirrors, percent-encodes with
 * `NON_ALPHANUMERIC` and so sends `%20`. Anything named with a space (`/Users/x/
 * My Project`, `my shot.png`) is the whole failure mode: the route looks up a
 * path that does not exist and answers 404 or empty, and the UI shows it as
 * "no data".
 */
/**
 * The browser build's replacement for the desktop's "pick a destination, then
 * write there" export. `save()` answers null in a tab, so the old path returned
 * one line later having silently done nothing.
 *
 * Pinned here rather than in `WikiView` because the failure mode is the *path*:
 * a route nobody serves 404s, `exportDoc`'s caller shows that as a failed
 * export, and no test would have caught the typo — the same class the
 * `LIVE_ROUTES` path sweep above exists for, which does not see this literal
 * because it is not a mapped command.
 */
describe("downloadWikiExport", () => {
  it("calls a path hooks_server serves, with the slug percent-encoded", async () => {
    expect(servedRoutes().exact).toContain("/wiki_export");

    const seen: string[] = [];
    const realFetch = globalThis.fetch;
    const realCreate = URL.createObjectURL;
    const realRevoke = URL.revokeObjectURL;
    globalThis.fetch = (async (input: RequestInfo | URL) => {
      seen.push(String(input));
      return new Response(new Blob(["# doc"]), { status: 200 });
    }) as typeof fetch;
    URL.createObjectURL = () => "blob:stub";
    URL.revokeObjectURL = () => {};
    try {
      const { downloadWikiExport } = await import("./liveProxy");
      await downloadWikiExport("arch/my notes", "v2", "notes.md");
    } finally {
      globalThis.fetch = realFetch;
      URL.createObjectURL = realCreate;
      URL.revokeObjectURL = realRevoke;
    }

    expect(seen).toHaveLength(1);
    // The whole pathname, not a substring: `toContain("/wiki_export")` is also
    // satisfied by a typo'd `/wiki_exportt`, which is exactly the mistake this
    // is here to catch (verified by mutating the literal).
    const url = new URL(seen[0]);
    expect(url.pathname.replace(/^\/__live/, "")).toBe("/wiki_export");
    expect(url.search).toContain("my%20notes");
    expect(url.search).toContain("version=v2");
  });
});

/**
 * The bundled Fleet SKILL.md, downloadable in the browser build.
 *
 * On the desktop `save_skill_file` writes a compile-time `include_str!`
 * constant to a path the user picks — the frontend never holds the text and a
 * tab has no path to write to, so this is the one gap in the export family that
 * needed a route rather than a re-routing. Pinned the same way as the wiki one:
 * the whole pathname, against what `hooks_server` really serves.
 */
describe("downloadFleetSkill", () => {
  it("calls a path hooks_server actually serves", async () => {
    expect(servedRoutes().exact).toContain("/fleet_skill");

    const seen: string[] = [];
    const realFetch = globalThis.fetch;
    const realCreate = URL.createObjectURL;
    const realRevoke = URL.revokeObjectURL;
    globalThis.fetch = (async (input: RequestInfo | URL) => {
      seen.push(String(input));
      return new Response(new Blob(["# Fleet"]), { status: 200 });
    }) as typeof fetch;
    URL.createObjectURL = () => "blob:stub";
    URL.revokeObjectURL = () => {};
    try {
      const { downloadFleetSkill } = await import("./liveProxy");
      await downloadFleetSkill();
    } finally {
      globalThis.fetch = realFetch;
      URL.createObjectURL = realCreate;
      URL.revokeObjectURL = realRevoke;
    }

    expect(seen).toHaveLength(1);
    expect(new URL(seen[0]).pathname.replace(/^\/__live/, "")).toBe("/fleet_skill");
  });
});

describe("query encoding matches RemoteBackend", () => {
  it("sends a space as %20, not as +", async () => {
    const seen: string[] = [];
    const realFetch = globalThis.fetch;
    globalThis.fetch = (async (input: RequestInfo | URL) => {
      seen.push(String(input));
      return new Response("[]", { status: 200 });
    }) as typeof fetch;
    try {
      const { liveInvoke } = await import("./liveProxy");
      await liveInvoke("get_messages", { jsonlPath: "/Users/x/My Project/a b.jsonl" });
    } finally {
      globalThis.fetch = realFetch;
    }
    expect(seen).toHaveLength(1);
    expect(seen[0]).toContain("My%20Project");
    expect(seen[0]).not.toContain("+");
  });
});

/**
 * `list_pending_decisions` is what the page reconciles its card set against —
 * on mount, on SSE reconnect, when the tab becomes visible, and on a timer. It
 * used to fan out to all six `/…/pending` routes and stitch the buckets (plus
 * the display-field resolution) back together in TypeScript, which put a third
 * copy of that union next to `LocalBackend`'s and the route handlers'. Now it
 * is one request to `/decisions/pending`, answered by the same
 * `pending_decisions::collect` the Tauri command calls.
 *
 * The failure mode this pins is silence: `useDecisionEvents` reads
 * `p.elicitation` / `p.fleetAsk` / … with `?.forEach`, so a payload that is the
 * wrong shape — or a path nobody serves — throws nothing and simply produces no
 * cards, which no click-through catches.
 */
describe("list_pending_decisions", () => {
  it("asks the one route hooks_server actually serves, and passes the buckets through", async () => {
    // The whole pathname against the real dispatch table: `toContain` on a
    // substring would also accept a typo'd `/decisions/pendingg`.
    expect(servedRoutes().exact).toContain("/decisions/pending");

    const payload = {
      guard: [{ id: "g1", sessionId: "s1", workspaceName: "resolved-ws", aiTitle: "t" }],
      elicitation: [],
      fleetAsk: [{ id: "f1", sessionId: "s1", workspaceName: "resolved-ws", aiTitle: "t" }],
      a2uiRender: [],
      planApproval: [],
      permissionPrompt: [],
    };
    const seen: string[] = [];
    const realFetch = globalThis.fetch;
    globalThis.fetch = (async (input: RequestInfo | URL) => {
      seen.push(new URL(String(input), "http://localhost").pathname);
      return new Response(JSON.stringify(payload), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    }) as typeof fetch;
    try {
      const { liveInvoke } = await import("./liveProxy");
      const res = await liveInvoke("list_pending_decisions", {});
      expect(res.handled).toBe(true);
      expect(res.value).toEqual(payload);
    } finally {
      globalThis.fetch = realFetch;
    }

    // One round trip, not seven — this runs on a timer now.
    expect(seen).toHaveLength(1);
    expect(seen[0].replace(/^\/__live/, "")).toBe("/decisions/pending");
  });

  it("degrades to an empty snapshot rather than a non-object the hook would read fields off", async () => {
    const realFetch = globalThis.fetch;
    globalThis.fetch = (async () =>
      new Response("null", {
        status: 200,
        headers: { "Content-Type": "application/json" },
      })) as typeof fetch;
    try {
      const { liveInvoke } = await import("./liveProxy");
      const res = await liveInvoke("list_pending_decisions", {});
      expect(res.value).toEqual({});
    } finally {
      globalThis.fetch = realFetch;
    }
  });
});

/**
 * The SSE bridge is the browser build's only live channel, and a name missing
 * from `FORWARDED_SSE_EVENTS` fails *silently*: the server broadcasts, nobody
 * listens, and the UI just never updates. That is how `decision-parked` was
 * lost until 2026-09-08—a card that timed out kept counting down in the
 * browser with no "Timed Out" badge, while the desktop (Tauri events, no
 * allowlist) showed it correctly.
 */
/**
 * The stream used to close itself for good after three failed attempts. Three
 * strikes takes about 24 seconds to collect — a server restart, a wifi switch or
 * a sleeping laptop is enough — and the page that spent them then had no live
 * channel for the rest of its life *and* stopped counting as a consumer, so the
 * server quit writing `~/.fleet/consumer.heartbeat` and every agent question
 * fell through to its own terminal prompt. Nothing in the UI said so.
 */
describe("event stream reconnection", () => {
  it("backs off and keeps trying, with no attempt count that ends in surrender", async () => {
    const { eventStreamRetryDelayMs } = await import("./liveProxy");
    // Doubling from 1s…
    expect(eventStreamRetryDelayMs(1)).toBe(1000);
    expect(eventStreamRetryDelayMs(2)).toBe(2000);
    expect(eventStreamRetryDelayMs(3)).toBe(4000);
    // …capped, so a deployment that cannot serve SSE is retried cheaply
    // forever rather than abandoned.
    expect(eventStreamRetryDelayMs(50)).toBe(30_000);
    expect(eventStreamRetryDelayMs(1_000_000)).toBe(30_000);
    // Finite for every input: an `Infinity` here would schedule a timeout that
    // never fires, which is surrender wearing a backoff's clothes.
    expect(Number.isFinite(eventStreamRetryDelayMs(1_000_000))).toBe(true);
  });

  it("no longer has a give-up threshold in the source", () => {
    const src = readFileSync(join(__dirname, "liveProxy.ts"), "utf8");
    expect(src).not.toContain("EVENT_STREAM_MAX_FAILURES");
    expect(src).not.toContain("gave up after");
  });
});

describe("forwarded SSE events", () => {
  /** Event names `useDecisionEvents` attaches a listener for. */
  function listenedDecisionEvents(): string[] {
    const src = readFileSync(join(__dirname, "..", "hooks", "useDecisionEvents.ts"), "utf8");
    const out = new Set<string>();
    for (const m of src.matchAll(/listen(?:<[^>]*>)?\(\s*"([a-z0-9-]+)"/g)) out.add(m[1]);
    // The dismissal listeners are built from an array literal, not a `listen("…")`
    // call site, so pick those names up too.
    for (const m of src.matchAll(/"([a-z0-9-]+-dismissed)"/g)) out.add(m[1]);
    return [...out].sort();
  }

  /** Event names `hooks_server` broadcasts over `/events`. */
  function broadcastEvents(): Set<string> {
    const dir = join(__dirname, "..", "..", "..", "claw-fleet-core", "src", "hooks_server");
    const src = readdirSync(dir)
      .filter((f) => f.endsWith(".rs"))
      .map((f) => readFileSync(join(dir, f), "utf8"))
      .join("\n");
    const out = new Set<string>();
    for (const m of src.matchAll(/broadcast\(\s*"([a-z0-9-]+)"/g)) out.add(m[1]);
    return out;
  }

  it("forwards every decision event the frontend listens for", () => {
    const listened = listenedDecisionEvents();
    // Guards the scanner itself.
    expect(listened).toContain("fleet-ask-request");
    expect(listened).toContain("decision-parked");
    expect(listened.filter((e) => !FORWARDED_SSE_EVENTS.includes(e))).toEqual([]);
  });

  it("forwards only events hooks_server really broadcasts", () => {
    const broadcast = broadcastEvents();
    expect(broadcast.has("fleet-ask-request")).toBe(true);
    expect(FORWARDED_SSE_EVENTS.filter((e) => !broadcast.has(e))).toEqual([]);
  });
});

/**
 * The browser build has no compile-time version constant, so the settings row
 * would print nothing at all unless this composite fetches one. `/health` is
 * the only public (token-free) route that carries it.
 */
describe("get_app_version composite", () => {
  async function withFetch(
    responder: (path: string) => Response,
    run: () => Promise<unknown>,
  ) {
    const realFetch = globalThis.fetch;
    const seen: string[] = [];
    globalThis.fetch = (async (input: RequestInfo | URL) => {
      const path = new URL(String(input), "http://localhost").pathname;
      seen.push(path);
      return responder(path);
    }) as typeof fetch;
    try {
      return { value: await run(), seen };
    } finally {
      globalThis.fetch = realFetch;
    }
  }

  it("reads the serving process's version off /health", async () => {
    const { liveInvoke } = await import("./liveProxy");
    const { value, seen } = await withFetch(
      () => new Response(JSON.stringify({ version: "2.6.2", status: "ok" }), { status: 200 }),
      () => liveInvoke("get_app_version", {}),
    );
    expect(seen[0].endsWith("/health")).toBe(true);
    expect(value).toEqual({ handled: true, value: "2.6.2" });
  });

  it("degrades to an empty string when the probe fails", async () => {
    const { liveInvoke } = await import("./liveProxy");
    const { value } = await withFetch(
      () => new Response("nope", { status: 500 }),
      () => liveInvoke("get_app_version", {}),
    );
    // Not "web", not "unknown" — the row hides on empty, and anything else
    // would be printed as if it were a version.
    expect(value).toEqual({ handled: true, value: "" });
  });

  it("degrades to an empty string when /health answers without a version", async () => {
    const { liveInvoke } = await import("./liveProxy");
    const { value } = await withFetch(
      () => new Response(JSON.stringify({ status: "ok" }), { status: 200 }),
      () => liveInvoke("get_app_version", {}),
    );
    expect(value).toEqual({ handled: true, value: "" });
  });

  it("reads the build commit off the same route", async () => {
    const { liveInvoke } = await import("./liveProxy");
    const { value, seen } = await withFetch(
      () =>
        new Response(JSON.stringify({ version: "2.6.2", commit: "b437239", status: "ok" }), {
          status: 200,
        }),
      () => liveInvoke("desktop_build_commit", {}),
    );
    expect(seen[0].endsWith("/health")).toBe(true);
    expect(value).toEqual({ handled: true, value: "b437239" });
  });

  it("passes \"unknown\" through for the settings row to filter", async () => {
    const { liveInvoke } = await import("./liveProxy");
    const { value } = await withFetch(
      () =>
        new Response(JSON.stringify({ version: "2.6.2", commit: "unknown", status: "ok" }), {
          status: 200,
        }),
      () => liveInvoke("desktop_build_commit", {}),
    );
    // The desktop's own command answers "unknown" the same way; the row filters
    // it in one place rather than each transport inventing its own empty.
    expect(value).toEqual({ handled: true, value: "unknown" });
  });

  it("degrades to an empty string when an older server omits commit", async () => {
    const { liveInvoke } = await import("./liveProxy");
    const { value } = await withFetch(
      () => new Response(JSON.stringify({ version: "2.6.1", status: "ok" }), { status: 200 }),
      () => liveInvoke("desktop_build_commit", {}),
    );
    expect(value).toEqual({ handled: true, value: "" });
  });
});

/**
 * The guidance appliers write the *host's* real `~/.claude/fleet-*.md`, so the
 * language they are written in has to come from the user, never from a default.
 *
 * What this pins down happened for real: `?mock&live` installs `tauri-mock`,
 * which — unlike `webTransport` — never calls `setHostPrefsSource`, and the old
 * fallback answered `locale: "en"`. The since-removed `controlPlaneSelfHeal`
 * posted these on every App mount, so one headless `live-ui.sh` screenshot run rewrote a Chinese
 * user's whole control plane in English, and every session started afterwards
 * answered in the wrong language.
 */
describe("guidance applies without a host locale", () => {
  async function invokeWithFetchSpy(cmd: string) {
    const { liveInvoke } = await import("./liveProxy");
    const realFetch = globalThis.fetch;
    const seen: string[] = [];
    globalThis.fetch = (async (input: RequestInfo | URL) => {
      seen.push(new URL(String(input), "http://localhost").pathname);
      return new Response("{}", { status: 200 });
    }) as typeof fetch;
    try {
      return { value: await liveInvoke(cmd, {}), seen };
    } finally {
      globalThis.fetch = realFetch;
    }
  }

  it("skips the probe entirely when no host-prefs source is installed", async () => {
    const { clearHostPrefsSource, GUIDANCE_COMMANDS } = await import("./liveProxy");
    clearHostPrefsSource();
    for (const cmd of GUIDANCE_COMMANDS) {
      const { value, seen } = await invokeWithFetchSpy(cmd);
      // Handled, so the caller does not fall through to the fixtures either —
      // the apply is simply a no-op.
      expect(value, cmd).toEqual({ handled: true, value: null });
      expect(seen, cmd).toEqual([]);
    }
  });

  it("skips when the installed source has no language on record", async () => {
    const { setHostPrefsSource } = await import("./liveProxy");
    setHostPrefsSource(() => ({ userTitle: "", locale: "" }));
    const { seen } = await invokeWithFetchSpy("apply_interaction_mode");
    expect(seen).toEqual([]);
  });

  it("forwards the apply once a language is known", async () => {
    const { setHostPrefsSource, clearHostPrefsSource } = await import("./liveProxy");
    setHostPrefsSource(() => ({ userTitle: "", locale: "zh" }));
    try {
      const { seen } = await invokeWithFetchSpy("apply_interaction_mode");
      expect(seen).toEqual([expect.stringContaining("/apply_interaction_mode")]);
    } finally {
      clearHostPrefsSource();
    }
  });

  it("guards every guidance route the proxy can reach", async () => {
    const { GUIDANCE_COMMANDS, LIVE_ROUTES } = await import("./liveProxy");
    // A guarded command that is not a route would be a typo silently guarding
    // nothing; a guidance route left out of the set is the original bug back.
    for (const cmd of GUIDANCE_COMMANDS) {
      expect(Object.keys(LIVE_ROUTES), cmd).toContain(cmd);
    }
    // "Writes guidance" is exactly "carries a locale in its body" — the
    // `remove_*` twins take none, and removal means the same thing in every
    // language, so they are deliberately not guarded.
    const guidanceRoutes = Object.keys(LIVE_ROUTES).filter((c) => {
      const body = LIVE_ROUTES[c]({}).body as Record<string, unknown> | undefined;
      return !!body && "locale" in body;
    });
    expect([...GUIDANCE_COMMANDS].sort()).toEqual(guidanceRoutes.sort());
  });
});
