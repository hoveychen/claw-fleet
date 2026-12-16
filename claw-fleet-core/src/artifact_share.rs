//! Read-only public share links for single artifacts.
//!
//! A share link is a capability: `GET /share/<token>` serves one artifact's
//! bytes to whoever holds the URL, with no login. The token is 32 bytes from
//! the OS RNG, base64url without padding, so the URL itself is the secret —
//! which is why `routes::is_tokenless` admits `/share/` without a bearer token.
//!
//! The record set lives in `~/.fleet/artifact-shares.json` (honouring
//! `FLEET_HOME` through [`crate::session::get_fleet_dir`]), next to the artifact
//! store it points into. A record names an artifact by id, never by path, so a
//! share always serves the artifact's *current* version and dies with it:
//! [`resolve`] fails once the artifact is deleted.
//!
//! Expiry is a required choice at creation time. [`ShareExpiry`] has no
//! `Default`, and the create request's `expiry` field is not `#[serde(default)]`,
//! so a request that omits it fails to deserialize instead of silently getting
//! some lifetime the creator never picked. "Never" is one of the choices, not a
//! fallback.
//!
//! Revocation flips `revoked` rather than deleting the record, so a revoked
//! token can never be resurrected by a later write that raced the revoke.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

const STORE_FILE: &str = "artifact-shares.json";
const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// Serializes read-modify-write cycles within this process. Cross-process
/// writers (desktop + a headless `fleet serve`) are rare for this file and the
/// write itself is atomic, so the worst case is a lost concurrent create.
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
}

/// What is persisted per link.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
struct ShareRecord {
    token: String,
    artifact_id: String,
    created_ms: u64,
    /// `None` = never expires (an explicit choice, see module docs).
    expires_ms: Option<u64>,
    #[serde(default)]
    revoked: bool,
}

/// One share link as answered to clients.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ShareLink {
    pub token: String,
    pub artifact_id: String,
    pub created_ms: u64,
    pub expires_ms: Option<u64>,
    pub revoked: bool,
    /// Server-relative path, always `/share/<token>`.
    pub path: String,
    /// Absolute URL when the host knows its public origin
    /// (`FLEET_PUBLIC_BASE_URL`); `None` otherwise. The browser build fills
    /// the gap from `location.origin`; the phone cannot (the relay is not the
    /// server's origin), so it shows `path` with a hint instead.
    pub url: Option<String>,
}

/// Body of the create request, shared by the HTTP route and the relay arm.
/// `expiry` is required — see module docs.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CreateShareReq {
    pub artifact_id: String,
    pub expiry: ShareExpiry,
}

impl ShareRecord {
    fn is_active(&self, now_ms: u64) -> bool {
        !self.revoked && self.expires_ms.map_or(true, |e| now_ms < e)
    }

