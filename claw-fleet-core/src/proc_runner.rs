//! Workspace command runner — user commands launched from the file browser page run
//! under a detached per-command **host process** (`<binary> fleet-proc-host
//! <id>`) instead of inside the desktop app / probe server:
//!
//! * the host owns the pty master, so full-terminal semantics (ansi, raw
//!   mode, interactive stdin) work through xterm.js on the frontend;
//! * the host is `setsid`-detached from its spawner, so commands survive the
//!   desktop app quitting — "runs under a daemon" — and any Fleet process can
//!   re-adopt them later purely through the on-disk registry;
//! * the command itself is spawned as a **session leader on the pty slave**,
//!   so its whole process group can be killed with one `killpg` — no orphan
//!   dev-server children left behind (contrast `session::kill_pid_tree`,
//!   which has to reconstruct the tree from `ps`).
//!
//! Registry layout (flat files, like `task_progress`):
//!   `~/.fleet/procs/<id>.json`  — [`ProcRecord`] metadata (host rewrites it)
//!   `~/.fleet/procs/<id>.out`   — raw pty output bytes (ansi preserved)
//!   `~/.fleet/procs/<id>.sock`  — unix control socket (stdin / resize)
//!   `~/.fleet/procs/<id>.ctl`   — Windows control file (JSON lines, appended
//!                                 by `send_control`, tailed by the host)
//!   `~/.fleet/procs/<id>.err`   — host's own stderr (diagnostics only)
//!
//! **Windows** has no pty/killpg, so the host runs a reduced transport:
//! `cmd /S /C <command>` on plain pipes (stdout+stderr merged into `<id>.out`;
//! commands see a non-TTY, so raw-mode/interactive fidelity is degraded and
//! resize is a logged no-op), stdin arrives via the `<id>.ctl` control file
//! the host tails, and kill is a `taskkill /F /T` on the command's tree.
//!
//! The spawner writes the initial `starting` record, then execs the host with
//! just the id; from that point the **host is the only writer** of the meta
//! file (avoids two-writer races). `list_procs` self-heals records whose host
//! died without writing an exit (kill -9, crash) using pid + start-time
//! identity, mirroring the pid-reuse defence in `permissions_injector`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde::{Deserialize, Serialize};

/// Marker first-arg both binaries (desktop app + fleet CLI) intercept before
/// their normal argv parsing to run [`host_main`] instead.
pub const HOST_ARGV_MARKER: &str = "fleet-proc-host";

/// How much output a fresh terminal attach replays (and the max chunk per
/// output poll).
const OUTPUT_CHUNK: u64 = 256 * 1024;

/// A `starting` record whose host never reported in after this long is
/// considered dead (host crashed before writing the `running` meta).
const STARTING_TIMEOUT_MS: u64 = 15_000;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum ProcStatus {
    Starting,
    /// The host is alive and waiting in the resource queue
    /// ([`crate::resource_queue`]); the command has not been started.
    Queued,
    Running,
    Exited,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct ProcRecord {
    pub id: String,
    pub workspace_path: String,
    pub command: String,
    pub status: ProcStatus,
    /// Pid of the command's shell — also its pgid (it is a session leader).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub child_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub host_pid: Option<u32>,
    /// Start time of the host process — pid-reuse guard for self-healing.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub host_start_time: Option<u64>,
    /// `None` on an exited record means the exit was inferred (host died
    /// without reporting), not observed.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub exit_code: Option<i32>,
    pub started_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub finished_ms: Option<u64>,
    pub cols: u16,
    pub rows: u16,
    /// Present on a job that declared resources (`fleet job run --need …`):
    /// what it needs and how its time in the queue went.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub queue: Option<crate::resource_queue::JobQueue>,
}

/// One incremental read of a proc's pty output. `record` piggybacks the
/// current metadata so the terminal view doesn't need a second poll to learn
/// the proc exited.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct ProcOutputChunk {
    pub data_b64: String,
    pub next_offset: u64,
    pub record: ProcRecord,
}

/// Body of `POST /proc_run`.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SpawnProcRequest {
    pub workspace_path: String,
    pub command: String,
    pub cols: u16,
    pub rows: u16,
}

/// Body of `POST /proc_input`.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProcInputRequest {
    pub id: String,
    pub data_b64: String,
}

/// Body of `POST /proc_resize`.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProcResizeRequest {
    pub id: String,
    pub cols: u16,
    pub rows: u16,
}

/// Body of `POST /proc_clear`. `id` clears one exited proc; otherwise every
/// exited proc (optionally scoped to `workspace_path`) is cleared.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ClearProcRequest {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub workspace_path: Option<String>,
}

/// Control message sent over the per-proc unix socket (JSON lines).
#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "op", rename_all = "lowercase")]
enum ControlMsg {
    Stdin { data_b64: String },
    Resize { cols: u16, rows: u16 },
}

pub fn procs_dir() -> Option<PathBuf> {
    crate::session::real_home_dir().map(|h| h.join(".fleet").join("procs"))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn meta_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}
fn out_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.out"))
}
/// `sockaddr_un` caps a socket path at 104 bytes on macOS (108 on Linux).
const MAX_SOCK_PATH: usize = 100;

/// The control socket of proc `id`: next to its record, unless that path is
/// too long to bind — an incognito session's private store
/// (`~/.fleet/incognito/cfg/<uuid>/fleet-procs`) is — in which case it goes in
/// a short per-user dir under `/tmp`. The socket carries only the id. `/tmp`,
/// not `$TMPDIR`: the host is detached and may not share the spawner's TMPDIR.
fn sock_path(dir: &Path, id: &str) -> PathBuf {
    let beside = dir.join(format!("{id}.sock"));
    if beside.as_os_str().len() <= MAX_SOCK_PATH {
        return beside;
    }
    short_sock_dir().join(format!("{id}.sock"))
}

fn short_sock_dir() -> PathBuf {
    #[cfg(unix)]
    let uid = unsafe { libc::getuid() };
    #[cfg(not(unix))]
    let uid = 0;
    PathBuf::from(format!("/tmp/fleet-proc-{uid}"))
}
/// Windows control transport: `send_control` appends JSON lines here and the
/// host tails it (there is no unix socket to connect to). Defined on every
/// platform so cleanup paths can remove it unconditionally.
fn ctl_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.ctl"))
}
fn err_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.err"))
}

/// Ids embed spawn time + spawner pid + an in-process counter — unique across
/// concurrent spawners without a rand dependency. Kept short: the id is part
/// of the control-socket path, and `sockaddr_un` caps paths at ~104 bytes.
fn gen_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!(
        "p{:x}{:x}{:x}",
        now_ms(),
        std::process::id() & 0xfff,
        seq & 0xff
    )
}

fn read_record(dir: &Path, id: &str) -> Result<ProcRecord, String> {
    let raw =
        fs::read_to_string(meta_path(dir, id)).map_err(|e| format!("no such proc {id}: {e}"))?;
    serde_json::from_str(&raw).map_err(|e| format!("corrupt proc meta {id}: {e}"))
}

fn write_record(dir: &Path, rec: &ProcRecord) -> Result<(), String> {
    let json = serde_json::to_string_pretty(rec).map_err(|e| e.to_string())?;
    let path = meta_path(dir, &rec.id);
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json).map_err(|e| e.to_string())?;
    let res = fs::rename(&tmp, &path).map_err(|e| e.to_string());
    // The desktop gates its listing of this dir on a watcher; tell it now, so
    // a list right after our own write does not wait on the event.
    crate::json_dir_cache::note_changed(&path);
    res
}

fn require_dir() -> Result<PathBuf, String> {
    let dir = procs_dir().ok_or("cannot determine home dir")?;
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    Ok(dir)
}

/// Subdirectory of an incognito session's private config dir holding the
/// procs it starts, so their command and output live and die with the session
/// instead of sitting in the shared [`procs_dir`] that every client lists.
const INCOGNITO_PROCS_SUBDIR: &str = "fleet-procs";

/// The store for procs started on behalf of `owner`: its private dir when it
/// is an incognito session, [`procs_dir`] otherwise. Created if missing.
pub fn require_dir_for(owner: Option<&str>) -> Result<PathBuf, String> {
    let Some(cfg) = owner.and_then(crate::incognito::config_dir) else {
        return require_dir();
    };
    let dir = cfg.join(INCOGNITO_PROCS_SUBDIR);
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    Ok(dir)
}

/// Whether `dir` is an incognito session's private proc store.
pub fn is_private_dir(dir: &Path) -> bool {
    crate::incognito::is_incognito_path(dir)
}

/// The store holding proc `id`: the shared one, else whichever incognito
/// session's private store has it. Falls back to the shared one, so a missing
/// id reports "not found" as before.
pub fn dir_of(id: &str) -> Result<PathBuf, String> {
    let shared = require_dir()?;
    if meta_path(&shared, id).is_file() {
        return Ok(shared);
    }
    Ok(crate::incognito::all_config_dirs()
        .into_iter()
        .map(|d| d.join(INCOGNITO_PROCS_SUBDIR))
        .find(|d| meta_path(d, id).is_file())
        .unwrap_or(shared))
}

