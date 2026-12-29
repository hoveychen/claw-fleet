//! Process-wide cache of agy run records (`~/.fleet/agy-runs/<run>.{json,out,err}`).
//!
//! `parked::session_pid` falls through to agy for every session the Claude and
//! Codex lookups do not find alive, and the desktop polls it per session (the
//! subtask-recovery panel, the session probe). Each call used to read and
//! fold every record's stream-json — 378 files / 13 MB on the machine profiled
//! 2026-12-07, ~23% of the desktop's busy samples.
//!
//! Each record is kept parsed together with the `(mtime, len)` stamps of its
//! three files and re-read only when a stamp changes. Which records get
//! stamped on a call:
//!
//! - every record, when the directory itself changed (a run was created,
//!   removed, or its meta rewritten — writers write-then-rename), when the
//!   directory's mtime is too recent to trust, or when the last full pass is
//!   older than [`FULL_EVERY`] — in that last case minus the ended records
//!   whose files are all long quiet, which wait [`QUIET_EVERY`];
//! - otherwise only the records whose turn has not ended. Those are the only
//!   ones liveness depends on (an ended run never becomes live again; a new
//!   turn is a new file), and they are the only ones whose `.out`/`.err` still
//!   grow.
//!
//! Liveness itself is never cached: callers still probe each candidate pid.
//! A file whose mtime falls within [`RACY_WINDOW`] of now is re-read even with
//! a matching stamp, so a rewrite inside one filesystem timestamp tick (coarse
//! on Linux) is never missed — git's racy-clean rule.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{last_non_empty_line, parse_run_output, RunMeta, RunRecord};

/// Upper bound on how stale an ended record's derived fields (error text,
/// stderr tail) can get when its files change without the directory changing.
const FULL_EVERY: Duration = Duration::from_secs(5);

/// An ended record whose files have not moved for this long is re-stamped only
/// this often while the directory itself stands still. Nothing writes to it any
/// more, and stamping all of them every 5s was ~4k `stat`s a scan
/// (2026-12-29). Spread over 0.5–1.5 of it per record.
const QUIET_EVERY: Duration = Duration::from_secs(600);

/// Files modified this recently are re-read regardless of their stamp.
const RACY_WINDOW: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Stamp {
    mtime: Option<SystemTime>,
    len: u64,
}

fn stamp_of(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    Some(Stamp {
        mtime: m.modified().ok(),
        len: m.len(),
    })
}

fn is_racy(stamp: Option<Stamp>, now: SystemTime) -> bool {
    match stamp {
        Some(Stamp {
            mtime: Some(t), ..
        }) => now.duration_since(t).map_or(true, |age| age < RACY_WINDOW),
        // Missing file: nothing to re-read. Unknown mtime: trust nothing.
        Some(Stamp { mtime: None, .. }) => true,
        None => false,
    }
}

fn mtime_ms(stamp: Option<Stamp>) -> Option<u64> {
    let t = stamp?.mtime?;
    Some(t.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64)
}

struct Entry {
    json: Option<Stamp>,
    out: Option<Stamp>,
    err: Option<Stamp>,
    /// `None` when the meta did not parse — cached too, so a malformed record
    /// is not re-read every call.
    record: Option<RunRecord>,
    checked: Instant,
}

impl Entry {
    fn load(json_path: &Path, json: Option<Stamp>, out: Option<Stamp>, err: Option<Stamp>) -> Self {
        let record = std::fs::read(json_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<RunMeta>(&b).ok())
            .map(|meta| {
                let out_text =
                    std::fs::read_to_string(json_path.with_extension("out")).unwrap_or_default();
                let err_text =
                    std::fs::read_to_string(json_path.with_extension("err")).unwrap_or_default();
                let mut outcome = parse_run_output(&out_text);
                outcome.absorb_stderr(&err_text);
                RunRecord {
                    meta,
                    outcome,
                    stderr_tail: last_non_empty_line(&err_text),
                }
            });
        Entry {
            json,
            out,
            err,
            record,
            checked: Instant::now(),
        }
    }

