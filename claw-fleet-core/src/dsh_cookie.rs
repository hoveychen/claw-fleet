//! The `dsh web` session cookie, shared by every Fleet process on the machine.
//!
//! dsh appends a device record to `~/.dsh/.credentials.yaml` for each launch
//! token exchange that arrives without a valid cookie, and re-parses and
//! rewrites the whole file while doing so. Records live 30 days. Fleet builds a
//! `DshClient` per call and starts a short-lived process every few seconds, so
//! exchanging per client grew that file to 10,930 records (2.2 MB) on one
//! machine by 2026-12-25. An in-process cache would not have helped: the cookie
//! has to outlive the process that obtained it.
//!
//! Measured against dsh 0.3.0-rc.4: a call with a cookie adds no record; an
//! exchange that presents a valid cookie renews that record instead of adding
//! one; and a cookie stays valid across a `dsh web` restart on the same port,
//! although the launch token does not.
//!
//! The store is a secret (it opens dsh's `/api`), hence `0600` from creation
//! and no `Debug` on anything that holds a cookie.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::atomic_json::JsonLoad;

const STORE_FILE: &str = "dsh-cookies.json";

/// Renew after a day: far inside dsh's 30-day lifetime, and a renewal costs one
/// rewrite of dsh's credentials file, so not on every process start either.
const RENEW_AFTER_MS: u64 = 24 * 60 * 60 * 1000;

/// dsh's own cookie lifetime. Older entries are worthless and get dropped.
const LIFETIME_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// How long to wait for another process that is logging in. A healthy exchange
/// takes milliseconds, a wedged dsh takes the client's 30s timeout; queueing
/// behind the latter would add up over every waiting process.
const LOCK_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    /// `name=value`, as replayed in the `Cookie` header.
    cookie: String,
    /// Hash of the launch token it was obtained with. A different token means a
    /// different `dsh web` process, whose acceptance is not taken for granted.
    token_hash: String,
    obtained_at_ms: u64,
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    /// Keyed by port: dsh binds a cookie to the authority that asked for it.
    #[serde(default)]
    ports: BTreeMap<u16, Entry>,
}

fn store_path() -> Option<PathBuf> {
    crate::session::get_fleet_dir().map(|d| d.join(STORE_FILE))
}

fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

fn token_hash(token: &str) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn load(path: &Path) -> Store {
    match crate::atomic_json::load_preserving(path) {
        JsonLoad::Loaded(store) => store,
        JsonLoad::Missing | JsonLoad::Unreadable | JsonLoad::Corrupt => Store::default(),
    }
}

/// The cookie to use for `port` right now, if the stored one needs no exchange.
fn usable(store: &Store, port: u16, hash: &str, rejected: Option<&str>, now: u64) -> Option<String> {
    let entry = store.ports.get(&port)?;
    // `checked_sub`: an entry from the future (clock set back) is not fresh.
    let fresh = now
        .checked_sub(entry.obtained_at_ms)
        .is_some_and(|age| age < RENEW_AFTER_MS);
    (fresh && entry.token_hash == hash && rejected != Some(entry.cookie.as_str()))
        .then(|| entry.cookie.clone())
}

/// Hold the store's lock for up to [`LOCK_WAIT`]. `None` means carry on
/// unlocked: a duplicate login is better than no login.
fn lock(path: &Path) -> Option<std::fs::File> {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("json.lock"))
        .ok()?;
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(file),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    }
}

/// The session cookie for the `dsh web` on `port`, calling `exchange` only when
/// no process on this machine holds a usable one.
///
/// `rejected` names a cookie the server has just answered 401 to, so it is not
/// handed straight back. `exchange` receives the previous cookie for this port,
/// even a rejected or outdated one: presenting it is what lets dsh renew the
/// record it already has, and an invalid one costs nothing extra.
pub(crate) fn obtain<E>(
    port: u16,
    launch_token: &str,
    rejected: Option<&str>,
    exchange: impl FnOnce(Option<&str>) -> Result<String, E>,
) -> Result<String, E> {
    let Some(path) = store_path() else {
        return exchange(rejected);
    };
    let hash = token_hash(launch_token);
    if let Some(cookie) = usable(&load(&path), port, &hash, rejected, now_ms()) {
        return Ok(cookie);
    }

    // Dropping the file releases the lock.
    let _lock = lock(&path);
    let store = load(&path);
    // Another process may have logged in while this one waited.
    if let Some(cookie) = usable(&store, port, &hash, rejected, now_ms()) {
        return Ok(cookie);
    }
    let previous = store.ports.get(&port).map(|e| e.cookie.as_str());
    let cookie = exchange(previous.or(rejected))?;

    // Re-read: without the lock, another port's entry may have landed meanwhile.
    let mut store = load(&path);
    let now = now_ms();
    store
        .ports
        .retain(|_, e| now.saturating_sub(e.obtained_at_ms) < LIFETIME_MS);
    store.ports.insert(
        port,
        Entry {
            cookie: cookie.clone(),
            token_hash: hash,
            obtained_at_ms: now,
        },
    );
    match serde_json::to_vec(&store) {
        Ok(bytes) => {
            if let Err(e) = crate::atomic_json::write_atomic_private(&path, &bytes) {
                crate::log_debug(&format!("dsh cookie store: write: {e}"));
            }
        }
        Err(e) => crate::log_debug(&format!("dsh cookie store: serialize: {e}")),
    }
    Ok(cookie)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(obtained_at_ms: u64) -> Store {
        let mut store = Store::default();
        store.ports.insert(
            4000,
            Entry {
                cookie: "a=1".into(),
                token_hash: "h".into(),
                obtained_at_ms,
            },
        );
        store
    }

    #[test]
    fn only_a_fresh_entry_for_the_same_server_is_usable() {
        let store = entry(1_000);
        assert_eq!(usable(&store, 4000, "h", None, 2_000).as_deref(), Some("a=1"));
        assert_eq!(usable(&store, 4001, "h", None, 2_000), None, "other port");
        assert_eq!(usable(&store, 4000, "x", None, 2_000), None, "other token");
        assert_eq!(usable(&store, 4000, "h", Some("a=1"), 2_000), None, "rejected");
        assert_eq!(usable(&store, 4000, "h", None, 1_000 + RENEW_AFTER_MS), None, "old");
        assert_eq!(usable(&store, 4000, "h", None, 500), None, "from the future");
    }

    #[test]
    fn a_failed_exchange_keeps_the_previous_cookie() {
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::paths::fleet_home_guard(home.path());
        let ok = |c: &'static str| move |_: Option<&str>| Ok::<_, String>(c.to_string());
        obtain(4000, "t1", None, ok("a=1")).unwrap();
        obtain(4000, "t2", None, |prev| {
            assert_eq!(prev, Some("a=1"));
            Err::<String, _>("down".to_string())
        })
        .unwrap_err();
        assert_eq!(
            obtain(4000, "t1", None, |_| Err("must not exchange".to_string())),
            Ok("a=1".into())
        );
    }
}
