//! The model catalog — per-model facts that more than one surface has to agree
//! on (which effort levels a model accepts, which capability tier it sits in).
//!
//! **The facts live in `models.toml`, not in this file.** `claw-fleet-core/models.toml`
//! is `include_str!`d as the built-in default so every Fleet build ships a current
//! copy; `~/.fleet/models.toml` overlays it **field by field**, so a user entry that
//! sets only `efforts` changes only the ladder and inherits the rest. An id the
//! built-in file doesn't know is simply added.
//!
//! A malformed user file is ignored and the built-in catalog stands. That is
//! deliberate: one slipped keystroke in an optional override should not strip
//! ladder facts from every session on the machine.
//!
//! Today's only consumer is [`crate::agent_source::route_launch`], which needs
//! the ladder to stop dropping effort on a cross-harness switch. The three
//! `*_guidance.rs` cheat-sheets and the two hand-written UI pickers
//! (`modelChoices.ts`, `Composer.tsx`) are meant to grow into consumers rather
//! than keep their own copies.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::Deserialize;

/// The built-in catalog, compiled in so a fresh install is never empty.
const BUILTIN: &str = include_str!("../models.toml");

/// Every effort level any harness accepts, weakest first.
///
/// The order is the whole point: mapping a level onto a ladder that lacks it
/// means "the strongest level this model does support that is no stronger than
/// what was asked for", which needs a total order across all three vocabularies.
/// `off` and `minimal` sit below `low` — `off` is a real dsh level, and
/// `minimal` is one older Codex builds offered and a stored session can still
/// carry.
const EFFORT_ORDER: [&str; 9] = [
    "off", "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "persistent",
];

/// One model's entry, as written in `models.toml`.
///
/// Every field but `id` is optional so a user override can name a single one.
/// `efforts = None` means "we don't assert a ladder for this model" — which for
/// a dsh entry means "ask dsh" — and is a different statement from an empty
/// list.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct ModelEntry {
    pub id: String,
    #[serde(default)]
    pub family: Option<String>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub efforts: Option<Vec<String>>,
    #[serde(default)]
    pub default_effort: Option<String>,
    /// Default context window in tokens. A **fallback** only — a session that
    /// reports its own effective window (every Codex turn does) wins.
    #[serde(default)]
    pub context: Option<u64>,
    /// Largest window the model can be opened with. Recorded, not yet consumed.
    #[serde(default)]
    pub max_context: Option<u64>,
    /// Display name for the cheat-sheets ("Fable 5.1", "Sol").
    #[serde(default)]
    pub label: Option<String>,
    /// `false` = resolvable but kept out of the cheat-sheet tables (bare
    /// aliases, dsh rows). Absent means listed.
    #[serde(default)]
    pub listed: Option<bool>,
    /// Superseded by this id. Such a row is not printed on its own; it is folded
    /// into the successor's row as "previous X still selectable, same price" —
    /// the shape all three cheat-sheets already used by hand.
    #[serde(default)]
    pub superseded_by: Option<String>,
    /// A difference worth keeping when this row folds into its successor's, e.g.
    /// an API restriction the newer model has and the older one does not.
    #[serde(default)]
    pub legacy_note_zh: Option<String>,
    #[serde(default)]
    pub legacy_note_en: Option<String>,
    /// Oldest harness CLI release that knows this model id (e.g. `"2.1.284"`
    /// for `claude-sonnet-5-5`). The API accepts a new id the day it ships, but
    /// the CLI that fronts it lags: an older CLI does not list it, and does not
    /// know its window or effort ladder. The pickers warn when the installed
    /// CLI is below this. Absent = no known floor.
    #[serde(default)]
    pub min_cli_version: Option<String>,
}

impl ModelEntry {
    /// Whether this row belongs in a cheat-sheet table.
    pub fn is_listed(&self) -> bool {
        self.listed.unwrap_or(true) && self.superseded_by.is_none()
    }

    /// Display name, falling back to the id when none is set.
    pub fn display(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.id)
    }

    /// Overlay `other`'s set fields onto `self`, leaving the rest alone. This is
    /// what makes a user entry that sets only `efforts` a ladder override rather
    /// than a wholesale replacement that blanks out `tier`.
    fn overlay(&mut self, other: ModelEntry) {
        if other.family.is_some() {
            self.family = other.family;
        }
        if other.tier.is_some() {
            self.tier = other.tier;
        }
        if other.efforts.is_some() {
            self.efforts = other.efforts;
        }
        if other.default_effort.is_some() {
            self.default_effort = other.default_effort;
        }
        if other.context.is_some() {
            self.context = other.context;
        }
        if other.max_context.is_some() {
            self.max_context = other.max_context;
        }
        if other.label.is_some() {
            self.label = other.label;
        }
        if other.listed.is_some() {
            self.listed = other.listed;
        }
        if other.superseded_by.is_some() {
            self.superseded_by = other.superseded_by;
        }
        if other.legacy_note_zh.is_some() {
            self.legacy_note_zh = other.legacy_note_zh;
        }
        if other.legacy_note_en.is_some() {
            self.legacy_note_en = other.legacy_note_en;
        }
        if other.min_cli_version.is_some() {
            self.min_cli_version = other.min_cli_version;
        }
    }
}

#[derive(Deserialize)]
struct CatalogFile {
    #[serde(default)]
    model: Vec<ModelEntry>,
}

/// Parse a catalog document, or `None` when it is not valid TOML.
fn parse(doc: &str) -> Option<Vec<ModelEntry>> {
    toml::from_str::<CatalogFile>(doc).ok().map(|f| f.model)
}

/// Merge a user document over a base catalog, matching on lowercased id.
///
/// **Order is preserved**: the built-in rows keep their file order and new user
/// rows are appended. The cheat-sheet tables are rendered straight off this
/// sequence, so ordering here is what puts Fable above Opus above Sonnet in the
/// generated markdown rather than whatever an id sort would produce.
fn merge(base: Vec<ModelEntry>, overlay: Vec<ModelEntry>) -> Vec<ModelEntry> {
    let mut out = base;
    let mut index: BTreeMap<String, usize> = out
        .iter()
        .enumerate()
        .map(|(i, e)| (e.id.trim().to_ascii_lowercase(), i))
        .collect();
    for entry in overlay {
        let key = entry.id.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        match index.get(&key) {
            Some(&i) => out[i].overlay(entry),
            None => {
                index.insert(key, out.len());
                out.push(entry);
            }
        }
    }
    out
}

/// Path of the optional user override, or `None` when there is no home dir.
fn user_catalog_path() -> Option<std::path::PathBuf> {
    crate::session::real_home_dir().map(|h| h.join(".fleet").join("models.toml"))
}

/// The merged catalog, computed once per process.
///
/// Cached rather than re-read per lookup because `route_launch` sits on the
/// spawn path: re-parsing two TOML documents to answer "does Sol take xhigh"
/// would be silly. The cost is that editing `~/.fleet/models.toml` takes effect
/// in processes started afterwards, which matches how the rest of Fleet's
/// `~/.fleet/*` config behaves.
pub fn catalog() -> &'static [ModelEntry] {
    static CATALOG: OnceLock<Vec<ModelEntry>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let base = parse(BUILTIN).unwrap_or_default();
        let overlay = user_catalog_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|doc| parse(&doc))
            .unwrap_or_default();
        merge(base, overlay)
    })
}

/// Strip Fleet's own `[1m]` context-window suffix, which is not part of any
/// model id (see [`crate::agent_source::source_for_model`]), and lowercase.
/// Also strips a redundant `agy:` prefix from `agy:gemini-*` ids (Gemini
/// models are catalogued bare, while non-Gemini agy models keep `agy:` so they
/// do not collide with Claude Code / Codex rows).
fn normalize_id(model: &str) -> String {
    let m = model.trim().to_ascii_lowercase();
    let base = m.split('[').next().unwrap_or(&m).trim();
    if let Some(rest) = base.strip_prefix(crate::agy_source::MODEL_PREFIX) {
        let rest = rest.trim();
        if rest.starts_with("gemini-") {
            return rest.to_string();
        }
    }
    base.to_string()
}

