//! CPU cost of one desktop rescan round, before and after the pipeline went
//! incremental (plan `session-pipeline-incr`).
//!
//! Builds a synthetic Fleet home with `--sessions` rows (main sessions plus
//! some subagents, launch notes, titles, marks, outcomes and focus records in
//! roughly the proportions of a busy real box), then repeatedly appends one
//! turn to ONE transcript and runs a round. Each step of the round is timed in
//! process CPU (`getrusage(RUSAGE_SELF)`, user + sys), so work a step hands to
//! another thread only counts when it is done synchronously — the usage warm
//! is called in its blocking form for that reason.
//!
//! The "legacy" round replays what `claw-fleet-desktop/src/local_backend.rs`
//! did per fs-watch round before this plan: full Claude scan, merge + enrich of
//! the whole list, serialize + frame every row, clone the list for the tray,
//! warm the usage cache over every row, hand every row to the search indexer,
//! and the post-round drain / auto-resume sweeps.
//!
//! Run (release, one size per process — the caches are process-global):
//!   cargo run --release -p claw-fleet-core --example session_round_bench -- --sessions 1500
//! Options: `--rounds N` (default 15), `--hot-mb M` size of the changed
//! transcript (default 3), `--mobile` also time the phone snapshot slimming,
//! `--skip-legacy` run only the incremental rounds, `--probe-enrich` time each
//! sub-step of an incremental commit on its own (one touched row).

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use claw_fleet_core::session::{self, SessionInfo};
use claw_fleet_core::session_pipeline;
use serde_json::{json, Value};

