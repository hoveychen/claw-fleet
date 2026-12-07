//! CPU benchmarks for two desktop poll paths that dominated a 2026-12-07
//! profile: `parked::session_pid` (falls through to agy's run records) and
//! `proc_runner::list_procs_in` plus the JSON the desktop hands its webview.
//!
//! Ignored by default — run explicitly:
//!
//! ```sh
//! cargo test -p claw-fleet-core --test perf_liveness_and_procs -- --ignored --nocapture --test-threads=1
//! ```
//!
//! `PERF_PROCS_SRC=<dir>` points the procs bench at a real `~/.fleet/procs`
//! (only its `*.json` records are copied); otherwise it synthesises
//! `PERF_PROCS_COUNT` (default 15000) records.
//!
//! Timing is the calling thread's CPU time (`CLOCK_THREAD_CPUTIME_ID`), not
//! wall-clock, so a busy machine does not inflate the numbers.

use std::fs;
use std::path::{Path, PathBuf};

fn thread_cpu_ns() -> u128 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid out-pointer, valid clock id.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    ts.tv_sec as u128 * 1_000_000_000 + ts.tv_nsec as u128
}

/// Mean CPU microseconds per call over `n` calls.
fn cpu_us_per_call(n: u32, mut f: impl FnMut()) -> f64 {
    let t0 = thread_cpu_ns();
    for _ in 0..n {
        f();
    }
    (thread_cpu_ns() - t0) as f64 / 1000.0 / n as f64
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "fleet-perf-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A dead pid: far above any real pid range on macOS/Linux defaults.
const DEAD_PID: u32 = 4_000_000;

/// ~34 KB of agy stream-json, the median `.out` size on the profiled machine
/// (13 MB over 378 files).
fn synthetic_out(conv: &str) -> String {
    let mut s = format!("{{\"event\":\"init\",\"conversation_id\":\"{conv}\"}}\n");
    let filler = "x".repeat(200);
    for i in 0..140 {
        s.push_str(&format!(
            "{{\"event\":\"step\",\"step_update\":{{\"state\":\"done\",\"step_type\":\"tool\",\"index\":{i},\"text\":\"{filler}\"}}}}\n"
        ));
    }
    s
}

fn write_run(dir: &Path, run_id: &str, conv: &str, pid: u32, ended: bool) {
    let mut meta = serde_json::json!({
        "runId": run_id,
        "kind": "new",
        "workspace": "/ws/perf",
        "prompt": "p",
        "startedMs": 1_700_000_000_000u64,
        "pid": pid,
        "conversationId": conv,
    });
    if ended {
        meta["endedMs"] = 1_700_000_100_000u64.into();
        meta["exitCode"] = 0.into();
    }
    fs::write(dir.join(format!("{run_id}.json")), meta.to_string()).unwrap();
    let mut out = synthetic_out(conv);
    if ended {
        out.push_str(&format!(
            "{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"{conv}\",\"status\":\"OK\"}}}}\n"
        ));
    }
    fs::write(dir.join(format!("{run_id}.out")), out).unwrap();
    fs::write(dir.join(format!("{run_id}.err")), "").unwrap();
}

#[test]
#[ignore]
fn perf_session_pid_with_400_agy_runs() {
    let home = scratch("agy");
    // SAFETY: this test binary runs the bench single-threaded.
    unsafe { std::env::set_var("FLEET_HOME", &home) };
    let runs = home.join(".fleet").join("agy-runs");
    fs::create_dir_all(&runs).unwrap();
    for i in 0..399 {
        write_run(&runs, &format!("run-{i:04}"), &format!("conv-{i:04}"), DEAD_PID, true);
    }
    // One agy turn still in flight, owned by this (live) test process.
    let me = std::process::id();
    write_run(&runs, "run-live", "conv-live", me, false);

    // A Claude session Fleet spawned whose process has since exited: the
    // launch note names a dead pid, so the Claude lookup comes back empty.
    claw_fleet_core::launch_spec::note_spawn(
        "claude-dead",
        claw_fleet_core::launch_spec::Spawn {
            source: "claude",
            kind: claw_fleet_core::launch_spec::SpawnKind::New,
            workspace: "/ws/perf",
            pid: Some(DEAD_PID),
            parent: None,
            transcript: None,
        },
    );

    // Real records are old; let the fixtures age past any "modified just
    // now, re-read to be safe" window so the bench measures the steady state.
    std::thread::sleep(std::time::Duration::from_millis(2100));

    use claw_fleet_core::parked::session_pid;
    assert_eq!(session_pid("claude-dead"), None);
    assert_eq!(session_pid("no-note-at-all"), None);
    assert_eq!(session_pid("conv-live"), Some(me), "live agy turn must be found");
    assert_eq!(session_pid("conv-0007"), None, "ended agy turn is not live");

    let n = 30;
    let claude = cpu_us_per_call(n, || {
        std::hint::black_box(session_pid("claude-dead"));
    });
    let unknown = cpu_us_per_call(n, || {
        std::hint::black_box(session_pid("no-note-at-all"));
    });
    let agy_live = cpu_us_per_call(n, || {
        std::hint::black_box(session_pid("conv-live"));
    });
    let agy_ended = cpu_us_per_call(n, || {
        std::hint::black_box(session_pid("conv-0007"));
    });
    println!("PERF session_pid (400 agy runs, ~34KB .out each), CPU µs/call over {n} calls:");
    println!("PERF   claude session, dead pid in note : {claude:>10.1}");
    println!("PERF   session with no launch note       : {unknown:>10.1}");
    println!("PERF   agy session, live turn            : {agy_live:>10.1}");
    println!("PERF   agy session, ended turn           : {agy_ended:>10.1}");

    let _ = fs::remove_dir_all(&home);
}

fn synthetic_proc(i: usize) -> serde_json::Value {
    serde_json::json!({
        "id": format!("p{i:015x}"),
        "workspacePath": format!("/Users/someone/workspace/project-{}", i % 40),
        "command": format!("cargo test -p claw-fleet-core --lib some_module::tests::case_{i} -- --nocapture 2>&1 | tail -40"),
        "status": "exited",
        "childPid": 30000 + (i % 30000),
        "hostPid": 30000 + (i % 30000),
        "hostStartTime": 1_796_000_000u64 + i as u64,
        "exitCode": 0,
        "startedMs": 1_796_000_000_000u64 + i as u64 * 1000,
        "finishedMs": 1_796_000_000_500u64 + i as u64 * 1000,
        "cols": 200,
        "rows": 50,
    })
}

#[test]
#[ignore]
fn perf_list_procs() {
    let dir = scratch("procs");
    match std::env::var_os("PERF_PROCS_SRC") {
        Some(src) => {
            for e in fs::read_dir(&src).unwrap().flatten() {
                let p = e.path();
                if p.extension().is_some_and(|x| x == "json") {
                    fs::copy(&p, dir.join(p.file_name().unwrap())).unwrap();
                }
            }
        }
        None => {
            let count: usize = std::env::var("PERF_PROCS_COUNT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(15_000);
            for i in 0..count {
                let v = synthetic_proc(i);
                let id = v["id"].as_str().unwrap().to_string();
                fs::write(
                    dir.join(format!("{id}.json")),
                    serde_json::to_string_pretty(&v).unwrap(),
                )
                .unwrap();
            }
        }
    }

    use claw_fleet_core::proc_runner::list_procs_in;
    let first = list_procs_in(&dir);
    let count = first.len();
    let json_len = serde_json::to_vec(&first).unwrap().len();

    let n = 10;
    let load = cpu_us_per_call(n, || {
        std::hint::black_box(list_procs_in(&dir));
    });
    let load_and_json = cpu_us_per_call(n, || {
        let v = list_procs_in(&dir);
        std::hint::black_box(serde_json::to_vec(&v).unwrap());
    });
    println!("PERF list_procs over {count} records ({json_len} bytes of JSON per poll), CPU µs/call over {n} warm calls:");
    println!("PERF   list_procs_in                     : {load:>10.1}");
    println!("PERF   list_procs_in + serde_json::to_vec: {load_and_json:>10.1}");

    // The UI's poll: pass back the version of the last answer.
    use claw_fleet_core::proc_runner::list_procs_in_since;
    let v = list_procs_in_since(&dir, None).version;
    let poll = |label: &str| {
        let us = cpu_us_per_call(n, || {
            let l = list_procs_in_since(&dir, Some(v));
            assert!(l.procs.is_none());
            std::hint::black_box(serde_json::to_vec(&l).unwrap());
        });
        println!("PERF   unchanged poll ({label}) + JSON: {us:>10.1}");
    };
    poll("ungated, fleet serve");
    // The desktop watches the dir and gates the listing on its events.
    claw_fleet_core::json_dir_cache::gate_dir(&dir);
    let _ = list_procs_in_since(&dir, None);
    poll("gated, desktop      ");

    let _ = fs::remove_dir_all(&dir);
}
