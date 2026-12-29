//! What each periodic sweep of a quiet desktop asks the disk for.
//!
//! Runs every sweep the desktop repeats on a timer against the real home (or
//! `FLEET_HOME`), several times, with the `~/.fleet` dirs gated as the desktop
//! gates them, and prints wall time and bytes this process read from disk per
//! run. To count the `stat`/`open`/`opendir` calls as well, preload an
//! interposer that dumps and clears its counters when `/__mark__/<name>` is
//! opened.
//!
//! Run: `cargo run -p claw-fleet-core --example idle_sweep_probe -- [rounds]`

use std::time::Instant;

use claw_fleet_core::{
    agent_source, artifacts, decision_history, json_dir_cache, library, library_index,
};

#[cfg(target_os = "macos")]
fn disk_read() -> u64 {
    let mut ri: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V4,
            &mut ri as *mut _ as *mut libc::rusage_info_t,
        )
    };
    if rc == 0 {
        ri.ri_diskio_bytesread
    } else {
        0
    }
}

#[cfg(not(target_os = "macos"))]
fn disk_read() -> u64 {
    0
}

fn timed(name: &str, round: usize, f: impl FnOnce() -> usize) {
    let (t, d) = (Instant::now(), disk_read());
    let n = f();
    let mb = disk_read().saturating_sub(d) as f64 / 1e6;
    eprintln!("{name} #{round}: {n} items, {:.2}s, {mb:.1} MB from disk", t.elapsed().as_secs_f64());
    let _ = std::fs::File::open(format!("/__mark__/{name}#{round}"));
}

fn main() {
    let rounds: usize = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(3);
    for d in json_dir_cache::gateable_dirs() {
        json_dir_cache::gate_dir(&d);
    }
    for d in json_dir_cache::gateable_trees() {
        json_dir_cache::gate_tree(&d);
    }
    let sources = agent_source::build_sources();
    // As the desktop's transcript watcher does once it is in place.
    for s in &sources {
        s.note_changed(Some(&[]));
    }
    let roots = library::Roots::home().expect("home");
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    for round in 0..rounds {
        for s in &sources {
            if s.is_available() {
                timed(s.name(), round, || s.scan_sessions().len());
            }
        }
        timed("artifacts", round, || artifacts::list().len());
        timed("library-sync", round, || {
            library_index::LibraryIndex::open_at(&library_index::db_path(&roots))
                .and_then(|i| i.sync(&roots))
                .map(|s| s.scanned)
                .unwrap_or(0)
        });
        timed("decision-stats", round, || {
            let _ = decision_history::compute_stats_for_date(&today);
            0
        });
    }
}
