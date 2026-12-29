//! Live thinking sidecars.
//!
//! Fleet-spawned sessions run headless `claude --print`. Historically their
//! stdout was discarded ([`crate::session_launch`] set `Stdio::null()`) and
//! Fleet relied entirely on the JSONL transcript the CLI writes on disk. The
//! transcript is written at *message-completion* granularity — an assistant
//! message (thinking + text + tool_use) only lands once its `stop_reason` is
//! set. So a file-tailing observer can render a *completed* thinking block, but
//! never the token-by-token reasoning stream a first-party client (e.g. the
//! VS Code extension) shows live.
//!
//! To close that gap we spawn those sessions with
//! `--output-format stream-json --verbose --include-partial-messages` and point
//! the child's stdout at a *sidecar* file under `~/.fleet/live-thinking/`. The
//! stream-json output is newline-delimited JSON that carries
//! `content_block_delta` events whose `delta.type == "thinking_delta"` — the
//! incremental reasoning tokens. Tailing the sidecar therefore yields live
//! thinking without any new protocol; it is the same SSE payload the client
//! sees, just teed to a file we already know how to tail.
//!
//! The sidecar is named by the child PID (known right after spawn); the
//! session id is recovered from the `session_id` field the stream stamps on
//! every event, so the naming scheme never has to change session-creation
//! semantics.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A sidecar untouched for longer than this is skipped by `parse_sidecar`
/// without even being opened.
///
/// The main saving in the 700ms `read_live_thinking` poll comes from bailing as
/// soon as a file's first `session_id` event proves it isn't the session we
/// want — that turns a non-matching file from "parse to EOF" into "read one
/// line". This gate is a cheaper second guard that avoids the `open` entirely
/// for the pile of dead-process sidecars that accumulate under
/// `~/.fleet/live-thinking/` between sweeps of the periodic reclaimer
/// ([`spawn_prune_loop`], which deletes them at twice this age).
///
/// Because the early-out already makes the per-file cost trivial, this is set
/// generously — far above the 120s streaming window — so a *live* session that
/// simply went quiet keeps showing its last thinking. That case is real: an
/// agent finishes reasoning, raises a decision card, and the user reads the
/// thinking while deciding. A session that resumes streaming bumps the file's
/// mtime and re-enters the window on the next poll.
const STALE_SKIP_SECS: u64 = 1800;

/// Directory holding one sidecar per live Fleet-spawned session.
/// `None` only when the real home dir can't be resolved.
pub fn sidecar_dir() -> Option<PathBuf> {
    crate::session::get_fleet_dir().map(|d| d.join("live-thinking"))
}

/// Sidecar path for a spawned child, keyed by its PID. The stream itself
/// carries the session id, so the filename only needs to be unique per live
/// process.
pub fn sidecar_path_for_pid(pid: u32) -> Option<PathBuf> {
    sidecar_dir().map(|d| d.join(format!("pid-{pid}.jsonl")))
}

/// Ensure the sidecar directory exists; returns the dir path.
pub fn ensure_sidecar_dir() -> Result<PathBuf, String> {
    let dir = sidecar_dir().ok_or("no fleet dir")?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    Ok(dir)
}

/// The live thinking snapshot for one session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct LiveThinking {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// Accumulated text of the most recent thinking block in the current turn.
    pub thinking: String,
    /// True while the turn appears in progress (no terminal `result` line yet
    /// and the sidecar was written to recently).
    pub streaming: bool,
    /// Seconds since the sidecar file was last modified.
    #[serde(rename = "updatedSecsAgo")]
    pub updated_secs_ago: f64,
}

/// Read the live thinking for `session_id` by scanning the sidecar dir for the
/// file whose stream carries a matching `session_id`, then reconstructing the
/// latest thinking block from its `thinking_delta` events.
///
/// Returns `None` when no sidecar matches (session not Fleet-spawned, already
/// pruned, or predates this feature).
pub fn read_live_thinking(session_id: &str) -> Option<LiveThinking> {
    let dir = sidecar_dir()?;
    let entries = std::fs::read_dir(&dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        if let Some(lt) = parse_sidecar(&path, session_id) {
            return Some(lt);
        }
    }
    None
}

