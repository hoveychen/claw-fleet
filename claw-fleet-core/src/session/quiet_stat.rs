//! Remembered `stat` results for transcripts that have gone quiet.
//!
//! A full Claude scan asks for the mtime of every registered transcript and
//! its subagents. With ~19k launch notes that was ~50k `stat`s per scan, twice
//! a minute, nearly all of them on files that had not moved in days — and on a
//! host whose vnode cache is full, each of those can turn into a disk read
//! (measured 2026-12-29).
//!
//! In a process with a file watcher on the transcript dirs, an answer about a
//! quiet path is kept for a while instead. The watcher drops the answers for a
//! path that moves (and for every dir above it) the moment it hears of it
//! ([`QuietStats::note_changed`]); the expiry only covers a notification that
//! never came. A process that never calls `note_changed` has no watcher and
//! always asks the disk.

use std::collections::HashMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

/// What a scan needs to know about one path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Facts {
    pub is_dir: bool,
    pub is_file: bool,
    pub mtime: Option<SystemTime>,
}

const MISSING: Facts = Facts { is_dir: false, is_file: false, mtime: None };

/// A path has to be untouched this long before its answer is kept.
const QUIET_AFTER: Duration = Duration::from_secs(3600);
/// Untouched this long (or absent) counts as settled for good.
const SETTLED_AFTER: Duration = Duration::from_secs(24 * 3600);
/// Mean time an answer is kept; the actual one is spread over 0.5–1.5 of it
/// per path, so the rechecks do not all land in one scan.
const QUIET_TTL: Duration = Duration::from_secs(15 * 60);
const SETTLED_TTL: Duration = Duration::from_secs(60 * 60);

#[derive(Default)]
struct Inner {
    /// Set once a watcher has reported in.
    watched: bool,
    /// Bumped by every `note_changed`: an answer read before one is not kept.
    generation: u64,
    kept: HashMap<PathBuf, (Facts, Instant)>,
}

#[derive(Default)]
pub(super) struct QuietStats(Mutex<Inner>);

impl QuietStats {
    /// The watcher saw `paths` move, or (`None`) may have missed something.
    pub fn note_changed(&self, paths: Option<&[PathBuf]>) {
        let mut inner = self.0.lock().unwrap();
        inner.watched = true;
        inner.generation += 1;
        match paths {
            None => inner.kept.clear(),
            Some(paths) => {
                for path in paths {
                    // The dirs above too: a new file changes their mtime, and
                    // its dir may be on record as absent.
                    for p in path.ancestors() {
                        inner.kept.remove(p);
                    }
                }
            }
        }
    }

    /// Drop expired answers, so paths nobody asks about any more go away.
    pub fn sweep(&self) {
        let now = Instant::now();
        self.0.lock().unwrap().kept.retain(|_, (_, until)| *until > now);
    }

    fn get(&self, path: &Path) -> Facts {
        let generation = {
            let inner = self.0.lock().unwrap();
            if !inner.watched {
                drop(inner);
                return stat(path);
            }
            if let Some((facts, until)) = inner.kept.get(path) {
                if *until > Instant::now() {
                    return *facts;
                }
            }
            inner.generation
        };
        let facts = stat(path);
        if let Some(ttl) = keep_for(path, &facts, SystemTime::now()) {
            let mut inner = self.0.lock().unwrap();
            if inner.generation == generation {
                inner.kept.insert(path.to_path_buf(), (facts, Instant::now() + ttl));
            }
        }
        facts
    }

    #[cfg(test)]
    pub fn kept_len(&self) -> usize {
        self.0.lock().unwrap().kept.len()
    }
}

/// How one session's paths are asked about.
#[derive(Clone, Copy)]
pub(super) struct Probe<'a> {
    stats: &'a QuietStats,
    /// False goes to the disk every time: the session may be running, or lies
    /// where the watcher does not look.
    trust_kept: bool,
}

impl<'a> Probe<'a> {
    pub fn new(stats: &'a QuietStats, trust_kept: bool) -> Self {
        Self { stats, trust_kept }
    }