// ─────────────────────────────────────────────────────────────────────────────
// Public API — spawn / list / kill / io (callers: LocalBackend + hooks_server)
// ─────────────────────────────────────────────────────────────────────────────

/// The user's login shell, as an absolute path.
///
/// `SHELL` is set by whatever logged the user in — it is *not* exported by the
/// shell itself. A Fleet launched from the Dock or Finder therefore often has no
/// `SHELL` in its environment at all, which is why the filesystem fallback here
/// is load-bearing rather than defensive padding.
fn resolve_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if Path::new("/bin/zsh").exists() {
                "/bin/zsh".into()
            } else {
                "/bin/sh".into()
            }
        })
}

/// What "open a terminal here" runs when the caller names no command.
///
/// Unix: the host execs `<shell> -lc <command>` against a real pty, so
/// re-execing the shell with `-i` is what turns that into an interactive
/// session — prompt, job control, `vim`, all of it. The path is resolved **here**
/// rather than written as `exec "$SHELL" -i`: the inner expansion happens inside
/// the host's own shell, which inherits the same empty `SHELL` and expands it to
/// nothing, and `exec "" -i` dies with `permission denied:` before any prompt
/// appears. See `default_shell_command_names_a_real_shell_not_a_variable`.
///
/// Windows has no ConPTY in this transport (see the module header): the command
/// runs on plain pipes and sees a non-TTY, so `cmd` there gives echoed output
/// and working stdin but no cursor addressing.
pub fn default_shell_command() -> String {
    if cfg!(windows) {
        "cmd".to_string()
    } else {
        format!("exec \"{}\" -i", resolve_shell())
    }
}

/// Whether this spawn request is a bare "give me a shell" that the Terminal feature
/// flag must refuse. Kept as a named predicate so the rule is one testable
/// line: **blank command + flag off**. A named command is never refused — see
/// the comment in [`spawn_proc_in`] for why the flag is not about those.
fn interactive_shell_denied(command: &str, terminal_enabled: bool) -> bool {
    command.trim().is_empty() && !terminal_enabled
}

/// Surfaced verbatim in the terminal panel of whichever client asked, so it
/// names the variable rather than just saying no.
fn terminal_disabled_error() -> String {
    format!(
        "terminal feature is disabled on this host — start Fleet with {}=1 to enable it",
        crate::feature_flags::TERMINAL_ENV
    )
}

/// Spawn `command` at `workspace_path`'s cwd under a detached host process.
/// An empty `command` means [`default_shell_command`], which requires the Terminal
/// feature flag ([`crate::feature_flags::terminal_enabled`]).
/// `host_exe` is the binary to re-exec with the [`HOST_ARGV_MARKER`] argv —
/// callers pass their own `std::env::current_exe()` (both the desktop app and
/// the fleet CLI intercept the marker), so no PATH lookup is involved.
pub fn spawn_proc(
    host_exe: &Path,
    workspace_path: &str,
    command: &str,
    cols: u16,
    rows: u16,
) -> Result<ProcRecord, String> {
    let dir = require_dir()?;
    spawn_proc_in(&dir, host_exe, workspace_path, command, cols, rows)
}

pub fn spawn_proc_in(
    dir: &Path,
    host_exe: &Path,
    workspace_path: &str,
    command: &str,
    cols: u16,
    rows: u16,
) -> Result<ProcRecord, String> {
    spawn_proc_queued_in(dir, host_exe, workspace_path, command, cols, rows, None)
}

/// [`spawn_proc_in`] for a command that declared resources: with `queue` set,
/// the host waits in the resource queue and starts the command only once
/// everything in `queue.needs` is granted to it.
pub fn spawn_proc_queued_in(
    dir: &Path,
    host_exe: &Path,
    workspace_path: &str,
    command: &str,
    cols: u16,
    rows: u16,
    queue: Option<crate::resource_queue::JobQueue>,
) -> Result<ProcRecord, String> {
    // A blank command means "just give me a terminal here" — the caller (a
    // terminal panel) has no business knowing what this host's shell is, and
    // guessing client-side would get Windows wrong.
    //
    // That same blankness is what makes this the one gate the Terminal feature flag
    // needs: it is the only request in the app that means "an interactive shell
    // on this machine, with no command named". Named commands (the clone
    // dialog, the workspace browser page's command panel) keep working with the flag off — they
    // are a narrower capability and the flag is not about them. Gating here
    // rather than in each client's handler is deliberate: all three clients
    // (Tauri command, `/proc_run` route, relay `proc_run`) funnel through this
    // function, so none of them can be the one that forgot.
    if interactive_shell_denied(command, crate::feature_flags::terminal_enabled()) {
        return Err(terminal_disabled_error());
    }
    let command = if command.trim().is_empty() {
        default_shell_command()
    } else {
        command.to_string()
    };
    if !Path::new(workspace_path).is_dir() {
        return Err(format!("workspace path does not exist: {workspace_path}"));
    }

    let rec = ProcRecord {
        id: gen_id(),
        workspace_path: workspace_path.to_string(),
        command: command.clone(),
        status: ProcStatus::Starting,
        child_pid: None,
        host_pid: None,
        host_start_time: None,
        exit_code: None,
        started_ms: now_ms(),
        finished_ms: None,
        cols,
        rows,
        queue,
    };
    write_record(dir, &rec)?;

    let err_file = fs::File::create(err_path(dir, &rec.id))
        .map_err(|e| format!("create host err log: {e}"))?;
    let mut cmd = crate::process_util::command(host_exe);
    cmd.arg(HOST_ARGV_MARKER)
        .arg(&rec.id)
        .env("FLEET_PROCS_DIR", dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(err_file);
    // Detach the host into its own session: killing / quitting the
    // spawner (desktop app, fleet serve) must not take the host down.
    // On Windows there is no setsid analogue and none is needed — a child
    // there is not killed with its parent by default (no job object).
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn proc host {}: {e}", host_exe.display()))?;
    if is_private_dir(dir) {
        crate::log_debug(&format!(
            "proc_runner: spawned host pid={} for incognito proc {}",
            child.id(),
            rec.id
        ));
    } else {
        crate::log_debug(&format!(
            "proc_runner: spawned host pid={} for proc {} ({})",
            child.id(),
            rec.id,
            rec.command
        ));
    }
    // Reap the direct child so it doesn't linger as a zombie; the host
    // keeps running detached regardless.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(rec)
}

/// All known procs, newest first, after self-healing stale `running` /
/// `starting` records whose host died without reporting an exit.
pub fn list_procs() -> Vec<ProcRecord> {
    let Some(dir) = procs_dir() else {
        return Vec::new();
    };
    list_procs_in(&dir)
}

pub fn list_procs_in(dir: &Path) -> Vec<ProcRecord> {
    list_procs_in_since(dir, None).procs.unwrap_or_default()
}

/// One answer to a proc-list poll.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProcListing {
    /// Identifies this listing; pass it back as `since` on the next poll.
    pub version: u64,
    /// Every proc, newest first — or `None` when `since` named the current
    /// version, i.e. nothing changed since the caller's last answer.
    pub procs: Option<Vec<ProcRecord>>,
}

/// [`list_procs`] for a poller: `None` procs when nothing changed since the
/// listing `since` names. The registry only grows (one record per job ever
/// run, 14.6k on the machine profiled 2026-12-07, 8 MB of JSON), and the
/// desktop polls it every 2s, so re-sending an unchanged list was most of
/// what this cost.
pub fn list_procs_since(since: Option<u64>) -> ProcListing {
    let Some(dir) = procs_dir() else {
        return ProcListing {
            version: 0,
            procs: Some(Vec::new()),
        };
    };
    list_procs_in_since(&dir, since)
}

pub fn list_procs_in_since(dir: &Path, since: Option<u64>) -> ProcListing {
    static CACHE: crate::json_dir_cache::JsonDirCache<ProcRecord> =
        crate::json_dir_cache::JsonDirCache::new();
    let (mut version, records) = CACHE.load_versioned(dir);
    // Liveness is not in the files: a host that died without recording its
    // exit still reads as running. Only unfinished records can be stale, and
    // they are few, so they are checked on every poll.
    let mut healed: std::collections::HashMap<String, ProcRecord> =
        std::collections::HashMap::new();
    for (_, rec) in records.iter().filter(|(_, r)| r.status != ProcStatus::Exited) {
        let mut rec = rec.clone();
        if heal_stale(dir, &mut rec) {
            let _ = write_record(dir, &rec);
            healed.insert(rec.id.clone(), rec);
        }
    }
    if !healed.is_empty() {
        // This answer differs from what `version` stands for, and the rewrite
        // gives the next listing a new version: hand out one nobody can hold.
        version = 0;
    }
    if version != 0 && since == Some(version) {
        return ProcListing {
            version,
            procs: None,
        };
    }
    let mut out: Vec<ProcRecord> = records
        .iter()
        .map(|(_, r)| healed.remove(&r.id).unwrap_or_else(|| r.clone()))
        .collect();
    out.sort_by(|a, b| b.started_ms.cmp(&a.started_ms));
    ProcListing {
        version,
        procs: Some(out),
    }
}