    fn to_link(&self, base_url: Option<&str>) -> ShareLink {
        let path = format!("{}{}", crate::routes::SHARE_PREFIX, self.token);
        ShareLink {
            token: self.token.clone(),
            artifact_id: self.artifact_id.clone(),
            created_ms: self.created_ms,
            expires_ms: self.expires_ms,
            revoked: self.revoked,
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
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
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

pub fn create(artifact_id: &str, expiry: ShareExpiry) -> Result<ShareLink, String> {
    create_in(
        &store_path_or_err()?,
        &artifacts_root_or_err()?,
        artifact_id,
        expiry,
        now_ms(),
        crate::acp::attachments::public_base_url().as_deref(),
    )
}

/// Active links (not revoked, not expired), newest first; all artifacts when
/// `artifact_id` is `None`.
pub fn list(artifact_id: Option<&str>) -> Result<Vec<ShareLink>, String> {
    Ok(list_in(
        &store_path_or_err()?,
        artifact_id,
        now_ms(),
        crate::acp::attachments::public_base_url().as_deref(),
    ))
}

pub fn revoke(token: &str) -> Result<(), String> {
    revoke_in(&store_path_or_err()?, token)
}

/// The artifact a token currently grants, or `Err` for an unknown, revoked or
/// expired token or a deleted artifact. Callers answer every `Err` the same
/// way (a bare 404) so the reason never leaks.
pub fn resolve(token: &str) -> Result<crate::artifacts::Artifact, String> {
    resolve_in(
        &store_path_or_err()?,
        &artifacts_root_or_err()?,
        token,
        now_ms(),
    )
}

// ── Root-parameterised core (tests drive these) ──────────────────────────────

pub(crate) fn create_in(
    store: &Path,
    artifacts_root: &Path,
    artifact_id: &str,
    expiry: ShareExpiry,
    now_ms: u64,
    base_url: Option<&str>,
) -> Result<ShareLink, String> {
    // Refuse a link to nothing: an id that does not resolve now never will.
    crate::artifacts::get_in(artifacts_root, artifact_id)?;
    let record = ShareRecord {
        token: new_token(),
        artifact_id: artifact_id.to_string(),
        created_ms: now_ms,
        expires_ms: expiry.expires_ms(now_ms),
        revoked: false,
    };
    let _g = STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut records = load(store);
    records.push(record.clone());
    save(store, &records)?;
    Ok(record.to_link(base_url))
}

pub(crate) fn list_in(
    store: &Path,
    artifact_id: Option<&str>,
    now_ms: u64,
    base_url: Option<&str>,
) -> Vec<ShareLink> {
    let mut out: Vec<ShareLink> = load(store)
        .iter()
        .filter(|r| r.is_active(now_ms))
        .filter(|r| artifact_id.map_or(true, |id| r.artifact_id == id))
        .map(|r| r.to_link(base_url))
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
) -> Result<crate::artifacts::Artifact, String> {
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
    crate::artifacts::get_in(artifacts_root, &rec.artifact_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _tmp: tempfile::TempDir,
        store: PathBuf,
        root: PathBuf,
        artifact_id: String,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("artifacts");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let src = ws.join("report.html");
        std::fs::write(&src, b"<h1>hi</h1>").unwrap();
        let a = crate::artifacts::add_in(&root, &src, None, None, &ws, None).unwrap();
        Fixture {
            store: tmp.path().join(STORE_FILE),
            root,
            artifact_id: a.id,
            _tmp: tmp,
        }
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
        let link = create_in(&f.store, &f.root, &f.artifact_id, ShareExpiry::Never, 5, None).unwrap();
        assert_eq!(link.path, format!("/share/{}", link.token));
        assert_eq!(link.expires_ms, None);
        assert_eq!(link.url, None);
        let a = resolve_in(&f.store, &f.root, &link.token, u64::MAX).unwrap();
        assert_eq!(a.id, f.artifact_id);
    }

    #[test]
    fn base_url_yields_full_url() {
        let f = fixture();
        let link = create_in(
            &f.store,
            &f.root,
            &f.artifact_id,
            ShareExpiry::OneDay,
            0,
            Some("https://fleet.example"),
        )
        .unwrap();
        assert_eq!(
            link.url.as_deref(),
            Some(format!("https://fleet.example/share/{}", link.token).as_str())
        );
    }

    #[test]
    fn expiry_choices_map_to_days() {
        assert_eq!(ShareExpiry::OneDay.expires_ms(10), Some(10 + DAY_MS));
        assert_eq!(ShareExpiry::SevenDays.expires_ms(0), Some(7 * DAY_MS));
        assert_eq!(ShareExpiry::ThirtyDays.expires_ms(0), Some(30 * DAY_MS));
        assert_eq!(ShareExpiry::Never.expires_ms(0), None);
    }

    #[test]
    fn create_request_without_expiry_is_rejected() {
        let err = serde_json::from_str::<CreateShareReq>(r#"{"artifactId":"x"}"#);
        assert!(err.is_err(), "a missing expiry must not default to anything");
        let err = serde_json::from_str::<CreateShareReq>(r#"{"artifactId":"x","expiry":"2d"}"#);
        assert!(err.is_err(), "only the offered choices are accepted");
        let ok: CreateShareReq =
            serde_json::from_str(r#"{"artifactId":"x","expiry":"never"}"#).unwrap();
        assert_eq!(ok.expiry, ShareExpiry::Never);
    }

    #[test]
    fn create_refuses_unknown_artifact() {
        let f = fixture();
        assert!(create_in(&f.store, &f.root, "20990101-000000", ShareExpiry::Never, 0, None).is_err());
        assert!(!f.store.exists());
    }

    #[test]
    fn expired_link_no_longer_resolves_or_lists() {
        let f = fixture();
        let link =
            create_in(&f.store, &f.root, &f.artifact_id, ShareExpiry::OneDay, 0, None).unwrap();
        assert!(resolve_in(&f.store, &f.root, &link.token, DAY_MS - 1).is_ok());
        assert!(resolve_in(&f.store, &f.root, &link.token, DAY_MS).is_err());
        assert!(list_in(&f.store, None, DAY_MS, None).is_empty());
    }

    #[test]
    fn revoked_link_no_longer_resolves_or_lists() {
        let f = fixture();
        let link = create_in(&f.store, &f.root, &f.artifact_id, ShareExpiry::Never, 0, None).unwrap();
        revoke_in(&f.store, &link.token).unwrap();
        assert!(resolve_in(&f.store, &f.root, &link.token, 1).is_err());
        assert!(list_in(&f.store, Some(&f.artifact_id), 1, None).is_empty());
        // Idempotent; an unknown token is an error.
        revoke_in(&f.store, &link.token).unwrap();
        assert!(revoke_in(&f.store, "nope").is_err());
    }

    #[test]
    fn deleted_artifact_no_longer_resolves() {
        let f = fixture();
        let link = create_in(&f.store, &f.root, &f.artifact_id, ShareExpiry::Never, 0, None).unwrap();
        crate::artifacts::delete_in(&f.root, &f.artifact_id).unwrap();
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
    fn list_filters_by_artifact_and_sorts_newest_first() {
        let f = fixture();
        let a = create_in(&f.store, &f.root, &f.artifact_id, ShareExpiry::Never, 1, None).unwrap();
        let b = create_in(&f.store, &f.root, &f.artifact_id, ShareExpiry::Never, 2, None).unwrap();
        let all = list_in(&f.store, Some(&f.artifact_id), 3, None);
        assert_eq!(
            all.iter().map(|l| l.token.as_str()).collect::<Vec<_>>(),
            vec![b.token.as_str(), a.token.as_str()]
        );
        assert!(list_in(&f.store, Some("other"), 3, None).is_empty());
    }
}