/// Parse one sidecar file. Returns `Some` only when the file's stream belongs
/// to `want_session`.
fn parse_sidecar(path: &Path, want_session: &str) -> Option<LiveThinking> {
    // Cheap `stat` before we open + read the whole file: a sidecar untouched
    // past the grace window belongs to a finished turn, so skip it without
    // parsing. This is what keeps the 700ms poll off the pile of dead-process
    // sidecars that accumulate under `~/.fleet/live-thinking/`. Reused at the
    // end for `updated_secs_ago` so we only `stat` once.
    let updated_secs_ago = match std::fs::metadata(path).and_then(|m| m.modified()) {
        // A future mtime (clock skew) means "just written" → age 0, not stale.
        Ok(mtime) => mtime.elapsed().map(|d| d.as_secs_f64()).unwrap_or(0.0),
        // Can't stat (file vanished mid-scan) → treat as stale and skip.
        Err(_) => f64::INFINITY,
    };
    if updated_secs_ago > STALE_SKIP_SECS as f64 {
        return None;
    }

    let mut fold = {
        let mut folds = FOLDS.lock().unwrap_or_else(|e| e.into_inner());
        folds
            .iter()
            .position(|(p, _)| p == path)
            .map(|i| folds.remove(i).1)
            .unwrap_or_default()
    };
    // Off the lock: the first read of a sidecar is the whole file.
    let read = fold.advance(path, want_session);
    let out = read.ok().and_then(|()| fold.snapshot(want_session, updated_secs_ago));
    let mut folds = FOLDS.lock().unwrap_or_else(|e| e.into_inner());
    folds.retain(|(p, _)| p != path);
    folds.push((path.to_path_buf(), fold));
    if folds.len() > FOLDS_CAP {
        folds.remove(0);
    }
    out
}

/// How far each sidecar has been read, least recently polled first. The poll
/// comes every 700ms and a turn's sidecar grows to tens of MB, all of which
/// used to be read and parsed again each time.
static FOLDS: Mutex<Vec<(PathBuf, Fold)>> = Mutex::new(Vec::new());
const FOLDS_CAP: usize = 64;

/// What the lines of one sidecar read so far add up to.
#[derive(Default)]
struct Fold {
    file_id: u64,
    /// Bytes consumed, always at a line start.
    offset: u64,
    file_session: Option<String>,
    /// Thinking text per content-block index for the *current* message; a
    /// `message_start` resets it so we only ever surface the latest turn's
    /// reasoning.
    blocks: BTreeMap<i64, String>,
    last_thinking_index: Option<i64>,
    saw_result: bool,
}