    /// Ended, long untouched, and stamped recently enough.
    fn may_wait(&self, name: &OsString, now: Instant, wall: SystemTime) -> bool {
        use std::hash::{Hash, Hasher};
        let quiet = |s: Option<Stamp>| {
            s.is_none_or(|s| {
                s.mtime
                    .and_then(|t| wall.duration_since(t).ok())
                    .is_some_and(|age| age >= QUIET_EVERY)
            })
        };
        let mut h = std::collections::hash_map::DefaultHasher::new();
        name.hash(&mut h);
        let every = QUIET_EVERY.mul_f64(0.5 + (h.finish() % 1000) as f64 / 1000.0);
        self.ended()
            && [self.json, self.out, self.err].into_iter().all(quiet)
            && now.saturating_duration_since(self.checked) < every
    }

    fn ended(&self) -> bool {
        self.record.as_ref().is_some_and(RunRecord::ended)
    }
}

/// The parsed records of one directory, oldest first.
#[derive(Default)]
pub struct Runs {
    pub records: Vec<RunRecord>,
    /// `.out` mtime (epoch ms) of `records[i]`, as of the stamp that loaded it.
    pub out_mtime_ms: Vec<Option<u64>>,
}

struct DirCache {
    dir: PathBuf,
    dir_stamp: Option<Stamp>,
    last_full: Option<Instant>,
    entries: HashMap<OsString, Entry>,
    snapshot: Arc<Runs>,
}

static CACHE: Mutex<Option<DirCache>> = Mutex::new(None);

/// Every run record under `dir`, oldest first — the same records
/// [`super::load_runs`] returns, served from memory where the
/// files have not changed.
pub fn runs(dir: &Path) -> Arc<Runs> {
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_none_or(|c| c.dir != dir) {
        *guard = Some(DirCache {
            dir: dir.to_path_buf(),
            dir_stamp: None,
            last_full: None,
            entries: HashMap::new(),
            snapshot: Arc::new(Runs::default()),
        });
    }
    let cache = guard.as_mut().expect("set above");
    refresh(cache, Instant::now(), SystemTime::now());
    cache.snapshot.clone()
}

fn refresh(cache: &mut DirCache, now: Instant, wall: SystemTime) {
    // Stamp the directory *before* listing it: a run created mid-listing then
    // moves the stamp again, and the next call lists once more.
    let dir_stamp = stamp_of(&cache.dir);
    let dir_moved =
        dir_stamp.is_none() || dir_stamp != cache.dir_stamp || is_racy(dir_stamp, wall);
    let full = dir_moved
        || cache
            .last_full
            .is_none_or(|t| now.duration_since(t) >= FULL_EVERY);
    let mut changed = false;
    if full {
        cache.dir_stamp = dir_stamp;
        cache.last_full = Some(now);
        let names: Vec<OsString> = match std::fs::read_dir(&cache.dir) {
            Ok(rd) => rd
                .filter_map(Result::ok)
                .map(|e| e.file_name())
                .filter(|n| Path::new(n).extension().is_some_and(|x| x == "json"))
                .collect(),
            Err(_) => Vec::new(),
        };
        let before = cache.entries.len();
        let keep: std::collections::HashSet<&OsString> = names.iter().collect();
        cache.entries.retain(|k, _| keep.contains(k));
        changed |= cache.entries.len() != before;
        for name in &names {
            if !dir_moved && cache.entries.get(name).is_some_and(|e| e.may_wait(name, now, wall)) {
                continue;
            }
            changed |= revalidate(cache, name, now, wall);
        }
    } else {
        let live: Vec<OsString> = cache
            .entries
            .iter()
            .filter(|(_, e)| !e.ended())
            .map(|(k, _)| k.clone())
            .collect();
        for name in &live {
            changed |= revalidate(cache, name, now, wall);
        }
    }
    if changed {
        let mut rows: Vec<(RunRecord, Option<u64>)> = cache
            .entries
            .values()
            .filter_map(|e| e.record.clone().map(|r| (r, mtime_ms(e.out))))
            .collect();
        rows.sort_by_key(|(r, _)| r.meta.started_ms);
        let (records, out_mtime_ms) = rows.into_iter().unzip();
        cache.snapshot = Arc::new(Runs {
            records,
            out_mtime_ms,
        });
    }
}