/// One proc's current record, self-healed like [`list_procs`] does.
pub fn get_proc(id: &str) -> Result<ProcRecord, String> {
    let dir = dir_of(id)?;
    get_proc_in(&dir, id)
}

pub fn get_proc_in(dir: &Path, id: &str) -> Result<ProcRecord, String> {
    let mut rec = read_record(dir, id)?;
    if heal_stale(dir, &mut rec) {
        let _ = write_record(dir, &rec);
    }
    Ok(rec)
}

/// Path of a proc's raw output log (may not exist yet while starting).
pub fn output_file_in(dir: &Path, id: &str) -> PathBuf {
    out_path(dir, id)
}

/// Whether the process that reported itself as `pid`, started at
/// `start_time`, is still running. The start time defends against pid reuse;
/// without one (it could not be read at the time) only the pid is checked.
/// Shared with the resource queue, whose holders are identified the same way.
pub(crate) fn host_alive(pid: u32, start_time: Option<u64>) -> bool {
    crate::session::is_process_alive(pid)
        && (start_time.is_none() || crate::session::process_start_time(pid) == start_time)
}

/// Whether `rec` claims to be live (not `exited`) but its host process is
/// provably gone. Pure: [`heal_stale`] acts on it, the retention sweep only
/// reads it.
fn host_gone(rec: &ProcRecord) -> bool {
    // Lazy: almost every record on disk is long `Exited`, and probing a pid
    // for each of them on every list poll was measurable.
    let host_alive = || match (rec.host_pid, rec.host_start_time) {
        (Some(pid), start) => host_alive(pid, start),
        (None, _) => false,
    };
    match rec.status {
        ProcStatus::Exited => false,
        // A queued host reports its pid before it starts waiting, so a dead
        // one is as provable as a dead running one.
        ProcStatus::Running | ProcStatus::Queued => !host_alive(),
        ProcStatus::Starting => {
            !host_alive() && now_ms().saturating_sub(rec.started_ms) > STARTING_TIMEOUT_MS
        }
    }
}

/// Returns true (and mutates `rec` to `exited`) when the record claims to be
/// live but its host process is provably gone.
fn heal_stale(dir: &Path, rec: &mut ProcRecord) -> bool {
    if !host_gone(rec) {
        return false;
    }
    // Host died without recording the exit — the command group may still be
    // alive (orphaned); leave it to an explicit kill, but stop reporting the
    // proc as running.
    rec.status = ProcStatus::Exited;
    rec.finished_ms = Some(now_ms());
    let _ = fs::remove_file(sock_path(dir, &rec.id));
    let _ = fs::remove_file(ctl_path(dir, &rec.id));
    true
}

/// Kill the command's whole process group (`killpg`), SIGTERM first with a 2s
/// SIGKILL escalation, or SIGKILL straight away when `force`.
pub fn kill_proc(id: &str, force: bool) -> Result<(), String> {
    let dir = dir_of(id)?;
    kill_proc_in(&dir, id, force)
}

pub fn kill_proc_in(dir: &Path, id: &str, force: bool) -> Result<(), String> {
    let rec = read_record(dir, id)?;
    if rec.status == ProcStatus::Exited {
        return Ok(());
    }
    // Still waiting for its resources: there is no command to signal. Taking
    // the request out of the queue makes the host record the job as cancelled.
    // If it was granted in the meantime, fall through and kill the command.
    if rec.status == ProcStatus::Queued && crate::resource_queue::cancel_request(id).is_ok() {
        return Ok(());
    }
    let Some(pgid) = rec.child_pid else {
        return Err("proc is still starting; try again in a moment".into());
    };
    #[cfg(unix)]
    {
        let target = -(pgid as libc::pid_t);
        let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
        let ret = unsafe { libc::kill(target, signal) };
        if ret != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            // Group already gone; list_procs will self-heal the record.
            return Ok(());
        }
        if !force {
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(2000));
                if unsafe { libc::kill(target, 0) } == 0 {
                    unsafe { libc::kill(target, libc::SIGKILL) };
                }
            });
        }
        Ok(())
    }
    // taskkill /T kills the whole tree under the shell; there is no graceful
    // tier on Windows, so `force` only affects logging. A nonzero exit means
    // the tree was already gone — `list_procs` self-heals the record.
    #[cfg(not(unix))]
    {
        let status = crate::process_util::command("taskkill")
            .args(["/F", "/T", "/PID", &pgid.to_string()])
            .status()
            .map_err(|e| format!("taskkill failed: {e}"))?;
        crate::log_debug(&format!(
            "proc_runner: taskkill /F /T /PID {pgid} (force={force}) -> {status}"
        ));
        Ok(())
    }
}

/// Incremental output read. `offset = None` tails: the first attach replays
/// at most the last [`OUTPUT_CHUNK`] bytes instead of the whole log.
pub fn proc_output(id: &str, offset: Option<u64>) -> Result<ProcOutputChunk, String> {
    let dir = dir_of(id)?;
    proc_output_in(&dir, id, offset)
}

pub fn proc_output_in(
    dir: &Path,
    id: &str,
    offset: Option<u64>,
) -> Result<ProcOutputChunk, String> {
    use std::io::{Read, Seek, SeekFrom};

    let mut record = read_record(dir, id)?;
    if heal_stale(dir, &mut record) {
        let _ = write_record(dir, &record);
    }
    let path = out_path(dir, id);
    let (data, next_offset) = match fs::File::open(&path) {
        Ok(mut f) => {
            let len = f.metadata().map_err(|e| e.to_string())?.len();
            let mut start = offset.unwrap_or_else(|| len.saturating_sub(OUTPUT_CHUNK));
            if start > len {
                // Log was truncated/replaced behind our back — restart.
                start = 0;
            }
            let take = (len - start).min(OUTPUT_CHUNK);
            let mut buf = vec![0u8; take as usize];
            f.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
            f.read_exact(&mut buf).map_err(|e| e.to_string())?;
            (buf, start + take)
        }
        // Host hasn't created the file yet.
        Err(_) => (Vec::new(), offset.unwrap_or(0)),
    };
    Ok(ProcOutputChunk {
        data_b64: base64::engine::general_purpose::STANDARD.encode(&data),
        next_offset,
        record,
    })
}

/// Forward raw stdin bytes (base64) to the command's pty.
pub fn proc_input(id: &str, data_b64: &str) -> Result<(), String> {
    let dir = dir_of(id)?;
    send_control(
        &dir,
        id,
        &ControlMsg::Stdin {
            data_b64: data_b64.to_string(),
        },
    )
}

/// Resize the command's pty.
pub fn proc_resize(id: &str, cols: u16, rows: u16) -> Result<(), String> {
    let dir = dir_of(id)?;
    send_control(&dir, id, &ControlMsg::Resize { cols, rows })
}

fn send_control(dir: &Path, id: &str, msg: &ControlMsg) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::net::UnixStream;

        let rec = read_record(dir, id)?;
        if rec.status == ProcStatus::Exited {
            return Err("proc has exited".into());
        }
        let mut stream = UnixStream::connect(sock_path(dir, id))
            .map_err(|e| format!("proc control socket unavailable: {e}"))?;
        let mut line = serde_json::to_string(msg).map_err(|e| e.to_string())?;
        line.push('\n');
        stream
            .write_all(line.as_bytes())
            .map_err(|e| format!("write control message: {e}"))
    }
    // Windows: append the JSON line to the `<id>.ctl` file the host tails.
    // Same wire format as the unix socket, different transport.
    #[cfg(not(unix))]
    {
        use std::io::Write;

        let rec = read_record(dir, id)?;
        if rec.status == ProcStatus::Exited {
            return Err("proc has exited".into());
        }
        let mut line = serde_json::to_string(msg).map_err(|e| e.to_string())?;
        line.push('\n');
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(ctl_path(dir, id))
            .map_err(|e| format!("open proc control file: {e}"))?;
        f.write_all(line.as_bytes())
            .map_err(|e| format!("write control message: {e}"))
    }
}

/// Remove one exited proc's registry files. Refuses while running.
pub fn clear_proc(id: &str) -> Result<(), String> {
    let dir = dir_of(id)?;
    clear_proc_in(&dir, id)
}

pub fn clear_proc_in(dir: &Path, id: &str) -> Result<(), String> {
    let mut rec = read_record(dir, id)?;
    let _ = heal_stale(dir, &mut rec);
    if rec.status != ProcStatus::Exited {
        return Err("proc is still running; kill it first".into());
    }
    for p in [
        meta_path(dir, id),
        out_path(dir, id),
        sock_path(dir, id),
        ctl_path(dir, id),
        err_path(dir, id),
    ] {
        let _ = fs::remove_file(p);
    }
    crate::json_dir_cache::note_changed(&meta_path(dir, id));
    Ok(())
}

/// Clear every exited proc, optionally scoped to one workspace. Returns how
/// many were cleared.
pub fn clear_finished_procs(workspace_path: Option<&str>) -> Result<u32, String> {
    let dir = require_dir()?;
    let mut cleared = 0;
    for rec in list_procs_in(&dir) {
        if rec.status != ProcStatus::Exited {
            continue;
        }
        if let Some(ws) = workspace_path {
            if rec.workspace_path != ws {
                continue;
            }
        }
        if clear_proc_in(&dir, &rec.id).is_ok() {
            cleared += 1;
        }
    }
    Ok(cleared)
}

