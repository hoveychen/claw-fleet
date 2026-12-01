//! Cross-runtime user-skill management for Claude Code, Codex, and agy.
//!
//! Fleet keeps an authoritative copy under `~/.fleet/skills/<slug>` and
//! projects it into each installed runtime's native discovery root. Existing
//! unmanaged skills are never overwritten: callers must explicitly adopt one
//! first.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::agy_source::agy_home;
use crate::session::{get_claude_dir, get_codex_dir, get_fleet_dir, real_home_dir};

const SKILL_FILE: &str = "SKILL.md";
const COPY_MARKER: &str = ".fleet-managed.json";
const MAX_DEPTH: usize = 12;
const AUTOSYNC_CONFIG_FILE: &str = "skill-autosync.json";

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SkillTarget {
    ClaudeCode,
    Codex,
    Agy,
}

impl SkillTarget {
    pub fn label(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }

    /// The [`crate::SKILL_TARGETS`] display name for this runtime, which is how
    /// [`crate::BundledSkill::skip_targets`] names them.
    fn display_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::Agy => "Gemini CLI",
        }
    }
}

/// Every installed runtime this slug is *supposed* to be projected into.
///
/// Only runtimes actually installed on this machine (per [`present_targets`])
/// are included, and a skill Fleet bundles may deliberately skip a runtime that
/// already ships an equivalent — `image-generation` skips Codex, which has its
/// own `imagegen`.
///
/// This has to be consulted in three places, not one. Projecting is the obvious
/// place; the subtle ones are the state classifier and the reconciler, which
/// otherwise read an uninstalled or deliberately-absent runtime as a *damaged*
/// projection (`Partial`) and would delete the skill outright, canonical copy
/// and all.
fn expected_targets(slug: &str) -> Vec<SkillTarget> {
    let present = present_targets();
    let Some(bundled) = crate::BUNDLED_SKILLS.iter().find(|s| s.name == slug) else {
        return present;
    };
    present
        .into_iter()
        .filter(|target| bundled.applies_to(target.display_name()))
        .collect()
}

/// Is this runtime expected to hold a projection of `slug`?
fn is_expected(slug: &str, target: SkillTarget) -> bool {
    expected_targets(slug).contains(&target)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SkillCompatibility {
    Both,
    ClaudeOnly,
    CodexOnly,
    Incompatible,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SkillSyncState {
    Shared,
    Partial,
    Conflict,
    Unmanaged,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillSyncEntry {
    pub slug: String,
    pub state: SkillSyncState,
    pub compatibility: SkillCompatibility,
    pub warnings: Vec<String>,
    pub canonical_path: Option<String>,
    pub claude_path: Option<String>,
    pub codex_path: Option<String>,
    #[serde(default)]
    pub agy_path: Option<String>,
    pub claude_managed: bool,
    pub codex_managed: bool,
    #[serde(default)]
    pub agy_managed: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillSyncAction {
    pub slug: String,
    pub target: String,
    pub action: String,
    pub path: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillSyncReport {
    pub items: Vec<SkillSyncEntry>,
    pub actions: Vec<SkillSyncAction>,
    pub conflicts: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CopyMarker {
    canonical_path: String,
    content_hash: String,
}

#[derive(Clone)]
struct Roots {
    canonical: PathBuf,
    claude: PathBuf,
    codex: PathBuf,
    agy: PathBuf,
    agy_home: PathBuf,
}

fn roots() -> Result<Roots, String> {
    let claude = get_claude_dir().ok_or_else(|| "cannot determine Claude directory".to_string())?;
    let fleet = get_fleet_dir().ok_or_else(|| "cannot determine Fleet directory".to_string())?;
    let codex = get_codex_dir().ok_or_else(|| "cannot determine Codex directory".to_string())?;
    let home = real_home_dir().ok_or_else(|| "cannot determine home directory".to_string())?;
    let agy_dir = agy_home().ok_or_else(|| "cannot determine agy directory".to_string())?;
    Ok(Roots {
        canonical: fleet.join("skills"),
        claude: claude.join("skills"),
        // Codex discovers skills from `$CODEX_HOME/skills` (default
        // `~/.codex/skills`) — per Codex's own skill-installer — NOT the legacy
        // `~/.agents/skills`.
        codex: codex.join("skills"),
        // agy reads global user skills from `~/.gemini/skills`.
        agy: home.join(".gemini").join("skills"),
        agy_home: agy_dir,
    })
}

fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && !slug.starts_with('.')
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn target_path(roots: &Roots, slug: &str, target: SkillTarget) -> PathBuf {
    match target {
        SkillTarget::ClaudeCode => roots.claude.join(slug),
        SkillTarget::Codex => roots.codex.join(slug),
        SkillTarget::Agy => roots.agy.join(slug),
    }
}

fn scan_skill_dirs(root: &Path, allow_flat: bool) -> BTreeMap<String, PathBuf> {
    let mut out = BTreeMap::new();
    let Ok(entries) = fs::read_dir(root) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if path.join(SKILL_FILE).is_file() {
            out.insert(name.to_string(), path);
        } else if allow_flat
            && path.is_file()
            && path.extension().and_then(|v| v.to_str()) == Some("md")
        {
            if let Some(stem) = path.file_stem().and_then(|v| v.to_str()) {
                out.insert(stem.to_string(), path);
            }
        }
    }
    out
}

fn skill_file(root: &Path) -> PathBuf {
    if root.is_file() {
        root.to_path_buf()
    } else {
        root.join(SKILL_FILE)
    }
}

fn compatibility(root: &Path) -> (SkillCompatibility, Vec<String>) {
    let path = skill_file(root);
    let Ok(body) = fs::read_to_string(&path) else {
        return (
            SkillCompatibility::Incompatible,
            vec![format!("cannot read {}", path.display())],
        );
    };
    let mut warnings = Vec::new();
    let mut invalid_metadata = false;
    if !(body.starts_with("---\n") || body.starts_with("---\r\n")) {
        warnings.push("SKILL.md has no YAML frontmatter".to_string());
        invalid_metadata = true;
    }
    if !body
        .lines()
        .any(|line| line.trim_start().starts_with("name:"))
    {
        warnings.push("frontmatter has no name field".to_string());
        invalid_metadata = true;
    }
    if !body
        .lines()
        .any(|line| line.trim_start().starts_with("description:"))
    {
        warnings.push("frontmatter has no description field".to_string());
        invalid_metadata = true;
    }

    let claude_only = ["AskUserQuestion", "EnterPlanMode", "ExitPlanMode"]
        .iter()
        .any(|needle| body.contains(needle));
    let codex_only = ["request_user_input", "functions.exec", "apply_patch tool"]
        .iter()
        .any(|needle| body.contains(needle));
    if claude_only {
        warnings.push("references Claude Code-specific tools".to_string());
    }
    if codex_only {
        warnings.push("references Codex-specific tools".to_string());
    }
    let level = if invalid_metadata {
        SkillCompatibility::Incompatible
    } else {
        match (claude_only, codex_only) {
            (false, false) => SkillCompatibility::Both,
            (true, false) => SkillCompatibility::ClaudeOnly,
            (false, true) => SkillCompatibility::CodexOnly,
            (true, true) => SkillCompatibility::Incompatible,
        }
    };
    (level, warnings)
}

fn collect_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!("skill tree exceeds maximum depth {MAX_DEPTH}"));
    }
    let mut entries = fs::read_dir(dir)
        .map_err(|e| format!("read {}: {e}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        if path.file_name().and_then(|v| v.to_str()) == Some(COPY_MARKER) {
            continue;
        }
        let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "skill contains unsupported symlink: {}",
                path.display()
            ));
        }
        if meta.is_dir() {
            collect_files(root, &path, depth + 1, out)?;
        } else if meta.is_file() {
            out.push(
                path.strip_prefix(root)
                    .map_err(|e| e.to_string())?
                    .to_path_buf(),
            );
        }
    }
    Ok(())
}

