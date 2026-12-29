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
//! a load reuses the last listing without touching the disk. In case an event
//! was lost, the dir's own mtime is checked every [`GATE_CHECK_EVERY`]; every
//! writer of a gated dir writes a temp file and renames it into place, so that
//! one `stat` sees whatever the lost event was about. A full listing is only a
//! once-a-day backstop ([`GATE_FULL_EVERY`]).
//!
//! A listing between two full ones `stat`s only the files a change was reported
//! for and those whose inode moved; the names and inodes come from the directory
//! itself (see [`begin_listing`]). One changed file used to cost a `stat` of
//! every sibling, and on a machine short of memory those inodes come from disk
//! each time: 20-50 MB per dir per pass with 12-20k files (2026-12-26).

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde::de::DeserializeOwned;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    mtime: Option<SystemTime>,
    len: u64,
    ino: Option<u64>,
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
        // Held across the listing: `begin_listing` hands the reported changes to
        // this pass alone, so no other pass may store its result in between.
        let mut lock = self.dirs.lock().unwrap();
        let guard = lock.get_or_insert_with(HashMap::new);
        if let Some(state) = guard.get(dir) {
            if listing_fresh(dir) {
                return (state.version, state.out.clone());
            }
        }
        let listing = begin_listing(dir);
        let Ok(entries) = fs::read_dir(dir) else {
            // Remember "no such dir" as an empty listing rather than no state:
            // otherwise every load of a missing gated dir lists it again and
            // bumps its generation, so nothing keyed on that generation
            // (`task_model::TaskGraph::load_shared`) is ever reused. Creating
            // the dir is a change the gate's watcher reports, which ends it.
            // An already-empty listing keeps its version, so a `since` poller
            // is not handed the same empty list again and again.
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
            let ino = entry_inode(&entry);
            let prev = old.remove(&name);
            if let Some(e) = prev.as_ref().filter(|e| listing.carries(&name, e.stamp.ino, ino)) {
                if e.value.is_some() {
                    order.push((name.clone(), stem));
                }
                fresh.extend(prev.map(|e| (name, e)));
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                changed |= prev.is_some();
                continue;
            };
            let stamp = Stamp {
                mtime: meta.modified().ok(),
                len: meta.len(),
                ino,
            };
            let cached = prev.filter(|e| e.stamp == stamp);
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

/// A value derived from one dir's listing (typically an id → field map),
/// rebuilt only when the listing's version moves. `JsonDirCache::load` copies
/// the whole listing and callers then built a map from it on every call: with
/// ~12k title and ~8.5k mark records that was ~40 ms per desktop rescan round
/// in a debug build even while the gate served the listing from memory.
pub struct DerivedIndex<R> {
    slot: Mutex<Option<(PathBuf, u64, Arc<R>)>>,
}

impl<R> DerivedIndex<R> {
    pub const fn new() -> Self {
        Self {
            slot: Mutex::new(None),
        }
    }

    /// `build(listing)` for `dir`'s current listing, reused while the listing
    /// version is unchanged. Versions are unique within the process, so a hit
    /// means exactly the listing the cached value was built from.
    pub fn get<T: DeserializeOwned + Clone>(
        &self,
        cache: &JsonDirCache<T>,
        dir: &Path,
        build: impl FnOnce(&[(String, T)]) -> R,
    ) -> Arc<R> {
        let (version, listing) = cache.load_versioned(dir);
        let mut slot = self.slot.lock().unwrap();
        if let Some((d, v, value)) = slot.as_ref() {
            if *v == version && d == dir {
                return value.clone();
            }
        }
        let value = Arc::new(build(&listing));
        *slot = Some((dir.to_path_buf(), version, value.clone()));
        value
    }
}

impl<R> Default for DerivedIndex<R> {
    fn default() -> Self {
        Self::new()
    }
}

// ── Change gate ──────────────────────────────────────────────────────────────

/// How often a gated dir's listing is re-validated even with no change
/// reported. Bounds the damage of a lost filesystem event to this much
/// staleness for anything that changes the dir's own mtime — a file created,
/// removed or renamed into place, which is how every writer of a gated dir
/// writes (`atomic_json::write_atomic` or its own write-then-rename).
///
/// Re-validation is one `stat` of the dir. It used to be a full listing: one
/// `lstat` per file, ~20k of them for `session-title` + `session-mark` — about
/// 280 ms per 30 s in a debug build on an idle machine and close to a second
/// when the box is busy, which was most of what a quiet desktop still spent in
/// `enrich_rows` (sample, 2026-12-07).
pub const GATE_CHECK_EVERY: Duration = Duration::from_secs(30);

/// How often a gated dir gets a full listing, one `stat` per file, however
/// quiet it looks. Only an in-place rewrite (which leaves both the dir mtime
/// and the inode alone) whose event was also lost has to wait for it, and no
/// current writer of a gated dir does that — a process older than 3.3.15 still
/// rewrites `task-progress` in place, and a tree's children can change below
/// the level the root's mtime covers.
///
/// Hourly, one pass over the ~110k files of all gated dirs read 0.5-1.1 GB
/// from disk in a burst, up to 39% of what the desktop read (2026-12-29).
pub const GATE_FULL_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

struct Gate {
    dir: PathBuf,
    /// Other spellings of `dir` an event may arrive under — the canonical
    /// path, when `~/.fleet` sits behind a symlink.
    aliases: Vec<PathBuf>,
    /// Watched recursively, any file counts, and a change below a child is
    /// reported as that child (see [`gate_tree`]).
    tree: bool,
    /// Something changed that no single child stands for: only a full listing
    /// will do.
    dirty: bool,
    /// The dir itself was reported, so its membership may have changed.
    relist: bool,
    /// Children reported changed since the last listing began.
    changed: HashSet<OsString>,
    /// When the listing was last known current: a full listing, or a
    /// re-validation that found the dir's mtime unchanged.
    last_check: Option<Instant>,
    last_full: Option<Instant>,
    /// The dir's mtime as of the last full listing, taken before it read the
    /// disk so a change landing mid-listing shows up as a mismatch later.
    dir_mtime: Option<SystemTime>,
    /// Bumped by every full listing, so a value derived from a listing can be
    /// cached against it (see [`listing_generation`]).
    generation: u64,
    /// How many changes were reported, ever (see [`change_count`]).
    changes: u64,
    /// Tree gates only: child → the value of `changes` when it was last
    /// reported (see [`changed_children`]).
    child_log: HashMap<OsString, u64>,
    /// The value of `changes` when something no single child stands for was
    /// last reported.
    unnamed_at: u64,
}

impl Gate {
    /// Something changed that cannot be named. A flat dir's files are all
    /// renamed into place, so its names and inodes tell which moved; a tree's
    /// children change below the level a listing sees and need a full one.
    fn distrust(&mut self) {
        if self.tree {
            self.dirty = true;
        } else {
            self.relist = true;
        }
        self.unnamed_at = self.changes;
    }

    /// Record a change reported at `path`, if it can matter to this dir.
    fn note(&mut self, path: &Path) {
        // Counting one that turns out not to matter only costs a reader a look.
        if std::iter::once(&self.dir)
            .chain(&self.aliases)
            .any(|d| path.starts_with(d) || d.starts_with(path))
        {
            self.changes += 1;
        }
        for d in std::iter::once(&self.dir).chain(&self.aliases) {
            if path == d {
                self.relist = true;
                self.unnamed_at = self.changes;
                return;
            }
            if let Ok(rest) = path.strip_prefix(d) {
                let mut parts = rest.components();
                let Some(child) = parts.next() else { return };
                if self.tree {
                    let child = child.as_os_str().to_os_string();
                    self.child_log.insert(child.clone(), self.changes);
                    self.changed.insert(child);
                } else if parts.next().is_some() {
                    self.distrust();
                } else if path.extension().is_some_and(|x| x == "json") {
                    // Gated readers list only the `*.json` children. A sibling
                    // log or socket (`procs/` streams job output into
                    // `<id>.out`), or a `.tmp` before its rename, cannot change
                    // what they see — the rename itself reports the `.json` path.
                    self.changed.insert(child.as_os_str().to_os_string());
                }
                return;
            }
            if d.starts_with(path) {
                self.distrust();
                return;
            }
        }
    }

    fn full_due(&self, now: Instant) -> bool {
        self.last_full
            .is_none_or(|t| now.saturating_duration_since(t) >= GATE_FULL_EVERY)
    }

    /// Whether the last listing can still be served at `now`, re-validating it
    /// against the dir's mtime once [`GATE_CHECK_EVERY`] has passed.
    fn fresh_at(&mut self, now: Instant) -> bool {
        if self.dirty || self.relist || !self.changed.is_empty() {
            return false;
        }
        let Some(check) = self.last_check else {
            return false;
        };
        if now.saturating_duration_since(check) < GATE_CHECK_EVERY {
            return true;
        }
        if self.full_due(now) {
            return false;
        }
        let mtime = fs::metadata(&self.dir).and_then(|m| m.modified()).ok();
        if mtime.is_some() && mtime == self.dir_mtime {
            self.last_check = Some(now);
            return true;
        }
        false
    }
}

static GATES: Mutex<Vec<Gate>> = Mutex::new(Vec::new());

/// The per-id dirs a scan re-reads every tick, and so the ones worth gating:
/// launch notes, manual marks, title overrides, task outcomes and handoff
/// chains. The chains are looked up once per row by the sub-task rail
/// (`subtask_recovery::descendants_of` → `handoff::chain_containing`);
/// ungated, each lookup `stat`ed all ~1000 chain files under this cache's
/// lock — ~40% of a 26 s phone `subtasks_recovery` (stall sample, 2026-11-01).
/// The incognito markers are looked up once per launch note by every claude
/// scan (`incognito::projects_dir`); ungated, each lookup opened a marker file
/// that almost never exists — ~8% of a quiet desktop's busy samples
/// (2026-12-07).
/// The task focus and task profile records are read for every session of every
/// task a round touches (`task_model::enrich_summaries_for`); ungated, that was
/// ~200 opens plus ~700 `stat`s per round (2026-12-29).
pub fn gateable_dirs() -> Vec<PathBuf> {
    [
        crate::launch_spec::spec_dir(),
        crate::session_mark::mark_dir(),
        crate::session_title::title_dir(),
        crate::task_outcome::outcome_dir(),
        crate::handoff::chain_dir(),
        crate::proc_runner::procs_dir(),
        crate::incognito::records_dir(),
        crate::task_progress::progress_dir(),
        crate::task_profile::profile_dir(),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The dirs worth gating as [trees](gate_tree): the artifact store, whose
/// metadata sits one level down, the decision history, which is `*.jsonl`
/// appended in place, and the other two stores the library index is built from
/// (see `library_summary::spawn_worker`).
pub fn gateable_trees() -> Vec<PathBuf> {
    let library = crate::library::Roots::home().ok();
    [
        crate::artifacts::artifacts_dir(),
        crate::decision_history::history_dir(),
        library.as_ref().map(|r| r.wiki.clone()),
        library.as_ref().map(crate::library::projects_dir),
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
    add_gate(dir, false);
}

/// [`gate_dir`] for a dir whose children are not all `*.json` files: needs a
/// recursive watcher. A change to a child, or to anything below it, names that
/// child in the next [`begin_listing`].
pub fn gate_tree(dir: &Path) {
    add_gate(dir, true);
}

fn add_gate(dir: &Path, tree: bool) {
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
        tree,
        dirty: true,
        relist: false,
        changed: HashSet::new(),
        last_check: None,
        last_full: None,
        dir_mtime: None,
        generation: 0,
        changes: 0,
        child_log: HashMap::new(),
        unnamed_at: 0,
    });
}

/// Whether this process watches `dir` (see [`gate_dir`]). A gated dir's
/// [`JsonDirCache`] load is free while nothing changed; an ungated one lists
/// the disk on every load, so a caller looking up one id should read that one
/// file instead.
pub fn is_gated(dir: &Path) -> bool {
    GATES.lock().unwrap().iter().any(|g| g.dir == dir)
}

/// Something at, under or above `path` changed: the next load of every gated
/// dir it touches lists the disk again, looking at the named child alone when
/// there is one. Writers in this process call it too,
/// so a load right after their own write does not wait on the watcher.
pub fn note_changed(path: &Path) {
    for g in GATES.lock().unwrap().iter_mut() {
        g.note(path);
    }
}

/// The watcher itself failed or lost track: distrust every gated dir. The flat
/// ones are listed again and only the files whose inode moved are `stat`ed; the
/// trees get a full pass.
pub fn note_all_changed() {
    for g in GATES.lock().unwrap().iter_mut() {
        g.changes += 1;
        g.distrust();
    }
}

/// How many changes were reported under `dirs` together, or `None` when any of
/// them is not watched. Equal counts from two calls mean nothing was reported
/// in between — for a poller that reads the dirs itself, unlike
/// [`listing_generation`], which needs someone to keep listing them.
pub fn change_count(dirs: &[&Path]) -> Option<u64> {
    let gates = GATES.lock().unwrap();
    dirs.iter()
        .map(|d| gates.iter().find(|g| g.dir == *d).map(|g| g.changes))
        .sum()
}

/// The children of a [tree-gated](gate_tree) `dir` reported changed after
/// [`change_count`] stood at `since`, for a reader that keeps its own copy.
/// `None` when that cannot be told — not such a dir, or something changed that
/// no single child stands for — and every child has to be looked at. Unlike
/// [`begin_listing`] this takes nothing away from other readers.
pub fn changed_children(dir: &Path, since: u64) -> Option<HashSet<OsString>> {
    let gates = GATES.lock().unwrap();
    let g = gates.iter().find(|g| g.dir == dir && g.tree)?;
    (g.unnamed_at <= since).then(|| {
        g.child_log
            .iter()
            .filter(|(_, at)| **at > since)
            .map(|(name, _)| name.clone())
            .collect()
    })
}

/// True when `dir` is gated, nothing changed since its last full listing, and
/// that listing is still known current (see [`GATE_CHECK_EVERY`] and
/// [`GATE_FULL_EVERY`]). An ungated dir is never fresh — every load lists it,
/// as before gates existed.
pub fn listing_fresh(dir: &Path) -> bool {
    listing_fresh_at(dir, Instant::now())
}

fn listing_fresh_at(dir: &Path, now: Instant) -> bool {
    GATES
        .lock()
        .unwrap()
        .iter_mut()
        .any(|g| g.dir == dir && g.fresh_at(now))
}

/// What a listing has to look at.
pub enum Listing {
    /// Every file.
    Full,
    /// These children, plus any whose inode moved since the last listing.
    Changed(HashSet<OsString>),
}

impl Listing {
    /// Whether what the last listing read for `name` still stands without a
    /// `stat`. Every writer of a gated dir creates or renames a file into
    /// place, so a write whose event was lost still shows as a new inode.
    pub fn carries(&self, name: &OsStr, old_ino: Option<u64>, ino: Option<u64>) -> bool {
        match self {
            Listing::Full => false,
            Listing::Changed(names) => ino.is_some() && ino == old_ino && !names.contains(name),
        }
    }
}

/// The inode `readdir` returned with `entry`, at no extra I/O. `None` where the
/// platform has none, which makes every listing `stat` every file.
pub fn entry_inode(entry: &fs::DirEntry) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirEntryExt;
        Some(entry.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = entry;
        None
    }
}

/// The generation of `dir`'s current listing while that listing is
/// [fresh](listing_fresh), else `None`. A value computed from loads of gated
/// dirs can be reused for as long as every dir it read reports the same
/// generation: an unchanged generation means no full listing ran since, and a
/// fresh one means none is due. Ungated dirs always answer `None`, so a process
/// without a watcher never reuses anything.
pub fn listing_generation(dir: &Path) -> Option<u64> {
    let now = Instant::now();
    GATES
        .lock()
        .unwrap()
        .iter_mut()
        .find_map(|g| (g.dir == dir && g.fresh_at(now)).then_some(g.generation))
}

/// Record that a listing of `dir` starts now, and say what it has to look at.
/// Clears the reported changes *before* the disk is read, so a change landing
/// mid-listing is not lost: it is reported again and the next load lists once
/// more. An ungated dir always gets a full listing.
///
/// The changes are handed out once: a reader must hold the lock over its cached
/// listing from this call until the new one is stored.
pub fn begin_listing(dir: &Path) -> Listing {
    begin_listing_at(dir, Instant::now())
}

fn begin_listing_at(dir: &Path, now: Instant) -> Listing {
    let mut gates = GATES.lock().unwrap();
    let Some(g) = gates.iter_mut().find(|g| g.dir == dir) else {
        return Listing::Full;
    };
    let full = g.dirty || g.full_due(now);
    let changed = std::mem::take(&mut g.changed);
    g.dirty = false;
    g.relist = false;
    g.last_check = Some(now);
    g.dir_mtime = fs::metadata(dir).and_then(|m| m.modified()).ok();
    g.generation += 1;
    if full {
        g.last_full = Some(now);
        Listing::Full
    } else {
        Listing::Changed(changed)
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
    fn change_count_moves_only_with_reported_changes() {
        let (a, b, c) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        gate_tree(a.path());
        gate_tree(b.path());
        let both = [a.path(), b.path()];
        assert_eq!(change_count(&[a.path(), c.path()]), None, "c is not watched");

        let before = change_count(&both).unwrap();
        // Other tests may call `note_all_changed`, so only lower bounds hold.
        note_changed(&a.path().join("doc/v2/index.md"));
        let after = change_count(&both).unwrap();
        assert!(after > before);
        note_changed(&b.path().join("x"));
        assert!(change_count(&both).unwrap() > after);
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
        let _ = begin_listing(gated.path());
        note_changed(&gated.path().join("p1.out"));
        note_changed(&gated.path().join("p1.sock"));
        note_changed(&gated.path().join("p1.json.tmp"));
        assert!(listing_fresh(gated.path()), "logs, sockets and temp files");
        note_changed(&gated.path().join("p1.json"));
        assert!(!listing_fresh(gated.path()));
        let _ = begin_listing(gated.path());
        note_changed(&gated.path().join("sub").join("x.out"));
        assert!(!listing_fresh(gated.path()), "deeper paths stay conservative");
    }

    #[test]
    fn derived_index_is_rebuilt_only_when_the_listing_changes() {
        let dir = tempfile::tempdir().unwrap();
        let cache = JsonDirCache::<Rec>::new();
        let index: DerivedIndex<HashMap<String, u32>> = DerivedIndex::new();
        let builds = std::cell::Cell::new(0);
        let get = || {
            index.get(&cache, dir.path(), |l| {
                builds.set(builds.get() + 1);
                l.iter().map(|(k, r)| (k.clone(), r.v)).collect()
            })
        };
        fs::write(dir.path().join("a.json"), r#"{"v":1}"#).unwrap();
        let first = get();
        let second = get();
        assert!(Arc::ptr_eq(&first, &second), "unchanged listing reuses the index");
        assert_eq!(builds.get(), 1);

        fs::write(dir.path().join("b.json"), r#"{"v":2}"#).unwrap();
        let third = get();
        assert_eq!(builds.get(), 2, "a new file rebuilds it");
        assert_eq!(third.get("b"), Some(&2));

        // A second dir through the same index is not served the first's value.
        let other = tempfile::tempdir().unwrap();
        let o = index.get(&cache, other.path(), |l| {
            l.iter().map(|(k, r)| (k.clone(), r.v)).collect()
        });
        assert!(o.is_empty());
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
        let _ = begin_listing_at(dir.path(), t0);
        assert!(listing_fresh_at(dir.path(), t0 + Duration::from_secs(1)));
        assert!(
            listing_fresh_at(dir.path(), t0 + GATE_CHECK_EVERY),
            "an untouched dir passes the cheap re-validation"
        );
        assert!(!listing_fresh_at(dir.path(), t0 + GATE_FULL_EVERY));
    }

    #[test]
    fn revalidation_catches_an_unreported_file_added_or_renamed_into_place() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.json"), r#"{"v":1}"#).unwrap();
        gate_dir(dir.path());
        // Backdate the dir so the write below lands on a different mtime even
        // where the kernel's coarse timestamp clock would otherwise give the
        // listing's stat and the write the same tick (seen on Linux CI).
        let backdate = |d: &Path| {
            fs::File::open(d)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(60))
                .unwrap();
        };
        backdate(dir.path());
        let t0 = Instant::now();
        let _ = begin_listing_at(dir.path(), t0);
        // Nobody calls `note_changed`: the event was lost.
        crate::atomic_json::write_atomic(&dir.path().join("a.json"), br#"{"v":2}"#).unwrap();
        assert!(
            listing_fresh_at(dir.path(), t0 + Duration::from_secs(1)),
            "between checks the listing is served as-is"
        );
        assert!(
            !listing_fresh_at(dir.path(), t0 + GATE_CHECK_EVERY),
            "an atomic rewrite moves the dir mtime"
        );

        backdate(dir.path());
        let _ = begin_listing_at(dir.path(), t0);
        fs::write(dir.path().join("b.json"), r#"{"v":3}"#).unwrap();
        assert!(!listing_fresh_at(dir.path(), t0 + GATE_CHECK_EVERY), "a new file");
    }

    #[test]
    fn in_place_rewrite_with_a_lost_event_waits_for_the_full_listing() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.json");
        fs::write(&p, r#"{"v":1}"#).unwrap();
        gate_dir(dir.path());
        let t0 = Instant::now();
        let _ = begin_listing_at(dir.path(), t0);
        fs::write(&p, r#"{"v":22}"#).unwrap();
        assert!(listing_fresh_at(dir.path(), t0 + GATE_CHECK_EVERY));
        assert!(!listing_fresh_at(dir.path(), t0 + GATE_FULL_EVERY));
    }

    #[test]
    fn title_and_mark_writers_move_the_dir_mtime() {
        // The cheap re-validation relies on every writer of a gated dir
        // creating, removing or renaming a file, never rewriting in place.
        let base = tempfile::tempdir().unwrap();
        let titles = base.path().join("titles");
        let marks = base.path().join("marks");
        let outcomes = base.path().join("outcomes");
        crate::session_title::set_title_in(&titles, "s", "/w", Some("one".into())).unwrap();
        crate::session_mark::set_mark_in(
            &marks,
            "s",
            "/w",
            Some(crate::session_mark::SessionMark::Pending),
        )
        .unwrap();
        crate::task_outcome::set_outcome_in(
            &outcomes,
            "s",
            "/w",
            Some(crate::task_outcome::TaskOutcome::Completed),
            "card",
            false,
        )
        .unwrap();
        let mtime = |d: &Path| fs::metadata(d).unwrap().modified().unwrap();
        let before = [mtime(&titles), mtime(&marks), mtime(&outcomes)];
        // Some filesystems keep second-granular mtimes.
        std::thread::sleep(Duration::from_millis(1100));
        crate::session_title::set_title_in(&titles, "s", "/w", Some("two".into())).unwrap();
        crate::session_mark::set_mark_in(
            &marks,
            "s",
            "/w",
            Some(crate::session_mark::SessionMark::Done),
        )
        .unwrap();
        crate::task_outcome::set_outcome_in(
            &outcomes,
            "s",
            "/w",
            Some(crate::task_outcome::TaskOutcome::Abandoned),
            "card",
            false,
        )
        .unwrap();
        let after = [mtime(&titles), mtime(&marks), mtime(&outcomes)];
        for (i, (b, a)) in before.iter().zip(&after).enumerate() {
            assert_ne!(b, a, "writer #{i} rewrote its file in place");
        }
    }

    #[test]
    fn ungated_dir_is_never_fresh_and_unrelated_changes_do_not_dirty() {
        let gated = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        assert!(!listing_fresh(other.path()));
        gate_dir(gated.path());
        let _ = begin_listing(gated.path());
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
        let _ = begin_listing(dir.path());
        let g1 = listing_generation(dir.path()).expect("fresh after a listing");
        assert_eq!(listing_generation(dir.path()), Some(g1), "stable while nothing changes");
        note_changed(&dir.path().join("a.json"));
        assert_eq!(listing_generation(dir.path()), None, "a noted change hides it");
        let _ = begin_listing(dir.path());
        let g2 = listing_generation(dir.path()).unwrap();
        assert_ne!(g1, g2, "every full listing is a new generation");
    }

    #[test]
    fn a_reported_change_restats_only_that_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = |n: &str| dir.path().join(n);
        fs::write(p("a.json"), r#"{"v":1}"#).unwrap();
        fs::write(p("b.json"), r#"{"v":1}"#).unwrap();
        let cache = JsonDirCache::<Rec>::new();
        gate_dir(dir.path());
        cache.load(dir.path());

        // Both change in place; only `a` is reported. Seeing the old `b` is the
        // proof that the pass did not look at it.
        fs::write(p("a.json"), r#"{"v":22}"#).unwrap();
        fs::write(p("b.json"), r#"{"v":22}"#).unwrap();
        note_changed(&p("a.json"));
        assert_eq!(
            sorted(cache.load(dir.path())),
            vec![("a".into(), 22), ("b".into(), 1)]
        );

    }

    #[cfg(unix)]
    #[test]
    fn a_lost_watcher_relists_a_flat_dir_without_a_stat_per_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = |n: &str| dir.path().join(n);
        for n in ["a.json", "b.json", "gone.json"] {
            fs::write(p(n), r#"{"v":1}"#).unwrap();
        }
        let cache = JsonDirCache::<Rec>::new();
        gate_dir(dir.path());
        cache.load(dir.path());

        crate::atomic_json::write_atomic(&p("a.json"), br#"{"v":22}"#).unwrap();
        fs::write(p("new.json"), r#"{"v":3}"#).unwrap();
        fs::remove_file(p("gone.json")).unwrap();
        // In place, which no writer does: the old value proves `b` was not looked at.
        fs::write(p("b.json"), r#"{"v":22}"#).unwrap();
        note_all_changed();
        assert_eq!(
            sorted(cache.load(dir.path())),
            vec![("a".into(), 22), ("b".into(), 1), ("new".into(), 3)]
        );
    }

    #[test]
    fn a_lost_watcher_still_costs_a_tree_a_full_pass() {
        let dir = tempfile::tempdir().unwrap();
        gate_tree(dir.path());
        let _ = begin_listing(dir.path());
        note_all_changed();
        assert!(matches!(begin_listing(dir.path()), Listing::Full));
    }

    #[test]
    fn no_full_listing_is_due_after_an_hour() {
        let dir = tempfile::tempdir().unwrap();
        gate_dir(dir.path());
        let t0 = Instant::now();
        let _ = begin_listing_at(dir.path(), t0);
        let later = t0 + Duration::from_secs(61 * 60);
        assert!(listing_fresh_at(dir.path(), later));
        note_changed(&dir.path().join("a.json"));
        assert!(matches!(begin_listing_at(dir.path(), later), Listing::Changed(_)));
    }

    #[test]
    fn changed_children_answers_each_reader_from_its_own_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let flat = tempfile::tempdir().unwrap();
        let count = || change_count(&[dir.path()]).unwrap();
        gate_tree(dir.path());
        gate_dir(flat.path());
        assert_eq!(changed_children(flat.path(), 0), None, "not a tree");

        let start = count();
        note_changed(&dir.path().join("x").join("meta.json"));
        let mid = count();
        note_changed(&dir.path().join("y").join("meta.json"));
        let _ = begin_listing(dir.path());
        let names = |since| changed_children(dir.path(), since);
        // Another test may report "everything changed" in between; then the
        // answer is `None`, which is also right.
        if let Some(got) = names(start) {
            assert_eq!(got, HashSet::from(["x".into(), "y".into()]));
        }
        if let Some(got) = names(mid) {
            assert_eq!(got, HashSet::from(["y".into()]));
        }
        let before = count();
        note_all_changed();
        assert_eq!(names(before), None, "no child can be named");
        if let Some(got) = names(count()) {
            assert!(got.is_empty(), "nothing since");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_partial_listing_still_sees_unreported_adds_removals_and_renames() {
        let dir = tempfile::tempdir().unwrap();
        let p = |n: &str| dir.path().join(n);
        for n in ["a.json", "b.json", "c.json"] {
            fs::write(p(n), r#"{"v":1}"#).unwrap();
        }
        let cache = JsonDirCache::<Rec>::new();
        gate_dir(dir.path());
        cache.load(dir.path());

        crate::atomic_json::write_atomic(&p("a.json"), br#"{"v":2}"#).unwrap();
        fs::remove_file(p("b.json")).unwrap();
        fs::write(p("d.json"), r#"{"v":4}"#).unwrap();
        // The only event that arrived names a file that did not change.
        note_changed(&p("c.json"));
        assert_eq!(
            sorted(cache.load(dir.path())),
            vec![("a".into(), 2), ("c".into(), 1), ("d".into(), 4)]
        );
    }

    #[test]
    fn a_tree_gate_names_the_child_a_deeper_change_belongs_to() {
        let dir = tempfile::tempdir().unwrap();
        gate_tree(dir.path());
        assert!(matches!(begin_listing(dir.path()), Listing::Full));
        note_changed(&dir.path().join("x").join("blob").join("f.bin"));
        assert!(!listing_fresh(dir.path()));
        let Listing::Changed(names) = begin_listing(dir.path()) else {
            panic!("one changed child must not cost a full listing");
        };
        assert_eq!(names, HashSet::from([OsString::from("x")]));
        assert!(listing_fresh(dir.path()));
    }
}