/// The catalog entry for `model`, if the catalog names it.
///
/// Matching is exact on the normalized id. A dated Claude alias
/// (`claude-haiku-4-5-20251001`) or an unlisted slug falls through to the
/// family defaults in [`effort_ladder`] rather than being fuzzy-matched here —
/// guessing which catalog row a near-miss id "meant" is how a picker ends up
/// offering a level the model rejects.
pub fn entry(model: &str) -> Option<&'static ModelEntry> {
    let id = normalize_id(model);
    catalog()
        .iter()
        .find(|e| e.id.trim().eq_ignore_ascii_case(&id))
}

/// The capability tier (`fast` / `standard` / `premium`) the catalog assigns
/// `model`, or `None` when it is not catalogued.
pub fn tier(model: &str) -> Option<&'static str> {
    entry(model)?.tier.as_deref()
}

/// The catalogued default context window for `model`, in tokens.
///
/// `None` means the catalog states no window for it — which is the case for
/// every Claude row on purpose: Claude's window follows a *family rule*
/// (Opus/Sonnet 4.6+, 5.x, Fable and Mythos are natively 1M; everything else is
/// 200K) that also has to honour dated aliases and Fleet's own `[1m]` suffix.
/// That rule cannot be enumerated id-by-id, so it stays in
/// [`crate::session::stats::context_window_for_model`] and this table does not
/// try to shadow it.
pub fn context_window(model: &str) -> Option<u64> {
    entry(model)?.context
}

/// The effort levels `model` accepts, weakest first, or `None` when we have no
/// ladder facts for it.
///
/// `None` is a real answer, not a failure. A dsh route names a model served
/// through the user's own provider block, and dsh publishes that model's true
/// ladder at runtime — so the catalog deliberately leaves `efforts` unset on dsh
/// rows, and callers treat `None` as "don't carry an effort over" rather than
/// inventing one.
pub fn effort_ladder(model: &str) -> Option<&'static [String]> {
    let id = normalize_id(model);
    if id.is_empty() {
        return None;
    }
    if let Some(efforts) = entry(&id).and_then(|e| e.efforts.as_deref()) {
        return Some(efforts);
    }
    // A Codex profile marker routes to Codex, but the model it selects comes
    // from the host's own `<CODEX_HOME>/<name>.config.toml` — which may well be
    // a third-party model behind a provider block. Falling through to the Codex
    // family ladder here would state a ladder for a model we cannot even name.
    if id.starts_with("profile:") {
        return None;
    }
    // Not catalogued (or catalogued without a ladder). Fall back to the family
    // ladder for the harness the id names — but only for Claude and Codex,
    // whose ladders are uniform enough to generalise. A dsh id gets `None`.
    match crate::agent_source::source_for_model(&id)? {
        "claude-code" => family_ladder("claude-fable-5-1"),
        // Unlisted `gpt-*` slugs are Codex models by construction. Luna's ladder
        // is the subset every listed Codex model supports, so mapping onto it
        // can only under-shoot, never hand Codex a level it rejects.
        "codex" => family_ladder("gpt-5.6-luna"),
        _ => None,
    }
}

/// The ladder of a known representative model, used as a family default.
fn family_ladder(representative: &str) -> Option<&'static [String]> {
    entry(representative)?.efforts.as_deref()
}

// ── Cheat-sheet rendering ───────────────────────────────────────────────────
//
// The three `*_guidance.rs` cheat-sheets used to hand-write the same model
// tables, six times over (claude / codex / dsh × zh / en). They drifted: all
// three claimed Codex tops out at `high` and offers `minimal`, and all three
// put Astra at 1.05M context. These helpers render the tables from the catalog
// so a fact is stated once.
//
// What stays per-harness is *prose*, not facts: which family leads, how dense
// the columns are, and dsh's preamble about `provider/model` addressing.

/// Format a token count the way the cheat-sheets write it: `1M`, `272K`.
fn window_label(tokens: u64) -> String {
    if tokens >= 1_000_000 && tokens % 1_000_000 == 0 {
        format!("{}M", tokens / 1_000_000)
    } else if tokens >= 1_000_000 {
        format!("{:.2}M", tokens as f64 / 1_000_000.0)
    } else {
        format!("{}K", tokens / 1_000)
    }
}

/// The context-window cell for a row.
///
/// Claude rows carry no `context` on purpose (the window is a family rule), so
/// this asks that rule — [`crate::session::stats::context_window_for_model`] —
/// rather than duplicating its answer into the table. Codex rows answer from
/// their catalogued value.
fn context_cell(e: &ModelEntry) -> String {
    let tokens = e
        .context
        .or_else(|| crate::session::stats::context_window_for_model(&e.id, 0));
    tokens.map(window_label).unwrap_or_else(|| "—".to_string())
}

/// The listed rows of one family, in catalog order.
pub fn listed_models(family: &str) -> Vec<&'static ModelEntry> {
    catalog()
        .iter()
        .filter(|e| e.is_listed())
        .filter(|e| {
            e.family
                .as_deref()
                .or_else(|| crate::agent_source::source_for_model(&e.id))
                .is_some_and(|f| f == family)
        })
        .collect()
}

// ── Picker catalog (the UI surface) ─────────────────────────────────────────

/// One selectable model, as the desktop and mobile pickers need it.
///
/// Deliberately not [`ModelEntry`]: the pickers want a display label and the
/// effort ladder, and they do **not** want prices or the superseded rows. Sending
/// the raw catalog would make every client re-derive the same filtering, which is
/// exactly the duplication this whole change is removing.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export))]
#[serde(rename_all = "camelCase")]
pub struct PickerModel {
    /// The value to send as `--model`.
    pub id: String,
    /// What to show in the menu.
    pub label: String,
    /// `claude` / `codex` / `dsh`.
    pub harness: String,
    /// `fast` / `standard` / `premium`, when the catalog assigns one.
    pub tier: Option<String>,
    /// Effort levels this model accepts, weakest first. Empty when we don't
    /// assert one (an uncatalogued dsh model — ask dsh).
    pub efforts: Vec<String>,
    /// The level the model itself defaults to, when known.
    pub default_effort: Option<String>,
    /// Oldest CLI release that supports this model, when the catalog records one.
    pub min_cli_version: Option<String>,
    /// The installed CLI is known to be older than `min_cli_version`. False when
    /// either version is unknown — an unreadable version is not evidence of an
    /// old binary, and a false alarm on every model would teach people to
    /// ignore the real one.
    pub needs_cli_upgrade: bool,
}

/// The selectable models for one harness, plus whether that harness is here.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export))]
#[serde(rename_all = "camelCase")]
pub struct PickerHarness {
    /// `claude` / `codex` / `dsh`.
    pub name: String,
    /// False when the harness is not installed here or is disabled in
    /// `~/.fleet/fleet-sources.json`. The picker greys it out or drops it —
    /// offering a model whose spawn is guaranteed to fail is a dead end the
    /// client should not have to discover by trying.
    pub available: bool,
    /// The version the installed CLI reports, when it could be read.
    pub cli_version: Option<String>,
    /// The shell command that upgrades this CLI through the channel it was
    /// installed with (`claude update`, `brew upgrade --cask claude-code`, …),
    /// so the upgrade hint names the right fix. `None` when the channel has no
    /// command of its own (an editor-bundled binary) or nothing is installed.
    pub upgrade_command: Option<String>,
    pub models: Vec<PickerModel>,
}