fn content_hash(root: &Path) -> Result<String, String> {
    if root.is_file() {
        let mut hasher = Sha256::new();
        hasher.update(SKILL_FILE.as_bytes());
        hasher.update([0]);
        hasher.update(fs::read(root).map_err(|e| e.to_string())?);
        hasher.update([0]);
        return Ok(format!("{:x}", hasher.finalize()));
    }
    let mut files = Vec::new();
    collect_files(root, root, 0, &mut files)?;
    let mut hasher = Sha256::new();
    for rel in files {
        hasher.update(rel.to_string_lossy().as_bytes());
        hasher.update([0]);
        hasher.update(fs::read(root.join(&rel)).map_err(|e| e.to_string())?);
        hasher.update([0]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn copy_tree(source: &Path, destination: &Path) -> Result<(), String> {
    fs::create_dir_all(destination).map_err(|e| e.to_string())?;
    if source.is_file() {
        fs::copy(source, destination.join(SKILL_FILE)).map_err(|e| e.to_string())?;
        return Ok(());
    }
    let mut files = Vec::new();
    collect_files(source, source, 0, &mut files)?;
    for rel in files {
        let to = destination.join(&rel);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::copy(source.join(&rel), &to).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn points_to(path: &Path, canonical: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return fs::canonicalize(path).ok() == fs::canonicalize(canonical).ok();
    }
    let marker = path.join(COPY_MARKER);
    let Ok(body) = fs::read_to_string(marker) else {
        return false;
    };
    let Ok(marker) = serde_json::from_str::<CopyMarker>(&body) else {
        return false;
    };
    fs::canonicalize(marker.canonical_path).ok() == fs::canonicalize(canonical).ok()
        && content_hash(path).ok().as_deref() == Some(marker.content_hash.as_str())
}

#[cfg(unix)]
fn symlink_dir(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(source, destination)
}

#[cfg(windows)]
fn symlink_dir(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(source, destination)
}

fn create_projection(canonical: &Path, destination: &Path) -> Result<String, String> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    match symlink_dir(canonical, destination) {
        Ok(()) => Ok("linked".to_string()),
        Err(_) => {
            let file_name = destination
                .file_name()
                .and_then(|value| value.to_str())
                .ok_or_else(|| "invalid projection destination".to_string())?;
            let staging = destination.with_file_name(format!(
                ".{file_name}.fleet-copy-staging-{}",
                std::process::id()
            ));
            if fs::symlink_metadata(&staging).is_ok() {
                return Err(format!(
                    "projection staging path already exists: {}",
                    staging.display()
                ));
            }
            if let Err(error) = copy_tree(canonical, &staging) {
                let _ = fs::remove_dir_all(&staging);
                return Err(error);
            }
            let marker = CopyMarker {
                canonical_path: fs::canonicalize(canonical)
                    .map_err(|e| e.to_string())?
                    .to_string_lossy()
                    .to_string(),
                content_hash: content_hash(canonical)?,
            };
            fs::write(
                staging.join(COPY_MARKER),
                serde_json::to_vec_pretty(&marker).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            if let Err(error) = fs::rename(&staging, destination) {
                let _ = fs::remove_dir_all(&staging);
                return Err(error.to_string());
            }
            Ok("copied".to_string())
        }
    }
}

fn project_one(
    roots: &Roots,
    slug: &str,
    target: SkillTarget,
    apply: bool,
) -> Result<Option<SkillSyncAction>, String> {
    let canonical = roots.canonical.join(slug);
    let destination = target_path(roots, slug, target);
    if points_to(&destination, &canonical) {
        return Ok(None);
    }
    if fs::symlink_metadata(&destination).is_ok() {
        return Err(format!(
            "{} already has an unmanaged skill '{}': {}",
            target.label(),
            slug,
            destination.display()
        ));
    }
    let action = if apply {
        create_projection(&canonical, &destination)?
    } else {
        "would-link".to_string()
    };
    Ok(Some(SkillSyncAction {
        slug: slug.to_string(),
        target: target.label().to_string(),
        action,
        path: destination.to_string_lossy().to_string(),
    }))
}

/// Return a merged view of Fleet-managed and runtime-native user skills.
pub fn inventory() -> Result<Vec<SkillSyncEntry>, String> {
    let roots = roots()?;
    let canonical = scan_skill_dirs(&roots.canonical, false);
    let claude = scan_skill_dirs(&roots.claude, true);
    let codex = scan_skill_dirs(&roots.codex, false);
    // Only scan `~/.gemini/skills` when agy is installed (`~/.gemini/antigravity-cli`
    // exists), so a Gemini CLI-only machine without agy does not get unmanaged
    // `~/.gemini/skills` entries swept into Fleet auto-reconcile.
    let agy = if roots.agy_home.is_dir() {
        scan_skill_dirs(&roots.agy, false)
    } else {
        BTreeMap::new()
    };
    let slugs: BTreeSet<_> = canonical
        .keys()
        .chain(claude.keys())
        .chain(codex.keys())
        .chain(agy.keys())
        .cloned()
        .collect();
    let mut entries = Vec::new();
    for slug in slugs {
        let canonical_path = canonical.get(&slug);
        let claude_path = claude.get(&slug);
        let codex_path = codex.get(&slug);
        let agy_path = agy.get(&slug);
        let claude_managed = canonical_path
            .zip(claude_path)
            .is_some_and(|(canonical, path)| points_to(path, canonical));
        let codex_managed = canonical_path
            .zip(codex_path)
            .is_some_and(|(canonical, path)| points_to(path, canonical));
        let agy_managed = canonical_path
            .zip(agy_path)
            .is_some_and(|(canonical, path)| points_to(path, canonical));
        // A runtime that is not installed or that this skill deliberately skips
        // counts as satisfied: absence there is the goal, not damage to repair.
        let claude_expected = is_expected(&slug, SkillTarget::ClaudeCode);
        let codex_expected = is_expected(&slug, SkillTarget::Codex);
        let agy_expected = is_expected(&slug, SkillTarget::Agy);
        let claude_ok = claude_managed || !claude_expected;
        let codex_ok = codex_managed || !codex_expected;
        let agy_ok = agy_managed || !agy_expected;
        let state = if canonical_path.is_none() {
            SkillSyncState::Unmanaged
        } else if claude_ok && codex_ok && agy_ok {
            SkillSyncState::Shared
        } else if (claude_expected && claude_path.is_some() && !claude_managed)
            || (codex_expected && codex_path.is_some() && !codex_managed)
            || (agy_expected && agy_path.is_some() && !agy_managed)
        {
            SkillSyncState::Conflict
        } else {
            SkillSyncState::Partial
        };
        let inspect = canonical_path
            .or(claude_path)
            .or(codex_path)
            .or(agy_path)
            .expect("slug came from one inventory");
        let (compatibility, warnings) = compatibility(inspect);
        entries.push(SkillSyncEntry {
            slug,
            state,
            compatibility,
            warnings,
            canonical_path: canonical_path.map(|p| p.to_string_lossy().to_string()),
            claude_path: claude_path.map(|p| p.to_string_lossy().to_string()),
            codex_path: codex_path.map(|p| p.to_string_lossy().to_string()),
            agy_path: agy_path.map(|p| p.to_string_lossy().to_string()),
            claude_managed,
            codex_managed,
            agy_managed,
        });
    }
    Ok(entries)
}

/// Preview or apply projections for every Fleet-managed skill.
pub fn sync(apply: bool) -> Result<SkillSyncReport, String> {
    let roots = roots()?;
    let canonical = scan_skill_dirs(&roots.canonical, false);
    let mut report = SkillSyncReport::default();
    for slug in canonical.keys() {
        for target in expected_targets(slug).iter().copied() {
            match project_one(&roots, slug, target, apply) {
                Ok(Some(action)) => report.actions.push(action),
                Ok(None) => {}
                Err(conflict) => report.conflicts.push(conflict),
            }
        }
    }
    report.items = inventory()?;
    Ok(report)
}

fn source_location(path: &Path, roots: &Roots) -> Result<(String, PathBuf, SkillTarget), String> {
    let path = path
        .canonicalize()
        .map_err(|e| format!("canonicalize {}: {e}", path.display()))?;
    let candidates = [
        (&roots.claude, true, SkillTarget::ClaudeCode),
        (&roots.codex, false, SkillTarget::Codex),
        (&roots.agy, false, SkillTarget::Agy),
    ];
    for (root, allow_flat, target) in candidates {
        let Ok(canonical_root) = root.canonicalize() else {
            continue;
        };
        if !path.starts_with(&canonical_root) {
            continue;
        }
        let relative = path
            .strip_prefix(&canonical_root)
            .map_err(|e| e.to_string())?;
        let first = relative
            .components()
            .next()
            .ok_or_else(|| "skill path points at the discovery root".to_string())?;
        let logical = root.join(first.as_os_str());
        if logical.is_file() {
            if !allow_flat || logical.extension().and_then(|v| v.to_str()) != Some("md") {
                return Err("only Claude flat .md skills can be adopted".to_string());
            }
            let slug = logical
                .file_stem()
                .and_then(|v| v.to_str())
                .ok_or_else(|| "invalid skill filename".to_string())?;
            return Ok((slug.to_string(), logical, target));
        }
        if !logical.join(SKILL_FILE).is_file() {
            return Err("skill directory has no SKILL.md".to_string());
        }
        let slug = logical
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or_else(|| "invalid skill directory".to_string())?;
        return Ok((slug.to_string(), logical, target));
    }
    Err("only global Claude, Codex, or agy user skills can be adopted".to_string())
}

fn replace_source_with_projection(
    source: &Path,
    destination: &Path,
    canonical: &Path,
) -> Result<(), String> {
    if source != destination && fs::symlink_metadata(destination).is_ok() {
        return Err(format!(
            "projection destination already exists: {}",
            destination.display()
        ));
    }
    let backup = source.with_extension(format!("fleet-adopt-backup-{}", std::process::id()));
    if fs::symlink_metadata(&backup).is_ok() {
        return Err(format!(
            "temporary backup already exists: {}",
            backup.display()
        ));
    }
    fs::rename(source, &backup).map_err(|e| e.to_string())?;
    let result = create_projection(canonical, destination);
    match result {
        Ok(_) => {
            if backup.is_dir() {
                fs::remove_dir_all(&backup).map_err(|e| e.to_string())?;
            } else {
                fs::remove_file(&backup).map_err(|e| e.to_string())?;
            }
            Ok(())
        }
        Err(error) => {
            let _ = if destination.is_dir() {
                fs::remove_dir_all(destination)
            } else {
                fs::remove_file(destination)
            };
            fs::rename(&backup, source).map_err(|restore| {
                format!("{error}; additionally failed to restore source: {restore}")
            })?;
            Err(error)
        }
    }
}

/// Adopt one existing global user skill and project it to all installed runtimes.
pub fn adopt(path: &Path) -> Result<SkillSyncReport, String> {
    let roots = roots()?;
    let (slug, source, source_target) = source_location(path, &roots)?;
    if !valid_slug(&slug) {
        return Err(format!("invalid skill slug: {slug}"));
    }
    let canonical = roots.canonical.join(&slug);
    fs::create_dir_all(&roots.canonical).map_err(|e| e.to_string())?;
    if canonical.exists() {
        if content_hash(&canonical)? != content_hash(&source)? {
            return Err(format!(
                "Fleet already manages different content for '{slug}'"
            ));
        }
    } else {
        let staging = roots
            .canonical
            .join(format!(".{slug}.staging-{}", std::process::id()));
        if let Err(error) = copy_tree(&source, &staging) {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }
        fs::rename(&staging, &canonical).map_err(|e| e.to_string())?;
    }

    let destination = target_path(&roots, &slug, source_target);
    if !points_to(&destination, &canonical) {
        replace_source_with_projection(&source, &destination, &canonical)?;
    }
    sync(true)
}

/// Remove one managed runtime projection without touching the canonical copy.
pub fn unlink(slug: &str, target: SkillTarget) -> Result<SkillSyncAction, String> {
    if !valid_slug(slug) {
        return Err(format!("invalid skill slug: {slug}"));
    }
    let roots = roots()?;
    let canonical = roots.canonical.join(slug);
    let path = target_path(&roots, slug, target);
    if !points_to(&path, &canonical) {
        return Err("refusing to remove an unmanaged skill".to_string());
    }
    let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() {
        fs::remove_file(&path).map_err(|e| e.to_string())?;
    } else {
        fs::remove_dir_all(&path).map_err(|e| e.to_string())?;
    }
    Ok(SkillSyncAction {
        slug: slug.to_string(),
        target: target.label().to_string(),
        action: "unlinked".to_string(),
        path: path.to_string_lossy().to_string(),
    })
}

// ── Automatic cross-runtime reconciliation ──────────────────────────────────
//
// The manual `adopt`/`sync`/`unlink` API above is opt-in per skill. On top of
// it, Fleet can *automatically* keep the two runtimes in lock-step whenever both
// are installed: newly-dropped skills get adopted and projected to both roots,
// and a skill deleted from one root is propagated (removed from the other root
// and the canonical copy). Because deletion propagation removes real user files,
// the whole behavior is gated behind an explicit opt-in toggle
// (`~/.fleet/skill-autosync.json`) *and* the "both runtimes present" check, so a
// single-runtime user is never touched.

/// User-controlled toggle for automatic skill interop.
///
/// Persisted at `~/.fleet/skill-autosync.json`, mirroring the
/// `~/.fleet/*.json` config convention used by
/// [`crate::permissions_injector`]. Defaults to **disabled** — automatic
/// reconciliation (which can delete skills) only runs after the user opts in
/// from onboarding.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AutoSyncConfig {
    #[serde(default)]
    pub enabled: bool,
}

impl Default for AutoSyncConfig {
    fn default() -> Self {
        Self { enabled: false }
    }
}

fn autosync_config_path() -> Option<PathBuf> {
    get_fleet_dir().map(|d| d.join(AUTOSYNC_CONFIG_FILE))
}

/// Load the auto-sync toggle. Missing / unparseable file → disabled.
pub fn load_autosync_config() -> AutoSyncConfig {
    let Some(path) = autosync_config_path() else {
        return AutoSyncConfig::default();
    };
    fs::read_to_string(&path)
        .ok()
        .and_then(|body| serde_json::from_str(&body).ok())
        .unwrap_or_default()
}

/// Persist the auto-sync toggle, creating `~/.fleet/` as needed.
pub fn save_autosync_config(config: &AutoSyncConfig) -> Result<(), String> {
    let path =
        autosync_config_path().ok_or_else(|| "cannot determine Fleet directory".to_string())?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    fs::write(&path, json).map_err(|e| e.to_string())
}

/// Whether automatic reconciliation is enabled by the user.
pub fn auto_sync_enabled() -> bool {
    load_autosync_config().enabled
}

/// Flip the auto-sync toggle on disk.
///
/// Enabling is not a filesystem event, so the directory watcher won't pick up
/// skills that were already present before the toggle. To match user
/// expectation ("turn it on → my skills sync"), a fresh enable reconciles once
/// immediately, adopting the already-present skills. Best-effort: a reconcile
/// error doesn't undo the toggle, and the gate inside `auto_reconcile` makes it
/// a no-op when only one runtime is present.
pub fn set_auto_sync_enabled(enabled: bool) -> Result<(), String> {
    save_autosync_config(&AutoSyncConfig { enabled })?;
    if enabled {
        let _ = auto_reconcile();
    }
    Ok(())
}

/// Every supported runtime currently installed on this machine.
///
/// Purely filesystem-based so it stays deterministic under a redirected
/// `FLEET_HOME` (tests) and matches interop semantics:
/// - Claude Code: [`get_claude_dir`] exists
/// - Codex: [`get_codex_dir`] exists
/// - agy: [`crate::agy_source::agy_home`] (`~/.gemini/antigravity-cli`) exists
pub fn present_targets() -> Vec<SkillTarget> {
    let mut targets = Vec::new();
    if get_claude_dir().is_some_and(|dir| dir.is_dir()) {
        targets.push(SkillTarget::ClaudeCode);
    }
    if get_codex_dir().is_some_and(|dir| dir.is_dir()) {
        targets.push(SkillTarget::Codex);
    }
    if agy_home().is_some_and(|dir| dir.is_dir()) {
        targets.push(SkillTarget::Agy);
    }
    targets
}

/// Are at least two supported runtimes present on this machine?
///
/// Kept under its historical name for backwards compatibility with existing
/// callers; returns `true` whenever two or more of Claude Code, Codex, and agy
/// are installed (see [`present_targets`]).
pub fn both_runtimes_present() -> bool {
    present_targets().len() >= 2
}

/// Converge all installed runtimes to a single shared skill set.
///
/// Hard-gated on [`both_runtimes_present`] (at least two installed runtimes): a
/// single-runtime machine returns an empty report untouched. For every
/// inventory entry:
///
/// - **Unmanaged** (present in a runtime root, no canonical copy) → *new
///   install* → [`adopt`] it (fully automatic, even when
///   [`SkillCompatibility::Incompatible`]; the `warnings` stay visible on the
///   returned items).
/// - **Partial** (a managed skill lost an expected projection) → *deletion* →
///   propagate the removal: unlink the surviving projection(s) and delete the
///   canonical copy.
/// - **Conflict** (differing content across runtimes) → left untouched for
///   manual resolution; surfaced in `conflicts`.
/// - **Shared** → no-op.
///
/// Idempotent: it converges on the current inventory snapshot rather than raw
/// events, so the watch events its own writes produce are no-ops on the next
/// pass.
pub fn auto_reconcile() -> Result<SkillSyncReport, String> {
    if !both_runtimes_present() {
        return Ok(SkillSyncReport::default());
    }
    let roots = roots()?;
    let mut report = SkillSyncReport::default();
    for entry in inventory()? {
        match entry.state {
            SkillSyncState::Unmanaged => {
                // New install dropped into a runtime root — adopt from wherever
                // it appeared (prefer Claude → Codex → agy when multiple have it).
                let source = entry
                    .claude_path
                    .as_deref()
                    .or(entry.codex_path.as_deref())
                    .or(entry.agy_path.as_deref());
                let Some(source) = source else { continue };
                match adopt(Path::new(source)) {
                    Ok(result) => {
                        report.actions.extend(result.actions);
                        report.conflicts.extend(result.conflicts);
                    }
                    Err(error) => report.conflicts.push(format!("{}: {error}", entry.slug)),
                }
            }
            SkillSyncState::Partial => {
                // A managed skill lost an expected projection → propagate the
                // deletion: remove the surviving projection(s) and the
                // canonical copy.
                if entry.claude_managed {
                    if let Ok(action) = unlink(&entry.slug, SkillTarget::ClaudeCode) {
                        report.actions.push(action);
                    }
                }
                if entry.codex_managed {
                    if let Ok(action) = unlink(&entry.slug, SkillTarget::Codex) {
                        report.actions.push(action);
                    }
                }
                if entry.agy_managed {
                    if let Ok(action) = unlink(&entry.slug, SkillTarget::Agy) {
                        report.actions.push(action);
                    }
                }
                let canonical = roots.canonical.join(&entry.slug);
                if canonical.exists() {
                    fs::remove_dir_all(&canonical).map_err(|e| e.to_string())?;
                    report.actions.push(SkillSyncAction {
                        slug: entry.slug.clone(),
                        target: "canonical".to_string(),
                        action: "removed".to_string(),
                        path: canonical.to_string_lossy().to_string(),
                    });
                }
            }
            SkillSyncState::Conflict => {
                report.conflicts.push(format!(
                    "{}: differing content across runtimes, left for manual resolution",
                    entry.slug
                ));
            }
            SkillSyncState::Shared => {}
        }
    }
    report.items = inventory()?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `FLEET_HOME` plus the `CODEX_HOME` pin this module also needs. The
    /// FLEET_HOME half — lock included — comes from the shared guard; only the
    /// CODEX_HOME override is local, and it rides the same critical section.
    struct HomeGuard {
        codex_home: Option<std::ffi::OsString>,
        // Declared last so it is released only after CODEX_HOME is restored.
        _fleet: crate::paths::FleetHomeGuard,
    }

    impl HomeGuard {
        fn new(path: &Path) -> Self {
            let fleet = crate::paths::fleet_home_guard(path);
            let codex_home = std::env::var_os("CODEX_HOME");
            // Pin CODEX_HOME into the temp home so get_codex_dir() resolves
            // to <temp>/.codex regardless of the ambient CODEX_HOME.
            // SAFETY: serialised by the FLEET_HOME lock the guard holds.
            unsafe { std::env::set_var("CODEX_HOME", path.join(".codex")) };
            Self {
                codex_home,
                _fleet: fleet,
            }
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.codex_home {
                    Some(old) => std::env::set_var("CODEX_HOME", old),
                    None => std::env::remove_var("CODEX_HOME"),
                }
            }
        }
    }

    fn write_skill(root: &Path, slug: &str, body: &str) -> PathBuf {
        let dir = root.join(slug);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(SKILL_FILE), body).unwrap();
        dir
    }

    #[test]
    fn adopt_projects_to_both_runtimes() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(temp.path());
        mark_codex_present(temp.path());
        let source = write_skill(
            &temp.path().join(".claude/skills"),
            "portable",
            "---\nname: portable\ndescription: Works everywhere\n---\nBody",
        );
        let report = adopt(&source.join(SKILL_FILE)).unwrap();
        let item = report
            .items
            .iter()
            .find(|item| item.slug == "portable")
            .unwrap();
        assert_eq!(item.state, SkillSyncState::Shared);
        assert!(item.claude_managed);
        assert!(item.codex_managed);
        assert!(!item.agy_managed);
        assert!(temp
            .path()
            .join(".fleet/skills/portable/SKILL.md")
            .is_file());
    }

    #[test]
    fn sync_reports_conflict_without_overwriting() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(temp.path());
        mark_claude_present(temp.path());
        write_skill(
            &temp.path().join(".fleet/skills"),
            "same-name",
            "---\nname: same-name\ndescription: canonical\n---\n",
        );
        let foreign = write_skill(
            &temp.path().join(".codex/skills"),
            "same-name",
            "---\nname: same-name\ndescription: foreign\n---\n",
        );
        let report = sync(true).unwrap();
        assert_eq!(report.conflicts.len(), 1);
        assert!(fs::read_to_string(foreign.join(SKILL_FILE))
            .unwrap()
            .contains("foreign"));
        assert!(temp
            .path()
            .join(".claude/skills/same-name/SKILL.md")
            .is_file());
    }

    #[test]
    fn unlink_refuses_unmanaged_content() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(temp.path());
        write_skill(
            &temp.path().join(".codex/skills"),
            "foreign",
            "---\nname: foreign\ndescription: foreign\n---\n",
        );
        let error = unlink("foreign", SkillTarget::Codex).unwrap_err();
        assert!(error.contains("unmanaged"));
        assert!(temp.path().join(".codex/skills/foreign/SKILL.md").is_file());
    }

    #[test]
    fn compatibility_marks_runtime_specific_tools() {
        let temp = tempfile::tempdir().unwrap();
        let claude = write_skill(
            temp.path(),
            "claude",
            "---\nname: claude\ndescription: x\n---\nUse AskUserQuestion",
        );
        assert_eq!(compatibility(&claude).0, SkillCompatibility::ClaudeOnly);
        let codex = write_skill(
            temp.path(),
            "codex",
            "---\nname: codex\ndescription: x\n---\nUse request_user_input",
        );
        assert_eq!(compatibility(&codex).0, SkillCompatibility::CodexOnly);
    }

    #[test]
    fn adopt_normalizes_a_flat_claude_skill() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(temp.path());
        mark_codex_present(temp.path());
        let flat = temp.path().join(".claude/skills/flat.md");
        fs::create_dir_all(flat.parent().unwrap()).unwrap();
        fs::write(&flat, "---\nname: flat\ndescription: flat skill\n---\nBody").unwrap();

        let report = adopt(&flat).unwrap();
        let item = report
            .items
            .iter()
            .find(|item| item.slug == "flat")
            .unwrap();
        assert_eq!(item.state, SkillSyncState::Shared);
        assert!(!flat.exists());
        assert!(temp.path().join(".claude/skills/flat/SKILL.md").is_file());
        assert!(temp.path().join(".codex/skills/flat/SKILL.md").is_file());
    }

    fn mark_claude_present(home: &Path) {
        fs::create_dir_all(home.join(".claude")).unwrap();
    }

    /// Mark Codex as present.
    fn mark_codex_present(home: &Path) {
        fs::create_dir_all(home.join(".codex")).unwrap();
    }

    /// Mark agy as present (`~/.gemini/antigravity-cli`).
    fn mark_agy_present(home: &Path) {
        fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
    }

    #[test]
    fn autosync_config_roundtrips() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(temp.path());
        assert!(!auto_sync_enabled());
        set_auto_sync_enabled(true).unwrap();
        assert!(auto_sync_enabled());
        assert!(temp.path().join(".fleet/skill-autosync.json").is_file());
        set_auto_sync_enabled(false).unwrap();
        assert!(!auto_sync_enabled());
    }

    #[test]
    fn both_runtimes_present_requires_both() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(temp.path());
        // Claude only.
        fs::create_dir_all(temp.path().join(".claude/skills")).unwrap();
        assert!(!both_runtimes_present());
        // Now Codex present too.
        mark_codex_present(temp.path());
        assert!(both_runtimes_present());
    }

    #[test]
    fn auto_reconcile_gated_off_when_single_runtime() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(temp.path());
        // Claude has a fresh skill, but no Codex present → gate closed.
        write_skill(
            &temp.path().join(".claude/skills"),
            "solo",
            "---\nname: solo\ndescription: x\n---\nBody",
        );
        let report = auto_reconcile().unwrap();
        assert!(report.actions.is_empty());
        assert!(!temp.path().join(".fleet/skills/solo").exists());
        assert!(!temp.path().join(".codex/skills/solo").exists());
    }

    #[test]
    fn a_bundled_skill_that_skips_a_runtime_is_never_projected_there() {
        // Measured on the real machine 2026-09-20: dropping the new skill into
        // ~/.claude/skills was enough for the watcher to adopt it and project a
        // symlink into ~/.codex/skills, straight past the install-time skip.
        let temp = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(temp.path());
        mark_codex_present(temp.path());
        write_skill(
            &temp.path().join(".claude/skills"),
            "image-generation",
            crate::IMAGE_SKILL_MD,
        );
        let report = auto_reconcile().unwrap();
        assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
        assert!(
            temp.path()
                .join(".claude/skills/image-generation/SKILL.md")
                .is_file(),
            "Claude must keep it"
        );
        assert!(
            !temp.path().join(".codex/skills/image-generation").exists(),
            "Codex ships its own imagegen; this must never land there"
        );
    }

    #[test]
    fn a_deliberately_skipped_runtime_does_not_make_a_skill_look_damaged() {
        // The dangerous half: `Partial` means "lost a projection", and
        // auto_reconcile repairs that by deleting the skill and its canonical
        // copy. A skill that is *supposed* to be missing from Codex must
        // classify as Shared, or it would delete itself on the next tick.
        let temp = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(temp.path());
        mark_codex_present(temp.path());
        write_skill(
            &temp.path().join(".claude/skills"),
            "image-generation",
            crate::IMAGE_SKILL_MD,
        );
        auto_reconcile().unwrap();

        let item = inventory()
            .unwrap()
            .into_iter()
            .find(|i| i.slug == "image-generation")
            .expect("skill should still be inventoried");
        assert_eq!(item.state, SkillSyncState::Shared, "{item:?}");

        // And a second pass must not undo the first.
        auto_reconcile().unwrap();
        assert!(
            temp.path()
                .join(".claude/skills/image-generation/SKILL.md")
                .is_file(),
            "a second reconcile deleted the skill"
        );
        assert!(
            temp.path()
                .join(".fleet/skills/image-generation/SKILL.md")
                .is_file(),
            "a second reconcile deleted the canonical copy"
        );
    }

    #[test]
    fn expected_targets_defaults_to_installed_runtimes_and_honors_skip_targets() {
        // Claude + Codex only
        {
            let temp = tempfile::tempdir().unwrap();
            let _guard = HomeGuard::new(temp.path());
            mark_claude_present(temp.path());
            mark_codex_present(temp.path());
            assert_eq!(
                expected_targets("some-user-skill"),
                vec![SkillTarget::ClaudeCode, SkillTarget::Codex]
            );
            assert_eq!(
                expected_targets("image-generation"),
                vec![SkillTarget::ClaudeCode]
            );
            assert_eq!(
                expected_targets("fleet"),
                vec![SkillTarget::ClaudeCode, SkillTarget::Codex]
            );
        }
        // Claude + agy only
        {
            let temp = tempfile::tempdir().unwrap();
            let _guard = HomeGuard::new(temp.path());
            mark_claude_present(temp.path());
            mark_agy_present(temp.path());
            assert_eq!(
                expected_targets("some-user-skill"),
                vec![SkillTarget::ClaudeCode, SkillTarget::Agy]
            );
            assert_eq!(
                expected_targets("image-generation"),
                vec![SkillTarget::ClaudeCode, SkillTarget::Agy]
            );
            assert_eq!(
                expected_targets("fleet"),
                vec![SkillTarget::ClaudeCode, SkillTarget::Agy]
            );
        }
        // All three runtimes
        {
            let temp = tempfile::tempdir().unwrap();
            let _guard = HomeGuard::new(temp.path());
            mark_claude_present(temp.path());
            mark_codex_present(temp.path());
            mark_agy_present(temp.path());
            assert_eq!(
                expected_targets("some-user-skill"),
                vec![SkillTarget::ClaudeCode, SkillTarget::Codex, SkillTarget::Agy]
            );
            assert_eq!(
                expected_targets("image-generation"),
                vec![SkillTarget::ClaudeCode, SkillTarget::Agy]
            );
            assert_eq!(
                expected_targets("fleet"),
                vec![SkillTarget::ClaudeCode, SkillTarget::Codex, SkillTarget::Agy]
            );
        }
    }

    #[test]
    fn auto_reconcile_adopts_new_skill_to_both() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(temp.path());
        mark_codex_present(temp.path());
        write_skill(
            &temp.path().join(".claude/skills"),
            "fresh",
            "---\nname: fresh\ndescription: newly dropped\n---\nBody",
        );
        let report = auto_reconcile().unwrap();
        assert!(
            report.conflicts.is_empty(),
            "conflicts: {:?}",
            report.conflicts
        );
        let item = report.items.iter().find(|i| i.slug == "fresh").unwrap();
        assert_eq!(item.state, SkillSyncState::Shared);
        assert!(temp.path().join(".fleet/skills/fresh/SKILL.md").is_file());
        assert!(temp.path().join(".claude/skills/fresh/SKILL.md").is_file());
        assert!(temp.path().join(".codex/skills/fresh/SKILL.md").is_file());
    }

    #[test]
    fn auto_reconcile_adopts_incompatible_skill_with_warnings() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(temp.path());
        mark_codex_present(temp.path());
        // References tools from BOTH runtimes → Incompatible, but still adopted.
        write_skill(
            &temp.path().join(".claude/skills"),
            "mixed",
            "---\nname: mixed\ndescription: x\n---\nUse AskUserQuestion and request_user_input",
        );
        let report = auto_reconcile().unwrap();
        let item = report.items.iter().find(|i| i.slug == "mixed").unwrap();
        assert_eq!(item.state, SkillSyncState::Shared);
        assert_eq!(item.compatibility, SkillCompatibility::Incompatible);
        assert!(!item.warnings.is_empty());
        assert!(temp.path().join(".codex/skills/mixed/SKILL.md").is_file());
    }

    #[test]
    fn auto_reconcile_propagates_deletion() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(temp.path());
        mark_codex_present(temp.path());
        write_skill(
            &temp.path().join(".claude/skills"),
            "doomed",
            "---\nname: doomed\ndescription: x\n---\nBody",
        );
        // First pass adopts to both.
        auto_reconcile().unwrap();
        assert!(temp.path().join(".codex/skills/doomed").exists());
        // User deletes the Claude projection.
        fs::remove_dir_all(temp.path().join(".claude/skills/doomed")).unwrap();
        // Second pass propagates the deletion to Codex + canonical.
        let report = auto_reconcile().unwrap();
        assert!(report.actions.iter().any(|a| a.action == "removed"));
        assert!(!temp.path().join(".codex/skills/doomed").exists());
        assert!(!temp.path().join(".fleet/skills/doomed").exists());
    }

    #[test]
    fn auto_reconcile_leaves_conflict_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(temp.path());
        mark_codex_present(temp.path());
        // Claude present (both-runtimes gate open) but holds no copy of `clash`.
        fs::create_dir_all(temp.path().join(".claude/skills")).unwrap();
        // Canonical copy exists...
        write_skill(
            &temp.path().join(".fleet/skills"),
            "clash",
            "---\nname: clash\ndescription: canonical\n---\n",
        );
        // ...but Codex holds an unmanaged, differing copy → Conflict.
        let foreign = write_skill(
            &temp.path().join(".codex/skills"),
            "clash",
            "---\nname: clash\ndescription: foreign\n---\n",
        );
        let report = auto_reconcile().unwrap();
        assert!(report.conflicts.iter().any(|c| c.contains("clash")));
        assert!(fs::read_to_string(foreign.join(SKILL_FILE))
            .unwrap()
            .contains("foreign"));
        assert!(temp.path().join(".fleet/skills/clash/SKILL.md").is_file());
    }

    // ── Bug-fix tests (skill-codex-dir-fix) ─────────────────────────────────

    /// Codex skills live in `$CODEX_HOME/skills` (default `~/.codex/skills`),
    /// per Codex's own skill-installer. The projection must target that, NOT the
    /// legacy `~/.agents/skills`. (Red against the old roots(); green after fix.)
    #[test]
    fn codex_projection_targets_codex_home_not_agents() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(temp.path());
        mark_codex_present(temp.path());
        let source = write_skill(
            &temp.path().join(".claude/skills"),
            "codex-dir",
            "---\nname: codex-dir\ndescription: x\n---\nBody",
        );
        adopt(&source.join(SKILL_FILE)).unwrap();
        assert!(
            temp.path()
                .join(".codex/skills/codex-dir/SKILL.md")
                .exists(),
            "Codex projection must land in ~/.codex/skills"
        );
        assert!(
            !temp.path().join(".agents/skills/codex-dir").exists(),
            "must NOT project into the legacy ~/.agents/skills"
        );
    }

    /// Enabling auto-sync must reconcile immediately so already-present skills
    /// get adopted — the watcher is event-driven and won't fire for skills that
    /// existed before the toggle. (Red: old set_auto_sync_enabled only writes
    /// config; green after fix triggers a reconcile on enable.)
    #[test]
    fn enabling_autosync_adopts_existing_skills() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(temp.path());
        mark_codex_present(temp.path());
        write_skill(
            &temp.path().join(".claude/skills"),
            "preexisting",
            "---\nname: preexisting\ndescription: was here before enable\n---\nBody",
        );
        // Toggle on — should collect the already-present skill right away.
        set_auto_sync_enabled(true).unwrap();
        assert!(
            temp.path()
                .join(".fleet/skills/preexisting/SKILL.md")
                .is_file(),
            "enabling auto-sync should adopt the pre-existing skill immediately"
        );
    }

    // ── Three-runtime & agy tests ───────────────────────────────────────────

    #[test]
    fn present_targets_and_gate_across_all_combinations() {
        // Single runtime: agy only → gate closed.
        {
            let temp = tempfile::tempdir().unwrap();
            let _guard = HomeGuard::new(temp.path());
            mark_agy_present(temp.path());
            assert_eq!(present_targets(), vec![SkillTarget::Agy]);
            assert!(!both_runtimes_present());
        }
        // Claude + agy → gate open.
        {
            let temp = tempfile::tempdir().unwrap();
            let _guard = HomeGuard::new(temp.path());
            mark_claude_present(temp.path());
            mark_agy_present(temp.path());
            assert_eq!(
                present_targets(),
                vec![SkillTarget::ClaudeCode, SkillTarget::Agy]
            );
            assert!(both_runtimes_present());
        }
        // Codex + agy → gate open.
        {
            let temp = tempfile::tempdir().unwrap();
            let _guard = HomeGuard::new(temp.path());
            mark_codex_present(temp.path());
            mark_agy_present(temp.path());
            assert_eq!(
                present_targets(),
                vec![SkillTarget::Codex, SkillTarget::Agy]
            );
            assert!(both_runtimes_present());
        }
        // All three → gate open.
        {
            let temp = tempfile::tempdir().unwrap();
            let _guard = HomeGuard::new(temp.path());
            mark_claude_present(temp.path());
            mark_codex_present(temp.path());
            mark_agy_present(temp.path());
            assert_eq!(
                present_targets(),
                vec![SkillTarget::ClaudeCode, SkillTarget::Codex, SkillTarget::Agy]
            );
            assert!(both_runtimes_present());
        }
    }

    #[test]
    fn claude_plus_codex_without_agy_never_misclassifies_partial_or_touches_gemini() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(temp.path());
        mark_codex_present(temp.path());
        write_skill(
            &temp.path().join(".claude/skills"),
            "cc-codex-only",
            "---\nname: cc-codex-only\ndescription: x\n---\nBody",
        );
        // Simulate a Gemini CLI user without agy (`~/.gemini/antigravity-cli`
        // absent): `~/.gemini/skills/gemini-only` must not be swept in.
        write_skill(
            &temp.path().join(".gemini/skills"),
            "gemini-only",
            "---\nname: gemini-only\ndescription: stray\n---\nBody",
        );

        let report = auto_reconcile().unwrap();
        assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
        let item = report
            .items
            .iter()
            .find(|i| i.slug == "cc-codex-only")
            .unwrap();
        assert_eq!(item.state, SkillSyncState::Shared);
        assert!(item.claude_managed);
        assert!(item.codex_managed);
        assert!(!item.agy_managed);
        assert!(item.agy_path.is_none());
        assert!(!temp.path().join(".gemini/skills/cc-codex-only").exists());
        assert!(
            !report.items.iter().any(|i| i.slug == "gemini-only"),
            "must not inventory ~/.gemini/skills when agy is not installed"
        );
        assert!(!temp.path().join(".fleet/skills/gemini-only").exists());

        // Second pass must NOT misclassify as Partial and delete.
        let second = auto_reconcile().unwrap();
        assert!(second.actions.is_empty());
        assert!(temp
            .path()
            .join(".fleet/skills/cc-codex-only/SKILL.md")
            .is_file());
        assert!(temp
            .path()
            .join(".claude/skills/cc-codex-only/SKILL.md")
            .is_file());
        assert!(temp
            .path()
            .join(".codex/skills/cc-codex-only/SKILL.md")
            .is_file());
    }

    #[test]
    fn claude_plus_agy_without_codex_adopts_syncs_unlinks_and_reconciles_safely() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(temp.path());
        mark_claude_present(temp.path());
        mark_agy_present(temp.path());

        // Adopt a skill originating from `~/.gemini/skills/`.
        let agy_skill = write_skill(
            &temp.path().join(".gemini/skills"),
            "from-agy",
            "---\nname: from-agy\ndescription: agy origin\n---\nBody",
        );
        let report = adopt(&agy_skill.join(SKILL_FILE)).unwrap();
        let item = report.items.iter().find(|i| i.slug == "from-agy").unwrap();
        assert_eq!(item.state, SkillSyncState::Shared);
        assert!(item.claude_managed);
        assert!(item.agy_managed);
        assert!(!item.codex_managed);
        assert!(item.agy_path.is_some());
        assert!(
            !temp.path().join(".codex").exists(),
            "must not project into uninstalled Codex"
        );

        // Auto-reconcile must NOT treat absent Codex as Partial and delete.
        let second = auto_reconcile().unwrap();
        assert!(second.actions.is_empty(), "{:?}", second.actions);
        assert!(temp.path().join(".fleet/skills/from-agy/SKILL.md").is_file());
        assert!(temp
            .path()
            .join(".claude/skills/from-agy/SKILL.md")
            .is_file());
        assert!(temp
            .path()
            .join(".gemini/skills/from-agy/SKILL.md")
            .is_file());

        // Also verify `image-generation` projects to both Claude and agy.
        write_skill(
            &temp.path().join(".claude/skills"),
            "image-generation",
            crate::IMAGE_SKILL_MD,
        );
        auto_reconcile().unwrap();
        let img = inventory()
            .unwrap()
            .into_iter()
            .find(|i| i.slug == "image-generation")
            .unwrap();
        assert_eq!(img.state, SkillSyncState::Shared);
        assert!(img.claude_managed);
        assert!(img.agy_managed);
        assert!(!temp.path().join(".codex").exists());

        // Unlinking agy turns `from-agy` into Partial, and reconcile propagates
        // deletion to Claude + canonical.
        let unlinked = unlink("from-agy", SkillTarget::Agy).unwrap();
        assert_eq!(unlinked.target, "agy");
        assert_eq!(unlinked.action, "unlinked");
        let after_unlink = inventory()
            .unwrap()
            .into_iter()
            .find(|i| i.slug == "from-agy")
            .unwrap();
        assert_eq!(after_unlink.state, SkillSyncState::Partial);

        let cleaned = auto_reconcile().unwrap();
        assert!(cleaned.actions.iter().any(|a| a.action == "removed"));
        assert!(!temp.path().join(".claude/skills/from-agy").exists());
        assert!(!temp.path().join(".gemini/skills/from-agy").exists());
        assert!(!temp.path().join(".fleet/skills/from-agy").exists());
    }

    #[test]
    fn all_three_runtimes_reconcile_adopt_priority_and_deletion() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = HomeGuard::new(temp.path());
        mark_claude_present(temp.path());
        mark_codex_present(temp.path());
        mark_agy_present(temp.path());

        // 1) Skill dropped only in agy → adopted to all 3 runtimes.
        write_skill(
            &temp.path().join(".gemini/skills"),
            "tri-skill",
            "---\nname: tri-skill\ndescription: from agy\n---\nBody",
        );
        let report = auto_reconcile().unwrap();
        assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
        let item = report
            .items
            .iter()
            .find(|i| i.slug == "tri-skill")
            .unwrap();
        assert_eq!(item.state, SkillSyncState::Shared);
        assert!(item.claude_managed);
        assert!(item.codex_managed);
        assert!(item.agy_managed);

        // 2) Removing the agy projection propagates deletion across all 3 + canonical.
        fs::remove_dir_all(temp.path().join(".gemini/skills/tri-skill")).unwrap();
        let cleaned = auto_reconcile().unwrap();
        assert!(cleaned.actions.iter().any(|a| a.action == "removed"));
        assert!(!temp.path().join(".claude/skills/tri-skill").exists());
        assert!(!temp.path().join(".codex/skills/tri-skill").exists());
        assert!(!temp.path().join(".gemini/skills/tri-skill").exists());
        assert!(!temp.path().join(".fleet/skills/tri-skill").exists());

        // 3) Unmanaged source priority: Codex beats agy when both hold an
        // unmanaged skill with different bodies (Claude absent).
        write_skill(
            &temp.path().join(".codex/skills"),
            "prio-codex",
            "---\nname: prio-codex\ndescription: codex-wins\n---\nCodex body",
        );
        write_skill(
            &temp.path().join(".gemini/skills"),
            "prio-codex",
            "---\nname: prio-codex\ndescription: agy-loses\n---\nAgy body",
        );
        auto_reconcile().unwrap();
        let canonical_body =
            fs::read_to_string(temp.path().join(".fleet/skills/prio-codex/SKILL.md")).unwrap();
        assert!(
            canonical_body.contains("codex-wins"),
            "Codex must take precedence over agy: {canonical_body}"
        );
    }

    #[test]
    fn skill_sync_entry_deserializes_without_agy_fields() {
        let legacy = r#"{
            "slug": "demo",
            "state": "shared",
            "compatibility": "both",
            "warnings": [],
            "canonicalPath": "/tmp/.fleet/skills/demo",
            "claudePath": "/tmp/.claude/skills/demo",
            "codexPath": "/tmp/.codex/skills/demo",
            "claudeManaged": true,
            "codexManaged": true
        }"#;
        let entry: SkillSyncEntry = serde_json::from_str(legacy).unwrap();
        assert_eq!(entry.agy_path, None);
        assert!(!entry.agy_managed);
    }
}
