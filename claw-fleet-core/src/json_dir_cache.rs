//! In-memory cache for "one small JSON file per id" directories.
//!
//! `~/.fleet/session-mark/`, `session-title/`, `task-outcome/`, `handoffs/`
//! and `procs/` each hold thousands of files that only ever grow, and every
//! incremental session rescan (plus every `list_procs` poll) used to open,
//! read and parse all of them. Measured 2026-10-15 on a 22h-old desktop
//! process: ~37% average CPU, mostly in `open(2)` under `enrich_all`.
//!
//! The cache keeps the parsed value per file together with the `(mtime, len)`
//! it was read at, and on each load only re-reads files whose stamp changed.
//! A per-file stamp is needed rather than the directory's mtime: the writers
//! use `fs::write`, which rewrites a file in place and leaves the directory
//! mtime untouched. Writers live in other processes too (the `fleet` CLI,
//! hooks), so invalidation has to come from the filesystem, not from calls.
//!
//! Even a fully cached load still `stat`s every file, and with ~17k of them
//! across these dirs that was most of what a quiet desktop rescan cost
//! (measured 2026-10-15, every 2s). A process that watches a dir for changes
//! can [`gate_dir`] it: while no change has been reported (see [`note_changed`])
//! a load reuses the last listing without touching the disk. A full listing
//! still runs every [`GATE_FULL_EVERY`] in case an event was lost.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde::de::DeserializeOwned;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    mtime: Option<SystemTime>,
    len: u64,
}

struct Entry<T> {
    stamp: Stamp,
    /// `None` when the file did not parse — cached too, so a malformed file
    /// is not re-read every scan.
    value: Option<T>,
}

struct DirState<T> {
    entries: HashMap<OsString, Entry<T>>,
    /// What the last full listing returned, served as-is while the dir's
    /// [gate](gate_dir) reports no change.
    out: Arc<Vec<(String, T)>>,
    /// Changes whenever a full listing finds the dir's content changed.
    version: u64,
}

/// A fresh listing version, unique within this process. Seeded from the wall
/// clock so a version handed out by an earlier process (and still held by a
/// client that outlived it) is not reissued; kept below 2^53 so it survives a
/// round trip through a JavaScript number.
fn next_version() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seed = *SEED.get_or_init(|| {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(1)
    });
    seed + NEXT.fetch_add(1, Ordering::Relaxed)
}

pub struct JsonDirCache<T> {
    /// `None` until first use: `HashMap::new` is not `const`, and these live
    /// in `static`s.
    dirs: Mutex<Option<HashMap<PathBuf, DirState<T>>>>,
}

impl<T: DeserializeOwned + Clone> JsonDirCache<T> {
    pub const fn new() -> Self {
        Self {
            dirs: Mutex::new(None),
        }
    }

    /// Every `*.json` file in `dir` that parses as `T`, as `(file stem, value)`
    /// in directory order. Unchanged files come from memory; changed and new
    /// ones are read; files gone from disk are dropped from the cache.
    pub fn load(&self, dir: &Path) -> Vec<(String, T)> {
        self.load_versioned(dir).1.as_ref().clone()
    }

