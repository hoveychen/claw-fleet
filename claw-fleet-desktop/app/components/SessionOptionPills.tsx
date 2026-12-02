import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import { ChevronLeft, ChevronRight } from "lucide-react";
import {
  AGENT_TOOL_CHOICES,
  cliUpgradeFor,
  effortChoicesFor,
  modelChoicesFor,
  CLAUDE_PERMISSION_MODE_CHOICES,

  codexProfileChoices,
  dshFindPick,
  dshLadderSpec,
  dshModelMenu,
  type CodexProfile,
  type ModelChoice,
} from "../modelChoices";
import { useModelCatalogState } from "../useModelCatalog";
import type { DshModelCatalog } from "../generated/types";
import { PillMenu, type PillMenuItem } from "./PillMenu";
import pillStyles from "./PillMenu.module.css";
import { Spinner } from "./loading";

/** The model / effort / permission-mode ghost pills shared by the new-session
 *  modal and the history panel's resume composer. `""` means "don't pass the
 *  flag" — the default item's label is supplied per host because the semantics
 *  differ (new session: CLI default; resume: keep the session's own settings). */
export function SessionOptionPills({
  model,
  effort,
  permissionMode,
  onModelChange,
  onEffortChange,
  onPermissionModeChange,
  disabled,
  permissionDefaultLabel,
  placement = "above",
  tool = "claude",
  onToolChange,
  toolChoices = AGENT_TOOL_CHOICES,
  showPermission = true,
}: {
  model: string;
  effort: string;
  permissionMode: string;
  onModelChange: (v: string) => void;
  onEffortChange: (v: string) => void;
  onPermissionModeChange: (v: string) => void;
  disabled?: boolean;
  /** Hide the permission-mode pill entirely. A schedule stores no permission
   *  mode (fired sessions inherit the CLI default), so its edit form omits it. */
  showPermission?: boolean;
  /** Label for the "" permission item; defaults to new_session.permission_default. */
  permissionDefaultLabel?: string;
  /** Popover side. Hosts near the top of a clipping panel (e.g. the resume
   *  composer in SessionDetail's header) must open below or the menu is cut
   *  off by the panel's overflow:hidden. */
  placement?: "above" | "below";
  /** Which agent tool the model/effort choices belong to. Codex has its own
   *  model ids + reasoning-effort scale and ignores Claude's permission modes,
   *  so the permission pill is hidden for it. */
  tool?: string;
  /** When provided, a leading tool-selector pill is shown (new-session only).
   *  Resume composers omit it — you can't change tool on an existing session. */
  onToolChange?: (v: string) => void;
  /** The agent tools offered by the tool-selector pill, already filtered to the
   *  monitored sources by the host. Defaults to the full catalog. When only one
   *  tool remains the pill is hidden — there is nothing to switch between. */
  toolChoices?: { value: string; label: string }[];
}) {
  const { t } = useTranslation();
  const isCodex = tool === "codex";
  const isDsh = tool === "dsh";
  // The `model_catalog` harness whose rows feed the flat model/effort menus.
  // agy has its own rows (gemini-* ids); everything unrecognised is Claude.
  const catalogHarness = isCodex ? "codex" : tool === "agy" ? "agy" : "claude";
  // Fleet's own model catalog (models.toml) — one source for both the model and
  // the effort menus, replacing the two lists this file used to hardcode.
  // `catalogLoaded` settles on failure too, so an IPC error ends the loading
  // rows instead of spinning the pills forever.
  const { catalog, loaded: catalogLoaded } = useModelCatalogState();
  const catalogLoading = !isDsh && catalog.length === 0 && !catalogLoaded;
  const toolLabel = toolChoices.find((x) => x.value === tool)?.label ?? "Claude";
  // Third-party Codex models are discovered from the host's profile files
  // rather than hardcoded — a `[model_providers.<id>]` block names no models,
  // so a profile is the only thing that does. Fetched only for Codex (the
  // Claude picker never shows them) and best-effort: a failure leaves the
  // built-in list intact rather than emptying the picker.
  const [codexProfiles, setCodexProfiles] = useState<CodexProfile[]>([]);
  // In flight → the model menu ends in a loading row, so profile models
  // appearing a beat later do not look like the list changing under the user.
  const [codexProfilesLoading, setCodexProfilesLoading] = useState(false);
  useEffect(() => {
    if (!isCodex) return;
    let live = true;
    setCodexProfilesLoading(true);
    invoke<CodexProfile[]>("list_codex_profiles")
      .then((p) => {
        if (live) setCodexProfiles(p ?? []);
      })
      .catch(() => {})
      .finally(() => {
        if (live) setCodexProfilesLoading(false);
      });
    return () => {
      live = false;
    };
  }, [isCodex]);
  // dsh addresses a model as `provider/model` and publishes the pair — plus a
  // per-model effort scale — through its own `llm.models` RPC, so neither of
  // Fleet's two curated lists applies to it. The catalogue is fetched instead,
  // and best-effort like Codex's profiles: a failure (no dsh on the host, the
  // server not starting, a `fleet serve` too old to know the route) leaves the
  // menu with only its "default" item, which is honest — the session then runs
  // on whatever `~/.dsh/settings.yaml` selects. Offering Claude's list here
  // would be worse than offering nothing: picking `claude-opus-5` for a dsh
  // session silently does nothing, because `dsh_source::split_model` needs a
  // provider prefix and drops a bare name.
  //
  // The fetch is NOT one-shot, though. The first load can land in `dsh web`'s
  // boot window right after the desktop relaunches (the server is reaped and
  // restarted on every app start), and a menu that never retries then lies —
  // "no options" — until the whole dialog is remounted. So the catalogue is
  // re-pulled every time the model popover opens (PillMenu.onOpen), and a
  // failure — transport error, or a partial catalogue whose per-provider
  // `failures` the harness answered — is shown in the menu with a retry,
  // instead of being swallowed.
  const [dshCatalog, setDshCatalog] = useState<DshModelCatalog | null>(null);
  /** Last transport failure of `dsh_models`, or null when the last attempt
   *  succeeded. The last good catalogue survives a failed refetch, so a flaky
   *  retry never blanks a menu that already rendered. */
  const [dshError, setDshError] = useState<string | null>(null);
  const [dshLoading, setDshLoading] = useState(false);
  /** Latest attempt wins — an older response never overwrites a newer one. */
  const dshFetchSeq = useRef(0);
  const loadDshCatalog = useCallback(() => {
    if (!isDsh) return;
    const seq = ++dshFetchSeq.current;
    setDshLoading(true);
    invoke<DshModelCatalog>("dsh_models")
      .then((c) => {
        if (seq !== dshFetchSeq.current) return;
        setDshCatalog(c ?? null);
        setDshError(null);
      })
      .catch((e: unknown) => {
        if (seq !== dshFetchSeq.current) return;
        setDshError(e instanceof Error ? e.message : String(e));
      })
      .finally(() => {
        if (seq === dshFetchSeq.current) setDshLoading(false);
      });
  }, [isDsh]);
  useEffect(() => {
    loadDshCatalog();
  }, [loadDshCatalog]);
  const dshMenu = useMemo(() => dshModelMenu(isDsh ? dshCatalog : null), [isDsh, dshCatalog]);
  const dshFailures = dshCatalog?.failures ?? [];
  // Which vendor folder the model menu is currently showing, `null` for the top
  // level. Deliberately *not* reset when the popover closes: after picking a
  // Claude model out of the `anthropic` folder, the next open lands back in that
  // folder, which is where the next pick almost always is.
  const [dshFolder, setDshFolder] = useState<string | null>(null);
  const modelChoices = useMemo(() => {
    if (isDsh) return [];
    return isCodex
      ? [...modelChoicesFor(catalog, "codex"), ...codexProfileChoices(codexProfiles)]
      : modelChoicesFor(catalog, catalogHarness);
  }, [isCodex, isDsh, codexProfiles, catalog, catalogHarness]);
  // dsh publishes the ladder per model, so the effort menu follows the current
  // pick rather than a fixed table. A model with no reasoning control offers
  // nothing but "default" — the honest rendering of "this model has no effort
  // knob", where showing the previous model's ladder would invite a value dsh
  // will not honour.
  const dshPick = useMemo(() => dshFindPick(dshMenu, model), [dshMenu, model]);
  // The ladder follows the model the session will *run on*, which is the
  // explicit pick when there is one and dsh's own default selection otherwise
  // (`dshLadderSpec`). The model pill keeps reading off `dshPick` so the
  // un-chosen state still shows its bare category name, not the default's.
  const dshLadderPick = useMemo(
    () => dshFindPick(dshMenu, dshLadderSpec(dshCatalog, model)),
    [dshMenu, dshCatalog, model],
  );
  // A model the installed CLI is too old for stays pickable — the API may well
  // accept the id — but the menu says which CLI it needs and how to get there,
  // and the pill keeps saying so after the pick.
  const cliHint = isDsh ? null : cliUpgradeFor(catalog, catalogHarness);
  const pickedChoice = modelChoices.find((m) => m.value === model);
  const pickedNeedsCli = !!(cliHint && pickedChoice?.needsCliUpgrade);
  const outdatedModels = cliHint ? modelChoices.filter((m) => m.needsCliUpgrade) : [];
  const cliSub = (m: Partial<ModelChoice>) =>
    cliHint && m.needsCliUpgrade
      ? t("new_session.model_needs_cli", { min: m.minCliVersion, current: cliHint.cliVersion })
      : undefined;
  const cliNote = cliHint
    ? cliHint.upgradeCommand
      ? t("new_session.cli_outdated_note", {
          name: toolLabel,
          current: cliHint.cliVersion,
          command: cliHint.upgradeCommand,
        })
      : t("new_session.cli_outdated_note_nocmd", { name: toolLabel, current: cliHint.cliVersion })
    : "";
  const effortChoices = isDsh
    ? (dshLadderPick?.efforts ?? [])
    : effortChoicesFor(catalog, catalogHarness, model);
  // A stale effort is cleared when the picked model does not accept it (e.g.
  // Codex `gpt-5.5` stopping at `xhigh`, or agy switching from Neon `xhigh` to
  // Carbon `high` or an Orchestrator with no effort ladder). Only meaningful
  // once the catalog has loaded: with an empty catalog every level looks
  // unsupported, and clearing on that would wipe a deliberate choice.
  useEffect(() => {
    if (isDsh || !effort || catalog.length === 0) return;
    if (!effortChoicesFor(catalog, catalogHarness, model).includes(effort)) {
      onEffortChange("");
    }
  }, [effort, isDsh, catalogHarness, model, onEffortChange, catalog]);
  // In the un-chosen ("") state a pill shows only its bare category name
  // ("Model"), not a "…: default" value: the prefix+value form made the
  // toolbar too wide to hold one row (English overflowed outright). The menu's
  // own default item still spells out what "no choice" means, and picking a
  // value replaces the label with that value.
  const modelLabel = isDsh
    ? (dshPick?.label ?? (model || t("new_session.model_pill_default")))
    : pickedChoice
      ? `${pickedChoice.label}${pickedNeedsCli ? " ⚠" : ""}`
      : t("new_session.model_pill_default");
  const effortLabel = effort || t("new_session.effort_pill_default");
  // dsh names a per-model default, so the un-chosen effort item can say which
  // one it means instead of a bare "Default".
  const effortDefaultLabel =
    isDsh && dshLadderPick?.defaultEffort
      ? `${t("new_session.effort_default")} (${dshLadderPick.defaultEffort})`
      : t("new_session.effort_default");
  // The model menu's rows. Every agent but dsh has one flat list; dsh gets two
  // levels because its catalogue is the host's whole provider space (278 models
  // across 43 vendors on the machine this was built against), and a flat popover
  // of that is not a menu.
  const openFolder = dshFolder ? dshMenu.folders.find((f) => f.id === dshFolder) : undefined;
  const folderLabel = (vendor: string, count: number) =>
    vendor ? `${vendor} (${count})` : t("new_session.model_other_vendors", { count });
  const modelItems: PillMenuItem[] = openFolder
    ? [
        {
          id: "..",
          label: folderLabel(openFolder.vendor, openFolder.models.length),
          icon: <ChevronLeft size={13} strokeWidth={2.2} />,
          keepOpen: true,
          onSelect: () => setDshFolder(null),
        },
        ...openFolder.models.map((m) => ({
          id: m.value,
          label: m.label,
          checked: m.value === model,
          onSelect: () => onModelChange(m.value),
        })),
      ]
    : [
        {
          id: "",
          label: t("new_session.model_default"),
          checked: model === "",
          onSelect: () => onModelChange(""),
        },
        ...(isDsh ? dshMenu.inline : modelChoices).map((m) => ({
          id: m.value,
          label: m.label,
          sub: cliSub(m),
          checked: m.value === model,
          onSelect: () => onModelChange(m.value),
        })),
        ...dshMenu.folders.map((f) => ({
          id: f.id,
          label: folderLabel(f.vendor, f.models.length),
          icon: <ChevronRight size={13} strokeWidth={2.2} />,
          keepOpen: true,
          onSelect: () => setDshFolder(f.id),
        })),
      ];
  const permissionLabel = permissionMode
    ? t(`new_session.permission_${permissionMode}`)
    : t("new_session.permission_pill_default");
  // The dsh catalogue's fetch status, pinned above the model menu's rows. A
  // transport failure and the harness's own per-provider failures both show
  // here with one shared retry; a quiet "refreshing" note covers the in-flight
  // state. The last good catalogue stays listed under it, so a failed refetch
  // degrades to "stale + why", never to a bare "default".
  const dshStatusHeader = () => (
    <>
      {dshLoading && (
        <div className={`${pillStyles.menu_note} ${pillStyles.menu_loading}`} role="status">
          <Spinner size={12} />
          <span>{t("new_session.model_loading")}</span>
        </div>
      )}
      {(dshError !== null || dshFailures.length > 0) && (
        <div className={pillStyles.menu_error}>
          <span className={pillStyles.menu_error_text}>
            {dshError !== null
              ? t("new_session.model_load_error", { message: dshError })
              : dshFailures
                  .map((f) =>
                    t("new_session.model_provider_failed", {
                      name: f.name,
                      message: f.message,
                    }),
                  )
                  .join("\n")}
          </span>
          <button
            type="button"
            className={pillStyles.menu_retry}
            disabled={dshLoading}
            onClick={() => loadDshCatalog()}
          >
            {t("new_session.model_retry")}
          </button>
        </div>
      )}
    </>
  );
  return (
    <>
      {onToolChange && toolChoices.length > 1 && (
        <PillMenu
          placement={placement}
          label={toolLabel}
          title={t("new_session.tool")}
          testId="agent-pill"
          disabled={disabled}
          items={toolChoices.map((x) => ({
            id: x.value,
            label: x.label,
            checked: x.value === tool,
            onSelect: () => onToolChange(x.value),
          }))}
        />
      )}
      <PillMenu
        placement={placement}
        label={modelLabel}
        title={
          pickedNeedsCli && cliHint
            ? `${t("new_session.model_needs_cli", {
                min: pickedChoice?.minCliVersion,
                current: cliHint.cliVersion,
              })}\n${cliNote}`
            : t("new_session.model")
        }
        testId="model-pill"
        disabled={disabled}
        items={modelItems}
        loading={catalogLoading || (isCodex && codexProfilesLoading)}
        onOpen={isDsh ? () => loadDshCatalog() : undefined}
        menuHeader={
          isDsh
            ? dshStatusHeader
            : outdatedModels.length > 0
              ? () => (
                  <div className={pillStyles.menu_warn} data-testid="model-cli-outdated">
                    {cliNote}
                  </div>
                )
              : undefined
        }
      />
      <PillMenu
        placement={placement}
        label={effortLabel}
        title={t("new_session.effort")}
        testId="effort-pill"
        disabled={disabled}
        loading={catalogLoading}
        items={[
          {
            id: "",
            label: effortDefaultLabel,
            checked: effort === "",
            onSelect: () => onEffortChange(""),
          },
          ...effortChoices.map((e) => ({
            id: e,
            label: e,
            checked: e === effort,
            onSelect: () => onEffortChange(e),
          })),
        ]}
      />
      {/* Neither Codex nor dsh has a --permission-mode analogue: Codex's
          sandbox/approval mapping is a later milestone, and dsh models the same
          ground as a preset plus an approval policy that only its own RPC can
          switch (`setApprovalPolicy` and friends answer "not found" — probed
          live). So the permission pill is Claude-only. Hosts with no permission
          concept (e.g. schedule edit) hide it outright. */}
      {showPermission && !isCodex && !isDsh && tool !== "agy" && (
        <PillMenu
          placement={placement}
          label={permissionLabel}
          title={t("new_session.permission")}
          disabled={disabled}
          items={[
            {
              id: "",
              label: permissionDefaultLabel ?? t("new_session.permission_default"),
              checked: permissionMode === "",
              onSelect: () => onPermissionModeChange(""),
            },
            ...CLAUDE_PERMISSION_MODE_CHOICES.map((m) => ({
              id: m,
              label: t(`new_session.permission_${m}`),
              checked: m === permissionMode,
              onSelect: () => onPermissionModeChange(m),
            })),
          ]}
        />
      )}
    </>
  );
}
