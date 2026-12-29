//! Conversation summaries kept across processes
//! (`~/.fleet/agy-conv-summaries.json`).
//!
//! A summary costs a read of the whole conversation database — bodies, base64
//! images and all — so a process that started cold read every one of them
//! before it could list a single agy session: 2 GB on 2026-12-29, for the
//! desktop at launch and for each short-lived `fleet` command that scans.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{ConvSummary, DbFingerprint};

/// Bump when the same database decodes to a different summary. Releases are
/// covered by the crate version next to it.
const FORMAT: u32 = 1;

/// Save once this much database has been decoded since the last save…
const SAVE_AFTER_BYTES: u64 = 64 * 1024 * 1024;
/// …or once anything has, this long after the last save.
const SAVE_EVERY: Duration = Duration::from_secs(600);
/// Databases untouched for longer are not saved: the scan lists 7 days.
const KEEP: Duration = Duration::from_secs(8 * 24 * 3600);

pub(super) struct Entry {
    pub fp: DbFingerprint,
    pub summary: Arc<ConvSummary>,
    /// False for a failed decode, which must be tried again next time.
    pub persist: bool,
}

/// `S` is the summary itself when read and a borrow of it when written.
#[derive(Serialize, Deserialize)]
struct DiskEntry<S> {
    fp: DbFingerprint,
    summary: S,
}

#[derive(Serialize, Deserialize)]
struct DiskFile<S> {
    format: u32,
    build: String,
    conversations: HashMap<PathBuf, DiskEntry<S>>,
}

pub(super) struct Store {
    entries: HashMap<PathBuf, Entry>,
    /// Databases decoded since the last save, with their sizes. By database,
    /// so one long conversation re-read all day counts once.
    unsaved: HashMap<PathBuf, u64>,
    last_save: Instant,
}

impl Store {
    pub fn load(path: Option<&Path>) -> Self {
        let entries = path
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<DiskFile<ConvSummary>>(&b).ok())
            .filter(|f| f.format == FORMAT && f.build == env!("CARGO_PKG_VERSION"))
            .map(|f| f.conversations)
            .unwrap_or_default()
            .into_iter()
            .map(|(db, e)| (db, Entry { fp: e.fp, summary: Arc::new(e.summary), persist: true }))
            .collect();
        Self { entries, unsaved: HashMap::new(), last_save: Instant::now() }
    }

    pub fn get(&self, db: &Path, fp: DbFingerprint) -> Option<Arc<ConvSummary>> {
        self.entries.get(db).filter(|e| e.fp == fp).map(|e| e.summary.clone())
    }

    pub fn put(&mut self, db: &Path, entry: Entry) {
        if entry.persist {
            self.unsaved.insert(db.to_path_buf(), entry.fp[0].0 + entry.fp[1].0);
        }
        self.entries.insert(db.to_path_buf(), entry);
    }

    /// The bytes to write, when a save is due (or `force`d and anything
    /// changed). Counts as saved from here on.
    pub fn take_due(&mut self, force: bool, now: Instant, now_ms: u64) -> Option<Vec<u8>> {
        let due = force
            || self.unsaved.values().sum::<u64>() >= SAVE_AFTER_BYTES
            || now.saturating_duration_since(self.last_save) >= SAVE_EVERY;
        if self.unsaved.is_empty() || !due {
            return None;
        }
        self.unsaved.clear();
        self.last_save = now;
        let oldest = now_ms.saturating_sub(KEEP.as_millis() as u64);
        let conversations = self
            .entries
            .iter()
            .filter(|(_, e)| e.persist && e.fp[0].1.max(e.fp[1].1) >= oldest)
            .map(|(db, e)| (db.clone(), DiskEntry { fp: e.fp, summary: &*e.summary }))
            .collect();
        serde_json::to_vec(&DiskFile {
            format: FORMAT,
            build: env!("CARGO_PKG_VERSION").to_string(),
            conversations,
        })
        .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(len: u64, mtime: u64, persist: bool) -> Entry {
        let mut summary = ConvSummary { last_preview: Some("hi".into()), ..Default::default() };
        summary.generations.rows.push(crate::agy_conv::Generation {
            key: "k".into(),
            input_tokens: 7,
            ..Default::default()
        });
        Entry { fp: [(len, mtime), (0, 0)], summary: Arc::new(summary), persist }
    }

    #[test]
    fn saved_summaries_come_back_for_the_same_fingerprint_only() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("s.json");
        let day = 24 * 3600 * 1000;
        let now_ms = 100 * day;
        let mut s = Store::load(None);
        s.put(Path::new("/a.db"), entry(10, now_ms, true));
        s.put(Path::new("/failed.db"), entry(10, now_ms, false));
        s.put(Path::new("/old.db"), entry(10, now_ms - 9 * day, true));
        std::fs::write(&file, s.take_due(true, Instant::now(), now_ms).unwrap()).unwrap();

        let back = Store::load(Some(&file));
        let got = back.get(Path::new("/a.db"), [(10, now_ms), (0, 0)]).unwrap();
        assert_eq!(got.last_preview.as_deref(), Some("hi"));
        assert_eq!(got.generations.rows[0].input_tokens, 7);
        assert!(back.get(Path::new("/a.db"), [(11, now_ms), (0, 0)]).is_none());
        assert_eq!(back.entries.len(), 1, "failed decodes and aged-out databases stay out");

        let other = std::fs::read_to_string(&file).unwrap().replace("\"format\":1", "\"format\":0");
        std::fs::write(&file, other).unwrap();
        assert!(Store::load(Some(&file)).entries.is_empty());
    }

    #[test]
    fn a_save_waits_for_enough_decoding_or_ten_minutes() {
        let mut s = Store::load(None);
        let t0 = Instant::now();
        assert!(s.take_due(true, t0, 0).is_none(), "nothing decoded, nothing to write");
        for _ in 0..10 {
            s.put(Path::new("/a.db"), entry(SAVE_AFTER_BYTES / 2, 1, true));
        }
        assert!(s.take_due(false, t0, 0).is_none(), "one database counts once");
        assert!(s.take_due(false, t0 + SAVE_EVERY, 0).is_some());
        s.put(Path::new("/a.db"), entry(SAVE_AFTER_BYTES, 1, true));
        assert!(s.take_due(false, t0 + SAVE_EVERY, 0).is_some());
    }
}