    /// [`Self::load`] without the copy, plus a version that changes whenever
    /// the listing does — equal versions from two calls mean equal listings,
    /// so a poller can skip work (or an answer) when nothing changed.
    pub fn load_versioned(&self, dir: &Path) -> (u64, Arc<Vec<(String, T)>>) {
        {
            let lock = self.dirs.lock().unwrap();
            if let Some(state) = lock.as_ref().and_then(|d| d.get(dir)) {
                if listing_fresh(dir) {
                    return (state.version, state.out.clone());
                }
            }
        }
        begin_full_listing(dir);
        let Ok(entries) = fs::read_dir(dir) else {
            // Remember "no such dir" as an empty listing rather than no state:
            // otherwise every load of a missing gated dir lists it again and
            // bumps its generation, so nothing keyed on that generation
            // (`task_model::TaskGraph::load_shared`) is ever reused. Creating
            // the dir is a change the gate's watcher reports, which ends it.
            // An already-empty listing keeps its version, so a `since` poller
            // is not handed the same empty list again and again.
            let mut lock = self.dirs.lock().unwrap();
            let guard = lock.get_or_insert_with(HashMap::new);
            let version = match guard.get(dir) {
                Some(s) if s.out.is_empty() => s.version,
                _ => next_version(),
            };
            let out = Arc::new(Vec::new());
            guard.insert(
                dir.to_path_buf(),
                DirState {
                    entries: HashMap::new(),
                    out: out.clone(),
                    version,
                },
            );
            return (version, out);
        };
        let mut lock = self.dirs.lock().unwrap();
        let guard = lock.get_or_insert_with(HashMap::new);
        let prev = guard.remove(dir);
        let had_prev = prev.is_some();
        let (mut old, prev_out, prev_version) = match prev {
            Some(s) => (s.entries, Some(s.out), s.version),
            None => (HashMap::new(), None, 0),
        };
        let mut fresh: HashMap<OsString, Entry<T>> = HashMap::with_capacity(old.len());
        let mut order: Vec<(OsString, String)> = Vec::new();
        let mut changed = !had_prev;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let path = Path::new(&name);
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()).map(String::from) else {
                continue;
            };
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let stamp = Stamp {
                mtime: meta.modified().ok(),
                len: meta.len(),
            };
            let cached = old.remove(&name).filter(|e| e.stamp == stamp);
            let value = match cached {
                Some(e) => e.value,
                None => {
                    changed = true;
                    fs::read_to_string(entry.path())
                        .ok()
                        .and_then(|s| serde_json::from_str::<T>(&s).ok())
                }
            };
            if value.is_some() {
                order.push((name.clone(), stem));
            }
            fresh.insert(name, Entry { stamp, value });
        }
        // Whatever is left in `old` is gone from disk.
        changed |= !old.is_empty();
        let (out, version) = match prev_out {
            Some(out) if !changed => (out, prev_version),
            _ => {
                let out: Vec<(String, T)> = order
                    .into_iter()
                    .filter_map(|(name, stem)| {
                        fresh.get(&name)?.value.clone().map(|v| (stem, v))
                    })
                    .collect();
                (Arc::new(out), next_version())
            }
        };
        guard.insert(
            dir.to_path_buf(),
            DirState {
                entries: fresh,
                out: out.clone(),
                version,
            },
        );
        (version, out)
    }
}

impl<T: DeserializeOwned + Clone> Default for JsonDirCache<T> {
    fn default() -> Self {
        Self::new()
    }
}

// ── Change gate ──────────────────────────────────────────────────────────────

/// How long a gated dir's listing may be reused before a full one runs anyway.
/// Bounds the damage of a lost filesystem event to this much staleness.
pub const GATE_FULL_EVERY: Duration = Duration::from_secs(30);

struct Gate {
    dir: PathBuf,
    /// Other spellings of `dir` an event may arrive under — the canonical
    /// path, when `~/.fleet` sits behind a symlink.
    aliases: Vec<PathBuf>,
    dirty: bool,
    last_full: Option<Instant>,
    /// Bumped by every full listing, so a value derived from a listing can be
    /// cached against it (see [`listing_generation`]).
    generation: u64,
}

impl Gate {
    fn covers(&self, path: &Path) -> bool {
        std::iter::once(&self.dir).chain(&self.aliases).any(|d| {
            if path.parent() == Some(d.as_path()) {
                // Gated readers list only the `*.json` children. A sibling
                // log or socket (`procs/` streams job output into `<id>.out`),
                // or a `.tmp` before its rename, cannot change what they see —
                // the rename itself reports the `.json` path.
                return path.extension().is_some_and(|x| x == "json");
            }
            path.starts_with(d) || d.starts_with(path)
        })
    }
}

static GATES: Mutex<Vec<Gate>> = Mutex::new(Vec::new());

