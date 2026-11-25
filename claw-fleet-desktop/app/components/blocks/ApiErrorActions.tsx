import { useCallback, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";

import {
  RETRY_LIVE_PROMPT,
  actionsForLiveSession,
  type ErrorAction,
  type SyntheticErrorInfo,
} from "../../../../shared-ts/syntheticError";
import type { Delivery, ProcRecord } from "../../types";
import { cliUpgradeFor, modelChoicesFor } from "../../modelChoices";
import { useModelCatalogState } from "../../useModelCatalog";
import { canResumeSession, resumeErrorText, resumeSession } from "../sessionResume";
import { ProcTerminal } from "../ProcTerminal";
import { ApiErrorBlock } from "./ApiErrorBlock";
import { Skeleton, Spinner } from "../loading";
import styles from "./ApiErrorBlock.module.css";

/** What a failed-turn card needs to know about the session it sits in. Passed
 *  down instead of the whole `SessionInfo` because `MessageList` deliberately
 *  does not take one — it renders transcripts from several sources, some of
 *  which have no live session behind them at all. */
export interface ApiErrorContext {
  sessionId: string;
  workspacePath: string;
  agentSource: string;
  isSubagent?: boolean;
  /** The session's process is still running (the composer's own
   *  `canEnqueueSession` test). A failed main-thread turn leaves it alive while
   *  a background subagent runs, and a resume is then refused. */
  live?: boolean;
  /** The refusal card that may still rewind-and-rewrite
   *  (`rewritableRefusalUuid` over the transcript); null when none may. */
  rewritableRefusal?: string | null;
}

/**
 * The failed-turn card, with its buttons connected.
 *
 * Split from `ApiErrorBlock` so the card stays a pure render: everything here
 * has a side effect (a resume, a spawned login shell, a browser tab) and needs
 * the session context, while the card itself is reused by the phone, which
 * reaches the same backend through an entirely different transport.
 *
 * With no `ctx` — a transcript opened for a session Fleet cannot act on — this
 * degrades to the card alone. That is the honest rendering: the classification
 * is still worth showing, the buttons would be lies.
 */
export function ApiErrorActions({
  info,
  ctx,
}: {
  info: SyntheticErrorInfo;
  ctx?: ApiErrorContext | null;
}) {
  const { t } = useTranslation();
  const [busy, setBusy] = useState<ErrorAction | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [done, setDone] = useState<ErrorAction | "rewrite" | null>(null);
  const [picking, setPicking] = useState(false);
  const [loginProc, setLoginProc] = useState<ProcRecord | null>(null);
  const [rewrite, setRewrite] = useState("");
  const [rewriting, setRewriting] = useState(false);
  const { catalog, loaded: catalogLoaded } = useModelCatalogState();

  const resumable = ctx
    ? canResumeSession({
        isSubagent: ctx.isSubagent ?? false,
        agentSource: ctx.agentSource,
      })
    : false;

  const harness = ctx?.agentSource === "codex" ? "codex" : "claude";
  const models = useMemo(() => modelChoicesFor(catalog, harness), [catalog, harness]);
  const cliHint = cliUpgradeFor(catalog, harness);

  /** Run a resume, reporting whatever the backend said if it refused. */
  const fire = useCallback(
    async (action: ErrorAction, args: { prompt?: string; model?: string }) => {
      if (!ctx) return;
      setBusy(action);
      setError(null);
      try {
        await resumeSession({
          sessionId: ctx.sessionId,
          workspacePath: ctx.workspacePath,
          agentSource: ctx.agentSource,
          ...args,
        });
        setDone(action);
      } catch (e) {
        setError(resumeErrorText(e));
      } finally {
        setBusy(null);
      }
    },
    [ctx],
  );

  const onAction = useCallback(
    (action: ErrorAction) => {
      if (!ctx) return;
      switch (action) {
        case "retry":
          if (ctx.live) {
            // Process still alive: a resume would be refused by the drive
            // lease, so hand the live process a "carry on" message — the same
            // path the composer's enqueue mode takes.
            setBusy("retry");
            setError(null);
            invoke<Delivery>("enqueue_session_message", {
              sessionId: ctx.sessionId,
              workspacePath: ctx.workspacePath,
              text: RETRY_LIVE_PROMPT,
            })
              .then(() => setDone("retry"))
              .catch((e: unknown) => setError(resumeErrorText(e)))
              .finally(() => setBusy(null));
            return;
          }
          // No prompt: the resumed agent picks up the turn the failure cut off,
          // which is the same thing the rate-limit control and the auto-resume
          // scheduler do.
          void fire("retry", {});
          return;
        case "compact":
          void fire("compact", { prompt: "/compact" });
          return;
        case "switchModel":
          setPicking((v) => !v);
          return;
        case "openUrl":
          if (info.url) {
            void import("@tauri-apps/plugin-opener").then(({ openUrl }) =>
              openUrl(info.url!).catch((e: unknown) => setError(resumeErrorText(e))),
            );
          }
          return;
        case "login":
          // `claude auth login` is an OAuth handshake: it prints a URL and then
          // waits for a pasted code, so it needs a real pty and a place to type
          // — not a fire-and-forget spawn. Fleet already owns both (the
          // Terminal page's proc runner), so the card borrows them
          // inline rather than sending the user off to find a terminal.
          setBusy("login");
          setError(null);
          invoke<ProcRecord>("run_workspace_proc", {
            workspacePath: ctx.workspacePath,
            command: "claude auth login",
            cols: 80,
            rows: 24,
          })
            .then((rec) => setLoginProc(rec))
            .catch((e: unknown) => setError(resumeErrorText(e)))
            .finally(() => setBusy(null));
          return;
      }
    },
    [ctx, fire, info.url],
  );

  // A button that cannot work must not be drawn. `openUrl` and `login` stand on
  // their own; everything else routes through a resume, so they disappear for a
  // subagent / IDE-attached / non-resumable session rather than failing on click.
  // A live process cannot be resumed with new launch settings either.
  const shown = ctx
    ? (ctx.live ? actionsForLiveSession(info.actions) : info.actions).filter(
        (a) => resumable || a === "openUrl" || a === "login",
      )
    : [];
  const view: SyntheticErrorInfo = shown.length === info.actions.length ? info : { ...info, actions: shown };

  // Rewind past the flagged turns and send a rewritten request. Only Claude
  // Code can resume from an earlier point, only a stopped process can be
  // resumed, and only the newest refusal with nothing after it qualifies.
  const canRewrite =
    !!ctx &&
    !!info.refusalUuid &&
    resumable &&
    !ctx.live &&
    ctx.agentSource !== "codex" &&
    ctx.rewritableRefusal === info.refusalUuid &&
    done !== "rewrite";

  const sendRewrite = useCallback(async () => {
    const text = rewrite.trim();
    if (!ctx || !info.refusalUuid || !text) return;
    setRewriting(true);
    setError(null);
    try {
      await resumeSession({
        sessionId: ctx.sessionId,
        workspacePath: ctx.workspacePath,
        agentSource: ctx.agentSource,
        prompt: text,
        rewindFromRefusal: info.refusalUuid,
      });
      setRewrite("");
      setDone("rewrite");
    } catch (e) {
      setError(resumeErrorText(e));
    } finally {
      setRewriting(false);
    }
  }, [ctx, info.refusalUuid, rewrite]);

  return (
    <>
      <ApiErrorBlock
        info={view}
        onAction={ctx && shown.length > 0 ? onAction : undefined}
        busy={busy}
      />
      {canRewrite && (
        <form
          className={styles.rewrite}
          data-testid="api-error-rewrite"
          onSubmit={(e) => {
            e.preventDefault();
            void sendRewrite();
          }}
        >
          <div className={styles.rewriteHint}>
            {t(
              "detail.api_error.rewrite_hint",
              "回到第一次被拦之前，换个说法重新发出请求（连续被拦的几轮和之后打的话会一起退掉，不再带进上下文）",
            )}
          </div>
          <textarea
            className={styles.rewriteInput}
            value={rewrite}
            rows={3}
            disabled={rewriting}
            placeholder={t("detail.api_error.rewrite_placeholder", "改写后的请求…")}
            onChange={(e) => setRewrite(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
                e.preventDefault();
                void sendRewrite();
              }
            }}
          />
          <button
            type="submit"
            className={styles.primary}
            disabled={rewriting || !rewrite.trim()}
            aria-busy={rewriting || undefined}
          >
            {rewriting && <Spinner size={12} />}
            {t("detail.api_error.rewrite_send", "回退并发送")}
          </button>
        </form>
      )}
      {picking && (
        <div className={styles.picker} data-testid="api-error-model-picker">
          <span className={styles.pickerLabel}>{t("detail.api_error.pick_model", "换成")}</span>
          {models.length === 0 ? (
            // Once the catalog fetch has settled (success or failure), an empty
            // model list is final: the placeholder gives way to a note.
            catalogLoaded ? (
              <span className={styles.note}>
                {t("detail.api_error.models_unavailable", "读不到模型列表")}
              </span>
            ) : (
              <span role="status" aria-busy="true" className={styles.pickerSkeleton}>
                {[64, 84, 72].map((w) => (
                  <Skeleton key={w} inline width={w} height={22} radius="var(--radius-pill)" />
                ))}
              </span>
            )
          ) : (
            models.map((m) => (
              <button
                key={m.value}
                type="button"
                className={styles.pickerItem}
                data-model={m.value}
                disabled={busy != null}
                title={
                  cliHint && m.needsCliUpgrade
                    ? t("new_session.model_needs_cli", {
                        min: m.minCliVersion,
                        current: cliHint.cliVersion,
                      }) + (cliHint.upgradeCommand ? ` · ${cliHint.upgradeCommand}` : "")
                    : undefined
                }
                onClick={() => {
                  setPicking(false);
                  void fire("switchModel", { model: m.value });
                }}
              >
                {m.label}
                {cliHint && m.needsCliUpgrade ? " ⚠" : ""}
              </button>
            ))
          )}
        </div>
      )}
      {loginProc && (
        <div className={styles.login} data-testid="api-error-login-terminal">
          <ProcTerminal
            proc={loginProc}
            height={220}
            onMissing={() => setLoginProc(null)}
            onRecord={(rec) => {
              // Authentication finished; the turn can be retried now, so say so
              // rather than leaving a dead shell on screen.
              if (rec.status === "exited") setLoginProc(null);
            }}
          />
        </div>
      )}
      {error && (
        <div className={styles.note} data-testid="api-error-failure" title={error}>
          {t("detail.api_error.failed", { defaultValue: "没能执行：{{err}}", err: error })}
        </div>
      )}
      {done && !error && (
        <div className={styles.note} data-testid="api-error-done">
          {done === "retry" && ctx?.live
            ? t("detail.api_error.sent_live", "已把「继续」送进正在运行的任务…")
            : done === "rewrite"
              ? t("detail.api_error.rewritten", "已回退到被拦之前并发出新请求，等会话接上…")
              : t("detail.api_error.resumed", "已重新拉起，等会话接上…")}
        </div>
      )}
    </>
  );
}