impl Fold {
    /// Read the complete lines added since the last call. The whole file is a
    /// single session's stream, so one that names another session than
    /// `want_session` is not read past the line that says so.
    fn advance(&mut self, path: &Path, want_session: &str) -> std::io::Result<()> {
        let mut file = std::fs::File::open(path)?;
        let meta = file.metadata()?;
        #[cfg(unix)]
        let file_id = std::os::unix::fs::MetadataExt::ino(&meta);
        #[cfg(not(unix))]
        let file_id = 0;
        if file_id != self.file_id || meta.len() < self.offset {
            *self = Fold { file_id, ..Default::default() };
        }
        if meta.len() == self.offset {
            return Ok(());
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        while self.file_session.as_deref().is_none_or(|s| s == want_session) {
            line.clear();
            let n = reader.read_until(b'\n', &mut line)?;
            // A line still being written is left for the next poll.
            if line.last() != Some(&b'\n') {
                break;
            }
            self.offset += n as u64;
            self.apply(&line);
        }
        Ok(())
    }

    fn apply(&mut self, line: &[u8]) {
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(line) else {
            return;
        };
        if self.file_session.is_none() {
            self.file_session =
                v.get("session_id").and_then(|s| s.as_str()).map(str::to_string);
        }
        match v.get("type").and_then(|t| t.as_str()) {
            Some("result") => self.saw_result = true,
            Some("stream_event") => {
                if let Some(event) = v.get("event") {
                    self.apply_event(event);
                }
            }
            _ => {}
        }
    }

    fn apply_event(&mut self, event: &serde_json::Value) {
        let index = || event.get("index").and_then(|i| i.as_i64()).unwrap_or(0);
        match event.get("type").and_then(|t| t.as_str()).unwrap_or("") {
            "message_start" => {
                // New assistant message → drop prior turn's blocks.
                self.blocks.clear();
                self.last_thinking_index = None;
                self.saw_result = false;
            }
            // The assistant message is complete, so its reasoning is no
            // longer streaming: from here until the next `message_start`
            // the agent is running tools. stream-json only emits
            // `message_stop` nested inside a `stream_event`, never at the
            // top level, so without this arm a tool call kept reporting
            // `streaming` and the stale block hid the working indicator.
            "message_stop" => self.saw_result = true,
            "content_block_start" => {
                let is_thinking = event
                    .get("content_block")
                    .and_then(|b| b.get("type"))
                    .and_then(|t| t.as_str())
                    == Some("thinking");
                if is_thinking {
                    self.blocks.entry(index()).or_default();
                    self.last_thinking_index = Some(index());
                }
            }
            "content_block_delta" => {
                let Some(delta) = event.get("delta") else { return };
                if delta.get("type").and_then(|t| t.as_str()) == Some("thinking_delta") {
                    if let Some(chunk) = delta.get("thinking").and_then(|t| t.as_str()) {
                        self.blocks.entry(index()).or_default().push_str(chunk);
                        self.last_thinking_index = Some(index());
                    }
                }
            }
            _ => {}
        }
    }

    fn snapshot(&self, want_session: &str, updated_secs_ago: f64) -> Option<LiveThinking> {
        let session_id = self.file_session.clone().filter(|s| s == want_session)?;
        let thinking = self
            .last_thinking_index
            .and_then(|idx| self.blocks.get(&idx).cloned())
            .unwrap_or_default();
        Some(LiveThinking {
            session_id,
            thinking,
            // Still streaming if we never saw the terminal result and the file
            // was touched within the streaming window.
            streaming: !self.saw_result && updated_secs_ago < 120.0,
            updated_secs_ago,
        })
    }
}

/// Age past which a sidecar is eligible for reclaiming by [`spawn_prune_loop`].
///
/// Nothing reads a sidecar once its mtime is older than [`STALE_SKIP_SECS`]
/// (30 min): `parse_sidecar` skips it without opening it. Twice that window
/// leaves a full extra half hour of margin, so a file is only ever deleted long
/// after the last moment it could have been shown. A file whose owning process
/// is still alive is kept regardless of age (see [`prune_old`]), so a turn that
/// sits quiet for hours behind a decision card keeps its sidecar.
pub const PRUNE_AGE_SECS: u64 = 2 * STALE_SKIP_SECS;

/// How often the background reclaimer sweeps the sidecar directory.
const PRUNE_INTERVAL_SECS: u64 = 10 * 60;

/// Start the periodic sidecar reclaimer on a background thread: one sweep now,
/// then one every [`PRUNE_INTERVAL_SECS`]. Idempotent per process, so every
/// long-lived host (the desktop app, `fleet serve`, `fleet webui`) can call it
/// unconditionally. A one-shot startup sweep alone let a desktop left open for
/// a day pile up 8 GB.
pub fn spawn_prune_loop() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("live-thinking-prune".into())
            .spawn(|| loop {
                prune_old(PRUNE_AGE_SECS);
                std::thread::sleep(std::time::Duration::from_secs(PRUNE_INTERVAL_SECS));
            });
    });
}

/// Remove sidecars older than `max_age_secs` whose owning process is gone.
/// Best-effort: errors are ignored.
pub fn prune_old(max_age_secs: u64) {
    if let Some(dir) = sidecar_dir() {
        prune_dir(&dir, max_age_secs);
    }
}