fn cpu_now() -> Duration {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let tv = |t: libc::timeval| Duration::new(t.tv_sec as u64, (t.tv_usec as u32) * 1000);
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn iso(ms: u64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms as i64)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn encode(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

struct Args {
    sessions: usize,
    rounds: usize,
    hot_mb: usize,
    mobile: bool,
    skip_legacy: bool,
    probe_enrich: bool,
}

fn parse_args() -> Args {
    let mut a = Args {
        sessions: 1500,
        rounds: 15,
        hot_mb: 3,
        mobile: false,
        skip_legacy: false,
        probe_enrich: false,
    };
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < argv.len() {
        let next = || argv.get(i + 1).and_then(|v| v.parse().ok());
        match argv[i].as_str() {
            "--sessions" => {
                a.sessions = next().expect("--sessions N");
                i += 1;
            }
            "--rounds" => {
                a.rounds = next().expect("--rounds N");
                i += 1;
            }
            "--hot-mb" => {
                a.hot_mb = next().expect("--hot-mb M");
                i += 1;
            }
            "--mobile" => a.mobile = true,
            "--skip-legacy" => a.skip_legacy = true,
            "--probe-enrich" => a.probe_enrich = true,
            other => panic!("unknown argument {other}"),
        }
        i += 1;
    }
    a
}

// ── Synthetic home ───────────────────────────────────────────────────────────

struct Synth {
    claude_dir: PathBuf,
    /// The transcript every round appends to.
    hot: PathBuf,
    hot_id: String,
    hot_ws: String,
    turn: u64,
}

fn user_line(id: &str, ws: &str, ts: u64, text: &str, sidechain: bool) -> String {
    json!({
        "type": "user",
        "message": {"role": "user", "content": text},
        "uuid": uuid::Uuid::new_v4().to_string(),
        "timestamp": iso(ts),
        "sessionId": id,
        "cwd": ws,
        "isSidechain": sidechain,
        "entrypoint": "claw-fleet-newsession",
    })
    .to_string()
}

fn assistant_line(id: &str, ws: &str, ts: u64, text: &str, sidechain: bool) -> String {
    json!({
        "type": "assistant",
        "message": {
            "id": format!("msg_{}", uuid::Uuid::new_v4().simple()),
            "type": "message",
            "role": "assistant",
            "model": "claude-opus-5-5",
            "content": [{"type": "text", "text": text}],
            "stop_reason": "end_turn",
            "usage": {
                "input_tokens": 120,
                "output_tokens": 340,
                "cache_read_input_tokens": 18000,
                "cache_creation_input_tokens": 900
            }
        },
        "uuid": uuid::Uuid::new_v4().to_string(),
        "timestamp": iso(ts),
        "sessionId": id,
        "cwd": ws,
        "isSidechain": sidechain,
    })
    .to_string()
}

fn write_transcript(path: &Path, id: &str, ws: &str, turns: usize, text_len: usize, sidechain: bool) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text: String = "lorem ipsum dolor sit amet ".repeat(text_len / 27 + 1);
    let mut out = String::new();
    let base = now_ms() - 3_600_000;
    for t in 0..turns {
        let ts = base + (t as u64) * 1000;
        out.push_str(&user_line(id, ws, ts, "please continue with the next step", sidechain));
        out.push('\n');
        out.push_str(&assistant_line(id, ws, ts + 500, &text[..text_len], sidechain));
        out.push('\n');
    }
    fs::write(path, out).unwrap();
}

fn build_home(root: &Path, total_rows: usize, hot_mb: usize) -> Synth {
    let home = root.join("home");
    let fleet = home.join(".fleet");
    let claude_dir = home.join(".claude");
    let projects = claude_dir.join("projects");
    let specs = fleet.join("launch-spec");
    let progress = fleet.join("task-progress");
    for d in [&projects, &specs, &progress] {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(fleet.join("hooks.jsonl"), "").unwrap();

    let workspaces: Vec<String> = (0..20)
        .map(|k| {
            let w = root.join("ws").join(format!("proj{k}"));
            fs::create_dir_all(&w).unwrap();
            w.to_string_lossy().into_owned()
        })
        .collect();

    let mains = total_rows * 5 / 6;
    let subs = total_rows - mains;
    let spawned_at = now_ms() - 3_600_000;
    let mut hot = None;
    for i in 0..mains {
        let id = uuid::Uuid::new_v4().to_string();
        let ws = &workspaces[i % workspaces.len()];
        let dir = projects.join(encode(ws));
        let transcript = dir.join(format!("{id}.jsonl"));
        if i == 0 {
            // ~2.6KB per turn at this text length.
            let turns = (hot_mb * 1024 * 1024) / 2600;
            write_transcript(&transcript, &id, ws, turns.max(12), 2000, false);
            hot = Some((transcript.clone(), id.clone(), ws.clone()));
        } else {
            write_transcript(&transcript, &id, ws, 12, 600, false);
        }
        if i < subs {
            let sub_dir = dir.join(&id).join("subagents");
            let agent = format!("agent-{}", &uuid::Uuid::new_v4().simple().to_string()[..16]);
            write_transcript(&sub_dir.join(format!("{agent}.jsonl")), &agent, ws, 3, 400, true);
            fs::write(
                sub_dir.join(format!("{agent}.meta.json")),
                r#"{"agentType":"general-purpose","description":"look around"}"#,
            )
            .unwrap();
        }
        let note = json!({
            "source": "claude",
            "workspace": ws,
            "transcript": transcript.to_string_lossy(),
            "entrypoint": "claw-fleet-newsession",
            "last_spawn_at_ms": spawned_at,
        });
        fs::write(specs.join(format!("{id}.json")), note.to_string()).unwrap();
        if i % 2 == 0 {
            claw_fleet_core::session_title::set_title(&id, ws, Some(format!("Task {i}"))).unwrap();
        }
        if i % 4 == 0 {
            claw_fleet_core::session_mark::set_mark(
                &id,
                ws,
                Some(claw_fleet_core::session_mark::SessionMark::Done),
            )
            .unwrap();
            claw_fleet_core::task_outcome::set_outcome(
                &id,
                ws,
                Some(claw_fleet_core::task_outcome::TaskOutcome::Completed),
                "",
                true,
            )
            .unwrap();
            let rec = json!({
                "workspacePath": ws,
                "planId": format!("plan-{i}"),
                "currentTask": "**P1** — do it",
                "updated": spawned_at,
            });
            fs::write(progress.join(format!("{id}.json")), rec.to_string()).unwrap();
        }
    }
    // Launch notes of sessions long gone, ~5x the live ones (a real box keeps
    // every note it ever wrote): half Claude with a cleaned-up transcript, half
    // Codex.
    for i in 0..mains * 5 {
        let id = uuid::Uuid::new_v4().to_string();
        let ws = &workspaces[i % workspaces.len()];
        let note = if i % 2 == 0 {
            json!({
                "source": "claude",
                "workspace": ws,
                "transcript": projects.join(encode(ws)).join(format!("{id}.jsonl")).to_string_lossy(),
            })
        } else {
            json!({"source": "codex", "workspace": ws})
        };
        fs::write(specs.join(format!("{id}.json")), note.to_string()).unwrap();
    }

    let (hot, hot_id, hot_ws) = hot.unwrap();
    Synth {
        claude_dir,
        hot,
        hot_id,
        hot_ws,
        turn: 0,
    }
}

impl Synth {
    /// Append one finished turn to the hot transcript.
    fn touch(&mut self) {
        self.turn += 1;
        let ts = now_ms();
        let mut f = OpenOptions::new().append(true).open(&self.hot).unwrap();
        let text = format!("turn {} {}", self.turn, "x".repeat(800));
        writeln!(f, "{}", user_line(&self.hot_id, &self.hot_ws, ts, "go on", false)).unwrap();
        writeln!(f, "{}", assistant_line(&self.hot_id, &self.hot_ws, ts + 1, &text, false)).unwrap();
        f.sync_all().ok();
    }
}

// ── Timing ───────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Steps {
    order: Vec<&'static str>,
    samples: HashMap<&'static str, Vec<Duration>>,
}

impl Steps {
    fn time<T>(&mut self, name: &'static str, f: impl FnOnce() -> T) -> T {
        let start = cpu_now();
        let out = f();
        let took = cpu_now().saturating_sub(start);
        if !self.order.contains(&name) {
            self.order.push(name);
        }
        self.samples.entry(name).or_default().push(took);
        out
    }

    fn median(v: &[Duration]) -> Duration {
        let mut v = v.to_vec();
        v.sort();
        v[v.len() / 2]
    }

    fn report(&self, title: &str, skip_warmup: usize) {
        println!("\n{title}  (median CPU ms per round, {} rounds)", self.samples.values().next().map_or(0, |v| v.len() - skip_warmup));
        let mut total = Duration::ZERO;
        for name in &self.order {
            let v = &self.samples[name][skip_warmup..];
            let m = Self::median(v);
            total += m;
            println!("  {:<28} {:>9.3}", name, m.as_secs_f64() * 1000.0);
        }
        println!("  {:<28} {:>9.3}", "TOTAL (sum of medians)", total.as_secs_f64() * 1000.0);
    }
}

// ── Legacy round ─────────────────────────────────────────────────────────────

struct Legacy {
    cache: session::ScanCache,
    store: Arc<Mutex<Vec<SessionInfo>>>,
    tracker: claw_fleet_core::session_delta::DeltaTracker,
    index: claw_fleet_core::search_index::SearchIndex,
    ar_last: Arc<Mutex<HashMap<String, Instant>>>,
    ar_inflight: Arc<AtomicUsize>,
    ar_fail: Arc<Mutex<HashMap<String, u32>>>,
    ar_se: Arc<Mutex<HashMap<String, u32>>>,
}

impl Legacy {
    fn round(&mut self, claude_dir: &Path, steps: &mut Steps, mobile: bool) {
        let scanned = steps.time("scan (claude)", || {
            session::scan_claude_sessions(claude_dir, &self.cache)
        });
        let merged = steps.time("merge + enrich", || {
            let mut s = scanned;
            session::promote_delegating_parents(&mut s);
            session::aggregate_subagent_rollup(&mut s);
            session::enrich_all(&mut s);
            session::sort_sessions(&mut s);
            let outcome_tags: HashMap<String, Vec<String>> = HashMap::new();
            for sess in &mut s {
                if let Some(tags) = outcome_tags.get(&sess.id) {
                    sess.last_outcome = Some(tags.clone());
                }
            }
            *self.store.lock().unwrap() = s.clone();
            s
        });
        let rows = steps.time("serialize + frame", || {
            claw_fleet_core::fresh_spawns::observe(&merged);
            let overlaid = claw_fleet_core::fresh_spawns::overlay(&merged);
            let list = overlaid.as_deref().unwrap_or(&merged);
            let rows: Vec<Value> = list.iter().filter_map(|s| serde_json::to_value(s).ok()).collect();
            let _ = self.tracker.frame(&rows);
            rows
        });
        steps.time("tray model", || {
            let cached = merged.to_vec();
            let active: Vec<SessionInfo> = cached
                .iter()
                .filter(|s| s.status != session::SessionStatus::Idle)
                .cloned()
                .collect();
            std::hint::black_box((cached, active));
        });
        if mobile {
            steps.time("mobile slim", || {
                let slim = claw_fleet_core::mobile_relay::slim_sessions_snapshot(&Value::Array(rows));
                std::hint::black_box(slim.to_string());
            });
        }
        steps.time("usage warm", || {
            claw_fleet_core::today_usage::warm_usage_cache_blocking(&merged);
        });
        steps.time("search index", || {
            let req: Vec<(String, String)> =
                merged.iter().map(|s| (s.jsonl_path.clone(), s.id.clone())).collect();
            self.index.index_batch(&req);
            let live: HashSet<String> = req.iter().map(|(p, _)| p.clone()).collect();
            let _ = self.index.cleanup_stale(&live);
        });
        steps.time("drain + auto-resume", || {
            claw_fleet_core::headless_runtime::maybe_fire_auto_resume(
                &self.store,
                &self.ar_last,
                &self.ar_inflight,
                &self.ar_fail,
                &self.ar_se,
            );
            claw_fleet_core::headless_runtime::maybe_drain_pending_messages(&self.store);
        });
    }
}

// ── Incremental round ────────────────────────────────────────────────────────

/// What the desktop does per fs-watch round now: rescan the reported
/// transcript plus the time-sensitive Claude rows by path, splice them in,
/// enrich and frame just the touched rows, and hand only those downstream.
struct Incremental {
    cache: session::ScanCache,
    store: Arc<Mutex<Vec<SessionInfo>>>,
    tracker: claw_fleet_core::session_delta::DeltaTracker,
    index: claw_fleet_core::search_index::SearchIndex,
    ar_last: Arc<Mutex<HashMap<String, Instant>>>,
    ar_inflight: Arc<AtomicUsize>,
    ar_fail: Arc<Mutex<HashMap<String, u32>>>,
    ar_se: Arc<Mutex<HashMap<String, u32>>>,
    /// The phone's per-row mirror and the delta baseline an online phone
    /// holds (`mobile_relay::publish_session_rows`).
    mirror: claw_fleet_core::mobile_relay::SessionsMirror,
    phone_baseline: HashMap<String, u64>,
}

impl Incremental {
    /// The calibration round, also the first one: the legacy full path.
    fn full(&mut self, claude_dir: &Path) {
        let mut s = session::scan_claude_sessions(claude_dir, &self.cache);
        let change = session_pipeline::commit_full(&mut s, &HashMap::new());
        let _ = session_pipeline::frame_round(&mut self.tracker, &s, &change);
        self.phone_baseline = self.mirror.sync(self.tracker.iter_rows()).baseline();
        claw_fleet_core::today_usage::warm_usage_cache_blocking(&s);
        let req: Vec<(String, String)> = s.iter().map(|s| (s.jsonl_path.clone(), s.id.clone())).collect();
        self.index.index_batch(&req);
        *self.store.lock().unwrap() = s;
    }

    fn round(&mut self, claude_dir: &Path, changed: &Path, steps: &mut Steps, mobile: bool) {
        let scan = steps.time("scan (claude paths)", || {
            let changed: HashSet<PathBuf> = [changed.to_path_buf()].into();
            let paths = {
                let list = self.store.lock().unwrap();
                session_pipeline::claude_round_paths(&list, &changed)
            };
            session::scan_claude_paths(claude_dir, &self.cache, &paths)
        });
        let change = steps.time("merge + enrich", || {
            let mut list = self.store.lock().unwrap();
            let input = session_pipeline::RoundInput {
                paths: Some(scan),
                ..Default::default()
            };
            session_pipeline::commit_round(&mut list, input, &HashMap::new(), now_ms())
        });
        steps.time("serialize + frame", || {
            let list = self.store.lock().unwrap();
            let _ = session_pipeline::frame_round(&mut self.tracker, &list, &change);
        });
        let touched: Vec<SessionInfo> = {
            let list = self.store.lock().unwrap();
            change.touched_rows(&list).cloned().collect()
        };
        steps.time("tray model", || {
            let list = self.store.lock().unwrap();
            let active: Vec<SessionInfo> = list
                .iter()
                .filter(|s| s.status != session::SessionStatus::Idle)
                .cloned()
                .collect();
            std::hint::black_box(active);
        });
        if mobile {
            // What an online phone costs per round: mirror the framed rows,
            // diff against its baseline and serialize the delta frame.
            steps.time("mobile slim", || {
                let pick = self.mirror.sync(self.tracker.iter_rows());
                let (upsert, remove) = pick.diff(&self.phone_baseline);
                let frame = serde_json::json!({
                    "event": "sessions_delta", "upsert": upsert, "remove": remove
                });
                std::hint::black_box(frame.to_string());
                self.phone_baseline = pick.baseline();
            });
        }
        steps.time("usage warm", || {
            claw_fleet_core::today_usage::warm_usage_rows_blocking(&touched);
        });
        steps.time("search index", || {
            let req: Vec<(String, String)> =
                touched.iter().map(|s| (s.jsonl_path.clone(), s.id.clone())).collect();
            self.index.index_batch(&req);
        });
        steps.time("drain + auto-resume", || {
            claw_fleet_core::headless_runtime::maybe_fire_auto_resume(
                &self.store,
                &self.ar_last,
                &self.ar_inflight,
                &self.ar_fail,
                &self.ar_se,
            );
            claw_fleet_core::headless_runtime::maybe_drain_pending_messages(&self.store);
        });
    }
}

/// Median CPU of `f` over `n` calls, in ms.
fn probe(n: usize, mut f: impl FnMut()) -> f64 {
    let mut v: Vec<Duration> = (0..n)
        .map(|_| {
            let t = cpu_now();
            f();
            cpu_now() - t
        })
        .collect();
    v.sort();
    v[v.len() / 2].as_secs_f64() * 1000.0
}

/// Each sub-step of `session_pipeline::commit_round`, timed alone against the
/// full list with one touched row: which of them still scale with the list.
fn probe_enrich(list: &[SessionInfo], hot_id: &str) {
    let n = 40;
    let one = || -> Vec<SessionInfo> { list.iter().filter(|s| s.id == hot_id).cloned().collect() };
    type Enr = fn(&mut [SessionInfo]);
    let enrichers: [(&str, Enr); 10] = [
        ("incognito", claw_fleet_core::incognito::enrich_sessions),
        ("handoff", claw_fleet_core::handoff::enrich_sessions),
        ("task_model", claw_fleet_core::task_model::enrich_sessions),
        ("watch", claw_fleet_core::watch::enrich_sessions),
        ("session_mark", claw_fleet_core::session_mark::enrich_sessions),
        ("task_outcome", claw_fleet_core::task_outcome::enrich_sessions),
        ("session_title", claw_fleet_core::session_title::enrich_sessions),
        ("pending_message", claw_fleet_core::pending_message::enrich_sessions),
        ("remote_disconnect", claw_fleet_core::remote_disconnect::enrich_sessions),
        ("mirror_guard", claw_fleet_core::mirror_guard::enrich_sessions),
    ];
    println!("\nPROBE: commit_round sub-steps, {} rows, 1 touched (median CPU ms)", list.len());
    for (name, f) in enrichers {
        let ms = probe(n, || {
            let mut rows = one();
            f(&mut rows);
        });
        println!("  enrich {name:<20} {ms:>8.3}");
    }
    let hot = list.iter().find(|s| s.id == hot_id).unwrap();
    let tops: HashSet<String> = hot
        .task_id
        .iter()
        .map(|t| hot.parent_task_id.clone().unwrap_or_else(|| t.clone()))
        .collect();
    let mut copy = list.to_vec();
    let ms = probe(n, || {
        claw_fleet_core::task_model::enrich_summaries_for(&mut copy, &tops);
    });
    println!("  enrich_summaries_for ({} tops) {ms:>8.3}", tops.len());
    let ms = probe(n, || session::sort_sessions(&mut copy));
    println!("  sort_sessions                {ms:>8.3}");
    let ms = probe(n, || {
        let pos: HashMap<String, usize> =
            copy.iter().enumerate().map(|(i, s)| (s.jsonl_path.clone(), i)).collect();
        std::hint::black_box(pos);
    });
    println!("  path->index map              {ms:>8.3}");
    let ms = probe(n, || {
        let fam: Vec<SessionInfo> = copy.iter().filter(|s| s.id == hot_id).cloned().collect();
        let mut fam = fam;
        session::promote_delegating_parents(&mut fam);
        session::aggregate_subagent_rollup(&mut fam);
    });
    println!("  family rollup                {ms:>8.3}");
    let ms = probe(n, || {
        let _ = session_pipeline::commit_round(&mut copy, Default::default(), &HashMap::new(), now_ms());
    });
    println!("  commit_round (empty input)   {ms:>8.3}");
    let hot_paths = session_pipeline::claude_round_paths(list, &HashSet::new());
    println!("  hot-set paths (no event)     {:>8}", hot_paths.len());
    let mut touched = 0;
    let ms = probe(n, || {
        let input = session_pipeline::RoundInput {
            paths: Some(session::PathScan {
                upserts: vec![hot.clone()],
                removed_paths: Vec::new(),
            }),
            ..Default::default()
        };
        touched = session_pipeline::commit_round(&mut copy, input, &HashMap::new(), now_ms())
            .touched
            .len();
    });
    println!("  commit_round (1 upsert)      {ms:>8.3}  ({touched} touched)");
}

fn main() {
    let args = parse_args();
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    // Before any core call: every path helper reads these.
    std::env::set_var("FLEET_HOME", &home);
    std::env::set_var("HOME", &home);
    std::env::set_var("CLAUDE_CONFIG_DIR", home.join(".claude"));

    let t = Instant::now();
    let mut synth = build_home(root.path(), args.sessions, args.hot_mb);
    // The desktop gates these dirs behind its ~/.fleet watcher
    // (`fleet_dir_gate`); this process writes nothing to them during the run.
    for d in claw_fleet_core::json_dir_cache::gateable_dirs() {
        claw_fleet_core::json_dir_cache::gate_dir(&d);
    }
    println!(
        "built {} rows (hot transcript {} KB) in {:.1}s; profile: {}",
        args.sessions,
        fs::metadata(&synth.hot).unwrap().len() / 1024,
        t.elapsed().as_secs_f64(),
        if cfg!(debug_assertions) { "debug" } else { "release" }
    );

    let warmup = 3;
    let mut legacy = Legacy {
        cache: session::ScanCache::new(),
        store: Arc::new(Mutex::new(Vec::new())),
        tracker: claw_fleet_core::session_delta::DeltaTracker::new(),
        index: claw_fleet_core::search_index::SearchIndex::open_at(&root.path().join("search.db"))
            .unwrap(),
        ar_last: Default::default(),
        ar_inflight: Default::default(),
        ar_fail: Default::default(),
        ar_se: Default::default(),
    };
    let mut steps = Steps::default();
    let legacy_rounds = if args.skip_legacy { 0 } else { warmup + args.rounds };
    for _ in 0..legacy_rounds {
        synth.touch();
        std::thread::sleep(Duration::from_millis(5));
        legacy.round(&synth.claude_dir, &mut steps, args.mobile);
    }
    if !args.skip_legacy {
        let rows = legacy.store.lock().unwrap().len();
        steps.report(&format!("LEGACY round, {rows} rows"), warmup);
    }
    let legacy_snapshot = legacy.store.lock().unwrap().clone();
    drop(legacy);

    // Same home, fresh caches: the incremental round starts the way the
    // desktop does, from one full round.
    let mut inc = Incremental {
        cache: session::ScanCache::new(),
        store: Arc::new(Mutex::new(Vec::new())),
        tracker: claw_fleet_core::session_delta::DeltaTracker::new(),
        index: claw_fleet_core::search_index::SearchIndex::open_at(&root.path().join("search-inc.db"))
            .unwrap(),
        ar_last: Default::default(),
        ar_inflight: Default::default(),
        ar_fail: Default::default(),
        ar_se: Default::default(),
        mirror: claw_fleet_core::mobile_relay::SessionsMirror::new(),
        phone_baseline: HashMap::new(),
    };
    inc.full(&synth.claude_dir);
    let mut steps = Steps::default();
    for _ in 0..(warmup + args.rounds) {
        synth.touch();
        std::thread::sleep(Duration::from_millis(5));
        inc.round(&synth.claude_dir, &synth.hot.clone(), &mut steps, args.mobile);
    }
    let rows = inc.store.lock().unwrap().len();
    steps.report(&format!("INCREMENTAL round, {rows} rows"), warmup);
    if args.probe_enrich {
        let list = inc.store.lock().unwrap().clone();
        probe_enrich(&list, &synth.hot_id);
    }

    // The incremental list must be the list a full round would build now.
    let mut full = session::scan_claude_sessions(&synth.claude_dir, &inc.cache);
    session_pipeline::commit_full(&mut full, &HashMap::new());
    let inc_list = inc.store.lock().unwrap().clone();
    let strip = |v: &[SessionInfo]| -> Vec<Value> {
        v.iter()
            .map(|s| {
                let mut j = serde_json::to_value(s).unwrap();
                // Speed decays with wall-clock time between the two derivations.
                for k in ["tokenSpeed", "agentTokenSpeed", "costSpeedUsdPerMin"] {
                    j.as_object_mut().unwrap().remove(k);
                }
                j
            })
            .collect()
    };
    let same = strip(&full) == strip(&inc_list);
    println!(
        "\nincremental list == full rebuild: {same} ({} vs {} rows; legacy run ended with {})",
        inc_list.len(),
        full.len(),
        legacy_snapshot.len()
    );
    if !same {
        let a = strip(&full);
        let b = strip(&inc_list);
        for (x, y) in a.iter().zip(b.iter()) {
            if x != y {
                println!("first diff:\n full: {x}\n inc:  {y}");
                break;
            }
        }
    }
}