// ─────────────────────────────────────────────────────────────────────────────
// Retention — ended procs are deleted once they are older than RETENTION_MS
// ─────────────────────────────────────────────────────────────────────────────

/// How long an ended proc's record and log outlive it (decided 2026-12-07).
/// Without it the shared registry only grows — one `.json` + `.out` + `.err`
/// per job ever run, 14.7k records / 421 MB on the machine that prompted
/// this — and every proc-list reload pays for all of them.
pub const RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// First sweep this long after startup, so it never competes with it.
const PRUNE_FIRST_DELAY: std::time::Duration = std::time::Duration::from_secs(120);
/// Then once per this interval for as long as the process lives.
const PRUNE_EVERY: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

/// The per-id files the sweep owns; anything else in the dir is left alone.
const RECORD_EXTS: &[&str] = &["json", "json.tmp", "out", "err", "sock", "ctl"];

/// What one retention sweep did — or, dry, would do.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct PruneReport {
    /// Records kept: possibly live, ended within the window, or named by a
    /// live watch.
    pub kept: usize,
    /// Records deleted because they ended before the window.
    pub pruned: usize,
    /// Ids with files but no readable record (a delete interrupted after the
    /// `.json` went, a corrupt `.json`) whose newest file is past the window.
    pub orphans_pruned: usize,
    /// Size of the deleted files.
    pub bytes: u64,
}

/// When `rec` ended, or `None` while it may still be live. "Ended" is the
/// record's own state: `exited`, or claiming to be live while
/// [`host_gone`] proves its host dead. The end time is the recorded
/// `finished_ms`; a dead host recorded none, so the newest mtime of the
/// proc's files stands in for it.
fn ended_at_ms(rec: &ProcRecord, newest_file_ms: Option<u64>) -> Option<u64> {
    if rec.status != ProcStatus::Exited && !host_gone(rec) {
        return None;
    }
    rec.finished_ms.or(newest_file_ms)
}

/// Whether the sweep deletes `rec` at `now`.
fn prune_due(rec: &ProcRecord, newest_file_ms: Option<u64>, now: u64, retention_ms: u64) -> bool {
    ended_at_ms(rec, newest_file_ms).is_some_and(|end| now.saturating_sub(end) > retention_ms)
}

fn mtime_ms(meta: &fs::Metadata) -> Option<u64> {
    let t = meta.modified().ok()?;
    Some(t.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64)
}

/// Delete every proc in `dir` that ended more than `retention_ms` before
/// `now`, all of its files together, skipping ids `protected` names. With
/// `dry_run` nothing is deleted and the report says what would have been.
///
/// A record's `.json` goes first: the lister only sees `.json` files, so a
/// sweep interrupted midway leaves at worst an orphan log — never a listed
/// record whose log is gone — and the next sweep collects the orphan.
pub fn prune_procs_in(
    dir: &Path,
    now: u64,
    retention_ms: u64,
    protected: &dyn Fn(&str) -> bool,
    dry_run: bool,
) -> PruneReport {
    #[derive(Default)]
    struct Files {
        /// `(path, len, is the record's .json)`.
        paths: Vec<(PathBuf, u64, bool)>,
        newest_ms: Option<u64>,
    }
    let mut report = PruneReport::default();
    let Ok(entries) = fs::read_dir(dir) else {
        return report;
    };
    let mut by_id: std::collections::BTreeMap<String, Files> = Default::default();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((id, ext)) = name.to_str().and_then(|n| n.split_once('.')) else {
            continue;
        };
        if id.is_empty() || !RECORD_EXTS.contains(&ext) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let files = by_id.entry(id.to_string()).or_default();
        files.newest_ms = files.newest_ms.max(mtime_ms(&meta));
        files.paths.push((entry.path(), meta.len(), ext == "json"));
    }
    for (id, mut files) in by_id {
        let record = read_record(dir, &id).ok();
        let due = !protected(&id)
            && match &record {
                Some(rec) => prune_due(rec, files.newest_ms, now, retention_ms),
                None => files
                    .newest_ms
                    .is_some_and(|m| now.saturating_sub(m) > retention_ms),
            };
        if !due {
            if record.is_some() {
                report.kept += 1;
            }
            continue;
        }
        if record.is_some() {
            report.pruned += 1;
        } else {
            report.orphans_pruned += 1;
        }
        // `.json` first; see the doc comment.
        files.paths.sort_by_key(|(_, _, is_meta)| !is_meta);
        for (path, len, _) in &files.paths {
            if dry_run || fs::remove_file(path).is_ok() {
                report.bytes += len;
            }
        }
        if !dry_run {
            // A store too deep for a socket beside it keeps it under /tmp.
            let _ = fs::remove_file(sock_path(dir, &id));
            crate::json_dir_cache::note_changed(&meta_path(dir, &id));
        }
    }
    report
}

/// Ids a live watch still names — a `wake: true` job's watch polls
/// `fleet job done <id>`, and deleting the record under it would turn that
/// into "no such proc". Watches are short-lived, so this is nearly always
/// empty; it is read once per sweep.
fn watched_ids() -> impl Fn(&str) -> bool {
    let cmds: Vec<String> = crate::watch::list()
        .into_iter()
        .flat_map(|w| [Some(w.until_cmd), w.capture_cmd, w.progress_cmd])
        .flatten()
        .collect();
    move |id: &str| cmds.iter().any(|c| c.contains(id))
}

/// One sweep of the shared registry ([`procs_dir`]). Incognito sessions'
/// private stores are not swept: they already go with their session.
pub fn prune_procs(dry_run: bool) -> Option<PruneReport> {
    let dir = procs_dir()?;
    if !dir.is_dir() {
        return None;
    }
    Some(prune_procs_in(&dir, now_ms(), RETENTION_MS, &watched_ids(), dry_run))
}

/// Start the retention sweep on its own thread: a first pass
/// [`PRUNE_FIRST_DELAY`] after the call, then every [`PRUNE_EVERY`]. Never on
/// a list/poll path. Once per process; the desktop and `fleet serve` call it
/// at startup, and both running on one machine is harmless — a sweep only
/// deletes what is already past the window, and a file another sweep beat it
/// to is simply skipped.
pub fn start_retention_sweeper() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("proc-retention".into())
        .spawn(|| {
            std::thread::sleep(PRUNE_FIRST_DELAY);
            loop {
                let started = std::time::Instant::now();
                if let Some(r) = prune_procs(false) {
                    crate::log_debug(&format!(
                        "proc_runner: retention sweep kept {} pruned {} (+{} orphans, {} bytes) in {:?}",
                        r.kept,
                        r.pruned,
                        r.orphans_pruned,
                        r.bytes,
                        started.elapsed()
                    ));
                }
                std::thread::sleep(PRUNE_EVERY);
            }
        });
}

// ─────────────────────────────────────────────────────────────────────────────
// Host process — runs as `<binary> fleet-proc-host <id>`
// ─────────────────────────────────────────────────────────────────────────────

/// Entry point both binaries call when argv[1] == [`HOST_ARGV_MARKER`].
/// Never returns.
pub fn host_main(id: &str) -> ! {
    let dir = std::env::var_os("FLEET_PROCS_DIR")
        .map(PathBuf::from)
        .or_else(procs_dir);
    let code = match dir {
        Some(dir) => match queue_then_run(&dir, id) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("fleet-proc-host {id}: {e}");
                mark_host_failed(&dir, id, &e);
                70 // EX_SOFTWARE
            }
        },
        None => {
            eprintln!("fleet-proc-host {id}: cannot determine procs dir");
            70
        }
    };
    std::process::exit(code)
}