/// Re-stamp one record and re-read it if any of its files changed. Returns
/// whether the cached set changed.
fn revalidate(cache: &mut DirCache, name: &OsString, now: Instant, wall: SystemTime) -> bool {
    let json_path = cache.dir.join(name);
    let json = stamp_of(&json_path);
    if json.is_none() {
        return cache.entries.remove(name).is_some();
    }
    let out = stamp_of(&json_path.with_extension("out"));
    let err = stamp_of(&json_path.with_extension("err"));
    let fresh = cache.entries.get(name).is_some_and(|e| {
        e.json == json
            && e.out == out
            && e.err == err
            && ![json, out, err].into_iter().any(|s| is_racy(s, wall))
    });
    if fresh {
        if let Some(e) = cache.entries.get_mut(name) {
            e.checked = now;
        }
        return false;
    }
    let mut entry = Entry::load(&json_path, json, out, err);
    entry.checked = now;
    cache.entries.insert(name.clone(), entry);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "agy-run-cache-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn write_run(dir: &Path, id: &str, conv: &str, pid: u32, ended: bool, started: u64) {
        let mut meta = serde_json::json!({
            "runId": id, "kind": "new", "workspace": "/ws", "prompt": "p",
            "startedMs": started, "pid": pid, "conversationId": conv,
        });
        if ended {
            meta["endedMs"] = (started + 10).into();
            meta["exitCode"] = 0.into();
        }
        fs::write(dir.join(format!("{id}.json")), meta.to_string()).unwrap();
        fs::write(
            dir.join(format!("{id}.out")),
            format!("{{\"event\":\"init\",\"conversation_id\":\"{conv}\"}}\n"),
        )
        .unwrap();
        fs::write(dir.join(format!("{id}.err")), "").unwrap();
    }

    fn fresh_cache(dir: &Path) -> DirCache {
        DirCache {
            dir: dir.to_path_buf(),
            dir_stamp: None,
            last_full: None,
            entries: HashMap::new(),
            snapshot: Arc::new(Runs::default()),
        }
    }

    /// Wall clock far enough ahead that no file counts as racy, so the tests
    /// exercise the stamp logic itself.
    fn calm() -> SystemTime {
        SystemTime::now() + Duration::from_secs(3600)
    }

    fn keys(c: &DirCache) -> Vec<String> {
        c.snapshot.records.iter().map(|r| r.session_key()).collect()
    }

    #[test]
    fn matches_uncached_loader() {
        let d = tmp("match");
        write_run(&d, "b", "conv-b", 1, true, 20);
        write_run(&d, "a", "conv-a", 2, false, 10);
        fs::write(d.join("junk.json"), "not json").unwrap();
        let mut c = fresh_cache(&d);
        refresh(&mut c, Instant::now(), calm());
        let uncached: Vec<String> = crate::agy_source::load_runs(&d)
            .iter()
            .map(|r| r.session_key())
            .collect();
        assert_eq!(keys(&c), uncached);
        assert_eq!(keys(&c), vec!["conv-a", "conv-b"]);
        assert_eq!(c.snapshot.out_mtime_ms.len(), 2);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn unchanged_records_are_not_reparsed() {
        let d = tmp("reuse");
        write_run(&d, "a", "conv-a", 2, true, 10);
        let mut c = fresh_cache(&d);
        let t0 = Instant::now();
        refresh(&mut c, t0, calm());
        let first = c.snapshot.clone();
        refresh(&mut c, t0 + Duration::from_millis(10), calm());
        assert!(Arc::ptr_eq(&first, &c.snapshot), "quiet call must reuse the snapshot");
        // A full pass with nothing changed reuses it too.
        refresh(&mut c, t0 + FULL_EVERY * 2, calm());
        assert!(Arc::ptr_eq(&first, &c.snapshot));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn live_record_is_restamped_without_a_dir_change() {
        let d = tmp("live");
        write_run(&d, "a", "conv-a", 2, false, 10);
        let mut c = fresh_cache(&d);
        let t0 = Instant::now();
        refresh(&mut c, t0, calm());
        assert!(!c.snapshot.records[0].ended());
        // The turn finishes: agy appends its result event to `.out`. No entry
        // is created or renamed, so the directory stamp stays put.
        let mut out = fs::OpenOptions::new()
            .append(true)
            .open(d.join("a.out"))
            .unwrap();
        use std::io::Write;
        writeln!(
            out,
            "{{\"event\":\"result\",\"result\":{{\"status\":\"OK\"}}}}"
        )
        .unwrap();
        drop(out);
        refresh(&mut c, t0 + Duration::from_millis(10), calm());
        assert!(c.snapshot.records[0].ended(), "a live record's .out must be re-read");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn new_and_removed_runs_are_seen() {
        let d = tmp("newrun");
        write_run(&d, "a", "conv-a", 2, true, 10);
        let mut c = fresh_cache(&d);
        let t0 = Instant::now();
        refresh(&mut c, t0, calm());
        write_run(&d, "b", "conv-b", 3, false, 20);
        // Force the dir stamp to differ even on a coarse-mtime filesystem.
        c.dir_stamp = None;
        refresh(&mut c, t0 + Duration::from_millis(10), calm());
        assert_eq!(keys(&c), vec!["conv-a", "conv-b"]);
        fs::remove_file(d.join("a.json")).unwrap();
        c.dir_stamp = None;
        refresh(&mut c, t0 + Duration::from_millis(20), calm());
        assert_eq!(keys(&c), vec!["conv-b"]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_quiet_ended_record_is_restamped_every_ten_minutes_or_when_the_dir_moves() {
        let d = tmp("quiet");
        let conv = |c: &DirCache| -> Vec<String> {
            c.snapshot.records.iter().filter_map(|r| r.meta.conversation_id.clone()).collect()
        };
        write_run(&d, "a", "conv-a", 2, true, 10);
        let mut c = fresh_cache(&d);
        let t0 = Instant::now();
        refresh(&mut c, t0, calm());
        // Rewritten in place: only a re-stamp can tell.
        let meta = fs::read_to_string(d.join("a.json")).unwrap();
        fs::write(d.join("a.json"), meta.replace("conv-a", "conv-long")).unwrap();
        refresh(&mut c, t0 + FULL_EVERY * 2, calm());
        assert_eq!(conv(&c), vec!["conv-a"], "a long-quiet record waits");
        refresh(&mut c, t0 + QUIET_EVERY * 2, calm());
        assert_eq!(conv(&c), vec!["conv-long"]);
        fs::write(d.join("a.json"), &meta).unwrap();
        c.dir_stamp = None;
        refresh(&mut c, t0 + QUIET_EVERY * 2 + Duration::from_millis(1), calm());
        assert_eq!(conv(&c), vec!["conv-a"], "a moved directory re-stamps everything");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn racy_files_are_reread_even_with_equal_stamps() {
        let d = tmp("racy");
        write_run(&d, "a", "conv-a", 2, true, 10);
        let mut c = fresh_cache(&d);
        let t0 = Instant::now();
        refresh(&mut c, t0, calm());
        // Same length, different content, and pretend the stamps match: the
        // racy rule alone must catch it.
        let meta = fs::read_to_string(d.join("a.json")).unwrap();
        fs::write(d.join("a.json"), meta.replace("conv-a", "conv-z")).unwrap();
        let stamp = stamp_of(&d.join("a.json"));
        c.entries.get_mut(OsString::from("a.json").as_os_str()).unwrap().json = stamp;
        c.dir_stamp = stamp_of(&d);
        refresh(&mut c, t0 + FULL_EVERY * 2, SystemTime::now());
        assert_eq!(
            c.snapshot.records[0].meta.conversation_id.as_deref(),
            Some("conv-z")
        );
        let _ = fs::remove_dir_all(&d);
    }
}