/// The per-id dirs a scan re-reads every tick, and so the ones worth gating:
/// launch notes, manual marks, title overrides, task outcomes and handoff
/// chains. The chains are looked up once per row by the sub-task rail
/// (`subtask_recovery::descendants_of` → `handoff::chain_containing`);
/// ungated, each lookup `stat`ed all ~1000 chain files under this cache's
/// lock — ~40% of a 26 s phone `subtasks_recovery` (stall sample, 2026-11-01).
pub fn gateable_dirs() -> Vec<PathBuf> {
    [
        crate::launch_spec::spec_dir(),
        crate::session_mark::mark_dir(),
        crate::session_title::title_dir(),
        crate::task_outcome::outcome_dir(),
        crate::handoff::chain_dir(),
        crate::proc_runner::procs_dir(),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Promise that this process reports every change under `dir` through
/// [`note_changed`] — call it only once a watcher on `dir` is running. From
/// then on, loads of `dir` (by [`JsonDirCache`] and the launch-note registry)
/// skip the disk while nothing changed. Starts dirty, so the first load after
/// it is a full one.
pub fn gate_dir(dir: &Path) {
    let mut gates = GATES.lock().unwrap();
    if gates.iter().any(|g| g.dir == dir) {
        return;
    }
    let aliases = fs::canonicalize(dir)
        .ok()
        .filter(|c| c != dir)
        .into_iter()
        .collect();
    gates.push(Gate {
        dir: dir.to_path_buf(),
        aliases,
        dirty: true,
        last_full: None,
        generation: 0,
    });
}

/// Something under (or above) `path` changed: the next load of every gated
/// dir it touches lists the disk again. Writers in this process call it too,
/// so a load right after their own write does not wait on the watcher.
pub fn note_changed(path: &Path) {
    for g in GATES.lock().unwrap().iter_mut() {
        if g.covers(path) {
            g.dirty = true;
        }
    }
}

/// The watcher itself failed or lost track: distrust every gated dir.
pub fn note_all_changed() {
    for g in GATES.lock().unwrap().iter_mut() {
        g.dirty = true;
    }
}

/// True when `dir` is gated, nothing changed since its last full listing, and
/// that listing is younger than [`GATE_FULL_EVERY`]. An ungated dir is never
/// fresh — every load lists it, as before gates existed.
pub fn listing_fresh(dir: &Path) -> bool {
    listing_fresh_at(dir, Instant::now())
}

fn listing_fresh_at(dir: &Path, now: Instant) -> bool {
    GATES.lock().unwrap().iter().any(|g| {
        g.dir == dir
            && !g.dirty
            && g.last_full
                .is_some_and(|t| now.duration_since(t) < GATE_FULL_EVERY)
    })
}

/// The generation of `dir`'s current listing while that listing is
/// [fresh](listing_fresh), else `None`. A value computed from loads of gated
/// dirs can be reused for as long as every dir it read reports the same
/// generation: an unchanged generation means no full listing ran since, and a
/// fresh one means none is due. Ungated dirs always answer `None`, so a process
/// without a watcher never reuses anything.
pub fn listing_generation(dir: &Path) -> Option<u64> {
    let now = Instant::now();
    GATES.lock().unwrap().iter().find_map(|g| {
        (g.dir == dir
            && !g.dirty
            && g.last_full
                .is_some_and(|t| now.duration_since(t) < GATE_FULL_EVERY))
        .then_some(g.generation)
    })
}

/// Record that a full listing of `dir` starts now. Clears the dirty bit
/// *before* the disk is read, so a change landing mid-listing is not lost: it
/// sets the bit again and the next load lists once more.
pub fn begin_full_listing(dir: &Path) {
    begin_full_listing_at(dir, Instant::now())
}

fn begin_full_listing_at(dir: &Path, now: Instant) {
    for g in GATES.lock().unwrap().iter_mut() {
        if g.dir == dir {
            g.dirty = false;
            g.last_full = Some(now);
            g.generation += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize, Clone, Debug, PartialEq)]
    struct Rec {
        v: u32,
    }

    fn sorted(mut v: Vec<(String, Rec)>) -> Vec<(String, u32)> {
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v.into_iter().map(|(k, r)| (k, r.v)).collect()
    }

    #[test]
    fn loads_parses_and_skips_non_json_and_malformed() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.json"), r#"{"v":1}"#).unwrap();
        fs::write(dir.path().join("b.json"), "not json").unwrap();
        fs::write(dir.path().join("c.txt"), r#"{"v":3}"#).unwrap();
        let cache = JsonDirCache::<Rec>::new();
        assert_eq!(sorted(cache.load(dir.path())), vec![("a".into(), 1)]);
    }

    #[test]
    fn picks_up_in_place_rewrites_additions_and_removals() {
        let dir = tempfile::tempdir().unwrap();
        let cache = JsonDirCache::<Rec>::new();
        fs::write(dir.path().join("a.json"), r#"{"v":1}"#).unwrap();
        fs::write(dir.path().join("b.json"), r#"{"v":2}"#).unwrap();
        assert_eq!(
            sorted(cache.load(dir.path())),
            vec![("a".into(), 1), ("b".into(), 2)]
        );

        // In-place rewrite with a different length, an addition, a removal.
        fs::write(dir.path().join("a.json"), r#"{"v":100}"#).unwrap();
        fs::write(dir.path().join("c.json"), r#"{"v":3}"#).unwrap();
        fs::remove_file(dir.path().join("b.json")).unwrap();
        assert_eq!(
            sorted(cache.load(dir.path())),
            vec![("a".into(), 100), ("c".into(), 3)]
        );
    }

    #[test]
    fn same_length_rewrite_is_seen_through_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let cache = JsonDirCache::<Rec>::new();
        let p = dir.path().join("a.json");
        fs::write(&p, r#"{"v":1}"#).unwrap();
        assert_eq!(sorted(cache.load(dir.path())), vec![("a".into(), 1)]);
        fs::write(&p, r#"{"v":2}"#).unwrap();
        // Force a distinct mtime so the test does not depend on timestamp
        // granularity of the filesystem it runs on.
        let later = SystemTime::now() + std::time::Duration::from_secs(5);
        fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert_eq!(sorted(cache.load(dir.path())), vec![("a".into(), 2)]);
    }

    #[test]
    fn unchanged_files_are_served_from_memory() {
        let dir = tempfile::tempdir().unwrap();
        let cache = JsonDirCache::<Rec>::new();
        let p = dir.path().join("a.json");
        fs::write(&p, r#"{"v":1}"#).unwrap();
        let stamp_before = fs::metadata(&p).unwrap().modified().unwrap();
        cache.load(dir.path());
        // Swap the content behind the cache's back while keeping the stamp:
        // a cache hit must return the remembered value, proving no re-read.
        fs::write(&p, r#"{"v":9}"#).unwrap();
        fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(stamp_before)
            .unwrap();
        assert_eq!(sorted(cache.load(dir.path())), vec![("a".into(), 1)]);
    }

    #[test]
    fn version_changes_only_when_the_listing_does() {
        let dir = tempfile::tempdir().unwrap();
        let cache = JsonDirCache::<Rec>::new();
        fs::write(dir.path().join("a.json"), r#"{"v":1}"#).unwrap();
        let (v1, l1) = cache.load_versioned(dir.path());
        let (v2, l2) = cache.load_versioned(dir.path());
        assert_eq!(v1, v2, "nothing changed");
        assert!(Arc::ptr_eq(&l1, &l2), "unchanged listing is shared, not rebuilt");

        // Non-json siblings (a job's output log) do not change the listing.
        fs::write(dir.path().join("a.out"), "output").unwrap();
        assert_eq!(cache.load_versioned(dir.path()).0, v1);

        fs::write(dir.path().join("b.json"), r#"{"v":2}"#).unwrap();
        let (v3, _) = cache.load_versioned(dir.path());
        assert_ne!(v3, v1, "addition");
        fs::remove_file(dir.path().join("b.json")).unwrap();
        let (v4, l4) = cache.load_versioned(dir.path());
        assert_ne!(v4, v3, "removal");
        assert_eq!(sorted(l4.as_ref().clone()), vec![("a".into(), 1)]);
    }

    #[test]
    fn gate_ignores_non_json_children_but_not_json_or_deeper_paths() {
        let gated = tempfile::tempdir().unwrap();
        gate_dir(gated.path());
        begin_full_listing(gated.path());
        note_changed(&gated.path().join("p1.out"));
        note_changed(&gated.path().join("p1.sock"));
        note_changed(&gated.path().join("p1.json.tmp"));
        assert!(listing_fresh(gated.path()), "logs, sockets and temp files");
        note_changed(&gated.path().join("p1.json"));
        assert!(!listing_fresh(gated.path()));
        begin_full_listing(gated.path());
        note_changed(&gated.path().join("sub").join("x.out"));
        assert!(!listing_fresh(gated.path()), "deeper paths stay conservative");
    }

    #[test]
    fn missing_dir_is_empty() {
        let cache = JsonDirCache::<Rec>::new();
        assert!(cache.load(Path::new("/nonexistent/fleet-json-dir-cache")).is_empty());
    }

    #[test]
    fn gated_dir_reuses_listing_until_a_change_is_noted() {
        let dir = tempfile::tempdir().unwrap();
        let cache = JsonDirCache::<Rec>::new();
        fs::write(dir.path().join("a.json"), r#"{"v":1}"#).unwrap();
        gate_dir(dir.path());
        assert_eq!(sorted(cache.load(dir.path())), vec![("a".into(), 1)]);

        // A write nobody reported is not seen: the listing is reused.
        fs::write(dir.path().join("b.json"), r#"{"v":2}"#).unwrap();
        assert_eq!(sorted(cache.load(dir.path())), vec![("a".into(), 1)]);

        // Once reported, the next load lists the disk again.
        note_changed(&dir.path().join("b.json"));
        assert_eq!(
            sorted(cache.load(dir.path())),
            vec![("a".into(), 1), ("b".into(), 2)]
        );
    }

    #[test]
    fn gate_forces_a_full_listing_after_the_fallback_window() {
        let dir = tempfile::tempdir().unwrap();
        gate_dir(dir.path());
        assert!(!listing_fresh(dir.path()), "a new gate starts dirty");
        let t0 = Instant::now();
        begin_full_listing_at(dir.path(), t0);
        assert!(listing_fresh_at(dir.path(), t0 + Duration::from_secs(1)));
        assert!(!listing_fresh_at(dir.path(), t0 + GATE_FULL_EVERY));
    }

    #[test]
    fn ungated_dir_is_never_fresh_and_unrelated_changes_do_not_dirty() {
        let gated = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        assert!(!listing_fresh(other.path()));
        gate_dir(gated.path());
        begin_full_listing(gated.path());
        note_changed(&other.path().join("x.json"));
        assert!(listing_fresh(gated.path()));
        note_changed(gated.path());
        assert!(!listing_fresh(gated.path()));
    }

    #[test]
    fn listing_generation_moves_with_each_full_listing_and_hides_stale_ones() {
        let dir = tempfile::tempdir().unwrap();
        let ungated = tempfile::tempdir().unwrap();
        assert_eq!(listing_generation(ungated.path()), None);
        gate_dir(dir.path());
        assert_eq!(listing_generation(dir.path()), None, "a new gate starts dirty");
        begin_full_listing(dir.path());
        let g1 = listing_generation(dir.path()).expect("fresh after a listing");
        assert_eq!(listing_generation(dir.path()), Some(g1), "stable while nothing changes");
        note_changed(&dir.path().join("a.json"));
        assert_eq!(listing_generation(dir.path()), None, "a noted change hides it");
        begin_full_listing(dir.path());
        let g2 = listing_generation(dir.path()).unwrap();
        assert_ne!(g1, g2, "every full listing is a new generation");
    }
}
