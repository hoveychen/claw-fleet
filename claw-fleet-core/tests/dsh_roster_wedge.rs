//! A `dsh web` that stalls on `session/list` gets replaced.
//!
//! On 2026-10-03 and 2026-10-04 a long-lived `dsh web` answered every other RPC
//! in milliseconds but never answered `session/list`. The process was alive, so
//! `ensure_alive` saw nothing wrong, and every roster scan ran into the client's
//! 30s timeout for hours. The roster now treats a stalled `session/list` as a
//! wedge and restarts the server.
//!
//! The fixture (`tests/fixtures/fake-dsh.js`) answers `host.describe` at once
//! — so adoption and health checks pass, as they did for the real wedge — and
//! holds `session/list` for longer than the client waits. The restarted fixture
//! reads its delay afresh, so lowering it mid-test models "a fresh server
//! answers fine".

use std::path::PathBuf;
use std::time::{Duration, Instant};

use claw_fleet_core::agent_source::AgentSource;
use claw_fleet_core::dsh_source::DshSource;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("fake-dsh.js")
}

#[test]
fn a_stalled_session_list_restarts_the_server() {
    if claw_fleet_core::process_util::which("node").is_none() {
        eprintln!("skipped: node not on PATH, the dsh fixture cannot run");
        return;
    }
    let fleet_home = tempfile::tempdir().expect("temp fleet home");
    std::env::set_var("FLEET_HOME", fleet_home.path());
    claw_fleet_core::launch_spec::record("session-fake-slow", None, None);
    std::env::set_var("FLEET_DSH_BIN", fixture());
    std::env::set_var("FAKE_DSH_HISTORY_DELAY_MS", "50");
    // Longer than the client's 30s timeout: the call can only end by stalling.
    std::env::set_var("FAKE_DSH_LIST_DELAY_MS", "120000");

    // Production restarts only after three stalls in a row; one is enough to
    // exercise the restart here.
    claw_fleet_core::dsh_source::set_wedge_stall_streak_for_tests(1);

    let source = DshSource::new();
    // Boot the fixture without touching the roster.
    let _ = source.get_messages_tail("dsh://session-probe", 1);
    let wedged_token = source
        .server_launch_token()
        .expect("the fixture server is up");
    let wedged_port = source.server_port().expect("the fixture server is up");

    // Whatever the restart spawns must answer promptly.
    std::env::set_var("FAKE_DSH_LIST_DELAY_MS", "50");

    let started = Instant::now();
    let stalled = source.scan_sessions();
    let stall_took = started.elapsed();
    assert!(stalled.is_empty(), "a stalled roster yields no rows");
    assert!(
        stall_took < Duration::from_secs(90),
        "the stalled scan should end at the client timeout, took {stall_took:?}"
    );

    // The restart runs on its own thread; wait for it to land.
    let deadline = Instant::now() + Duration::from_secs(120);
    while claw_fleet_core::dsh_source::wedge_restart_in_flight() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(
        !claw_fleet_core::dsh_source::wedge_restart_in_flight(),
        "the wedge restart did not finish within 120s"
    );

    let fresh_token = source
        .server_launch_token()
        .expect("a server is up after the restart");
    assert_ne!(
        fresh_token, wedged_token,
        "the wedged server must have been replaced"
    );

    // The restart asks for the remembered port again, so only the token tells
    // the two servers apart — and the event follower must notice, or it keeps
    // the dead cookie and never publishes the cursor a history read needs.
    let same_port = source.server_port() == Some(wedged_port);
    let history = source.get_messages_tail("dsh://session-fake-slow", 5);

    let started = Instant::now();
    let rows = source.scan_sessions();
    let fresh_took = started.elapsed();
    claw_fleet_core::dsh_source::shutdown();

    assert!(
        same_port,
        "the restart was expected to reuse the port; this test only covers the \
         follower's token check when it does"
    );
    let history = history.expect("history reads work against the replacement server");
    assert!(
        !history.is_empty(),
        "the follower must track the replacement's token"
    );

    assert!(
        fresh_took < Duration::from_secs(5),
        "the replacement answers session/list promptly, took {fresh_took:?}"
    );
    assert!(
        rows.iter().any(|s| s.id.contains("session-fake-slow")),
        "the replacement's roster reaches the scan: {:?}",
        rows.iter().map(|s| &s.id).collect::<Vec<_>>()
    );
}