/// The model catalog as the pickers consume it.
///
/// One core function behind all three clients (desktop Tauri command,
/// `fleet serve` route, mobile relay arm) — the "one data plane, three clients"
/// contract in `CLAUDE.md`. It replaces two hand-maintained TS lists that had
/// drifted from each other and from the guidance sheets.
pub fn picker_catalog() -> Vec<PickerHarness> {
    picker_catalog_full(
        |family| {
            crate::agent_source::find_source_by_api_name(
                &crate::agent_source::build_sources(),
                crate::agent_source::normalize_tool(family),
            )
            .is_some()
        },
        cached_cli_install,
        |agy_available| {
            agy_available
                .then(crate::agy_source::cached_models)
                .flatten()
        },
    )
}

/// [`picker_catalog`] against an injectable availability probe, with no CLI
/// version known (so nothing is flagged for upgrade) and the static `models.toml`
/// fallback for agy (never spawning `agy models`).
pub fn picker_catalog_with(is_available: impl Fn(&str) -> bool) -> Vec<PickerHarness> {
    picker_catalog_for(is_available, |_| None)
}

/// [`picker_catalog`] with availability and CLI-install probes injectable.
/// Uses the static `models.toml` fallback for agy so unit tests never spawn an
/// `agy models` subprocess.
pub fn picker_catalog_for(
    is_available: impl Fn(&str) -> bool,
    cli_install: impl Fn(&str) -> Option<crate::harness_status::CliInstall>,
) -> Vec<PickerHarness> {
    picker_catalog_full(is_available, cli_install, |_| None)
}

/// [`picker_catalog`] with all probes injectable, including the dynamic
/// `agy models` provider. Returning `None` or an empty `Vec` falls back to the
/// static `models.toml` agy rows.
pub fn picker_catalog_full(
    is_available: impl Fn(&str) -> bool,
    cli_install: impl Fn(&str) -> Option<crate::harness_status::CliInstall>,
    agy_models: impl Fn(bool) -> Option<Vec<crate::agy_source::AgyModel>>,
) -> Vec<PickerHarness> {
    ["claude-code", "codex", "dsh", "agy"]
        .into_iter()
        .map(|family| {
            let available = is_available(family);
            let install = cli_install(family);
            let cli_version = install.as_ref().and_then(|i| i.version.clone());
            let upgrade_command = install.as_ref().and_then(|i| {
                let plan = crate::harness_install::update_plan(
                    family,
                    Some(&i.channel),
                    Some(&i.path),
                )
                .ok()?;
                // The plan pins the resolved binary, whose file name can be a
                // bare version (`~/.local/share/claude/versions/2.1.280`).
                let program = if plan.program == i.path {
                    if family == "claude-code" { "claude" } else { family }.to_string()
                } else {
                    plan.program
                };
                Some(display_command(&program, &plan.args))
            });
            let models = if family == "agy" {
                match agy_models(available).filter(|v| !v.is_empty()) {
                    Some(dynamic) => dynamic
                        .into_iter()
                        .map(|m| PickerModel {
                            id: m.id,
                            label: m.label,
                            harness: "agy".to_string(),
                            tier: None,
                            efforts: m.efforts,
                            default_effort: None,
                            min_cli_version: None,
                            needs_cli_upgrade: false,
                        })
                        .collect(),
                    None => static_picker_models(family, cli_version.as_deref()),
                }
            } else {
                static_picker_models(family, cli_version.as_deref())
            };
            PickerHarness {
                name: match family {
                    "claude-code" => "claude".to_string(),
                    other => other.to_string(),
                },
                available,
                models,
                cli_version,
                upgrade_command,
            }
        })
        .collect()
}

fn static_picker_models(family: &str, cli_version: Option<&str>) -> Vec<PickerModel> {
    listed_models(family)
        .into_iter()
        .map(|e| PickerModel {
            id: e.id.clone(),
            label: e.display().to_string(),
            harness: harness_of(e).to_string(),
            tier: e.tier.clone(),
            efforts: e.efforts.clone().unwrap_or_default(),
            default_effort: e.default_effort.clone(),
            min_cli_version: e.min_cli_version.clone(),
            needs_cli_upgrade: is_below(cli_version, e.min_cli_version.as_deref()),
        })
        .collect()
}

/// `installed < required`, comparing the numeric `major.minor.patch` core.
/// False when either side is missing or unparseable.
fn is_below(installed: Option<&str>, required: Option<&str>) -> bool {
    let core = |v: Option<&str>| v.and_then(crate::dsh_server::numeric_core);
    match (core(installed), core(required)) {
        (Some(have), Some(need)) => have < need,
        _ => false,
    }
}

