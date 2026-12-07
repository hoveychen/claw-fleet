//! What the usage warmer costs on the dsh path, with no dsh change and after a
//! one-round roster blip (plan `index-usage-incr` P2).
//!
//! 1. Scans the live dsh roster with the real home (the launch registry that
//!    filters it lives there).
//! 2. Copies `usage-breakdown-cache.json` and `dsh-generation-cost.json` into a
//!    scratch `FLEET_HOME`, so nothing under the real `~/.fleet` is written.
//! 3. Times `warm_usage_rows_blocking` over the dsh rows with nothing changed,
//!    then replays the blip the desktop saw on 2026-12-07: `today_usage` over a
//!    list without the dsh rows, then a warm over the rows coming back.
//! 4. Times `dsh_session_calls` against `session_events` on one session, so
//!    the pricing half (cost-cache load included) can be read off.
//!
//! Run: `cargo run --release -p claw-fleet-core --example dsh_blip_bench`

use std::time::{Duration, Instant};

use claw_fleet_core::agent_source::AgentSource;

fn avg(n: u32, mut f: impl FnMut()) -> Duration {
    let t = Instant::now();
    for _ in 0..n {
        f();
    }
    t.elapsed() / n
}

fn main() {
    let home = std::env::var("HOME").expect("HOME");
    let rows = claw_fleet_core::dsh_source::DshSource::new().scan_sessions();
    println!("dsh rows: {}", rows.len());
    assert!(!rows.is_empty(), "dsh roster empty — is the dsh server up?");

    let scratch = std::env::temp_dir().join(format!("dsh-blip-bench-{}", std::process::id()));
    let fleet = scratch.join(".fleet");
    std::fs::create_dir_all(&fleet).unwrap();
    for f in ["usage-breakdown-cache.json", "dsh-generation-cost.json"] {
        std::fs::copy(format!("{home}/.fleet/{f}"), fleet.join(f)).unwrap();
    }
    std::env::set_var("FLEET_HOME", &scratch);

    use claw_fleet_core::today_usage as tu;
    let t = Instant::now();
    let _ = tu::today_usage(&rows);
    println!("first today_usage (loads cache): {:?}", t.elapsed());

    let steady = avg(20, || tu::warm_usage_rows_blocking(&rows));
    println!("steady warm over {} dsh rows, nothing changed: {steady:?}/call", rows.len());

    let _ = tu::today_usage(&[]);
    let t = Instant::now();
    tu::warm_usage_rows_blocking(&rows);
    println!("warm after a one-round roster blip: {:?}", t.elapsed());

    let big = rows.iter().max_by_key(|r| r.total_input_tokens).unwrap();
    let uri = big.jsonl_path.clone();
    let _ = claw_fleet_core::dsh_cost::dsh_session_calls(&uri);
    let hist = avg(5, || {
        let _ = claw_fleet_core::dsh_source::session_events(&uri);
    });
    let whole = avg(5, || {
        let _ = claw_fleet_core::dsh_cost::dsh_session_calls(&uri);
    });
    println!(
        "one session ({}): history {hist:?}, history+pricing {whole:?}, pricing ≈ {:?}",
        big.id,
        whole.saturating_sub(hist)
    );
    // The smallest session that has spent anything: its history is a page or
    // two, so the cost-cache load is most of what one pricing costs.
    let small = rows
        .iter()
        .filter(|r| r.total_output_tokens > 0)
        .min_by_key(|r| r.total_input_tokens)
        .unwrap();
    let uri = small.jsonl_path.clone();
    let _ = claw_fleet_core::dsh_cost::dsh_session_calls(&uri);
    let mut hist = Duration::ZERO;
    let mut whole = Duration::ZERO;
    for _ in 0..20 {
        hist += avg(1, || {
            let _ = claw_fleet_core::dsh_source::session_events(&uri);
        });
        whole += avg(1, || {
            let _ = claw_fleet_core::dsh_cost::dsh_session_calls(&uri);
        });
    }
    println!(
        "small session ({}): history {:?}, history+pricing {:?} (avg of 20, interleaved)",
        small.id,
        hist / 20,
        whole / 20
    );
    let _ = std::fs::remove_dir_all(&scratch);
}