/// The whole life of a host: wait in the resource queue if the job declared
/// resources, run the command, release. A job without `queue` goes straight to
/// [`run_host`], exactly as before the queue existed.
///
/// The host is the holder — `(pid, start time)` of this process — so the
/// resources come back the moment it exits, and are reaped by anyone's next
/// scheduling pass if it is killed.
fn queue_then_run(dir: &Path, id: &str) -> Result<i32, String> {
    use crate::resource_queue::{self as rq, AcquireError, QueueEnd};

    let mut rec = read_record(dir, id)?;
    let Some(queue) = rec.queue.clone().filter(|q| q.inherited_from.is_none()) else {
        return run_host(dir, id);
    };

    // Report in before waiting: `heal_stale` needs the pid to tell a queued
    // job from one whose host died in the queue.
    let host_pid = std::process::id();
    rec.status = ProcStatus::Queued;
    rec.host_pid = Some(host_pid);
    rec.host_start_time = crate::session::process_start_time(host_pid);
    write_record(dir, &rec)?;

    // An incognito session's command stays in its private store.
    let private = is_private_dir(dir);
    let acquired = rq::acquire(
        rq::AcquireSpec {
            id: rec.id.clone(),
            kind: rq::RequestKind::Job,
            needs: queue.needs.clone(),
            priority: queue.priority,
            max_wait: queue.max_wait_ms.map(std::time::Duration::from_millis),
            command: if private { String::new() } else { rec.command.clone() },
            workspace: (!private).then(|| rec.workspace_path.clone()),
            session_id: queue.session_id.clone().filter(|_| !private),
        },
        |_| false,
    );
    let grant = match acquired {
        Ok(grant) => grant,
        Err(e) => {
            // The command never ran. Say why in the job's own log, where
            // `fleet job wait` shows it, and end with a code no command uses.
            let (end, code) = match &e {
                AcquireError::Timeout { .. } => (QueueEnd::Timeout, rq::EXIT_QUEUE_TIMEOUT),
                AcquireError::Cancelled | AcquireError::Aborted => {
                    (QueueEnd::Cancelled, rq::EXIT_QUEUE_CANCELLED)
                }
                AcquireError::Rejected(_) => (QueueEnd::Rejected, rq::EXIT_QUEUE_REJECTED),
            };
            let _ = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(out_path(dir, id))
                .and_then(|mut f| {
                    use std::io::Write;
                    writeln!(f, "fleet: {e}")
                });
            let mut rec = read_record(dir, id)?;
            rec.status = ProcStatus::Exited;
            rec.exit_code = Some(code);
            rec.finished_ms = Some(now_ms());
            if let Some(q) = rec.queue.as_mut() {
                q.end = Some(end);
            }
            write_record(dir, &rec)?;
            eprintln!("fleet-proc-host {id}: left the resource queue: {e}");
            return Ok(0);
        }
    };

    let mut rec = read_record(dir, id)?;
    if let Some(q) = rec.queue.as_mut() {
        q.granted_ms = Some(now_ms());
    }
    write_record(dir, &rec)?;
    let result = run_host(dir, id);
    match &result {
        Ok(code) => grant.release_with_exit(*code),
        Err(_) => grant.release(),
    }
    result
}

/// The environment a job's command gets on top of the host's own: the id of
/// the grant it runs under, so a nested `--need` can be resolved against it
/// ([`crate::resource_queue::check_nested`]). A job that inherited an outer
/// grant already has that grant's id in its environment.
fn grant_env(rec: &ProcRecord) -> Option<(&'static str, String)> {
    let q = rec.queue.as_ref()?;
    (q.inherited_from.is_none() && q.granted_ms.is_some())
        .then(|| (crate::resource_queue::GRANT_ENV, rec.id.clone()))
}

/// Best-effort: record the host-side failure so the UI shows an exited proc
/// instead of a forever-`starting` ghost.
fn mark_host_failed(dir: &Path, id: &str, _err: &str) {
    if let Ok(mut rec) = read_record(dir, id) {
        rec.status = ProcStatus::Exited;
        rec.finished_ms = Some(now_ms());
        let _ = write_record(dir, &rec);
    }
    let _ = fs::remove_file(sock_path(dir, id));
    let _ = fs::remove_file(ctl_path(dir, id));
}

/// Read complete new JSON lines from the control file starting at `offset`.
/// Returns the parsed messages and the offset just past the last complete
/// line — a partial trailing line stays unconsumed for the next poll. Pure
/// file logic, shared by the Windows host loop and unit-tested everywhere.
#[cfg(any(not(unix), test))]
fn drain_control_file(path: &Path, offset: u64) -> (Vec<ControlMsg>, u64) {
    let (lines, next) = drain_lines(path, offset);
    let msgs = lines
        .iter()
        .filter_map(|l| serde_json::from_slice::<ControlMsg>(l).ok())
        .collect();
    (msgs, next)
}

