//! Read-only public share links for artifacts — one file, or a package of many.
//!
//! A share link is a capability: `GET /share/<token>` serves to whoever holds
//! the URL, with no login. The token is 32 bytes from the OS RNG, base64url
//! without padding, so the URL itself is the secret — which is why
//! `routes::is_tokenless` admits `/share/` without a bearer token.
//!
//! A share holds a non-empty, ordered list of artifact ids plus a title:
//!
//! - **one item** — `/share/<token>` answers with that file's bytes, exactly
//!   as the first (single-artifact) version of this feature did;
//! - **two or more** — `/share/<token>` answers with a static, script-free
//!   index page ([`render_index_html`]) listing the files, each reachable at
//!   `/share/<token>/f/<artifact-id>` and all of them at once as a streamed
//!   zip at `/share/<token>/zip`.
//!
//! The record set lives in `~/.fleet/artifact-shares.json` (honouring
//! `FLEET_HOME` through [`crate::session::get_fleet_dir`]), next to the artifact
//! store it points into. A record names artifacts by id, never by path, so a
//! share always serves each artifact's *current* version and loses an item
//! when that artifact is deleted: deleted items are skipped, and a share whose
//! items are all gone resolves to nothing.
//!
//! Records written before packages existed carry a single `artifactId`; they
//! load as one-item packages (see [`ShareRecord::normalize`]) and keep serving.
//!
//! Expiry is a required choice at creation time. [`ShareExpiry`] has no
//! `Default`, and the create request's `expiry` field is not `#[serde(default)]`,
//! so a request that omits it fails to deserialize instead of silently getting
//! some lifetime the creator never picked. "Never" is one of the choices, not a
//! fallback. The same holds for agents: `fleet__artifact action=share` and
//! `fleet artifact share` refuse a missing expiry.
//!
//! Revocation flips `revoked` rather than deleting the record, so a revoked
//! token can never be resurrected by a later write that raced the revoke.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

const STORE_FILE: &str = "artifact-shares.json";
const DAY_MS: u64 = 24 * 60 * 60 * 1000;
/// Upper bound on items per package — a guard against a runaway caller, far
/// above anything a person would hand over in one link.
const MAX_ITEMS: usize = 500;
const MAX_TITLE_CHARS: usize = 200;

/// Serializes read-modify-write cycles within this process. Cross-process
/// writers (desktop + a headless `fleet serve` + an agent's `fleet artifact
/// share`) are rare for this file and the write itself is atomic, so the worst
/// case is a lost concurrent create.
static STORE_LOCK: Mutex<()> = Mutex::new(());

/// The lifetimes a creator may pick. Deliberately no `Default`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShareExpiry {
    #[serde(rename = "1d")]
    OneDay,
    #[serde(rename = "7d")]
    SevenDays,
    #[serde(rename = "30d")]
    ThirtyDays,
    #[serde(rename = "never")]
    Never,
}

impl ShareExpiry {
    fn expires_ms(self, now_ms: u64) -> Option<u64> {
        let days = match self {
            ShareExpiry::OneDay => 1,
            ShareExpiry::SevenDays => 7,
            ShareExpiry::ThirtyDays => 30,
            ShareExpiry::Never => return None,
        };
        Some(now_ms + days * DAY_MS)
    }

    /// Parse the CLI / MCP spelling (`1d`, `7d`, `30d`, `never`).
    pub fn parse(s: &str) -> Result<Self, String> {
        serde_json::from_value(serde_json::Value::String(s.trim().to_string())).map_err(|_| {
            format!("unknown expiry '{s}': pick one of 1d, 7d, 30d, never")
        })
    }
}

/// Who minted a link, so the share list can label agent-made ones.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ShareCreator {
    /// `ui` (the web build or the phone), `agent` (the MCP tool, or the CLI
    /// run inside an agent session), `cli` (the CLI run by hand).
    pub kind: CreatorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum CreatorKind {
    /// Also what records from before this field existed load as — they could
    /// only have been made in the UI.
    #[default]
    Ui,
    Agent,
    Cli,
}

impl ShareCreator {
    pub fn ui() -> Self {
        Self::default()
    }

    pub fn agent(session_id: Option<&str>) -> Self {
        Self {
            kind: CreatorKind::Agent,
            session_id: session_id.filter(|s| !s.is_empty()).map(str::to_string),
        }
    }

    /// The CLI: an agent when it runs inside a session (the env carries its
    /// id), a person otherwise.
    pub fn cli_from_env() -> Self {
        let sid = std::env::var("FLEET_SESSION_ID")
            .ok()
            .or_else(|| std::env::var("CLAUDE_CODE_SESSION_ID").ok())
            .filter(|s| !s.is_empty());
        match sid {
            Some(s) => Self::agent(Some(&s)),
            None => Self {
                kind: CreatorKind::Cli,
                session_id: None,
            },
        }
    }
}

