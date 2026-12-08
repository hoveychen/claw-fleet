//! Per-call cost of the task rail's sub-task list and of the incognito marker
//! lookups a claude scan makes, against the real `~/.fleet`.
//!
//!     cargo run -p claw-fleet-core --example subtask_recovery_bench -- <coordinator-id> [rounds]
//!
//! Each step runs twice: ungated (a process with no `~/.fleet` watcher — the
//! code path every call took before the dirs were gated for these readers)
//! and gated (the desktop, which watches `json_dir_cache::gateable_dirs`).
//! Nothing writes the gated dirs during the run, so no watcher is needed to
//! keep the gated numbers honest. Read-only apart from the verdict cache the
//! list path keeps, exactly as the desktop does.

use std::time::Instant;

fn time<T>(rounds: usize, mut f: impl FnMut() -> T) -> (f64, T) {
    let mut last = f(); // warm-up: first full listing of every dir
    let t = Instant::now();
    for _ in 0..rounds {
        last = f();
    }
    (t.elapsed().as_secs_f64() * 1000.0 / rounds as f64, last)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let coordinator = args.next().expect("usage: subtask_recovery_bench <coordinator-id> [rounds]");
    let rounds: usize = args.next().map(|r| r.parse().unwrap()).unwrap_or(10);
    let ids: Vec<String> = claw_fleet_core::launch_spec::registry().keys().cloned().collect();
    println!(
        "profile {}, {} launch notes, {rounds} rounds",
        if cfg!(debug_assertions) { "debug" } else { "release" },
        ids.len()
    );

    let mut report = |label: &str| {
        let (graph_ms, _) = time(rounds, claw_fleet_core::task_model::TaskGraph::load_shared);
        let (list_ms, rows) =
            time(rounds, || claw_fleet_core::subtask_recovery::descendants_of(&coordinator));
        let (incog_ms, hits) = time(rounds, || {
            ids.iter()
                .filter(|id| claw_fleet_core::incognito::projects_dir(id).is_some())
                .count()
        });
        println!(
            "{label:>8}: TaskGraph::load_shared {graph_ms:>9.2} ms | descendants_of {list_ms:>9.2} ms ({} rows) | incognito::projects_dir x{} {incog_ms:>9.2} ms ({hits} incognito)",
            rows.len(),
            ids.len()
        );
    };
    report("ungated");
    for d in claw_fleet_core::json_dir_cache::gateable_dirs() {
        claw_fleet_core::json_dir_cache::gate_dir(&d);
    }
    report("gated");
}