/// The transport under [`drain_control_file`]: the complete, non-empty lines
/// appended to `path` since `offset`, and the offset just past the last one.
/// Also tails `claude_host`'s Windows control file.
pub(crate) fn drain_lines(path: &Path, offset: u64) -> (Vec<Vec<u8>>, u64) {
    use std::io::{Read, Seek, SeekFrom};

    let Ok(mut f) = fs::File::open(path) else {
        return (Vec::new(), offset);
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    // Truncated/replaced behind our back → restart from the top.
    let start = if offset > len { 0 } else { offset };
    if len == start {
        return (Vec::new(), start);
    }
    let mut buf = vec![0u8; (len - start) as usize];
    if f.seek(SeekFrom::Start(start)).is_err() || f.read_exact(&mut buf).is_err() {
        return (Vec::new(), start);
    }
    let Some(last_newline) = buf.iter().rposition(|&b| b == b'\n') else {
        return (Vec::new(), start);
    };
    let lines = buf[..=last_newline]
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .map(<[u8]>::to_vec)
        .collect();
    (lines, start + last_newline as u64 + 1)
}

/// Windows host loop: `cmd /S /C <command>` on plain pipes. stdout+stderr are
/// merged into `<id>.out` by handing the child two handles to the same
/// appending file; stdin arrives via the `<id>.ctl` file that `send_control`
/// appends to; resize is a logged no-op (no ConPTY — commands see a non-TTY).
#[cfg(not(unix))]
fn run_host(dir: &Path, id: &str) -> Result<i32, String> {
    use std::io::Write;

    let mut rec = read_record(dir, id)?;

    let out_file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(out_path(dir, id))
        .map_err(|e| format!("open out log: {e}"))?;
    let err_clone = out_file
        .try_clone()
        .map_err(|e| format!("clone out log handle: {e}"))?;

    // /S: treat everything after /C as one command string (quotes preserved).
    let mut cmd = crate::process_util::command("cmd");
    cmd.arg("/S")
        .arg("/C")
        .arg(&rec.command)
        .current_dir(&rec.workspace_path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::from(out_file))
        .stderr(std::process::Stdio::from(err_clone));
    if let Some((key, value)) = grant_env(&rec) {
        cmd.env(key, value);
    }
    let mut child = cmd.spawn().map_err(|e| format!("spawn cmd /S /C: {e}"))?;
    drop(cmd);

    let host_pid = std::process::id();
    rec.status = ProcStatus::Running;
    rec.child_pid = Some(child.id());
    rec.host_pid = Some(host_pid);
    rec.host_start_time = crate::session::process_start_time(host_pid);
    write_record(dir, &rec)?;
    eprintln!(
        "fleet-proc-host {id}: running pid={} via cmd pipes (no ConPTY: non-TTY output, resize ignored)",
        rec.child_pid.unwrap_or(0)
    );

    // Poll loop: forward control-file stdin to the child, watch for exit.
    let ctl = ctl_path(dir, id);
    let mut stdin_pipe = child.stdin.take();
    let mut ctl_offset: u64 = 0;
    let mut resize_noted = false;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| format!("wait: {e}"))? {
            break status;
        }
        let (msgs, next) = drain_control_file(&ctl, ctl_offset);
        ctl_offset = next;
        for msg in msgs {
            match msg {
                ControlMsg::Stdin { data_b64 } => {
                    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data_b64)
                    else {
                        continue;
                    };
                    if let Some(pipe) = stdin_pipe.as_mut() {
                        if pipe.write_all(&bytes).and_then(|_| pipe.flush()).is_err() {
                            // Child closed its stdin; stop forwarding.
                            stdin_pipe = None;
                        }
                    }
                }
                ControlMsg::Resize { cols, rows } => {
                    if !resize_noted {
                        eprintln!(
                            "fleet-proc-host {id}: resize({cols}x{rows}) ignored — pipes transport has no pty"
                        );
                        resize_noted = true;
                    }
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };

    let exit_code = status.code().unwrap_or(1);
    let mut rec = read_record(dir, id)?;
    rec.status = ProcStatus::Exited;
    rec.exit_code = Some(exit_code);
    rec.finished_ms = Some(now_ms());
    write_record(dir, &rec)?;
    let _ = fs::remove_file(ctl_path(dir, id));
    eprintln!("fleet-proc-host {id}: exited with code {exit_code}");
    Ok(0)
}

/// The host loop: open a pty, spawn the command as a session leader on the
/// slave side, pump master → `<id>.out`, serve stdin/resize over the control
/// socket, and record the exit code when the command finishes.
#[cfg(unix)]
fn run_host(dir: &Path, id: &str) -> Result<i32, String> {
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;

    let mut rec = read_record(dir, id)?;

    // 1. pty pair, sized to the requesting terminal.
    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    let mut winsize = libc::winsize {
        ws_row: rec.rows.max(2),
        ws_col: rec.cols.max(2),
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let ret = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut winsize,
        )
    };
    if ret != 0 {
        return Err(format!("openpty: {}", std::io::Error::last_os_error()));
    }
    // Owned wrappers so the fds close on every exit path.
    let master_fd: OwnedFd = unsafe { OwnedFd::from_raw_fd(master) };
    let slave_fd: OwnedFd = unsafe { OwnedFd::from_raw_fd(slave) };
    // A test process can run several hosts concurrently. Without CLOEXEC, a
    // command spawned by one host inherits every other host's pty fds, keeps
    // their slave sides open, and prevents their master reads from ever
    // observing EOF. Production also benefits from not leaking unrelated pty
    // descriptors into commands.
    for fd in [&master_fd, &slave_fd] {
        let raw = fd.as_raw_fd();
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
        if flags < 0 || unsafe { libc::fcntl(raw, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            return Err(format!(
                "set pty close-on-exec: {}",
                std::io::Error::last_os_error()
            ));
        }
    }

    // 2. Spawn `<shell> -lc <command>` at the workspace cwd, as a session
    //    leader with the pty slave as its controlling terminal. Login shell
    //    (-l) so the user's PATH/profile applies even when the spawner was a
    //    GUI app with a minimal environment.
    let shell = resolve_shell();
    let stdio = |fd: &OwnedFd| -> Result<std::process::Stdio, String> {
        // Keep the duplicate close-on-exec as well. Command's child setup
        // moves it onto fd 0/1/2, which clears CLOEXEC for the intended stdio,
        // while concurrent commands cannot inherit the temporary duplicate.
        let dup = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return Err(format!(
                "dup pty slave: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(unsafe { std::process::Stdio::from_raw_fd(dup) })
    };
    let mut cmd = std::process::Command::new(&shell);
    cmd.arg("-lc")
        .arg(&rec.command)
        .current_dir(&rec.workspace_path)
        .env("TERM", "xterm-256color")
        .stdin(stdio(&slave_fd)?)
        .stdout(stdio(&slave_fd)?)
        .stderr(stdio(&slave_fd)?);
    if let Some((key, value)) = grant_env(&rec) {
        cmd.env(key, value);
    }
    unsafe {
        cmd.pre_exec(|| {
            // New session + controlling tty: makes the command (and every
            // descendant that doesn't detach itself) one killable group.
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // 3. Control socket: stdin + resize, JSON lines per connection. Bound
    //    BEFORE the command spawns — a bind failure must not leave an
    //    unmanaged command behind.
    let sock = sock_path(dir, id);
    if let Some(parent) = sock.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::remove_file(&sock);
    let listener = std::os::unix::net::UnixListener::bind(&sock)
        .map_err(|e| format!("bind {}: {e}", sock.display()))?;

    let mut child = cmd.spawn().map_err(|e| format!("spawn {shell}: {e}"))?;
    drop(slave_fd);
    // `Command::spawn` borrows `&mut cmd` and does NOT consume it, so `cmd`
    // keeps its three configured Stdio handles — the parent-side dups of the
    // pty slave — open until it drops at end of scope. On Linux the master
    // read at step 5 only reports EIO once *every* slave fd is closed, so
    // those retained dups would keep this pump loop blocked forever after the
    // command exits (a 6h CI hang). macOS reports EOF as soon as the child's
    // slave fds close, which masked the leak. Drop `cmd` now to release them.
    drop(cmd);

    // Under its own grant: if this host is killed outright, whoever reaps the
    // grant kills the command's session group before handing the resources
    // on. Recorded before `running` is reported, so a running job's command
    // is always on record.
    if grant_env(&rec).is_some() {
        if let Err(e) = crate::resource_queue::record_child(&rec.id, child.id(), true) {
            eprintln!("fleet-proc-host {id}: could not record the command in the resource queue: {e}");
        }
    }

    // 4. Report in: from here the host owns the meta file.
    let host_pid = std::process::id();
    rec.status = ProcStatus::Running;
    rec.child_pid = Some(child.id());
    rec.host_pid = Some(host_pid);
    rec.host_start_time = crate::session::process_start_time(host_pid);
    write_record(dir, &rec)?;

    {
        use std::os::fd::AsRawFd;
        let master_raw = master_fd.as_raw_fd();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let reader = std::io::BufReader::new(stream);
                for line in std::io::BufRead::lines(reader).map_while(Result::ok) {
                    let Ok(msg) = serde_json::from_str::<ControlMsg>(&line) else {
                        continue;
                    };
                    match msg {
                        ControlMsg::Stdin { data_b64 } => {
                            if let Ok(bytes) =
                                base64::engine::general_purpose::STANDARD.decode(data_b64)
                            {
                                let mut off = 0;
                                while off < bytes.len() {
                                    let n = unsafe {
                                        libc::write(
                                            master_raw,
                                            bytes[off..].as_ptr() as *const libc::c_void,
                                            bytes.len() - off,
                                        )
                                    };
                                    if n <= 0 {
                                        break;
                                    }
                                    off += n as usize;
                                }
                            }
                        }
                        ControlMsg::Resize { cols, rows } => {
                            let ws = libc::winsize {
                                ws_row: rows.max(2),
                                ws_col: cols.max(2),
                                ws_xpixel: 0,
                                ws_ypixel: 0,
                            };
                            unsafe { libc::ioctl(master_raw, libc::TIOCSWINSZ as _, &ws) };
                        }
                    }
                }
            }
        });
    }

    // 5. Pump pty output to the log until the command side closes.
    let mut out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(out_path(dir, id))
        .map_err(|e| format!("open out log: {e}"))?;
    let mut buf = [0u8; 8192];
    loop {
        use std::os::fd::AsRawFd;
        let n = unsafe {
            libc::read(
                master_fd.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        if n > 0 {
            let _ = out.write_all(&buf[..n as usize]);
            continue;
        }
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            // EIO = every slave fd closed → command (group) is done.
        }
        break;
    }
    let _ = out.flush();

    // 6. Record the exit.
    let status = child.wait().map_err(|e| format!("wait: {e}"))?;
    let exit_code = status.code().unwrap_or_else(|| {
        use std::os::unix::process::ExitStatusExt;
        status.signal().map(|s| 128 + s).unwrap_or(1)
    });
    let mut rec = read_record(dir, id)?;
    rec.status = ProcStatus::Exited;
    rec.exit_code = Some(exit_code);
    rec.finished_ms = Some(now_ms());
    write_record(dir, &rec)?;
    let _ = fs::remove_file(sock_path(dir, id));
    Ok(0)
}

#[cfg(test)]
mod drain_control_file_tests {
    use super::*;
    use std::io::Write as _;

    /// The Windows host tails the control file in 50ms polls; a poll landing
    /// mid-append must consume only complete lines and pick the partial one up
    /// once its newline arrives.
    #[test]
    fn consumes_complete_lines_and_leaves_the_partial_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p1.ctl");
        let mut f = fs::File::create(&path).unwrap();
        write!(
            f,
            "{}\n{}\n{{\"op\":\"stdin\",\"data_", // third line cut mid-append
            r#"{"op":"stdin","data_b64":"aGk="}"#, r#"{"op":"resize","cols":120,"rows":40}"#,
        )
        .unwrap();

        let (msgs, offset) = drain_control_file(&path, 0);
        assert_eq!(msgs.len(), 2, "only the two complete lines parse");
        assert!(matches!(&msgs[0], ControlMsg::Stdin { data_b64 } if data_b64 == "aGk="));
        assert!(matches!(
            msgs[1],
            ControlMsg::Resize {
                cols: 120,
                rows: 40
            }
        ));

        // Nothing new yet: same offset, no messages.
        let (again, same) = drain_control_file(&path, offset);
        assert!(again.is_empty());
        assert_eq!(same, offset);

        // The append completes → exactly the finished line is drained.
        write!(f, "b64\":\"eW8=\"}}\n").unwrap();
        let (rest, end) = drain_control_file(&path, offset);
        assert_eq!(rest.len(), 1);
        assert!(matches!(&rest[0], ControlMsg::Stdin { data_b64 } if data_b64 == "eW8="));
        assert_eq!(end, path.metadata().unwrap().len());
    }

    #[test]
    fn truncated_file_restarts_and_missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p2.ctl");
        assert_eq!(
            drain_control_file(&path, 5).1,
            5,
            "missing file keeps the offset"
        );

        fs::write(&path, "{\"op\":\"stdin\",\"data_b64\":\"YQ==\"}\n").unwrap();
        // Offset beyond the (shorter) file = it was replaced → restart at 0.
        let (msgs, end) = drain_control_file(&path, 9999);
        assert_eq!(msgs.len(), 1);
        assert_eq!(end, path.metadata().unwrap().len());
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        // Short name on purpose: the control socket lives here and unix
        // socket paths are capped at ~104 bytes.
        let dir = std::env::temp_dir().join(format!("fpr-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed_record(dir: &Path, command: &str, cwd: &Path) -> ProcRecord {
        let rec = ProcRecord {
            id: gen_id(),
            workspace_path: cwd.to_string_lossy().into_owned(),
            command: command.to_string(),
            status: ProcStatus::Starting,
            child_pid: None,
            host_pid: None,
            host_start_time: None,
            exit_code: None,
            started_ms: now_ms(),
            finished_ms: None,
            cols: 80,
            rows: 24,
            queue: None,
        };
        write_record(dir, &rec).unwrap();
        rec
    }

    /// The Terminal flag gate, stated as the two facts that matter: a bare shell
    /// request needs the flag, a named command never does. Everything the three
    /// clients do funnels through `spawn_proc_in`, so this predicate is the
    /// whole policy.
    #[test]
    fn only_a_blank_command_is_gated_by_the_terminal_flag() {
        assert!(
            interactive_shell_denied("", false),
            "a bare shell request with the flag off must be refused"
        );
        assert!(
            interactive_shell_denied("   ", false),
            "whitespace is still a bare shell request"
        );
        assert!(
            !interactive_shell_denied("", true),
            "the flag being on is exactly what makes the terminal work"
        );
        for named in ["pnpm build", "git clone https://x/y.git .", "cargo test"] {
            assert!(
                !interactive_shell_denied(named, false),
                "{named:?} is a named command — the flag is not about those"
            );
        }
    }

    /// End of the wire, not just the predicate: with the flag off, the spawn
    /// path itself refuses and names the variable, and it does so *before*
    /// writing a registry record (a refused request must leave no `starting`
    /// proc behind for `list_procs` to later self-heal into an exit).
    #[test]
    fn blank_command_spawn_refuses_and_writes_no_record_when_flag_is_off() {
        crate::feature_flags::force_terminal_for_tests(Some(false));
        let dir = temp_dir("flagoff");
        let err = spawn_proc_in(
            &dir,
            Path::new("/nonexistent-host-exe"),
            &std::env::temp_dir().to_string_lossy(),
            "",
            80,
            24,
        )
        .expect_err("blank command must be refused while the flag is off");
        assert!(
            err.contains(crate::feature_flags::TERMINAL_ENV),
            "the refusal must name the variable that lifts it: {err}"
        );
        let records = fs::read_dir(&dir).unwrap().count();
        assert_eq!(records, 0, "a refused spawn must not leave a record behind");
        crate::feature_flags::force_terminal_for_tests(None);
    }

    /// The blank-command terminal must not defer the shell lookup to the shell
    /// it is about to run inside. `SHELL` is set by whatever logged the user in,
    /// not by the shell itself, so a GUI-launched Fleet (Dock / Finder, minimal
    /// environment — see the desktop CLAUDE.md note on PATH) often has no
    /// `SHELL` at all. `exec "$SHELL" -i` then expands to `exec "" -i` and the
    /// terminal dies on `permission denied:` before showing a prompt:
    ///
    /// ```text
    /// $ env -u SHELL /bin/zsh -lc 'exec "$SHELL" -i'
    /// zsh:1: permission denied:
    /// ```
    ///
    /// Resolving the path here (in the host's own environment, with a filesystem
    /// fallback) is what makes the command self-contained.
    #[cfg(unix)]
    #[test]
    fn default_shell_command_names_a_real_shell_not_a_variable() {
        let cmd = default_shell_command();
        assert!(
            !cmd.contains("$SHELL"),
            "blank-command shell defers to $SHELL, which is unset under a GUI \
             launch: {cmd:?}"
        );
        // Whatever it names must actually be there to exec.
        let path = cmd
            .trim_start_matches("exec ")
            .trim_start_matches('"')
            .split('"')
            .next()
            .unwrap_or_default()
            .to_string();
        assert!(
            Path::new(&path).is_absolute() && Path::new(&path).exists(),
            "not an executable shell path: {path:?} (from {cmd:?})"
        );
    }

    /// End-to-end proof that the resolved command really yields an interactive
    /// shell on a pty: feed it a line of stdin and read the result back.
    #[cfg(unix)]
    #[test]
    fn default_shell_command_runs_an_interactive_shell() {
        let dir = temp_dir("shell");
        let rec = seed_record(&dir, &default_shell_command(), &std::env::temp_dir());

        let dir2 = dir.clone();
        let id = rec.id.clone();
        let host = std::thread::spawn(move || run_host(&dir2, &id));

        for _ in 0..100 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if sock_path(&dir, &rec.id).exists() {
                break;
            }
        }
        let payload =
            base64::engine::general_purpose::STANDARD.encode(b"echo ok-from-shell\nexit\n");
        send_control(&dir, &rec.id, &ControlMsg::Stdin { data_b64: payload }).unwrap();

        host.join().unwrap().unwrap();
        let chunk = proc_output_in(&dir, &rec.id, None).unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(chunk.data_b64)
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("ok-from-shell"),
            "interactive shell produced no output: {text:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn host_runs_in_a_store_too_deep_for_a_socket_beside_it() {
        // As deep as an incognito session's private store.
        let base = temp_dir("deep");
        let dir = base.join("incognito/cfg/0d19e226-377c-4ff3-9941-3fcea2dba4d9/fleet-procs");
        fs::create_dir_all(&dir).unwrap();
        let rec = seed_record(&dir, "echo deep-store-ok; exit 4", &std::env::temp_dir());
        assert!(dir.join(format!("{}.sock", rec.id)).as_os_str().len() > MAX_SOCK_PATH);
        let sock = sock_path(&dir, &rec.id);
        assert!(sock.as_os_str().len() <= MAX_SOCK_PATH, "{}", sock.display());

        assert_eq!(run_host(&dir, &rec.id).unwrap(), 0);
        let after = read_record(&dir, &rec.id).unwrap();
        assert_eq!(after.exit_code, Some(4));
        assert!(!sock.exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn host_runs_command_captures_output_and_exit_code() {
        let dir = temp_dir("run");
        let rec = seed_record(&dir, "echo hello-from-pty; exit 3", &std::env::temp_dir());

        let code = run_host(&dir, &rec.id).unwrap();
        assert_eq!(code, 0);

        let after = read_record(&dir, &rec.id).unwrap();
        assert_eq!(after.status, ProcStatus::Exited);
        assert_eq!(after.exit_code, Some(3));
        assert!(after.finished_ms.is_some());

        let chunk = proc_output_in(&dir, &rec.id, None).unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(chunk.data_b64)
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("hello-from-pty"),
            "pty output missing: {text:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn kill_proc_terminates_whole_group() {
        let dir = temp_dir("kill");
        // A parent that spawns a grandchild: killpg must take both down.
        let rec = seed_record(
            &dir,
            "sleep 300 & child=$!; echo started; wait $child",
            &std::env::temp_dir(),
        );

        let dir2 = dir.clone();
        let id = rec.id.clone();
        let host = std::thread::spawn(move || run_host(&dir2, &id));

        // Wait for the host to report running.
        let mut running = None;
        for _ in 0..100 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if let Ok(r) = read_record(&dir, &rec.id) {
                if r.status == ProcStatus::Running {
                    running = Some(r);
                    break;
                }
            }
        }
        let running = running.expect("proc never reached running state");
        let pgid = running.child_pid.unwrap();

        kill_proc_in(&dir, &rec.id, false).unwrap();
        let code = host.join().unwrap().unwrap();
        assert_eq!(code, 0);

        let after = read_record(&dir, &rec.id).unwrap();
        assert_eq!(after.status, ProcStatus::Exited);
        // SIGTERM'd shell reports 128+15.
        assert_eq!(after.exit_code, Some(143));

        // The whole group must be gone (ESRCH on signal 0 to -pgid).
        std::thread::sleep(std::time::Duration::from_millis(200));
        let ret = unsafe { libc::kill(-(pgid as libc::pid_t), 0) };
        assert_eq!(ret, -1, "process group {pgid} still alive");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stdin_over_control_socket_reaches_command() {
        let dir = temp_dir("stdin");
        let rec = seed_record(&dir, "read line; echo got:$line", &std::env::temp_dir());

        let dir2 = dir.clone();
        let id = rec.id.clone();
        let host = std::thread::spawn(move || run_host(&dir2, &id));

        for _ in 0..100 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if sock_path(&dir, &rec.id).exists() {
                break;
            }
        }
        let payload = base64::engine::general_purpose::STANDARD.encode(b"ping\n");
        send_control(&dir, &rec.id, &ControlMsg::Stdin { data_b64: payload }).unwrap();

        host.join().unwrap().unwrap();
        let chunk = proc_output_in(&dir, &rec.id, None).unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(chunk.data_b64)
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("got:ping"), "stdin echo missing: {text:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_heals_stale_running_record_and_clear_removes_files() {
        let dir = temp_dir("heal");
        let mut rec = seed_record(&dir, "true", &std::env::temp_dir());
        // Fabricate a "running" record owned by a dead host pid.
        rec.status = ProcStatus::Running;
        rec.host_pid = Some(u32::MAX - 1);
        rec.child_pid = Some(u32::MAX - 1);
        write_record(&dir, &rec).unwrap();
        fs::write(out_path(&dir, &rec.id), b"x").unwrap();

        let listed = list_procs_in(&dir);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].status, ProcStatus::Exited);
        assert_eq!(listed[0].exit_code, None);

        clear_proc_in(&dir, &rec.id).unwrap();
        assert!(!meta_path(&dir, &rec.id).exists());
        assert!(!out_path(&dir, &rec.id).exists());
        assert!(list_procs_in(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn listing_since_its_own_version_is_empty_until_something_changes() {
        let dir = temp_dir("since");
        let mut rec = seed_record(&dir, "true", &std::env::temp_dir());
        rec.status = ProcStatus::Exited;
        write_record(&dir, &rec).unwrap();

        let first = list_procs_in_since(&dir, None);
        assert_eq!(first.procs.as_ref().map(Vec::len), Some(1));
        assert_ne!(first.version, 0);
        let again = list_procs_in_since(&dir, Some(first.version));
        assert_eq!(again.version, first.version);
        assert_eq!(again.procs, None, "unchanged registry answers no procs");
        // A stale or foreign version gets the full list.
        assert!(list_procs_in_since(&dir, Some(first.version + 1)).procs.is_some());
        assert!(list_procs_in_since(&dir, Some(0)).procs.is_some());

        // Output streaming into the log changes nothing in the listing...
        fs::write(out_path(&dir, &rec.id), b"more output").unwrap();
        assert_eq!(list_procs_in_since(&dir, Some(first.version)).procs, None);
        // ...a new record does.
        let second = seed_record(&dir, "true", &std::env::temp_dir());
        let after = list_procs_in_since(&dir, Some(first.version));
        assert_ne!(after.version, first.version);
        let ids: Vec<String> = after.procs.unwrap().into_iter().map(|r| r.id).collect();
        assert!(ids.contains(&second.id) && ids.contains(&rec.id));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_healed_record_is_never_answered_as_unchanged() {
        let dir = temp_dir("sheal");
        let mut rec = seed_record(&dir, "true", &std::env::temp_dir());
        rec.status = ProcStatus::Running;
        rec.host_pid = Some(u32::MAX - 1);
        write_record(&dir, &rec).unwrap();
        let healed = list_procs_in_since(&dir, None);
        assert_eq!(healed.version, 0, "a heal hands out a version nobody holds");
        assert_eq!(healed.procs.unwrap()[0].status, ProcStatus::Exited);
        // The healed record was written back: the next listing is a new,
        // stable version showing it exited.
        let next = list_procs_in_since(&dir, Some(0));
        assert_ne!(next.version, 0);
        assert_eq!(next.procs.unwrap()[0].status, ProcStatus::Exited);
        let _ = fs::remove_dir_all(&dir);
    }

    const DAY_MS: u64 = 24 * 60 * 60 * 1000;

    fn record(status: ProcStatus, started_ms: u64, finished_ms: Option<u64>) -> ProcRecord {
        ProcRecord {
            id: gen_id(),
            workspace_path: "/tmp".into(),
            command: "true".into(),
            status,
            child_pid: None,
            host_pid: None,
            host_start_time: None,
            exit_code: None,
            started_ms,
            finished_ms,
            cols: 80,
            rows: 24,
            queue: None,
        }
    }

    /// A record whose host is this very test process: provably alive.
    fn live(started_ms: u64) -> ProcRecord {
        let pid = std::process::id();
        ProcRecord {
            host_pid: Some(pid),
            host_start_time: crate::session::process_start_time(pid),
            ..record(ProcStatus::Running, started_ms, None)
        }
    }

    /// A record claiming to run under a host that does not exist.
    fn dead_host(started_ms: u64) -> ProcRecord {
        ProcRecord {
            host_pid: Some(u32::MAX - 1),
            ..record(ProcStatus::Running, started_ms, None)
        }
    }

    #[test]
    fn prune_predicate_keeps_live_and_recent_and_drops_old_ended() {
        let now = now_ms();
        let week = RETENTION_MS;
        // Running for a month: never pruned, however old its files are.
        let running = live(now - 30 * DAY_MS);
        assert!(!prune_due(&running, Some(now - 30 * DAY_MS), now, week));
        for status in [ProcStatus::Queued, ProcStatus::Starting] {
            let r = ProcRecord { status, ..live(now - 30 * DAY_MS) };
            assert!(!prune_due(&r, Some(now - 30 * DAY_MS), now, week), "{status:?}");
        }
        // A spawn whose host has not reported in yet is still inside its
        // grace period: live.
        let starting = record(ProcStatus::Starting, now, None);
        assert!(!prune_due(&starting, Some(now - 30 * DAY_MS), now, week));

        // Ended 6 days ago: kept. 8 days ago: pruned — by `finished_ms`, even
        // though its files were touched just now.
        let six = record(ProcStatus::Exited, now - 7 * DAY_MS, Some(now - 6 * DAY_MS));
        assert!(!prune_due(&six, Some(now), now, week));
        let eight = record(ProcStatus::Exited, now - 9 * DAY_MS, Some(now - 8 * DAY_MS));
        assert!(prune_due(&eight, Some(now), now, week));

        // Host died without writing an end: ended per the liveness check,
        // aged by its newest file.
        let dead = dead_host(now - 30 * DAY_MS);
        assert!(prune_due(&dead, Some(now - 8 * DAY_MS), now, week));
        assert!(!prune_due(&dead, Some(now - 6 * DAY_MS), now, week));
        assert!(!prune_due(&dead, None, now, week), "no age known: keep");
    }

    fn put(dir: &Path, name: &str, bytes: &[u8], mtime_ms: u64) {
        let path = dir.join(name);
        fs::write(&path, bytes).unwrap();
        let f = fs::File::options().write(true).open(&path).unwrap();
        f.set_modified(UNIX_EPOCH + std::time::Duration::from_millis(mtime_ms))
            .unwrap();
    }

    fn put_record(dir: &Path, rec: &ProcRecord, mtime_ms: u64) {
        let json = serde_json::to_string(rec).unwrap();
        put(dir, &format!("{}.json", rec.id), json.as_bytes(), mtime_ms);
        put(dir, &format!("{}.out", rec.id), b"output", mtime_ms);
        put(dir, &format!("{}.err", rec.id), b"", mtime_ms);
    }

    #[test]
    fn prune_sweep_deletes_old_ended_records_whole_and_nothing_else() {
        let dir = temp_dir("prune");
        let now = now_ms();
        let old = now - 8 * DAY_MS;

        let running = live(now - 30 * DAY_MS);
        put_record(&dir, &running, old);
        let recent = record(ProcStatus::Exited, now - 7 * DAY_MS, Some(now - 6 * DAY_MS));
        put_record(&dir, &recent, now - 6 * DAY_MS);
        let ended = record(ProcStatus::Exited, now - 9 * DAY_MS, Some(old));
        put_record(&dir, &ended, now); // fresh files: the recorded end decides
        put(&dir, &format!("{}.ctl", ended.id), b"", now);
        let dead = dead_host(now - 30 * DAY_MS);
        put_record(&dir, &dead, old);
        let dead_recent = dead_host(now - 30 * DAY_MS);
        put_record(&dir, &dead_recent, now - DAY_MS);
        let watched = record(ProcStatus::Exited, now - 9 * DAY_MS, Some(old));
        put_record(&dir, &watched, old);
        // A delete that died after its `.json`, and a write mid-rename.
        put(&dir, "porphan.out", b"leftover", old);
        put(&dir, "pfresh.json.tmp", b"{", now);
        // Not ours: never touched, however old.
        put(&dir, "README.md", b"keep me", old);
        put(&dir, "notes", b"keep me", old);

        let protected = |id: &str| id == watched.id;
        let dry = prune_procs_in(&dir, now, RETENTION_MS, &protected, true);
        assert_eq!((dry.kept, dry.pruned, dry.orphans_pruned), (4, 2, 1));
        assert!(dry.bytes > 0);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 23, "a dry run deletes nothing");

        let wet = prune_procs_in(&dir, now, RETENTION_MS, &protected, false);
        assert_eq!(wet, dry, "the sweep does what its dry run reported");
        for gone in [&ended, &dead] {
            for ext in ["json", "out", "err", "ctl"] {
                assert!(!dir.join(format!("{}.{ext}", gone.id)).exists(), "{}.{ext}", gone.id);
            }
        }
        assert!(!dir.join("porphan.out").exists());
        for kept in ["pfresh.json.tmp", "README.md", "notes"] {
            assert!(dir.join(kept).exists(), "{kept}");
        }
        let mut listed: Vec<String> = list_procs_in(&dir).into_iter().map(|r| r.id).collect();
        listed.sort();
        let mut want = vec![running.id, recent.id, dead_recent.id, watched.id.clone()];
        want.sort();
        assert_eq!(listed, want);
        for id in &want {
            assert!(dir.join(format!("{id}.out")).exists(), "kept record lost its log");
        }

        // Nothing left to do on a second pass.
        let again = prune_procs_in(&dir, now, RETENTION_MS, &protected, false);
        assert_eq!((again.kept, again.pruned, again.orphans_pruned), (4, 0, 0));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Not a test: run the sweep against a COPY of a real registry.
    ///
    /// ```text
    /// FLEET_PRUNE_DIR=/path/to/copy cargo test -p claw-fleet-core --lib \
    ///   proc_runner::tests::prune_report_for_dir -- --ignored --nocapture
    /// ```
    ///
    /// Dry unless `FLEET_PRUNE_APPLY=1`; refuses the live [`procs_dir`].
    #[test]
    #[ignore]
    fn prune_report_for_dir() {
        let Ok(dir) = std::env::var("FLEET_PRUNE_DIR") else {
            return;
        };
        let dir = PathBuf::from(dir).canonicalize().unwrap();
        let live = procs_dir().and_then(|d| d.canonicalize().ok());
        assert_ne!(Some(&dir), live.as_ref(), "point this at a copy, not the live registry");
        let apply = std::env::var("FLEET_PRUNE_APPLY").as_deref() == Ok("1");
        let started = std::time::Instant::now();
        let r = prune_procs_in(&dir, now_ms(), RETENTION_MS, &watched_ids(), !apply);
        println!(
            "{} {}: kept {} pruned {} orphans {} bytes {} in {:?}",
            if apply { "APPLIED" } else { "DRY" },
            dir.display(),
            r.kept,
            r.pruned,
            r.orphans_pruned,
            r.bytes,
            started.elapsed()
        );
    }
}