/// What is persisted per link.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
struct ShareRecord {
    token: String,
    #[serde(default)]
    artifact_ids: Vec<String>,
    /// Single-artifact records from before packages. Read, folded into
    /// `artifact_ids` by [`ShareRecord::normalize`], never written back.
    #[serde(default, skip_serializing)]
    artifact_id: Option<String>,
    #[serde(default)]
    title: String,
    created_ms: u64,
    /// `None` = never expires (an explicit choice, see module docs).
    expires_ms: Option<u64>,
    #[serde(default)]
    revoked: bool,
    #[serde(default)]
    creator: ShareCreator,
}

/// One item of a share as answered to clients. `missing` once the artifact is
/// deleted; the share keeps working with the rest.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ShareItem {
    pub artifact_id: String,
    pub title: String,
    pub name: String,
    pub size_bytes: u64,
    pub missing: bool,
}

/// One share link as answered to clients.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ShareLink {
    pub token: String,
    /// The package, in order.
    pub artifact_ids: Vec<String>,
    /// First item — kept for clients written against the single-artifact
    /// shape.
    pub artifact_id: String,
    pub title: String,
    pub items: Vec<ShareItem>,
    pub created_ms: u64,
    pub expires_ms: Option<u64>,
    pub revoked: bool,
    pub creator: ShareCreator,
    /// Server-relative path, always `/share/<token>`.
    pub path: String,
    /// Absolute URL when the host knows its public origin
    /// (`FLEET_PUBLIC_BASE_URL`); `None` otherwise. The browser build fills
    /// the gap from `location.origin`; the phone and agents cannot, so they
    /// show `path` with a hint instead.
    pub url: Option<String>,
}

/// Body of the create request, shared by the HTTP route and the relay arm.
/// `expiry` is required — see module docs. `artifactId` (one) is still
/// accepted from clients written before packages.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CreateShareReq {
    #[serde(default)]
    pub artifact_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    pub expiry: ShareExpiry,
}

impl CreateShareReq {
    /// The ids to share: `artifactIds`, else the legacy single `artifactId`.
    pub fn ids(&self) -> Vec<String> {
        if !self.artifact_ids.is_empty() {
            return self.artifact_ids.clone();
        }
        self.artifact_id.iter().cloned().collect()
    }
}

/// What a token currently grants: the title and every item still present,
/// in package order.
#[derive(Clone, Debug)]
pub struct SharePackage {
    pub token: String,
    pub title: String,
    /// The package's size when it was created — `1` means `/share/<token>`
    /// serves the file itself, even if other items have since been deleted
    /// from a larger package (that one keeps its index page).
    pub declared_len: usize,
    pub items: Vec<crate::artifacts::Artifact>,
}

impl SharePackage {
    /// Whether `/share/<token>` answers with the file itself rather than the
    /// index page.
    pub fn is_single(&self) -> bool {
        self.declared_len == 1
    }

    /// The item with this id, if it is part of the package and still exists.
    pub fn item(&self, artifact_id: &str) -> Option<&crate::artifacts::Artifact> {
        self.items.iter().find(|a| a.id == artifact_id)
    }
}

impl ShareRecord {
    /// Fold the legacy single `artifactId` into `artifact_ids`.
    fn normalize(mut self) -> Self {
        if self.artifact_ids.is_empty() {
            if let Some(id) = self.artifact_id.take() {
                self.artifact_ids.push(id);
            }
        }
        self.artifact_id = None;
        self
    }

    fn is_active(&self, now_ms: u64) -> bool {
        !self.revoked && self.expires_ms.map_or(true, |e| now_ms < e) && !self.artifact_ids.is_empty()
    }

    fn to_link(&self, artifacts_root: Option<&Path>, base_url: Option<&str>) -> ShareLink {
        let path = format!("{}{}", crate::routes::SHARE_PREFIX, self.token);
        let items: Vec<ShareItem> = self
            .artifact_ids
            .iter()
            .map(|id| match artifacts_root.and_then(|r| crate::artifacts::get_in(r, id).ok()) {
                Some(a) => ShareItem {
                    artifact_id: a.id,
                    title: a.title,
                    name: a.name,
                    size_bytes: a.size_bytes,
                    missing: false,
                },
                None => ShareItem {
                    artifact_id: id.clone(),
                    title: String::new(),
                    name: String::new(),
                    size_bytes: 0,
                    missing: true,
                },
            })
            .collect();
        // A legacy record has no title; the single item's is the obvious one.
        let title = if self.title.is_empty() {
            items
                .iter()
                .find(|i| !i.missing)
                .map(|i| i.title.clone())
                .unwrap_or_default()
        } else {
            self.title.clone()
        };
        ShareLink {
            token: self.token.clone(),
            artifact_id: self.artifact_ids.first().cloned().unwrap_or_default(),
            artifact_ids: self.artifact_ids.clone(),
            title,
            items,
            created_ms: self.created_ms,
            expires_ms: self.expires_ms,
            revoked: self.revoked,
            creator: self.creator.clone(),
            url: base_url.map(|b| format!("{b}{path}")),
            path,
        }
    }
}

fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

fn store_path_or_err() -> Result<PathBuf, String> {
    crate::session::get_fleet_dir()
        .map(|d| d.join(STORE_FILE))
        .ok_or_else(|| "cannot determine fleet dir".to_string())
}

fn artifacts_root_or_err() -> Result<PathBuf, String> {
    crate::artifacts::artifacts_dir().ok_or_else(|| "cannot determine artifact store".to_string())
}

fn load(path: &Path) -> Vec<ShareRecord> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<ShareRecord>>(&b).ok())
        .unwrap_or_default()
        .into_iter()
        .map(ShareRecord::normalize)
        .collect()
}

fn save(path: &Path, records: &[ShareRecord]) -> Result<(), String> {
    let bytes =
        serde_json::to_vec_pretty(records).map_err(|e| format!("encode share links: {e}"))?;
    crate::atomic_json::write_atomic(path, &bytes).map_err(|e| format!("write share links: {e}"))
}

/// 32 bytes from the OS RNG, base64url without padding (43 chars).
fn new_token() -> String {
    use aes_gcm::aead::rand_core::RngCore;
    use base64::Engine;
    let mut bytes = [0u8; 32];
    aes_gcm::aead::OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// A token can only ever be what [`new_token`] produces. Checked before any
/// lookup so a path tail never reaches anything but an equality compare.
fn valid_token(token: &str) -> bool {
    token.len() == 43
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

// ── Public API (default locations) ───────────────────────────────────────────

pub fn create(
    artifact_ids: &[String],
    title: Option<&str>,
    expiry: ShareExpiry,
    creator: ShareCreator,
) -> Result<ShareLink, String> {
    create_in(
        &store_path_or_err()?,
        &artifacts_root_or_err()?,
        artifact_ids,
        title,
        expiry,
        creator,
        now_ms(),
        crate::acp::attachments::public_base_url().as_deref(),
    )
}

/// Active links (not revoked, not expired), newest first; only those that
/// contain `artifact_id` when it is given.
pub fn list(artifact_id: Option<&str>) -> Result<Vec<ShareLink>, String> {
    Ok(list_in(
        &store_path_or_err()?,
        artifacts_root_or_err().ok().as_deref(),
        artifact_id,
        now_ms(),
        crate::acp::attachments::public_base_url().as_deref(),
    ))
}

pub fn revoke(token: &str) -> Result<(), String> {
    revoke_in(&store_path_or_err()?, token)
}

/// What a token currently grants, or `Err` for an unknown, revoked or expired
/// token or a package whose artifacts are all deleted. Callers answer every
/// `Err` the same way (a bare 404) so the reason never leaks.
pub fn resolve(token: &str) -> Result<SharePackage, String> {
    resolve_in(
        &store_path_or_err()?,
        &artifacts_root_or_err()?,
        token,
        now_ms(),
    )
}

/// The full URL to hand a person, or the path plus a one-line hint when the
/// host has no `FLEET_PUBLIC_BASE_URL`. For agents and the CLI.
pub fn describe_for_agent(link: &ShareLink) -> String {
    let n = link.artifact_ids.len();
    let expiry = match link.expires_ms {
        None => "never expires".to_string(),
        Some(ms) => format!(
            "expires {}",
            chrono::DateTime::from_timestamp_millis(ms as i64)
                .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_else(|| ms.to_string())
        ),
    };
    let head = format!(
        "Share link created — \"{}\", {n} file{}, {expiry}. Effective now; the user can revoke it on the 产出 page.",
        link.title,
        if n == 1 { "" } else { "s" }
    );
    match &link.url {
        Some(url) => format!("{head}\n{url}"),
        None => format!(
            "{head}\n{}\n(No public base URL is configured on this host — FLEET_PUBLIC_BASE_URL is unset — so this is only the path; prefix it with the address the server is reachable at.)",
            link.path
        ),
    }
}

// ── Root-parameterised core (tests drive these) ──────────────────────────────

#[allow(clippy::too_many_arguments)]
pub(crate) fn create_in(
    store: &Path,
    artifacts_root: &Path,
    artifact_ids: &[String],
    title: Option<&str>,
    expiry: ShareExpiry,
    creator: ShareCreator,
    now_ms: u64,
    base_url: Option<&str>,
) -> Result<ShareLink, String> {
    // Dedupe, keep order.
    let mut ids: Vec<String> = Vec::new();
    for id in artifact_ids {
        let id = id.trim();
        if !id.is_empty() && !ids.iter().any(|x| x == id) {
            ids.push(id.to_string());
        }
    }
    if ids.is_empty() {
        return Err("a share needs at least one artifact id".to_string());
    }
    if ids.len() > MAX_ITEMS {
        return Err(format!("a share holds at most {MAX_ITEMS} artifacts"));
    }
    // Refuse a link to nothing: an id that does not resolve now never will.
    let mut first_title = String::new();
    let mut missing = Vec::new();
    for id in &ids {
        match crate::artifacts::get_in(artifacts_root, id) {
            Ok(a) => {
                if first_title.is_empty() {
                    first_title = a.title;
                }
            }
            Err(_) => missing.push(id.clone()),
        }
    }
    if !missing.is_empty() {
        return Err(format!("unknown artifact id(s): {}", missing.join(", ")));
    }
    let title = match title.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => t.chars().take(MAX_TITLE_CHARS).collect(),
        None if ids.len() == 1 => first_title,
        None => format!("{first_title} +{}", ids.len() - 1),
    };
    let record = ShareRecord {
        token: new_token(),
        artifact_ids: ids,
        artifact_id: None,
        title,
        created_ms: now_ms,
        expires_ms: expiry.expires_ms(now_ms),
        revoked: false,
        creator,
    };
    let _g = STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut records = load(store);
    records.push(record.clone());
    save(store, &records)?;
    Ok(record.to_link(Some(artifacts_root), base_url))
}

pub(crate) fn list_in(
    store: &Path,
    artifacts_root: Option<&Path>,
    artifact_id: Option<&str>,
    now_ms: u64,
    base_url: Option<&str>,
) -> Vec<ShareLink> {
    let mut out: Vec<ShareLink> = load(store)
        .iter()
        .filter(|r| r.is_active(now_ms))
        .filter(|r| artifact_id.map_or(true, |id| r.artifact_ids.iter().any(|x| x == id)))
        .map(|r| r.to_link(artifacts_root, base_url))
        .collect();
    out.sort_by(|a, b| b.created_ms.cmp(&a.created_ms));
    out
}

pub(crate) fn revoke_in(store: &Path, token: &str) -> Result<(), String> {
    let _g = STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut records = load(store);
    let rec = records
        .iter_mut()
        .find(|r| r.token == token)
        .ok_or_else(|| "share link not found".to_string())?;
    if rec.revoked {
        return Ok(());
    }
    rec.revoked = true;
    save(store, &records)
}

pub(crate) fn resolve_in(
    store: &Path,
    artifacts_root: &Path,
    token: &str,
    now_ms: u64,
) -> Result<SharePackage, String> {
    if !valid_token(token) {
        return Err("invalid share token".to_string());
    }
    let records = load(store);
    let rec = records
        .iter()
        .find(|r| r.token == token)
        .ok_or_else(|| "unknown share token".to_string())?;
    if !rec.is_active(now_ms) {
        return Err("share link revoked or expired".to_string());
    }
    let items: Vec<_> = rec
        .artifact_ids
        .iter()
        .filter_map(|id| crate::artifacts::get_in(artifacts_root, id).ok())
        .collect();
    if items.is_empty() {
        return Err("every shared artifact was deleted".to_string());
    }
    let title = if rec.title.is_empty() {
        items[0].title.clone()
    } else {
        rec.title.clone()
    };
    Ok(SharePackage {
        token: rec.token.clone(),
        title,
        declared_len: rec.artifact_ids.len(),
        items,
    })
}

// ── Package index page and zip ───────────────────────────────────────────────

/// Escape for both HTML text and double-quoted attribute values.
pub(crate) fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn human_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// Relative href from `/share/<token>` to one item. Relative so the page
/// keeps working behind a gateway that mounts the server under a prefix.
pub fn item_href(token: &str, artifact_id: &str) -> String {
    format!("{token}/f/{artifact_id}")
}

/// The package's index page: static HTML, no script, every user string
/// escaped. Served under a CSP that forbids script anyway (see the route).
/// `zh` picks the Chinese copy (from the viewer's `Accept-Language`).
pub fn render_index_html(pkg: &SharePackage, zh: bool) -> String {
    let t = |zh_s: &'static str, en_s: &'static str| if zh { zh_s } else { en_s };
    let total: u64 = pkg.items.iter().map(|a| a.size_bytes).sum();
    let token = &pkg.token;
    let mut rows = String::new();
    for a in &pkg.items {
        let href = escape_html(&item_href(token, &a.id));
        let shown_title = if a.title.is_empty() { &a.name } else { &a.title };
        let sub = if a.title.is_empty() || a.title == a.name {
            String::new()
        } else {
            format!("<div class=\"n\">{}</div>", escape_html(&a.name))
        };
        rows.push_str(&format!(
            "<li><div class=\"m\"><a class=\"t\" href=\"{href}\" target=\"_blank\" rel=\"noopener noreferrer\">{title}</a>{sub}</div>\
             <span class=\"s\">{size}</span>\
             <a class=\"b\" href=\"{href}\" target=\"_blank\" rel=\"noopener noreferrer\">{open}</a>\
             <a class=\"b\" href=\"{href}?download=1\">{dl}</a></li>\n",
            title = escape_html(shown_title),
            size = escape_html(&human_size(a.size_bytes)),
            open = t("预览", "Open"),
            dl = t("下载", "Download"),
        ));
    }
    format!(
        "<!doctype html>\n<html lang=\"{lang}\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<meta name=\"robots\" content=\"noindex, nofollow\">\
<title>{title}</title><style>\
:root{{color-scheme:light dark;--bg:#faf8f5;--fg:#24211d;--mute:#7a7268;--line:#e7e1d8;--acc:#b5652b}}\
@media (prefers-color-scheme:dark){{:root{{--bg:#1c1a18;--fg:#ece7e0;--mute:#a39a8f;--line:#35312c;--acc:#e09257}}}}\
body{{margin:0;background:var(--bg);color:var(--fg);font:15px/1.5 -apple-system,BlinkMacSystemFont,\"Segoe UI\",\"PingFang SC\",\"Microsoft YaHei\",sans-serif}}\
main{{max-width:760px;margin:0 auto;padding:32px 16px}}\
h1{{font-size:22px;margin:0 0 4px;overflow-wrap:anywhere}}\
.meta{{color:var(--mute);font-size:13px;margin-bottom:20px}}\
.all{{display:inline-block;margin-bottom:20px;padding:8px 14px;border:1px solid var(--acc);border-radius:8px;color:var(--acc);text-decoration:none}}\
ul{{list-style:none;margin:0;padding:0;border-top:1px solid var(--line)}}\
li{{display:flex;align-items:center;gap:12px;padding:12px 0;border-bottom:1px solid var(--line)}}\
.m{{flex:1;min-width:0}}.t{{color:var(--fg);text-decoration:none;font-weight:500;overflow-wrap:anywhere}}.t:hover{{text-decoration:underline}}\
.n{{color:var(--mute);font-size:12px;overflow-wrap:anywhere}}.s{{color:var(--mute);font-size:13px;white-space:nowrap}}\
.b{{color:var(--acc);font-size:13px;text-decoration:none;white-space:nowrap}}.b:hover{{text-decoration:underline}}\
footer{{margin-top:24px;color:var(--mute);font-size:12px}}\
</style></head><body><main>\
<h1>{title}</h1><div class=\"meta\">{count} · {total}</div>\
<a class=\"all\" href=\"{zip}\">{all}</a>\
<ul>\n{rows}</ul>\
<footer>{footer}</footer></main></body></html>\n",
        lang = if zh { "zh-CN" } else { "en" },
        title = escape_html(&pkg.title),
        count = escape_html(&if zh {
            format!("{} 个文件", pkg.items.len())
        } else {
            format!(
                "{} file{}",
                pkg.items.len(),
                if pkg.items.len() == 1 { "" } else { "s" }
            )
        }),
        total = escape_html(&human_size(total)),
        zip = escape_html(&format!("{token}/zip")),
        all = t("全部下载（zip）", "Download all (zip)"),
        footer = t("只读分享，由 Fleet 提供。", "Read-only share, served by Fleet."),
    )
}

/// Suggested download name for the package's zip.
///
/// The title is free text, not a path: a `/` in it (`Q3/Q4`, `<b>x</b>`) must
/// not cut it down to its last segment, so every character a filesystem would
/// refuse becomes `_` here.
pub fn zip_filename(pkg: &SharePackage) -> String {
    let stem: String = pkg
        .title
        .chars()
        .map(|c| {
            if c.is_control() || "/\\:*?\"<>|".contains(c) {
                '_'
            } else {
                c
            }
        })
        .take(120)
        .collect();
    let stem = stem.trim().trim_matches('.').trim();
    let stem = if stem.trim_matches('_').is_empty() { "shared" } else { stem };
    format!("{stem}.zip")
}

/// Stream every present item of the package into a store-only zip. Duplicate
/// filenames across artifacts get a suffix ([`crate::zip_stream::unique_member_name`]).
pub fn write_package_zip<W: std::io::Write>(
    artifacts_root: &Path,
    pkg: &SharePackage,
    sink: W,
) -> Result<(), String> {
    let mut zip = crate::zip_stream::ZipStream::new(sink);
    let mut used = std::collections::HashSet::new();
    for a in &pkg.items {
        let blob = crate::artifacts::blob_path(artifacts_root, a);
        let Ok(meta) = std::fs::metadata(&blob) else {
            continue;
        };
        let mut source =
            std::fs::File::open(&blob).map_err(|e| format!("open '{}': {e}", a.name))?;
        let name = crate::zip_stream::unique_member_name(
            &crate::zip_stream::sanitize_member_name(&a.name),
            &mut used,
        );
        zip.add(&name, meta.len(), &mut source)
            .map_err(|e| format!("archive '{}': {e}", a.name))?;
    }
    zip.finish().map_err(|e| format!("finish archive: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _tmp: tempfile::TempDir,
        store: PathBuf,
        root: PathBuf,
        ids: Vec<String>,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("artifacts");
        let mut ids = Vec::new();
        // Two files share a name to exercise the zip's de-duplication.
        for (dir, name, body) in [
            ("a", "report.html", &b"<h1>hi</h1>"[..]),
            ("b", "data.csv", b"x,y\n1,2\n"),
            ("c", "report.html", b"<h1>other</h1>"),
        ] {
            let ws = tmp.path().join("ws").join(dir);
            std::fs::create_dir_all(&ws).unwrap();
            let src = ws.join(name);
            std::fs::write(&src, body).unwrap();
            let a = crate::artifacts::add_in(&root, &src, None, None, &ws, None).unwrap();
            ids.push(a.id);
        }
        Fixture {
            store: tmp.path().join(STORE_FILE),
            root,
            ids,
            _tmp: tmp,
        }
    }

    fn one(f: &Fixture) -> Vec<String> {
        vec![f.ids[0].clone()]
    }

    fn mk(f: &Fixture, ids: &[String], expiry: ShareExpiry, now: u64) -> ShareLink {
        create_in(&f.store, &f.root, ids, None, expiry, ShareCreator::ui(), now, None).unwrap()
    }

    #[test]
    fn token_is_43_chars_of_base64url_and_unique() {
        let a = new_token();
        let b = new_token();
        assert!(valid_token(&a), "{a}");
        assert_ne!(a, b);
    }

    #[test]
    fn create_then_resolve_serves_the_artifact() {
        let f = fixture();
        let link = mk(&f, &one(&f), ShareExpiry::Never, 5);
        assert_eq!(link.path, format!("/share/{}", link.token));
        assert_eq!(link.expires_ms, None);
        assert_eq!(link.url, None);
        assert_eq!(link.artifact_id, f.ids[0]);
        let p = resolve_in(&f.store, &f.root, &link.token, u64::MAX).unwrap();
        assert!(p.is_single());
        assert_eq!(p.items[0].id, f.ids[0]);
    }

    #[test]
    fn package_keeps_order_dedupes_and_defaults_its_title() {
        let f = fixture();
        let ids = vec![f.ids[2].clone(), f.ids[0].clone(), f.ids[2].clone(), f.ids[1].clone()];
        let link = mk(&f, &ids, ShareExpiry::SevenDays, 0);
        assert_eq!(link.artifact_ids, vec![f.ids[2].clone(), f.ids[0].clone(), f.ids[1].clone()]);
        assert_eq!(link.items.len(), 3);
        assert_eq!(link.title, "report.html +2");
        let p = resolve_in(&f.store, &f.root, &link.token, 1).unwrap();
        assert!(!p.is_single());
        assert!(p.item(&f.ids[1]).is_some());
        assert!(p.item("20990101-000000").is_none());
    }

    #[test]
    fn explicit_title_wins_and_creator_is_recorded() {
        let f = fixture();
        let link = create_in(
            &f.store,
            &f.root,
            &f.ids,
            Some("  Q3 交付包  "),
            ShareExpiry::OneDay,
            ShareCreator::agent(Some("sess-1")),
            0,
            None,
        )
        .unwrap();
        assert_eq!(link.title, "Q3 交付包");
        let listed = list_in(&f.store, Some(&f.root), None, 1, None);
        assert_eq!(listed[0].creator.kind, CreatorKind::Agent);
        assert_eq!(listed[0].creator.session_id.as_deref(), Some("sess-1"));
    }

    #[test]
    fn base_url_yields_full_url() {
        let f = fixture();
        let link = create_in(
            &f.store,
            &f.root,
            &one(&f),
            None,
            ShareExpiry::OneDay,
            ShareCreator::ui(),
            0,
            Some("https://fleet.example"),
        )
        .unwrap();
        assert_eq!(
            link.url.as_deref(),
            Some(format!("https://fleet.example/share/{}", link.token).as_str())
        );
        assert!(describe_for_agent(&link).contains("https://fleet.example/share/"));
    }

    #[test]
    fn agent_description_hints_when_no_base_url() {
        let f = fixture();
        let link = mk(&f, &f.ids, ShareExpiry::Never, 0);
        let text = describe_for_agent(&link);
        assert!(text.contains(&link.path));
        assert!(text.contains("FLEET_PUBLIC_BASE_URL"));
        assert!(text.contains("3 files"));
    }

    #[test]
    fn expiry_choices_map_to_days() {
        assert_eq!(ShareExpiry::OneDay.expires_ms(10), Some(10 + DAY_MS));
        assert_eq!(ShareExpiry::SevenDays.expires_ms(0), Some(7 * DAY_MS));
        assert_eq!(ShareExpiry::ThirtyDays.expires_ms(0), Some(30 * DAY_MS));
        assert_eq!(ShareExpiry::Never.expires_ms(0), None);
        assert_eq!(ShareExpiry::parse("7d").unwrap(), ShareExpiry::SevenDays);
        assert!(ShareExpiry::parse("2d").is_err());
        assert!(ShareExpiry::parse("").is_err());
    }

    #[test]
    fn create_request_without_expiry_is_rejected() {
        let err = serde_json::from_str::<CreateShareReq>(r#"{"artifactIds":["x"]}"#);
        assert!(err.is_err(), "a missing expiry must not default to anything");
        let err = serde_json::from_str::<CreateShareReq>(r#"{"artifactId":"x","expiry":"2d"}"#);
        assert!(err.is_err(), "only the offered choices are accepted");
        let ok: CreateShareReq =
            serde_json::from_str(r#"{"artifactId":"x","expiry":"never"}"#).unwrap();
        assert_eq!(ok.expiry, ShareExpiry::Never);
        assert_eq!(ok.ids(), vec!["x".to_string()], "legacy single-id body still works");
        let ok: CreateShareReq =
            serde_json::from_str(r#"{"artifactIds":["a","b"],"title":"t","expiry":"1d"}"#).unwrap();
        assert_eq!(ok.ids(), vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn create_refuses_empty_and_unknown_ids() {
        let f = fixture();
        let err = create_in(
            &f.store,
            &f.root,
            &[f.ids[0].clone(), "20990101-000000".into()],
            None,
            ShareExpiry::Never,
            ShareCreator::ui(),
            0,
            None,
        )
        .unwrap_err();
        assert!(err.contains("20990101-000000"), "{err}");
        assert!(create_in(&f.store, &f.root, &[], None, ShareExpiry::Never, ShareCreator::ui(), 0, None).is_err());
        assert!(!f.store.exists());
    }

    /// Records from the single-artifact version carry `artifactId` and no
    /// title or creator; they must keep serving and listing.
    #[test]
    fn legacy_single_id_record_still_resolves() {
        let f = fixture();
        let token = new_token();
        std::fs::write(
            &f.store,
            format!(
                r#"[{{"token":"{token}","artifactId":"{}","createdMs":1,"expiresMs":null,"revoked":false}}]"#,
                f.ids[1]
            ),
        )
        .unwrap();
        let p = resolve_in(&f.store, &f.root, &token, 2).unwrap();
        assert!(p.is_single());
        assert_eq!(p.items[0].id, f.ids[1]);
        let listed = list_in(&f.store, Some(&f.root), Some(&f.ids[1]), 2, None);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].title, "data.csv");
        assert_eq!(listed[0].creator.kind, CreatorKind::Ui);
        // A later write re-saves it in the new shape, still resolvable.
        mk(&f, &one(&f), ShareExpiry::Never, 3);
        let raw = std::fs::read_to_string(&f.store).unwrap();
        assert!(!raw.contains("\"artifactId\""), "{raw}");
        assert!(resolve_in(&f.store, &f.root, &token, 4).is_ok());
    }

    #[test]
    fn expired_link_no_longer_resolves_or_lists() {
        let f = fixture();
        let link = mk(&f, &one(&f), ShareExpiry::OneDay, 0);
        assert!(resolve_in(&f.store, &f.root, &link.token, DAY_MS - 1).is_ok());
        assert!(resolve_in(&f.store, &f.root, &link.token, DAY_MS).is_err());
        assert!(list_in(&f.store, None, None, DAY_MS, None).is_empty());
    }

    #[test]
    fn revoked_link_no_longer_resolves_or_lists() {
        let f = fixture();
        let link = mk(&f, &one(&f), ShareExpiry::Never, 0);
        revoke_in(&f.store, &link.token).unwrap();
        assert!(resolve_in(&f.store, &f.root, &link.token, 1).is_err());
        assert!(list_in(&f.store, None, Some(&f.ids[0]), 1, None).is_empty());
        // Idempotent; an unknown token is an error.
        revoke_in(&f.store, &link.token).unwrap();
        assert!(revoke_in(&f.store, "nope").is_err());
    }

    #[test]
    fn deleted_items_are_skipped_and_all_gone_is_an_error() {
        let f = fixture();
        let link = mk(&f, &f.ids, ShareExpiry::Never, 0);
        crate::artifacts::delete_in(&f.root, &f.ids[0]).unwrap();
        let p = resolve_in(&f.store, &f.root, &link.token, 1).unwrap();
        assert_eq!(p.items.len(), 2);
        assert!(!p.is_single(), "a package stays a package when items go");
        let listed = list_in(&f.store, Some(&f.root), None, 1, None);
        assert!(listed[0].items[0].missing);
        crate::artifacts::delete_in(&f.root, &f.ids[1]).unwrap();
        crate::artifacts::delete_in(&f.root, &f.ids[2]).unwrap();
        assert!(resolve_in(&f.store, &f.root, &link.token, 1).is_err());
    }

    #[test]
    fn unknown_and_malformed_tokens_fail() {
        let f = fixture();
        assert!(resolve_in(&f.store, &f.root, "", 0).is_err());
        assert!(resolve_in(&f.store, &f.root, "../../etc/passwd", 0).is_err());
        assert!(resolve_in(&f.store, &f.root, &new_token(), 0).is_err());
    }

    #[test]
    fn list_filters_by_member_and_sorts_newest_first() {
        let f = fixture();
        let a = mk(&f, &one(&f), ShareExpiry::Never, 1);
        let b = mk(&f, &f.ids, ShareExpiry::Never, 2);
        let all = list_in(&f.store, None, Some(&f.ids[0]), 3, None);
        assert_eq!(
            all.iter().map(|l| l.token.as_str()).collect::<Vec<_>>(),
            vec![b.token.as_str(), a.token.as_str()]
        );
        assert_eq!(list_in(&f.store, None, Some(&f.ids[2]), 3, None).len(), 1);
        assert!(list_in(&f.store, None, Some("other"), 3, None).is_empty());
    }

    #[test]
    fn index_page_escapes_user_strings_and_has_no_script() {
        let f = fixture();
        let link = create_in(
            &f.store,
            &f.root,
            &f.ids,
            Some("<script>alert(1)</script> & \"q\""),
            ShareExpiry::Never,
            ShareCreator::ui(),
            0,
            None,
        )
        .unwrap();
        let p = resolve_in(&f.store, &f.root, &link.token, 1).unwrap();
        let html = render_index_html(&p, true);
        assert!(!html.to_ascii_lowercase().contains("<script"), "{html}");
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt; &amp; &quot;q&quot;"));
        for id in &f.ids {
            assert!(html.contains(&format!("{}/f/{id}", link.token)));
        }
        assert!(html.contains(&format!("{}/zip", link.token)));
        assert!(html.contains("全部下载"));
        assert!(render_index_html(&p, false).contains("Download all"));
    }

    #[test]
    fn zip_filename_keeps_the_whole_title() {
        let pkg = |title: &str| SharePackage {
            token: String::new(),
            title: title.to_string(),
            declared_len: 2,
            items: Vec::new(),
        };
        assert_eq!(zip_filename(&pkg("<b>Q3</b> 交付包")), "_b_Q3__b_ 交付包.zip");
        assert_eq!(zip_filename(&pkg("Q3/Q4 report")), "Q3_Q4 report.zip");
        assert_eq!(zip_filename(&pkg("..")), "shared.zip");
        assert_eq!(zip_filename(&pkg("///")), "shared.zip");
    }

    #[test]
    fn package_zip_holds_every_item_with_unique_names() {
        let f = fixture();
        let link = mk(&f, &f.ids, ShareExpiry::Never, 0);
        let p = resolve_in(&f.store, &f.root, &link.token, 1).unwrap();
        let mut buf = Vec::new();
        write_package_zip(&f.root, &p, &mut buf).unwrap();
        // Central directory names, read back without a zip crate: each CD
        // record is `PK\x01\x02`, name length at +28, name at +46.
        let mut names = Vec::new();
        let mut i = 0;
        while i + 46 <= buf.len() {
            if buf[i..i + 4] == [0x50, 0x4b, 0x01, 0x02] {
                let n = u16::from_le_bytes([buf[i + 28], buf[i + 29]]) as usize;
                names.push(String::from_utf8(buf[i + 46..i + 46 + n].to_vec()).unwrap());
                i += 46 + n;
            } else {
                i += 1;
            }
        }
        assert_eq!(names.len(), 3, "{names:?}");
        assert!(names.contains(&"report.html".to_string()));
        assert!(names.contains(&"data.csv".to_string()));
        assert_eq!(names.iter().collect::<std::collections::HashSet<_>>().len(), 3);
    }
}