fn prune_dir(dir: &Path, max_age_secs: u64) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let stale = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map(|d| d.as_secs() > max_age_secs)
            .unwrap_or(false);
        if !stale {
            continue;
        }
        // A live writer keeps writing into the inode after an unlink, but the
        // reader lists the directory, so deleting a running turn's file would
        // blank its live thinking for the rest of the turn. A recycled pid only
        // delays reclaiming by one turn's lifetime.
        if sidecar_pid(&path).is_some_and(crate::session::is_process_alive) {
            continue;
        }
        let _ = std::fs::remove_file(&path);
    }
}

/// The child pid a `pid-<pid>.jsonl` sidecar is named after. `spawn-*` temp
/// names (renamed within moments of spawning) carry no claude pid.
fn sidecar_pid(path: &Path) -> Option<u32> {
    path.file_stem()?.to_str()?.strip_prefix("pid-")?.parse().ok()
}

/// Whether a raw stream-json line from the CLI is worth writing to the
/// sidecar. Top-level `user` lines are dropped: they echo tool results — with
/// `--verbose`, including every subagent's base64 screenshots, ~670 KB a line —
/// and made up ~96% of a 200 MB sidecar. The reader only consumes `system` /
/// `stream_event` / `result` lines, and the session id it keys on is stamped on
/// the `system` lines that open every stream.
///
/// A prefix check, not a parse: the host copies every line. The CLI writes
/// `type` first on user lines (not on every line — `result` lines open with
/// other keys); a user line that ever arrived in another order would only be
/// kept, never lose a line the reader needs.
pub fn keep_sidecar_line(line: &[u8]) -> bool {
    let start = line.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(line.len());
    !line[start..].starts_with(br#"{"type":"user""#)
}

/// Delete every sidecar whose stream belongs to `session_id`, whatever its
/// age. A session's first stamped event names it, so each file costs one or
/// two lines to rule out.
pub fn remove_for_session(session_id: &str) {
    let Some(dir) = sidecar_dir() else { return };
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        if stream_session(&path).as_deref() == Some(session_id) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// The session id the first stamped event of a sidecar carries.
fn stream_session(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    BufReader::new(file).lines().map_while(Result::ok).find_map(|line| {
        let v: serde_json::Value = serde_json::from_str(&line).ok()?;
        v.get("session_id")?.as_str().map(str::to_string)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_sidecar(dir: &Path, name: &str, lines: &[&str]) -> PathBuf {
        let p = dir.join(name);
        let mut f = std::fs::File::create(&p).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
        p
    }

    #[test]
    fn parses_thinking_deltas_for_matching_session() {
        let tmp = std::env::temp_dir().join(format!("lt-test-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let path = write_sidecar(
            &tmp,
            "pid-1.jsonl",
            &[
                r#"{"type":"system","session_id":"abc"}"#,
                r#"{"type":"stream_event","event":{"type":"message_start"},"session_id":"abc"}"#,
                r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}},"session_id":"abc"}"#,
                r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"17 * 23"}},"session_id":"abc"}"#,
                r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":" = 391"}},"session_id":"abc"}"#,
            ],
        );
        let lt = parse_sidecar(&path, "abc").expect("should match");
        assert_eq!(lt.session_id, "abc");
        assert_eq!(lt.thinking, "17 * 23 = 391");
        assert!(lt.streaming, "no result line + fresh file → streaming");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn returns_none_for_non_matching_session() {
        let tmp = std::env::temp_dir().join(format!("lt-test2-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let path = write_sidecar(
            &tmp,
            "pid-2.jsonl",
            &[r#"{"type":"system","session_id":"other"}"#],
        );
        assert!(parse_sidecar(&path, "abc").is_none());
        let _ = std::fs::remove_file(&path);
    }

    /// Backdate a file's mtime by `secs_ago` seconds (unix `utimes`), so we can
    /// exercise the stale-skip path without waiting real time.
    #[cfg(unix)]
    fn backdate_mtime(path: &Path, secs_ago: u64) {
        use std::os::unix::ffi::OsStrExt;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let when = now - secs_ago as i64;
        let tv = libc::timeval {
            tv_sec: when as libc::time_t,
            tv_usec: 0,
        };
        let times = [tv, tv];
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let rc = unsafe { libc::utimes(c.as_ptr(), times.as_ptr()) };
        assert_eq!(rc, 0, "utimes failed");
    }

    #[cfg(unix)]
    #[test]
    fn skips_sidecar_stale_beyond_grace_window() {
        let tmp = std::env::temp_dir().join(format!("lt-test-stale-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let path = write_sidecar(
            &tmp,
            "pid-9.jsonl",
            &[
                r#"{"type":"system","session_id":"stale"}"#,
                r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}},"session_id":"stale"}"#,
                r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"old reasoning"}},"session_id":"stale"}"#,
            ],
        );
        // Backdate well past the streaming grace window. Even though the session
        // id matches, a long-untouched sidecar must be skipped so the 700ms hot
        // poll path never parses finished sessions' files.
        backdate_mtime(&path, STALE_SKIP_SECS + 100);
        assert!(
            parse_sidecar(&path, "stale").is_none(),
            "sidecar older than the grace window must be skipped without parsing"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn nested_message_stop_ends_streaming_until_next_message() {
        let tmp = std::env::temp_dir().join(format!("lt-test4-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let head = [
            r#"{"type":"stream_event","event":{"type":"message_start"},"session_id":"m"}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}},"session_id":"m"}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan"}},"session_id":"m"}"#,
            r#"{"type":"stream_event","event":{"type":"message_stop"},"session_id":"m"}"#,
        ];
        let path = write_sidecar(&tmp, "pid-4.jsonl", &head);
        let lt = parse_sidecar(&path, "m").unwrap();
        assert!(!lt.streaming, "a finished message (tool running) is not streaming");

        let mut resumed = head.to_vec();
        resumed.push(r#"{"type":"stream_event","event":{"type":"message_start"},"session_id":"m"}"#);
        let path = write_sidecar(&tmp, "pid-4.jsonl", &resumed);
        assert!(parse_sidecar(&path, "m").unwrap().streaming, "next message streams again");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_growing_sidecar_is_read_from_where_the_last_poll_stopped() {
        let tmp = tempfile::tempdir().unwrap();
        let delta = |t: &str| {
            format!(
                r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"thinking_delta","thinking":"{t}"}}}},"session_id":"g"}}"#
            )
        };
        let path = write_sidecar(tmp.path(), "pid-6.jsonl", &[&delta("one")]);
        let append = |bytes: &str| {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(bytes.as_bytes()).unwrap();
        };
        let thinking = || parse_sidecar(&path, "g").unwrap().thinking;
        assert_eq!(thinking(), "one");
        assert_eq!(thinking(), "one", "polling again adds nothing");

        // Blank out what was already read, keeping its length: a re-read from
        // the top would lose "one".
        let len = std::fs::metadata(&path).unwrap().len() as usize;
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let mut blank = vec![b' '; len - 1];
        blank.push(b'\n');
        (&f).write_all(&blank).unwrap();

        let next = delta(" two");
        append(&next[..20]);
        assert_eq!(thinking(), "one", "half a line waits");
        append(&format!("{}\n", &next[20..]));
        assert_eq!(thinking(), "one two");
        assert!(parse_sidecar(&path, "other").is_none());
        assert_eq!(thinking(), "one two", "a poll for another session loses nothing");

        // A file that shrank is another stream: start over.
        std::fs::write(&path, format!("{}\n", delta("new"))).unwrap();
        assert_eq!(thinking(), "new");
    }

    #[test]
    fn message_start_resets_prior_turn() {
        let tmp = std::env::temp_dir().join(format!("lt-test3-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let path = write_sidecar(
            &tmp,
            "pid-3.jsonl",
            &[
                r#"{"type":"stream_event","event":{"type":"message_start"},"session_id":"s"}"#,
                r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}},"session_id":"s"}"#,
                r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"OLD"}},"session_id":"s"}"#,
                r#"{"type":"stream_event","event":{"type":"message_start"},"session_id":"s"}"#,
                r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}},"session_id":"s"}"#,
                r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"NEW"}},"session_id":"s"}"#,
            ],
        );
        let lt = parse_sidecar(&path, "s").unwrap();
        assert_eq!(lt.thinking, "NEW");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn keep_sidecar_line_drops_only_user_lines() {
        assert!(!keep_sidecar_line(br#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":[{"type":"image","source":{"data":"AAAA"}}]}]},"parent_tool_use_id":"t1","session_id":"s"}"#));
        assert!(!keep_sidecar_line(b"  {\"type\":\"user\",\"message\":{}}\n"));
        assert!(keep_sidecar_line(br#"{"type":"system","subtype":"init","session_id":"s"}"#));
        assert!(keep_sidecar_line(br#"{"type":"stream_event","event":{"type":"message_start"},"session_id":"s"}"#));
        assert!(keep_sidecar_line(br#"{"type":"result","session_id":"s"}"#));
        assert!(keep_sidecar_line(br#"{"type":"assistant","message":{"role":"user"}}"#));
        assert!(keep_sidecar_line(b"\n"));
    }

    /// The host writes a stream through `keep_sidecar_line`; the filtered file
    /// must still be recognised by session id and rebuild the same thinking.
    #[test]
    fn filtered_stream_keeps_session_and_thinking() {
        let tmp = std::env::temp_dir().join(format!("lt-test-filter-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let big_image = format!(
            r#"{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"t1","content":[{{"type":"image","source":{{"type":"base64","media_type":"image/png","data":"{}"}}}}]}}]}},"parent_tool_use_id":"t0","session_id":"f"}}"#,
            "A".repeat(200_000)
        );
        let raw: Vec<String> = [
            r#"{"type":"system","subtype":"hook_started","session_id":"f"}"#,
            r#"{"type":"system","subtype":"init","session_id":"f"}"#,
            r#"{"type":"stream_event","event":{"type":"message_start"},"session_id":"f"}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}},"session_id":"f"}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"look at "}},"session_id":"f"}"#,
            big_image.as_str(),
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"ok"}]},"session_id":"f"}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"the shot"}},"session_id":"f"}"#,
        ]
        .iter()
        .map(|l| l.to_string())
        .collect();
        let kept: Vec<&str> = raw
            .iter()
            .map(String::as_str)
            .filter(|l| keep_sidecar_line(format!("{l}\n").as_bytes()))
            .collect();
        assert_eq!(kept.len(), raw.len() - 2, "both user lines dropped, nothing else");
        let path = write_sidecar(&tmp, "pid-5.jsonl", &kept);
        assert!(std::fs::metadata(&path).unwrap().len() < 10_000);
        let lt = parse_sidecar(&path, "f").expect("filtered sidecar still matches its session");
        assert_eq!(lt.thinking, "look at the shot");
        assert!(lt.streaming);
        assert_eq!(stream_session(&path).as_deref(), Some("f"));
        assert!(parse_sidecar(&path, "other").is_none());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn prune_dir_removes_only_old_files_of_dead_processes() {
        let tmp = std::env::temp_dir().join(format!("lt-test-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let line = [r#"{"type":"system","session_id":"p"}"#];
        // Pid far above any real pid_max: never alive.
        let old_dead = write_sidecar(&tmp, "pid-999999999.jsonl", &line);
        let old_spawn = write_sidecar(&tmp, "spawn-1-2.jsonl", &line);
        let old_live = write_sidecar(&tmp, &format!("pid-{}.jsonl", std::process::id()), &line);
        let fresh_dead = write_sidecar(&tmp, "pid-999999998.jsonl", &line);
        let old_other = tmp.join("notes.txt");
        std::fs::write(&old_other, "x").unwrap();
        for p in [&old_dead, &old_spawn, &old_live, &old_other] {
            backdate_mtime(p, PRUNE_AGE_SECS + 100);
        }
        prune_dir(&tmp, PRUNE_AGE_SECS);
        assert!(!old_dead.exists(), "old sidecar of a dead process is reclaimed");
        assert!(!old_spawn.exists(), "old un-renamed spawn temp file is reclaimed");
        assert!(old_live.exists(), "a live process's sidecar is kept whatever its age");
        assert!(fresh_dead.exists(), "a recent sidecar is kept");
        assert!(old_other.exists(), "non-jsonl files are left alone");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