    pub fn facts(&self, path: &Path) -> Facts {
        if self.trust_kept {
            self.stats.get(path)
        } else {
            stat(path)
        }
    }

    pub fn is_file(&self, path: &Path) -> bool {
        self.facts(path).is_file
    }

    pub fn is_dir(&self, path: &Path) -> bool {
        self.facts(path).is_dir
    }
}

fn stat(path: &Path) -> Facts {
    match fs::metadata(path) {
        Ok(m) => Facts { is_dir: m.is_dir(), is_file: m.is_file(), mtime: m.modified().ok() },
        Err(_) => MISSING,
    }
}

/// How long the answer for `path` may be kept; `None` when it is too fresh.
fn keep_for(path: &Path, facts: &Facts, now: SystemTime) -> Option<Duration> {
    let ttl = match facts.mtime {
        None => SETTLED_TTL,
        Some(m) => match now.duration_since(m).ok()? {
            age if age >= SETTLED_AFTER => SETTLED_TTL,
            age if age >= QUIET_AFTER => QUIET_TTL,
            _ => return None,
        },
    };
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut hasher);
    let spread = (hasher.finish() % 1000) as f64 / 1000.0;
    Some(ttl.mul_f64(0.5 + spread))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn age(path: &Path, secs: u64) {
        let when = SystemTime::now() - Duration::from_secs(secs);
        fs::File::open(path).unwrap().set_modified(when).unwrap();
    }

    #[test]
    fn without_a_watcher_nothing_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("a.jsonl");
        let stats = QuietStats::default();
        let probe = Probe::new(&stats, true);
        assert!(!probe.is_file(&f));
        fs::write(&f, "x").unwrap();
        assert!(probe.is_file(&f));
        assert_eq!(stats.kept_len(), 0);
    }

    #[test]
    fn a_quiet_answer_is_kept_until_the_watcher_names_the_path() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("a.jsonl");
        fs::write(&f, "x").unwrap();
        age(&f, 2 * 3600);
        let stats = QuietStats::default();
        stats.note_changed(Some(&[]));
        let probe = Probe::new(&stats, true);
        let before = probe.facts(&f);
        age(&f, 5 * 3600);
        assert_eq!(probe.facts(&f), before, "a quiet file is not asked about again");
        assert_ne!(Probe::new(&stats, false).facts(&f), before, "an untrusting probe reads the disk");
        stats.note_changed(Some(std::slice::from_ref(&f)));
        assert_ne!(probe.facts(&f), before);
        age(&f, 9 * 3600);
        stats.note_changed(None);
        assert_eq!(probe.facts(&f), stat(&f), "a possible miss drops everything");
    }

    #[test]
    fn a_new_file_drops_the_answers_for_the_dirs_above_it() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sid/subagents");
        let stats = QuietStats::default();
        stats.note_changed(Some(&[]));
        let probe = Probe::new(&stats, true);
        assert!(!probe.is_dir(&sub));
        fs::create_dir_all(&sub).unwrap();
        assert!(!probe.is_dir(&sub), "absence is remembered");
        stats.note_changed(Some(&[sub.join("agent-1.jsonl")]));
        assert!(probe.is_dir(&sub));
    }

    #[test]
    fn a_recent_file_is_never_kept_and_old_ones_expire_spread_out() {
        let now = SystemTime::now();
        let at = |secs| Facts {
            is_dir: false,
            is_file: true,
            mtime: Some(now - Duration::from_secs(secs)),
        };
        let p = Path::new("/a");
        assert_eq!(keep_for(p, &at(60), now), None);
        let quiet = keep_for(p, &at(2 * 3600), now).unwrap();
        assert!(quiet >= QUIET_TTL / 2 && quiet < QUIET_TTL * 3 / 2);
        let settled: std::collections::HashSet<Duration> = (0..50)
            .map(|i| keep_for(Path::new(&format!("/{i}")), &MISSING, now).unwrap())
            .collect();
        assert!(settled.len() > 40, "expiries are spread per path");
    }
}