/// An upgrade plan as a user would type it: the program's file name rather
/// than an absolute path (`npm install -g …`, not `/opt/homebrew/bin/npm …`).
fn display_command(program: &str, args: &[String]) -> String {
    let name = std::path::Path::new(program)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| program.to_string());
    std::iter::once(name)
        .chain(args.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// How long a probed CLI version is reused. The picker catalog is fetched on
/// every menu mount and every relay request; one `--version` subprocess per
/// harness per minute is plenty, and an upgrade shows up within that minute.
const CLI_PROBE_TTL: std::time::Duration = std::time::Duration::from_secs(60);

fn cached_cli_install(source: &str) -> Option<crate::harness_status::CliInstall> {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Instant;
    type Cache = HashMap<String, (Instant, Option<crate::harness_status::CliInstall>)>;
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((at, hit)) = cache.lock().ok()?.get(source) {
        if at.elapsed() < CLI_PROBE_TTL {
            return hit.clone();
        }
    }
    // Probe outside the lock: `--version` can take seconds on a cold start and
    // must not stall a concurrent request for another harness.
    let fresh = crate::harness_status::cli_install(source);
    if let Ok(mut c) = cache.lock() {
        c.insert(source.to_string(), (Instant::now(), fresh.clone()));
    }
    fresh
}

/// The harness column value for a row.
fn harness_of(e: &ModelEntry) -> &str {
    match e
        .family
        .as_deref()
        .or_else(|| crate::agent_source::source_for_model(&e.id))
    {
        Some("claude-code") => "claude",
        Some(other) => other,
        None => "?",
    }
}

/// The effort cell: the ladder, dot-separated, or a pointer when we don't state
/// one (dsh publishes its own at runtime).
fn effort_cell(e: &ModelEntry, locale: &str) -> String {
    match e.efforts.as_deref() {
        Some(l) => l.join("·"),
        // agy models without a ladder (the orchestrators) take no effort at all.
        None if harness_of(e) == "agy" => "—".to_string(),
        None => if locale == "zh" { "见 dsh" } else { "ask dsh" }.to_string(),
    }
}

/// **The** model cheat-sheet — one document, shared by all three harnesses.
///
/// It used to be three hand-written sheets (claude / codex / dsh), each with a
/// zh and an en variant, each ordering and paraphrasing the same facts its own
/// way. Six copies is six chances to drift, and they had: all three claimed
/// Codex tops out at `high`, all three put Astra at 1.05M context, and the dsh
/// one listed no dsh model at all.
///
/// So there is one sheet now. It is also deliberately terse: a table of facts
/// (tier, window, price, effort ladder) instead of a prose "when to pick"
/// column, with the tier vocabulary explained once underneath. An agent
/// choosing a model needs the ladder and the tier; it does not need a paragraph
/// per model.
pub fn render_sheet(locale: &str) -> String {
    render_sheet_with(locale, |family| {
        crate::agent_source::find_source_by_api_name(
            &crate::agent_source::build_sources(),
            crate::agent_source::normalize_tool(family),
        )
        .is_some()
    })
}

/// [`render_sheet`] against an injectable availability probe.
///
/// The sheet only lists harnesses that exist on this machine, so tests must be
/// able to say which those are rather than inheriting the developer's
/// `fleet-sources.json` and installed binaries — the same reason
/// [`crate::agent_source::route_launch_with`] takes one.
///
/// **Why filter at all**: the guidance files are regenerated by the app (the
/// desktop re-applies them on every mount), so the sheet can simply reflect this
/// machine. Listing a harness that is not installed, then adding a paragraph
/// telling the agent not to pick from it, asks the reader to do a filtering job
/// the renderer already had the facts to do. `build_sources` is the same probe
/// `route_launch` uses to decide whether a cross-harness spawn is even possible,
/// so the sheet and the spawn agree by construction.
pub fn render_sheet_with(locale: &str, is_available: impl Fn(&str) -> bool) -> String {
    let zh = locale == "zh";
    let mut s = String::new();

    let families: Vec<&str> = ["claude-code", "codex", "dsh", "agy"]
        .into_iter()
        .filter(|f| is_available(f))
        .collect();
    // Every probe said no — almost certainly a broken probe rather than a
    // machine with no agent installed at all (something rendered this sheet).
    // An empty table helps nobody, so fall back to listing everything.
    let families: Vec<&str> = if families.is_empty() {
        vec!["claude-code", "codex", "dsh", "agy"]
    } else {
        families
    };
    let has = |f: &str| families.contains(&f);

    if zh {
        s.push_str("# Fleet 模型选择速查 (managed by Claw Fleet — do not edit)\n\n");
        s.push_str(
            "给 subagent、workflow agent 或新会话选模型时用。**默认继承父/会话模型**,\
只有明确判断另一档更合适时才 override。入口:`Agent` 的 `model`、`Workflow` \
`agent()` 的 `opts.model`/`opts.effort`、`fleet` spawn 的 `--model`、\
`cws dispatch` 的 `--model`/`--effort`。\n\n",
        );
        s.push_str("| 模型 | ID | harness | 档次 | 上下文 | effort |\n");
        s.push_str("|---|---|---|---|---|---|\n");
    } else {
        s.push_str("# Fleet model-selection cheat-sheet (managed by Claw Fleet — do not edit)\n\n");
        s.push_str(
            "For picking a model for a subagent, a workflow agent or a new session. \
**Default to inheriting the parent/session model**; override only with a clear reason \
another tier fits. Where: the `Agent` tool's `model`, `Workflow` `agent()`'s \
`opts.model`/`opts.effort`, `fleet` spawn's `--model`, `cws dispatch`'s \
`--model`/`--effort`.\n\n",
        );
        s.push_str("| Model | ID | Harness | Tier | Context | Effort |\n");
        s.push_str("|---|---|---|---|---|---|\n");
    }

    for family in &families {
        for e in listed_models(family) {
            s.push_str(&format!(
                "| {} | `{}` | {} | {} | {} | {} |\n",
                e.display(),
                e.id,
                harness_of(e),
                e.tier.as_deref().unwrap_or("—"),
                context_cell(e),
                effort_cell(e, locale),
            ));
        }
    }

    // Superseded models, folded into one line rather than a row each.
    let legacy: Vec<String> = catalog()
        .iter()
        .filter(|e| e.superseded_by.is_some())
        // Same harness gate as the table: a superseded model from a harness that
        // is not here would otherwise reappear on this line after its own row
        // was filtered out. Live since 2026-09-10: the two retired DeepSeek
        // flash aliases are superseded dsh rows, so a Claude-only sheet really
        // does have to drop them.
        .filter(|e| {
            e.family
                .as_deref()
                .or_else(|| crate::agent_source::source_for_model(&e.id))
                .is_some_and(|f| has(f))
        })
        .map(|e| {
            let caveat = if zh {
                &e.legacy_note_zh
            } else {
                &e.legacy_note_en
            };
            match caveat.as_deref() {
                Some(c) if zh => format!("`{}`（{c}）", e.id),
                Some(c) => format!("`{}` ({c})", e.id),
                None => format!("`{}`", e.id),
            }
        })
        .collect();
    if !legacy.is_empty() {
        s.push('\n');
        if zh {
            s.push_str(&format!("前代同价仍可选:{}。\n", legacy.join("、")));
        } else {
            s.push_str(&format!(
                "Previous generations, still selectable at the same price: {}.\n",
                legacy.join(", ")
            ));
        }
    }

    if zh {
        if has("dsh") {
            s.push_str(
                "\n`deepseek-v4-pro` 同样已退役、由 `deepseek-flash` 承接,且**不收图片输入**。\n",
            );
        }
        s.push_str(
            "\n## 档次\n\n\
- **premium** — 硬推理、最终综合、对抗性校验、长程主循环。最贵,别做机械活。\n\
- **standard** — 编码接近 premium、成本明显更低,日常编码默认。\n\
- **fast** — 分类、抽取、机械活、大批量并行 subagent、延迟敏感任务。\n\
\n\
effort 与档次是两个独立旋钮,都往上顶最贵。编码和 agentic 一般 `xhigh` 最划算,\
`low` 给 subagent 和简单任务。\n",
        );
        if has("dsh") {
            s.push_str(
                "\n\
## dsh 怎么点名模型\n\
\n\
写成 `provider/model`,以**第一个 `/`** 分界(`openrouter/anthropic/claude-haiku-4.5`)。\
表里只列内置的 `deepseek-official`;第三方 provider 配了什么读 `~/.dsh/settings.yaml`,\
别猜。DeepSeek 的 effort **没有 `medium`**,默认 `high`;「见 dsh」表示梯子要问 dsh。\n",
            );
        }
        if has("agy") {
            s.push_str(
                "\n\
## agy 怎么点名模型\n\
\n\
agy 是 Google 的 Antigravity CLI。Gemini 用裸 id,其余模型带 `agy:` 前缀\
(`agy:claude-opus-5-5`)——裸 `claude-*` 会走 Claude Code。Google 没公布档次,\
那一列留空;实时列表以 `agy models` 为准。\n",
            );
        }
    } else {
        if has("dsh") {
            s.push_str(
                "\n`deepseek-v4-pro` is retired too (served by `deepseek-flash`) and \
**rejects image input**.\n",
            );
        }
        s.push_str(
            "\n## Tiers\n\n\
- **premium** — hard reasoning, final synthesis, adversarial verification, long-horizon \
main loops. Most expensive; not for mechanical work.\n\
- **standard** — near-premium coding at noticeably lower cost; the everyday default.\n\
- **fast** — classification, extraction, mechanical work, high-volume parallel \
subagents, latency-sensitive tasks.\n\
\n\
Tier and effort are independent knobs; both up is the expensive corner. `xhigh` is \
usually the sweet spot for coding and agentic work, `low` for subagents and simple tasks.\n",
        );
        if has("dsh") {
            s.push_str(
                "\n\
## How dsh names a model\n\
\n\
Write `provider/model`, split on the **first `/`** \
(`openrouter/anthropic/claude-haiku-4.5`). Only the built-in `deepseek-official` route \
is listed; read `~/.dsh/settings.yaml` for third-party providers, don't guess. DeepSeek \
efforts have **no `medium`** (default `high`); \"ask dsh\" means ask dsh for the ladder.\n",
            );
        }
        if has("agy") {
            s.push_str(
                "\n\
## How agy names a model\n\
\n\
agy is Google's Antigravity CLI. Gemini ids are bare; anything else it serves carries \
`agy:` (`agy:claude-opus-5-5`), because a bare `claude-*` id routes to Claude Code. \
Google publishes no tiers, so that column is empty; `agy models` is the live list.\n",
            );
        }
    }
    s
}

/// Rank of an effort level in [`EFFORT_ORDER`], or `None` for an unrecognised
/// one.
fn rank(effort: &str) -> Option<usize> {
    let e = effort.trim().to_ascii_lowercase();
    EFFORT_ORDER.iter().position(|l| *l == e)
}

/// Carry `effort` over to `target_model`, clamping it onto that model's ladder.
///
/// Returns `None` when the effort should be dropped — an unrecognised level, or
/// a target whose ladder we have no facts about. Otherwise returns the strongest
/// level the target supports that is no stronger than `effort`, which is
/// `effort` itself whenever the target's ladder contains it.
///
/// Clamping *down* rather than up is deliberate: effort costs money and time, so
/// the failure mode of guessing high is a surprise bill, while guessing low is a
/// weaker turn the user can retry. The one case with no level at or below the
/// request (asking for `minimal` on a ladder that starts at `low`) falls back to
/// the target's weakest level, since dropping the effort entirely would land on
/// the harness default, which is *stronger* than what was asked for.
pub fn map_effort(effort: &str, target_model: &str) -> Option<&'static str> {
    let want = rank(effort)?;
    let ladder = effort_ladder(target_model)?;
    ladder
        .iter()
        .rev()
        .find(|l| rank(l).is_some_and(|r| r <= want))
        .or_else(|| ladder.first())
        .map(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Look a row up in a merged catalog by id, panicking when absent.
    fn find<'a>(catalog: &'a [ModelEntry], id: &str) -> &'a ModelEntry {
        catalog
            .iter()
            .find(|e| e.id == id)
            .unwrap_or_else(|| panic!("no `{id}` row in the merged catalog"))
    }

    /// The built-in file has to parse — it is compiled in, so a syntax error
    /// here is a silently empty catalog in every build, not a startup failure.
    #[test]
    fn builtin_catalog_parses_and_is_not_empty() {
        let entries = parse(BUILTIN).expect("built-in models.toml must be valid TOML");
        assert!(entries.len() >= 10, "got {} entries", entries.len());
        for e in &entries {
            assert!(!e.id.trim().is_empty(), "every entry needs an id");
        }
    }

    /// The bug this module exists to fix: a Claude session at `xhigh` handing
    /// off to Codex used to lose the level entirely and land on Codex's
    /// `medium` default, on the stated grounds that "Codex has no xhigh".
    /// Every listed Codex model in the cache does.
    #[test]
    fn xhigh_survives_the_hop_to_codex() {
        for model in [
            "gpt-6.3-astra",
            "gpt-6.2-sol",
            "gpt-6.2-astra",
            "gpt-6.1-sol",
            "gpt-6.1-terra",
            "gpt-6-astra",
            "gpt-6-sol",
            "gpt-6-luna",
            "gpt-5.6-sol",
            "gpt-5.6-terra",
            "gpt-5.6-luna",
        ] {
            assert_eq!(map_effort("xhigh", model), Some("xhigh"), "{model}");
            assert_eq!(map_effort("max", model), Some("max"), "{model}");
        }
    }

    /// `gpt-5.5` is the one listed model whose ladder really does stop short, so
    /// `max` clamps to its top rather than being carried over or dropped.
    #[test]
    fn max_clamps_down_on_a_shorter_ladder() {
        assert_eq!(map_effort("max", "gpt-5.5"), Some("xhigh"));
        assert_eq!(map_effort("xhigh", "gpt-5.5"), Some("xhigh"));
        assert_eq!(map_effort("high", "gpt-5.5"), Some("high"));
    }

    /// The reverse hop. Codex's `ultra` has no Claude counterpart and clamps to
    /// Claude's top level.
    #[test]
    fn ultra_clamps_to_claude_max() {
        assert_eq!(map_effort("ultra", "claude-opus-5"), Some("max"));
        assert_eq!(map_effort("ultra", "claude-opus-5[1m]"), Some("max"));
        assert_eq!(map_effort("medium", "claude-sonnet-5"), Some("medium"));
    }

    #[test]
    fn persistent_is_available_only_on_gpt63_astra() {
        assert_eq!(map_effort("persistent", "gpt-6.3-astra"), Some("persistent"));
        assert_eq!(map_effort("persistent", "gpt-6.2-astra"), Some("ultra"));
        assert_eq!(map_effort("persistent", "claude-opus-5"), Some("max"));
    }

    /// A level below the target's floor maps to that floor, not to `None`:
    /// dropping it would silently *raise* the effort to the harness default.
    #[test]
    fn weakest_levels_map_to_the_ladder_floor() {
        assert_eq!(map_effort("minimal", "gpt-5.6-sol"), Some("low"));
        assert_eq!(map_effort("off", "claude-opus-5"), Some("low"));
    }

    /// The catalogued dsh rows carry a real, measured ladder; uncatalogued dsh
    /// ids still get none.
    ///
    /// The `deepseek-official` ladder is `off / low / high / max` — note the
    /// **missing `medium`**, which is exactly the kind of fact nobody guesses
    /// right, and the reason these came from a live query
    /// (`dsh_source::live_probe::dump_dsh_models`) rather than from reasoning.
    /// The openrouter half of dsh's catalog really does vary per model (some
    /// carry `minimal`, some carry `off`, some publish an empty list), so those
    /// stay unasserted.
    #[test]
    fn catalogued_dsh_rows_carry_the_measured_ladder() {
        assert_eq!(tier("deepseek-official/deepseek-v4-pro"), Some("premium"));
        assert_eq!(
            tier("deepseek-official/deepseek-v4-flash-vision-exp"),
            Some("standard")
        );
        let ladder = effort_ladder("deepseek-official/deepseek-v4-pro").expect("ladder");
        assert_eq!(ladder, ["off", "low", "high", "max"]);

        // `medium` is not on that ladder, so carrying one over clamps down to
        // `low` rather than being dropped or passed through verbatim.
        assert_eq!(
            map_effort("medium", "deepseek-official/deepseek-v4-pro"),
            Some("low")
        );
        assert_eq!(
            map_effort("high", "deepseek-official/deepseek-v4-pro"),
            Some("high")
        );
        assert_eq!(
            map_effort("ultra", "deepseek-official/deepseek-v4-flash"),
            Some("max")
        );

        // An uncatalogued dsh id is still declined rather than guessed at.
        assert_eq!(effort_ladder("openrouter/anthropic/claude-opus-5"), None);
        assert_eq!(
            map_effort("high", "openrouter/anthropic/claude-opus-5"),
            None
        );
    }

    /// Codex profile markers name a model the host's profile file picks, so the
    /// ladder is not ours to state.
    #[test]
    fn profile_markers_yield_no_ladder() {
        assert_eq!(effort_ladder("profile:work"), None);
        assert_eq!(effort_ladder(""), None);
    }

    /// An unrecognised effort string is dropped rather than guessed at.
    #[test]
    fn unknown_effort_is_dropped() {
        assert_eq!(map_effort("turbo", "gpt-5.6-sol"), None);
        assert_eq!(map_effort("", "gpt-5.6-sol"), None);
    }

    /// An uncatalogued id still routes to a harness, so it gets that family's
    /// conservative ladder rather than no ladder at all. This is what keeps a
    /// dated Claude alias and a Codex slug newer than this build working.
    #[test]
    fn uncatalogued_ids_fall_back_to_the_family_ladder() {
        assert_eq!(map_effort("max", "claude-haiku-4-5-20251001"), Some("max"));
        assert_eq!(map_effort("ultra", "gpt-7-whatever"), Some("max"));
    }

    /// Every id either picker can hand us must be catalogued with a tier.
    ///
    /// The ladder would survive an omission (the family fallback covers it), but
    /// `tier` would not — an uncatalogued id silently drops out of any
    /// cross-harness tier mapping. This list is the two hand-written pickers,
    /// `claw-fleet-desktop/app/modelChoices.ts` (`CLAUDE_MODEL_CHOICES` +
    /// `CODEX_MODEL_CHOICES`) and `mobile-web/src/views/Composer.tsx`, which
    /// hold the same ids. When those grow an entry, this test is what fails.
    #[test]
    fn every_selectable_model_has_a_tier() {
        for id in [
            "claude-fable-5-2",
            "claude-fable-5-1",
            "claude-fable-5",
            "claude-opus-5-6",
            "claude-opus-5-5",
            "claude-opus-5",
            "claude-opus-4-8",
            "claude-sonnet-5-6",
            "claude-sonnet-5-5",
            "claude-sonnet-5",
            "claude-sonnet-4-6",
            "claude-haiku-5-5",
            "claude-haiku-4-5-20251001",
            "gpt-6.3-astra",
            "gpt-6.2-sol",
            "gpt-6.2-astra",
            "gpt-6.1-sol",
            "gpt-6.1-terra",
            "gpt-6-astra",
            "gpt-6-sol",
            "gpt-6-luna",
            "gpt-5.6-sol",
            "gpt-5.6-terra",
            "gpt-5.6-luna",
            "gpt-5.5",
        ] {
            assert!(tier(id).is_some(), "{id} is selectable but has no tier");
            assert!(effort_ladder(id).is_some(), "{id} has no ladder");
        }
    }

    /// Codex rows carry a window; Claude rows deliberately do not, because
    /// Claude's window is a family rule (dated aliases, the `[1m]` suffix) that
    /// an id-keyed table cannot express. `context_window` returning `None` for
    /// Claude is what keeps `stats.rs`'s family logic in charge.
    #[test]
    fn codex_rows_carry_a_window_and_claude_rows_do_not() {
        assert_eq!(context_window("gpt-6-astra"), Some(272_000));
        assert_eq!(context_window("gpt-5.6-sol"), Some(272_000));
        assert_eq!(context_window("gpt-5.5"), Some(272_000));
        assert_eq!(entry("gpt-6-astra").unwrap().max_context, Some(872_000));
        // gpt-5.5 is the one whose ceiling equals its default window.
        assert_eq!(entry("gpt-5.5").unwrap().max_context, Some(272_000));

        assert_eq!(context_window("claude-opus-5-5"), None);
        assert_eq!(context_window("claude-opus-5"), None);
        assert_eq!(context_window("claude-haiku-4-5-20251001"), None);
    }

    /// A harness that is not installed here does not appear at all — neither its
    /// rows nor the prose that only makes sense alongside them.
    ///
    /// This replaced a paragraph that listed every harness and then told the
    /// agent not to pick from the missing ones. The guidance file is regenerated
    /// by the app, so the renderer already knows; making the reader filter is
    /// work we can just do.
    #[test]
    fn an_absent_harness_is_omitted_entirely() {
        let claude_only = render_sheet_with("zh", |f| f == "claude-code");
        assert!(claude_only.contains("claude-opus-5"));
        assert!(!claude_only.contains("gpt-5.6-sol"), "codex rows leaked");
        assert!(!claude_only.contains("deepseek"), "dsh rows leaked");
        // The dsh-only and codex-only sections go with them.
        assert!(!claude_only.contains("dsh 怎么点名模型"));
        assert!(!claude_only.contains("DeepSeek 那三行"));
        // The tier vocabulary is harness-independent and stays.
        assert!(claude_only.contains("## 档次"));

        let no_dsh = render_sheet_with("en", |f| f != "dsh");
        assert!(no_dsh.contains("gpt-5.6-sol"));
        assert!(!no_dsh.contains("deepseek"));
        assert!(!no_dsh.contains("How dsh names a model"));
    }

    /// What the dsh half of the sheet says about DeepSeek, checked against what
    /// was actually measured on 2026-09-10 rather than against habit.
    ///
    /// Both claims here used to be wrong in the same direction — the sheet was
    /// written when `deepseek-v4-flash` really did refuse images and told the
    /// agent to route pictures to `-vision-exp`. DeepSeek has since retired both
    /// of those models behind V4.1 Flash, and the live check is unambiguous: the
    /// same 64×64 PNG sent to `deepseek-flash` and to `deepseek-v4-flash` came
    /// back with the same answer and field-for-field identical token counts
    /// (228 prompt / 44 completion / 42 reasoning), and the official pricing
    /// page marks Vision ✓ for flash and "Not supported" for pro. Sending an
    /// agent chasing a `-vision-exp` row that is now just an alias is worse than
    /// saying nothing.
    #[test]
    fn the_dsh_section_names_v41_flash_and_puts_the_image_caveat_on_pro() {
        for locale in ["zh", "en"] {
            let sheet = render_sheet_with(locale, |f| f == "dsh");
            assert!(
                sheet.contains("deepseek-official/deepseek-flash"),
                "{locale}: V4.1 Flash must have its own row"
            );
            // The retired aliases are named once, on the legacy tail — never as
            // rows of their own.
            assert_eq!(
                sheet
                    .matches("deepseek-official/deepseek-v4-flash-vision-exp")
                    .count(),
                1,
                "{locale}: the retired alias belongs on the legacy line only"
            );
            let caveat = if locale == "zh" {
                "不收图片输入"
            } else {
                "rejects image input"
            };
            let line = sheet
                .lines()
                .find(|l| l.contains(caveat))
                .unwrap_or_else(|| panic!("{locale}: the image caveat must still be stated"));
            assert!(
                line.contains("deepseek-v4-pro"),
                "{locale}: the caveat now belongs to pro, not to flash — got {line:?}"
            );
        }
    }

    /// A probe that answers "no" to everything is a broken probe, not a machine
    /// with no agent on it — something had to render this sheet. Falling back to
    /// the full table beats emitting an empty one.
    #[test]
    fn a_probe_that_finds_nothing_falls_back_to_everything() {
        let all = render_sheet_with("zh", |_| false);
        assert!(all.contains("claude-opus-5"));
        assert!(all.contains("gpt-5.6-sol"));
        assert!(all.contains("deepseek-official/deepseek-flash"));
    }

    /// The picker catalog carries what a menu needs and nothing else.
    ///
    /// Notably it keeps *unavailable* harnesses in the list with
    /// `available: false`, unlike the cheat-sheet which omits them. The two want
    /// different things: an agent reading prose should not see a model it cannot
    /// use, but a picker may want to show the harness greyed out with a reason
    /// rather than have it silently vanish. Sending the flag lets each client
    /// decide; sending nothing would not.
    /// agy rows join the sheet once agy is installed (Fleet now reads agy
    /// session bodies live), and vanish with their prose when it is not.
    #[test]
    fn the_sheet_lists_agy_models_only_when_agy_is_installed() {
        for locale in ["zh", "en"] {
            let sheet = render_sheet_with(locale, |_| true);
            assert!(sheet.contains("`gemini-4-neon`"), "{locale}: agy row missing");
            assert!(sheet.contains("`agy:claude-opus-5-5`"), "{locale}: prefixed agy row missing");
            let orch = sheet
                .lines()
                .find(|l| l.contains("`gemini-pro-orchestrator`"))
                .expect("orchestrator row");
            assert!(!orch.contains("dsh"), "{locale}: agy row points at dsh: {orch}");

            let no_agy = render_sheet_with(locale, |f| f != "agy");
            assert!(!no_agy.contains("gemini-"), "{locale}: agy rows leaked");
            assert!(!no_agy.contains("agy:"), "{locale}: agy prose leaked");
        }
    }

    #[test]
    fn picker_catalog_reports_availability_per_harness() {
        let cat = picker_catalog_with(|f| f == "claude-code");
        let names: Vec<&str> = cat.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["claude", "codex", "dsh", "agy"]);
        assert!(cat[0].available);
        assert!(!cat[1].available);
        assert!(!cat[2].available);
        assert!(!cat[3].available);

        let agy_ids: Vec<&str> = cat[3].models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            agy_ids,
            [
                "gemini-4-neon",
                "gemini-4-carbon",
                "gemini-4-hydrogen",
                "gemini-pro-orchestrator-neon",
                "gemini-pro-orchestrator",
                "gemini-pro-orchestrator-argon",
                "agy:claude-opus-5-5",
                "agy:claude-sonnet-5-5",
            ]
        );
        assert_eq!(
            cat[3].models[0].efforts,
            vec!["low", "medium", "high", "xhigh"]
        );
        assert!(cat[3].models[3].efforts.is_empty(), "orchestrator has no effort ladder");
        assert_eq!(
            cat[3].models[6].efforts,
            vec!["low", "medium", "high"]
        );
        // Models are listed regardless of availability — the flag is the signal.
        assert!(!cat[1].models.is_empty(), "codex models still enumerated");
    }

    #[test]
    fn picker_catalog_full_uses_dynamic_agy_models_and_falls_back_when_absent() {
        let dynamic = vec![
            crate::agy_source::AgyModel {
                id: "gemini-5-alpha".into(),
                label: "Gemini 5 Alpha".into(),
                efforts: vec!["low".into(), "high".into()],
            },
            crate::agy_source::AgyModel {
                id: "agy:claude-opus-6".into(),
                label: "Claude Opus 6".into(),
                efforts: vec!["medium".into(), "high".into()],
            },
        ];
        let cat = picker_catalog_full(|_| true, |_| None, |_| Some(dynamic.clone()));
        let agy = cat.iter().find(|h| h.name == "agy").unwrap();
        assert_eq!(agy.models.len(), 2);
        assert_eq!(agy.models[0].id, "gemini-5-alpha");
        assert_eq!(agy.models[0].efforts, vec!["low", "high"]);
        assert_eq!(agy.models[1].id, "agy:claude-opus-6");
        assert_eq!(agy.models[1].harness, "agy");

        // Empty dynamic list falls back to static models.toml.
        let fallback = picker_catalog_full(|_| true, |_| None, |_| Some(vec![]));
        let agy_fb = fallback.iter().find(|h| h.name == "agy").unwrap();
        assert!(agy_fb.models.iter().any(|m| m.id == "gemini-4-neon"));
        assert!(agy_fb.models.iter().any(|m| m.id == "agy:claude-opus-5-5"));
    }

    #[test]
    fn agy_effort_ladders_and_clamping() {
        assert_eq!(
            effort_ladder("gemini-4-neon").unwrap(),
            ["low", "medium", "high", "xhigh"]
        );
        // Redundant `agy:` prefix on a gemini id resolves to the same row.
        assert_eq!(
            effort_ladder("agy:gemini-4-neon").unwrap(),
            ["low", "medium", "high", "xhigh"]
        );
        assert_eq!(
            effort_ladder("agy:claude-opus-5-5").unwrap(),
            ["low", "medium", "high"]
        );
        // Bare `claude-opus-5-5` keeps Claude Code's 5-level ladder.
        assert_eq!(
            effort_ladder("claude-opus-5-5").unwrap(),
            ["low", "medium", "high", "xhigh", "max"]
        );
        // Orchestrators have no effort ladder.
        assert_eq!(effort_ladder("gemini-pro-orchestrator"), None);
        assert_eq!(map_effort("high", "gemini-pro-orchestrator"), None);
        // Clamping onto agy ladders.
        assert_eq!(map_effort("max", "gemini-4-neon"), Some("xhigh"));
        assert_eq!(map_effort("xhigh", "agy:claude-opus-5-5"), Some("high"));
        assert_eq!(map_effort("medium", "agy:claude-sonnet-5-5"), Some("medium"));
    }

    /// A model newer than the installed CLI is flagged, with the fix spelled out
    /// through the channel the CLI was installed with.
    #[test]
    fn picker_catalog_flags_models_the_installed_cli_is_too_old_for() {
        let install = |v: &str| crate::harness_status::CliInstall {
            path: "/Users/x/.local/share/claude/versions/2.1.280".into(),
            channel: "native-installer".into(),
            version: Some(v.into()),
        };
        let pick = |cat: &[PickerHarness], id: &str| {
            cat[0].models.iter().find(|m| m.id == id).cloned().unwrap()
        };

        let old = picker_catalog_for(|_| true, |f| (f == "claude-code").then(|| install("2.1.280")));
        assert_eq!(old[0].cli_version.as_deref(), Some("2.1.280"));
        assert_eq!(old[0].upgrade_command.as_deref(), Some("claude update"));
        assert!(!pick(&old, "claude-opus-5").needs_cli_upgrade, "280 is past Opus 5's floor");

        let mid = picker_catalog_for(|_| true, |f| (f == "claude-code").then(|| install("2.1.284")));
        assert!(pick(&mid, "claude-haiku-5-5").needs_cli_upgrade, "Haiku 5.5 needs 2.1.293");

        let late = picker_catalog_for(|_| true, |f| (f == "claude-code").then(|| install("2.1.319")));
        assert!(!pick(&late, "claude-haiku-5-5").needs_cli_upgrade);
        assert!(pick(&late, "claude-fable-5-2").needs_cli_upgrade, "Fable 5.2 needs 2.1.321");

        let pre56 = picker_catalog_for(|_| true, |f| (f == "claude-code").then(|| install("2.1.353")));
        assert!(!pick(&pre56, "claude-fable-5-2").needs_cli_upgrade);
        for id in ["claude-opus-5-6", "claude-sonnet-5-6"] {
            let m = pick(&pre56, id);
            assert_eq!(m.min_cli_version.as_deref(), Some("2.1.354"), "{id}");
            assert!(m.needs_cli_upgrade, "{id} needs 2.1.354");
        }

        let new = picker_catalog_for(|_| true, |f| (f == "claude-code").then(|| install("2.1.354")));
        assert!(new[0].models.iter().all(|m| !m.needs_cli_upgrade));

        // An unreadable version flags nothing.
        let unknown = picker_catalog_for(|_| true, |_| None);
        assert!(unknown.iter().flat_map(|h| &h.models).all(|m| !m.needs_cli_upgrade));
        assert_eq!(unknown[0].upgrade_command, None);
    }

    #[test]
    fn version_floor_compares_numerically() {
        assert!(is_below(Some("2.1.99"), Some("2.1.100")));
        assert!(!is_below(Some("2.1.284"), Some("2.1.284")));
        assert!(!is_below(Some("2.2.0"), Some("2.1.284")));
        assert!(!is_below(None, Some("2.1.284")));
        assert!(!is_below(Some("2.1.0"), None));
    }

    /// Superseded rows and bare aliases stay out of the menus, and every entry
    /// carries the ladder the effort picker needs.
    #[test]
    fn picker_catalog_omits_aliases_and_superseded_rows() {
        let cat = picker_catalog_with(|_| true);
        let all: Vec<&str> = cat
            .iter()
            .flat_map(|h| h.models.iter().map(|m| m.id.as_str()))
            .collect();
        assert!(all.contains(&"claude-opus-5-6"));
        // Opus 5.5 is the same price as 5.6, so it folds into the 5.6 row.
        assert!(!all.contains(&"claude-opus-5-5"));
        // Opus 5 is *not* superseded — it is a full price tier cheaper on 5.5+,
        // so both stay listed rather than folding into one "same price" row.
        assert!(all.contains(&"claude-opus-5"));
        assert!(!all.contains(&"opus"), "bare alias leaked into the menu");
        assert!(
            !all.contains(&"claude-opus-4-8"),
            "superseded row leaked into the menu"
        );
        // Sonnet 5 and 5.5 *are* superseded: same price as 5.6, so only 5.6 is offered.
        assert!(all.contains(&"claude-sonnet-5-6"));
        assert!(!all.contains(&"claude-sonnet-5-5"));
        assert!(!all.contains(&"claude-sonnet-5"));
        // Haiku 5.5 is a tenth of 4.5's price, so both stay listed.
        assert!(all.contains(&"claude-haiku-5-5"));
        assert!(all.contains(&"claude-haiku-4-5-20251001"));
        // Fable 5.2 is cheaper than 5.1 ($8/$40 vs $10/$50), so both stay listed.
        assert!(all.contains(&"claude-fable-5-2"));
        assert!(all.contains(&"claude-fable-5-1"));

        let claude = &cat[0];
        for m in &claude.models {
            assert!(!m.label.is_empty(), "{} has no label", m.id);
            assert_eq!(m.harness, "claude");
            assert!(!m.efforts.is_empty(), "{} has no ladder", m.id);
        }
    }

    /// There is **one** sheet, not three. All three harnesses render the same
    /// bytes for a given locale.
    ///
    /// This is the whole point of the merge: three hand-written variants meant
    /// three chances to be wrong about one fact, and all three were wrong about
    /// Codex's effort ladder at once. If someone reintroduces a per-harness
    /// flavour, this fails.
    #[test]
    fn all_three_harnesses_get_the_same_sheet() {
        for locale in ["zh", "en"] {
            let a = crate::model_guidance::render_guidance(locale);
            let b = crate::codex_guidance::render_codex_model_block(locale);
            let c = crate::dsh_guidance::render_dsh_model_block(locale);
            assert_eq!(a, b, "codex sheet diverged ({locale})");
            assert_eq!(a, c, "dsh sheet diverged ({locale})");
            assert!(!a.trim().is_empty());
        }
    }

    /// The sheet must not mix punctuation systems: the English variant had CJK
    /// full-width parens around the legacy caveat, because the clause builder
    /// used `（）` unconditionally.
    #[test]
    fn english_sheet_uses_ascii_punctuation() {
        let en = render_sheet("en");
        for bad in ['（', '）', '：', '；', '、', '，', '。'] {
            assert!(!en.contains(bad), "English sheet contains `{bad}`");
        }
    }

    /// Every listed row carries a tier — the one qualitative signal the sheet
    /// and the pickers both print, and what `llm_provider` tiers against.
    #[test]
    fn every_listed_row_has_a_tier() {
        for family in ["claude-code", "codex", "dsh"] {
            for e in listed_models(family) {
                assert!(e.tier.is_some(), "{} has no tier", e.id);
            }
        }
    }

    /// dsh's own rows stay listed, and state exactly what was measured.
    ///
    /// They were `listed = false` at first, on the reasoning that dsh publishes
    /// its real catalog at runtime and a static copy would rot. That reasoning
    /// holds for the ~270 openrouter entries and not for the built-in
    /// `deepseek-official` route. The result was a cheat-sheet written *for a dsh
    /// agent* that named no dsh model at all.
    ///
    /// Every field on these rows has a named source.
    ///
    /// Ladders come from a live `session/modelCatalog` query. The Flash windows
    /// come from `contextPressure.contextWindow` in real local sessions (1M,
    /// consistently across 26 of them); Pro never ran here, so its 1M is the
    /// boss's own answer rather than a measurement — flagged as such in
    /// `models.toml` so the two kinds of source stay distinguishable.
    ///
    /// Since 2026-09-10 exactly **one** of the four is listed. DeepSeek retired
    /// the models behind `deepseek-v4-flash` and `-flash-vision-exp` and serves
    /// both names off V4.1 Flash, and announced V4 Pro's orderly retirement
    /// (its requests move to V4.1 Flash on 2026-09-14); the boss's call was to
    /// stop offering Pro rather than keep recommending a model on its way out.
    ///
    /// The two hidings use *different* fields on purpose. The aliases get
    /// `superseded_by`, which folds them into the Flash row's "previous
    /// generations, still selectable at the same price" tail — and for them that
    /// sentence is literally true. Pro gets a plain `listed = false`, because it
    /// is billed at three times Flash until the 14th and that same tail would
    /// state a false price equivalence. Either way every measured field survives:
    /// all four ids are still live on the wire and dsh still offers them, so
    /// deleting a row would only turn a known model into an uncatalogued one.
    #[test]
    fn dsh_route_models_state_only_what_was_measured() {
        let rows = listed_models("dsh");
        let ids: Vec<&str> = rows.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["deepseek-official/deepseek-flash"]);
        // The retired aliases are hidden from the menu but still fully answerable.
        for id in [
            "deepseek-official/deepseek-v4-flash",
            "deepseek-official/deepseek-v4-flash-vision-exp",
        ] {
            let e = entry(id).unwrap_or_else(|| panic!("{id} must stay catalogued"));
            assert!(!e.is_listed(), "{id} should be folded into the Flash row");
            assert_eq!(
                e.superseded_by.as_deref(),
                Some("deepseek-official/deepseek-flash"),
                "{id}"
            );
        }
        // Pro is delisted, but NOT as a superseded row: it is still its own
        // model at its own (dearer) price until the 14th.
        let pro = entry("deepseek-official/deepseek-v4-pro").expect("pro must stay catalogued");
        assert!(
            !pro.is_listed(),
            "pro is retiring and no longer recommended"
        );
        assert_eq!(pro.superseded_by, None, "pro must not claim Flash's price");
        assert_eq!(
            pro.tier.as_deref(),
            Some("premium"),
            "delisting is not re-tiering"
        );
        for e in catalog()
            .iter()
            .filter(|e| e.family.as_deref() == Some("dsh"))
        {
            assert!(e.tier.is_some(), "{} has no tier", e.id);
            assert_eq!(
                e.efforts.as_deref(),
                Some(
                    [
                        "off".to_string(),
                        "low".to_string(),
                        "high".to_string(),
                        "max".to_string()
                    ]
                    .as_slice()
                ),
                "{} should carry the measured deepseek-official ladder",
                e.id
            );
            assert_eq!(e.default_effort.as_deref(), Some("high"), "{}", e.id);
        }
        for id in [
            "deepseek-official/deepseek-flash",
            "deepseek-official/deepseek-v4-pro",
            "deepseek-official/deepseek-v4-flash",
            "deepseek-official/deepseek-v4-flash-vision-exp",
        ] {
            assert_eq!(context_window(id), Some(1_000_000), "{id}");
        }
    }

    /// The bare aliases are legal `--model` values, so they resolve too.
    #[test]
    fn bare_claude_aliases_resolve() {
        assert_eq!(tier("opus"), Some("premium"));
        assert_eq!(tier("sonnet"), Some("standard"));
        assert_eq!(tier("haiku"), Some("fast"));
        assert_eq!(tier("fable"), Some("premium"));
    }

    /// Fleet's `[1m]` suffix is not part of any model id and must not stop a
    /// lookup from finding the row.
    #[test]
    fn context_suffix_is_stripped_before_lookup() {
        assert_eq!(tier("claude-opus-5[1m]"), tier("claude-opus-5"));
        assert_eq!(tier("  Claude-Opus-5  "), Some("premium"));
    }

    /// A user entry that names one field overrides that field only. Blanking
    /// `tier` here would break the cross-harness tier mapping as a side effect
    /// of someone pinning a ladder.
    #[test]
    fn user_overlay_is_field_level() {
        let base = parse(BUILTIN).unwrap();
        let overlay =
            parse("[[model]]\nid = \"gpt-5.6-sol\"\nefforts = [\"low\", \"medium\"]\n").unwrap();
        let merged = merge(base, overlay);
        let sol = find(&merged, "gpt-5.6-sol");
        assert_eq!(
            sol.efforts.as_deref(),
            Some(["low".to_string(), "medium".to_string()].as_slice())
        );
        assert_eq!(sol.tier.as_deref(), Some("premium"), "tier must survive");
        assert_eq!(sol.family.as_deref(), Some("codex"), "family must survive");
    }

    /// An id the built-in file doesn't know is added, not rejected.
    #[test]
    fn user_overlay_can_add_a_model() {
        let overlay =
            parse("[[model]]\nid = \"gpt-9-future\"\ntier = \"premium\"\nefforts = [\"low\"]\n")
                .unwrap();
        let merged = merge(parse(BUILTIN).unwrap(), overlay);
        assert_eq!(
            find(&merged, "gpt-9-future").tier.as_deref(),
            Some("premium")
        );
    }

    /// A malformed user file is ignored rather than emptying the catalog: one
    /// slipped keystroke should not strip ladder facts from every session.
    #[test]
    fn malformed_overlay_is_ignored() {
        assert!(parse("this is not toml = = =").is_none());
        let merged = merge(
            parse(BUILTIN).unwrap(),
            parse("nope = = =").unwrap_or_default(),
        );
        assert!(merged.iter().any(|e| e.id == "gpt-5.6-sol"));
    }
}
