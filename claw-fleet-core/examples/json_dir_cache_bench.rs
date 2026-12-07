//! Per-round cost of the session-title / session-mark indexes over the real
//! `~/.fleet` dirs with nothing changing, as the desktop's rescan pays it.
//!
//! - full listing: what every gate re-validation cost before (one `lstat`
//!   per file, nothing re-read), and what still runs every `GATE_FULL_EVERY`;
//! - old gated round: `load()` (a copy of the listing) + a fresh `HashMap`;
//! - new gated round: `DerivedIndex::get` (the cached map, shared);
//! - re-validation: one `stat` of the dir, what now runs every
//!   `GATE_CHECK_EVERY`.
//!
//! `cargo run -p claw-fleet-core --example json_dir_cache_bench [--release]`
use claw_fleet_core::json_dir_cache::{self, DerivedIndex, JsonDirCache};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

fn per_round(rounds: u32, mut f: impl FnMut()) -> f64 {
    let t = Instant::now();
    for _ in 0..rounds {
        f();
    }
    t.elapsed().as_secs_f64() * 1e3 / rounds as f64
}

fn main() {
    let home = PathBuf::from(std::env::var("HOME").unwrap()).join(".fleet");
    for name in ["session-title", "session-mark"] {
        let dir = home.join(name);
        let cache: JsonDirCache<serde_json::Value> = JsonDirCache::new();
        let t = Instant::now();
        let n = cache.load_versioned(&dir).1.len();
        println!("{name}: {n} records, cold load {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
        let full = per_round(10, || {
            cache.load_versioned(&dir);
        });
        println!("  full listing (ungated, all cached): {full:.1} ms");

        json_dir_cache::gate_dir(&dir);
        cache.load_versioned(&dir);
        let old = per_round(50, || {
            let m: HashMap<String, serde_json::Value> = cache.load(&dir).into_iter().collect();
            std::hint::black_box(m);
        });
        let index: DerivedIndex<HashMap<String, serde_json::Value>> = DerivedIndex::new();
        let new = per_round(10_000, || {
            let m = index.get(&cache, &dir, |l| l.iter().cloned().collect());
            std::hint::black_box(m);
        });
        let check = per_round(10_000, || {
            std::hint::black_box(std::fs::metadata(&dir).and_then(|m| m.modified()).ok());
        });
        println!("  old gated round (load clone + HashMap): {old:.3} ms");
        println!("  new gated round (DerivedIndex hit):     {new:.4} ms");
        println!("  re-validation (stat of the dir):        {check:.4} ms");
    }
}
