//! Incremental per-file fold of Claude transcripts.
//!
//! The usage receipts and the daily report both need every finalized turn of a
//! day's transcripts. Those files are append-only and large (4 GB touched in
//! one day on 2026-12-25), and the report is recomputed every ten minutes, so
//! folding them whole each time read the day's total over and over: 2 TB in 51
//! hours. Here each file is folded once and then only its new bytes are read.
//!
//! One fold carries what both consumers need, so a file that moved is read once
//! for the two of them.
//!
//! The report scheduler saves the folds after each round ([`persist`]) and the
//! next process starts from them, so a restart does not re-read the day either.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::today_usage::{local_date_str, local_tz_id, parse_iso_ms, SessionCells};

/// What one local day contributed to a transcript, beyond tokens and cost.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct DayActivity {
    /// Hashes of the message ids already counted on this day.
    #[serde(with = "id_set")]
    seen: HashSet<u64>,
    pub(crate) tool_calls: HashMap<String, u32>,
    pub(crate) web_search_requests: u64,
}

/// A Claude transcript folded up to some point: the results so far plus what
/// the fold needs to carry on — the message ids already counted (a streamed
/// turn is written several times under one id) and the model in flight.
///
/// Ids are kept as 64-bit hashes: a transcript holds thousands of them, and at
/// that count a collision is out of reach (about 1e-12 per file).
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct ClaudeFold {
    #[serde(with = "cell_list")]
    pub(crate) cells: SessionCells,
    /// Keyed by local date. A day is present iff a finalized assistant turn
    /// carries a timestamp on it.
    pub(crate) days: BTreeMap<String, DayActivity>,
    pub(crate) ai_title: Option<String>,
    pub(crate) slug: Option<String>,
    #[serde(with = "id_set")]
    seen: HashSet<u64>,
    last_model: Option<String>,
}

/// Not `DefaultHasher`: these go to disk, and its algorithm may change between
/// Rust releases.
fn id_hash(id: &str) -> u64 {
    let digest = Sha256::digest(id.as_bytes());
    u64::from_le_bytes(digest[..8].try_into().expect("8 bytes"))
}

/// Message-id hashes as one base64 string; as JSON numbers they made up most of
/// the file.
mod id_set {
    use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine as _};
    use serde::{de::Error, Deserialize, Deserializer, Serializer};
    use std::collections::HashSet;

    pub(super) fn serialize<S: Serializer>(ids: &HashSet<u64>, s: S) -> Result<S::Ok, S::Error> {
        let bytes: Vec<u8> = ids.iter().flat_map(|id| id.to_le_bytes()).collect();
        s.serialize_str(&STANDARD_NO_PAD.encode(bytes))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<HashSet<u64>, D::Error> {
        let bytes = STANDARD_NO_PAD
            .decode(String::deserialize(d)?)
            .map_err(D::Error::custom)?;
        if bytes.len() % 8 != 0 {
            return Err(D::Error::custom("truncated id list"));
        }
        Ok(bytes
            .chunks_exact(8)
            .map(|b| u64::from_le_bytes(b.try_into().expect("8 bytes")))
            .collect())
    }
}

/// Cells as a list: a JSON object cannot be keyed by a `(date, model)` tuple.
mod cell_list {
    use crate::today_usage::{LineAcc, SessionCells};
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(cells: &SessionCells, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(cells.iter())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<SessionCells, D::Error> {
        Ok(Vec::<((String, String), LineAcc)>::deserialize(d)?
            .into_iter()
            .collect())
    }
}

impl ClaudeFold {
    #[cfg(test)]
    pub(crate) fn feed(&mut self, text: &str) {
        for line in text.lines() {
            self.feed_line(line);
        }
    }

    fn feed_line(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if let Some(s) = v.get("slug").and_then(Value::as_str) {
            if self.slug.as_deref() != Some(s) {
                self.slug = Some(s.to_string());
            }
        }
        match v.get("type").and_then(Value::as_str) {
            Some("ai-title") => {
                if let Some(t) = v.get("aiTitle").and_then(Value::as_str) {
                    self.ai_title = Some(t.to_string());
                }
            }
            Some("assistant") => self.feed_assistant(&v),
            _ => {}
        }
    }

    fn feed_assistant(&mut self, v: &Value) {
        let Some(msg) = v.get("message").and_then(Value::as_object) else {
            return;
        };
        if msg.get("stop_reason").map_or(true, Value::is_null) {
            return;
        }
        let id = msg
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(id_hash);
        let date = v
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_iso_ms)
            .map(local_date_str);
        let usage = msg.get("usage");
        let web_search = usage
            .and_then(|u| u.get("server_tool_use"))
            .and_then(|s| s.get("web_search_requests"))
            .and_then(Value::as_u64)
            .unwrap_or(0);

        // Activity dedups within a day while usage dedups across the file, so
        // an id repeated on both sides of midnight counts its tools on both
        // days and its tokens on the first.
        if let Some(date) = &date {
            if !self.days.contains_key(date) {
                self.days.insert(date.clone(), DayActivity::default());
            }
            let day = self.days.get_mut(date).expect("inserted above");
            if id.is_none_or(|id| day.seen.insert(id)) {
                day.web_search_requests = day.web_search_requests.saturating_add(web_search);
                for block in msg
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                        continue;
                    }
                    if let Some(name) = block.get("name").and_then(Value::as_str) {
                        *day.tool_calls.entry(name.to_string()).or_insert(0) += 1;
                    }
                }
            }
        }

        if id.is_some_and(|id| !self.seen.insert(id)) {
            return;
        }

        // Advance model tracking even for undated turns (matches the range folder).
        // Placeholder ids (`<synthetic>` control turns, `unknown`) never open a
        // line of their own; their usage folds under the real model in flight.
        let turn_model = msg
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| crate::session::is_real_model_id(m));
        if let Some(m) = turn_model {
            self.last_model = Some(m.to_string());
        }
        let model = self.last_model.clone().unwrap_or_default();

        let count = |key: &str| {
            usage
                .and_then(|u| u.get(key))
                .and_then(Value::as_u64)
                .unwrap_or(0)
        };
        let turn = crate::model_cost::TurnUsage {
            input_tokens: count("input_tokens"),
            output_tokens: count("output_tokens"),
            cache_creation_tokens: count("cache_creation_input_tokens"),
            cache_creation_1h_tokens: crate::model_cost::parse_cache_creation_1h(usage),
            cache_read_tokens: count("cache_read_input_tokens"),
            web_search_requests: web_search,
        };
        let cost = crate::model_cost::turn_cost_usd(&model, &turn);
        // Empty date bucket = no timestamp: every day-bounded window drops it.
        self.cells
            .entry((date.unwrap_or_default(), model))
            .or_default()
            .add(
                turn.input_tokens,
                turn.cache_creation_tokens,
                turn.cache_creation_1h_tokens,
                turn.cache_read_tokens,
                turn.output_tokens,
                cost,
            );
    }
}

/// How many bytes before the resume point must still read the same for the
/// file to count as "the one folded so far, plus more".
const ANCHOR_LEN: u64 = 1024;

/// One transcript's fold and the evidence needed to resume it.
#[derive(Serialize, Deserialize)]
struct FileFold {
    fold: ClaudeFold,
    /// [`tz_key`] the date buckets were cut under.
    tz: String,
    identity: u64,
    modified: Option<SystemTime>,
    /// Bytes folded: up to the end of the last complete line.
    offset: u64,
    /// Bytes seen, a line still being written included.
    eof: u64,
    /// Hash of the bytes just before `offset` — not the bytes, which are
    /// conversation text and would end up in the saved file.
    anchor: [u8; 32],
}

/// Inode on Unix; elsewhere the creation time, which a replaced file changes too.
fn identity(meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        std::os::unix::fs::MetadataExt::ino(meta)
    }
    #[cfg(not(unix))]
    {
        meta.created()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as u64)
    }
}

fn read_anchor(file: &mut std::fs::File, offset: u64) -> std::io::Result<[u8; 32]> {
    let len = offset.min(ANCHOR_LEN);
    let mut anchor = vec![0u8; len as usize];
    file.seek(SeekFrom::Start(offset - len))?;
    file.read_exact(&mut anchor)?;
    Ok(Sha256::digest(&anchor).into())
}

/// Bring `prev` up to date with `path`. Returns the fold and how many bytes
/// were read to get there, the anchor check aside.
///
/// Unchanged (same file, size and mtime) reads nothing; grown reads the tail.
/// Anything else — shorter, replaced, rewritten at the same size, different
/// bytes before the resume point, or date buckets cut under another timezone —
/// starts over from byte zero.
fn advance(path: &Path, prev: Option<FileFold>, tz: &str) -> std::io::Result<(FileFold, u64)> {
    let prev = prev.filter(|p| p.tz == tz);
    if let Some(p) = prev.as_ref() {
        let meta = std::fs::metadata(path)?;
        if identity(&meta) == p.identity
            && meta.len() == p.eof
            && p.modified.is_some()
            && meta.modified().ok() == p.modified
        {
            return Ok((prev.expect("checked above"), 0));
        }
    }

    let mut file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    let identity = identity(&meta);
    let prev = match prev {
        Some(p)
            if p.identity == identity
                && meta.len() > p.eof
                && read_anchor(&mut file, p.offset)? == p.anchor =>
        {
            Some(p)
        }
        _ => None,
    };
    let (mut fold, start) = prev.map_or_else(Default::default, |p| (p.fold, p.offset));

    file.seek(SeekFrom::Start(start))?;
    let mut offset = start;
    let mut eof = start;
    let mut reader = BufReader::with_capacity(256 * 1024, &mut file);
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)? as u64;
        if n == 0 {
            break;
        }
        eof += n;
        // A last line with no newline counts as complete when it parses on its
        // own — a half-written JSON object cannot — so a transcript that simply
        // ends without a newline still has its last turn counted. Otherwise it
        // is left for the next call.
        if line.last() != Some(&b'\n')
            && serde_json::from_slice::<serde::de::IgnoredAny>(&line).is_err()
        {
            break;
        }
        fold.feed_line(&String::from_utf8_lossy(&line));
        offset = eof;
    }
    drop(reader);

    // The mtime belongs to the bytes read only if nothing was appended since;
    // when something was, the size already tells the next call.
    let modified = file
        .metadata()
        .ok()
        .filter(|m| m.len() == eof)
        .and_then(|m| m.modified().ok());
    let anchor = read_anchor(&mut file, offset)?;
    Ok((
        FileFold {
            fold,
            tz: tz.to_string(),
            identity,
            modified,
            offset,
            eof,
            anchor,
        },
        eof - start,
    ))
}

/// Identifies the timezone rules local dates are computed under.
///
/// The zone name alone is not enough: CoreFoundation caches it for the life of
/// the process, while `chrono::Local` follows `/etc/localtime`. The January and
/// July offsets come from chrono and are stable across DST switches.
pub(crate) fn tz_key() -> String {
    use chrono::{Datelike, TimeZone};
    static MEMO: Mutex<Option<(Instant, String)>> = Mutex::new(None);
    let mut memo = MEMO.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((at, key)) = memo.as_ref() {
        if at.elapsed() < Duration::from_secs(1) {
            return key.clone();
        }
    }
    let year = chrono::Local::now().year();
    let offset = |month| {
        chrono::Local
            .with_ymd_and_hms(year, month, 1, 12, 0, 0)
            .earliest()
            .map(|t| t.format("%z").to_string())
            .unwrap_or_default()
    };
    let key = format!("{} {} {}", local_tz_id(), offset(1), offset(7));
    *memo = Some((Instant::now(), key.clone()));
    key
}

/// How long an untouched fold is kept. Has to outlast the report's ten-minute
/// round, which touches every transcript of the day. A time limit rather than a
/// count: a day with more transcripts than the count would evict each fold
/// before its next use and read everything again every round.
const KEEP_UNTOUCHED: Duration = Duration::from_secs(45 * 60);
const SWEEP_EVERY: Duration = Duration::from_secs(60);

type Slot = Arc<Mutex<Option<FileFold>>>;

#[derive(Default)]
struct Folds {
    slots: HashMap<String, (Instant, Slot)>,
    swept: Option<Instant>,
}

impl Folds {
    fn from_saved(files: HashMap<String, FileFold>, now: Instant) -> Self {
        Folds {
            slots: files
                .into_iter()
                .map(|(path, file)| (path, (now, Arc::new(Mutex::new(Some(file))))))
                .collect(),
            swept: Some(now),
        }
    }

    fn slot(&mut self, path: &str, now: Instant) -> Slot {
        if self
            .swept
            .is_none_or(|t| now.saturating_duration_since(t) >= SWEEP_EVERY)
        {
            self.swept = Some(now);
            self.slots
                .retain(|_, (used, _)| now.saturating_duration_since(*used) < KEEP_UNTOUCHED);
        }
        let entry = self
            .slots
            .entry(path.to_string())
            .or_insert_with(|| (now, Slot::default()));
        entry.0 = now;
        entry.1.clone()
    }
}

static FOLDS: Mutex<Option<Folds>> = Mutex::new(None);
/// Set when a fold moved since the last [`persist`].
static DIRTY: AtomicBool = AtomicBool::new(false);

/// Bring `path`'s fold up to date and read it with `f`. `None` when the file
/// cannot be read.
///
/// Callers after the same file wait for one fold; different files do not wait
/// for each other.
pub(crate) fn with_fold<R>(path: &str, f: impl FnOnce(&ClaudeFold) -> R) -> Option<R> {
    let slot = FOLDS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(|| {
            let saved = saved_path().map(|p| load_from(&p)).unwrap_or_default();
            Folds::from_saved(saved, Instant::now())
        })
        .slot(path, Instant::now());
    let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
    // Taken out while it is being advanced, so an error or a panic halfway
    // leaves nothing behind and the next call starts over.
    let (file, read) = advance(Path::new(path), slot.take(), &tz_key()).ok()?;
    if read > 0 {
        DIRTY.store(true, Ordering::Relaxed);
    }
    Some(f(&slot.insert(file).fold))
}

// ── Saved folds ──────────────────────────────────────────────────────────────
//
// A saved fold is trusted exactly as far as one in memory: `advance` checks it
// against the file (inode, size, mtime, anchor, timezone) before resuming it.
// What `advance` cannot see is that the code which made the fold has changed —
// `semantics` covers that. Processes overwrite each other's file whole; a lost
// entry only costs reading that transcript again.

/// Bump when something the fold depends on changes outside the files hashed by
/// [`semantics`]: `LineAcc`, timestamp parsing, `session::is_real_model_id`.
const SAVED_VERSION: u32 = 1;

/// Identifies the code that made a fold. Costs are computed while folding, so a
/// price change must throw saved folds away; hashing the sources makes that
/// automatic, at the price of one full read after an upgrade that touched them.
fn semantics() -> String {
    let mut h = Sha256::new();
    h.update(SAVED_VERSION.to_le_bytes());
    h.update(include_str!("model_cost.rs"));
    h.update(include_str!("claude_fold.rs"));
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Only transcripts written to this recently are saved. A report covers today,
/// so older ones (a backfill of past days folds up to 90 days of them) would
/// only make the file big.
const SAVE_MODIFIED_WITHIN: Duration = Duration::from_secs(2 * 24 * 3600);

#[derive(Serialize)]
struct SavedRef<'a> {
    semantics: String,
    files: &'a BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct Saved {
    semantics: String,
    files: HashMap<String, FileFold>,
}

/// `~/.fleet/claude-fold-cache.json`. None in unit tests, which must neither
/// see nor touch the user's file.
fn saved_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    crate::session::real_home_dir().map(|h| h.join(".fleet").join("claude-fold-cache.json"))
}

/// Folds saved by an earlier process. Empty when the file is absent, damaged or
/// made by different code; everything is then folded from the transcripts.
fn load_from(path: &Path) -> HashMap<String, FileFold> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Saved>(&bytes).ok())
        .filter(|saved| saved.semantics == semantics())
        .map(|saved| saved.files)
        .unwrap_or_default()
}

fn store_to(path: &Path, slots: Vec<(String, Slot)>, now: SystemTime) -> std::io::Result<()> {
    let mut files = BTreeMap::new();
    for (name, slot) in slots {
        // Incognito titles must not outlive the session's own directory.
        if crate::incognito::is_incognito_path(Path::new(&name)) {
            continue;
        }
        let slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(file) = slot.as_ref() else { continue };
        let recent = file.modified.is_none_or(|m| {
            now.duration_since(m)
                .map_or(true, |age| age < SAVE_MODIFIED_WITHIN)
        });
        if recent {
            files.insert(name, serde_json::to_value(file)?);
        }
    }
    let bytes = serde_json::to_vec(&SavedRef {
        semantics: semantics(),
        files: &files,
    })?;
    crate::atomic_json::write_atomic_private(path, &bytes)
}

/// Save the folds for the next process, if any moved since the last call.
pub(crate) fn persist() {
    let Some(path) = saved_path() else { return };
    if !DIRTY.swap(false, Ordering::Relaxed) {
        return;
    }
    let slots = FOLDS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .flat_map(|folds| folds.slots.iter())
        .map(|(name, (_, slot))| (name.clone(), slot.clone()))
        .collect();
    if let Err(e) = store_to(&path, slots, SystemTime::now()) {
        DIRTY.store(true, Ordering::Relaxed);
        crate::log_debug(&format!("[claude-fold] saving folds failed: {e}"));
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// Save one fold and read it back, as a restart would.
    pub(super) fn restart(dir: &Path, path: &Path, state: FileFold) -> Option<FileFold> {
        let saved = dir.join("folds.json");
        let name = path.to_string_lossy().to_string();
        let slot = Arc::new(Mutex::new(Some(state)));
        store_to(&saved, vec![(name.clone(), slot)], SystemTime::now()).unwrap();
        load_from(&saved).remove(&name)
    }

    /// Fold `text` in two steps with a restart after the first `cut` bytes.
    pub(crate) fn fold_across_a_restart(text: &[u8], cut: usize) -> ClaudeFold {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, &text[..cut]).unwrap();
        let state = advance(&path, None, "tz").unwrap().0;
        let offset = state.offset;
        let state = restart(dir.path(), &path, state);
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut file, &text[cut..]).unwrap();
        let (state, read) = advance(&path, state, "tz").unwrap();
        assert_eq!(read, text.len() as u64 - offset, "resumed, not started over");
        state.fold
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn turn(id: &str, ts: &str, out: u64, tool: &str) -> String {
        serde_json::json!({
            "type": "assistant", "slug": format!("slug-{id}"), "timestamp": ts,
            "message": {
                "id": id, "model": "claude-opus-5-5", "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "你好"}, {"type": "tool_use", "name": tool}],
                "usage": {"input_tokens": 10, "output_tokens": out,
                          "server_tool_use": {"web_search_requests": 1}}
            }
        })
        .to_string()
    }

    /// Everything a consumer can read off a fold, in comparable form.
    fn view(f: &ClaudeFold) -> String {
        let cells: BTreeMap<_, _> = f.cells.iter().map(|(k, v)| (k, format!("{v:?}"))).collect();
        let days: Vec<_> = f
            .days
            .iter()
            .map(|(d, a)| (d, a.tool_calls.iter().collect::<BTreeMap<_, _>>(), a.web_search_requests))
            .collect();
        format!("{cells:?} {days:?} {:?} {:?}", f.ai_title, f.slug)
    }

    fn whole(text: &[u8]) -> String {
        let mut f = ClaudeFold::default();
        f.feed(&String::from_utf8_lossy(text));
        view(&f)
    }

    fn corpus() -> Vec<u8> {
        [
            turn("m1", "2026-12-07T01:00:00Z", 5, "Bash"),
            r#"{"type":"user","message":{"content":"问题"}}"#.to_string(),
            turn("m2", "2026-12-07T02:00:00Z", 7, "Edit"),
            r#"{"type":"ai-title","aiTitle":"标题一"}"#.to_string(),
            "not json".to_string(),
            turn("m2", "2026-12-07T02:00:01Z", 7, "Edit"),
            // The same id two days later: tokens once, tools on both days.
            turn("m2", "2026-12-09T02:00:01Z", 7, "Read"),
            String::new(),
            r#"{"type":"ai-title","aiTitle":"标题二"}"#.to_string(),
            turn("m3", "2026-12-09T03:00:00Z", 11, "Bash"),
        ]
        .join("\n")
        .into_bytes()
    }

    #[test]
    fn appends_cut_at_any_byte_match_a_whole_fold() {
        let text = corpus();
        let dir = tempfile::tempdir().unwrap();
        for step in [1usize, 7, 64, 333] {
            let path = dir.path().join(format!("{step}.jsonl"));
            std::fs::write(&path, b"").unwrap();
            let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            let mut state = None;
            for chunk in text.chunks(step) {
                file.write_all(chunk).unwrap();
                state = Some(advance(&path, state.take(), "tz").unwrap().0);
            }
            assert_eq!(view(&state.unwrap().fold), whole(&text), "step {step}");
        }
    }

    #[test]
    fn only_appended_bytes_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let mut text = corpus();
        text.push(b'\n');
        std::fs::write(&path, &text).unwrap();
        let (state, read) = advance(&path, None, "tz").unwrap();
        assert_eq!(read, text.len() as u64);
        let (state, read) = advance(&path, Some(state), "tz").unwrap();
        assert_eq!(read, 0, "an unchanged file must not be read");
        let more = turn("m4", "2026-12-09T04:00:00Z", 1, "Bash") + "\n";
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(more.as_bytes())
            .unwrap();
        let (state, read) = advance(&path, Some(state), "tz").unwrap();
        assert_eq!(read, more.len() as u64);
        text.extend_from_slice(more.as_bytes());
        assert_eq!(view(&state.fold), whole(&text));
    }

    #[test]
    fn a_rewritten_file_is_folded_from_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let a = turn("a", "2026-12-07T01:00:00Z", 5, "Bash") + "\n";
        let b = turn("b", "2026-12-07T01:00:00Z", 6, "Bash") + "\n";
        let long = format!("{b}{b}{}\n", turn("c", "2026-12-08T01:00:00Z", 1, "Edit"));
        assert_eq!(a.len(), b.len());
        for (name, before, after) in [
            ("shorter", format!("{a}{a}"), b.clone()),
            ("same size", a.clone(), b.clone()),
            ("longer", a.clone(), long.clone()),
            ("emptied", a.clone(), String::new()),
        ] {
            let path = dir.path().join("t.jsonl");
            std::fs::write(&path, &before).unwrap();
            let state = advance(&path, None, "tz").unwrap().0;
            std::thread::sleep(Duration::from_millis(5));
            std::fs::write(&path, &after).unwrap();
            let state = advance(&path, Some(state), "tz").unwrap().0;
            assert_eq!(view(&state.fold), whole(after.as_bytes()), "{name}");
        }
        // Replaced by rename, sharing a long prefix with the old one.
        let path = dir.path().join("r.jsonl");
        std::fs::write(&path, &a).unwrap();
        let state = advance(&path, None, "tz").unwrap().0;
        let tmp = dir.path().join("r.tmp");
        std::fs::write(&tmp, format!("{a}{b}")).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        let (state, read) = advance(&path, Some(state), "tz").unwrap();
        assert_eq!(read, (a.len() + b.len()) as u64);
        assert_eq!(view(&state.fold), whole(format!("{a}{b}").as_bytes()));
    }

    #[test]
    fn a_timezone_change_recuts_the_days() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, corpus()).unwrap();
        let state = advance(&path, None, "one").unwrap().0;
        let (_, read) = advance(&path, Some(state), "two").unwrap();
        assert_eq!(read, corpus().len() as u64);
    }

    #[test]
    fn folds_in_use_survive_a_sweep_and_idle_ones_do_not() {
        let start = Instant::now();
        let mut folds = Folds::default();
        for i in 0..1000 {
            folds.slot(&format!("day-{i}"), start);
        }
        folds.slot("idle", start);
        let next_round = start + Duration::from_secs(11 * 60);
        for i in 0..1000 {
            folds.slot(&format!("day-{i}"), next_round);
        }
        assert_eq!(folds.slots.len(), 1001);
        folds.slot("day-0", start + KEEP_UNTOUCHED + Duration::from_secs(1));
        assert_eq!(folds.slots.len(), 1000);
        assert!(!folds.slots.contains_key("idle"));
    }

    #[test]
    fn a_restart_at_any_point_matches_a_whole_fold() {
        let text = corpus();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, b"").unwrap();
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        let mut state = None;
        for chunk in text.chunks(97) {
            file.write_all(chunk).unwrap();
            let (next, _) = advance(&path, state.take(), "tz").unwrap();
            state = testing::restart(dir.path(), &path, next);
            let (next, read) = advance(&path, state.take(), "tz").unwrap();
            assert_eq!(read, 0, "an unchanged file must not be read after a restart");
            state = Some(next);
        }
        assert_eq!(view(&state.unwrap().fold), whole(&text));
    }

    #[test]
    fn costs_survive_a_restart_bit_for_bit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let text: String = (0..500)
            .map(|i| turn(&format!("m{i}"), "2026-12-07T01:00:00Z", i * 7919 + 1, "Bash") + "\n")
            .collect();
        std::fs::write(&path, &text).unwrap();
        let state = advance(&path, None, "tz").unwrap().0;
        let before = view(&state.fold);
        let state = testing::restart(dir.path(), &path, state).unwrap();
        assert_eq!(view(&state.fold), before);
    }

    #[test]
    fn saved_folds_are_checked_against_the_file_and_the_code() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let a = turn("a", "2026-12-07T01:00:00Z", 5, "Bash") + "\n";
        let b = turn("b", "2026-12-07T01:00:00Z", 6, "Edit") + "\n";
        std::fs::write(&path, &a).unwrap();
        let state = advance(&path, None, "tz").unwrap().0;
        let state = testing::restart(dir.path(), &path, state);

        // Rewritten longer while nothing was running.
        std::fs::write(&path, format!("{b}{b}")).unwrap();
        let state = advance(&path, state, "tz").unwrap().0;
        assert_eq!(view(&state.fold), whole(format!("{b}{b}").as_bytes()));
        let state = testing::restart(dir.path(), &path, state);
        let read = advance(&path, state, "other").unwrap().1;
        assert_eq!(read, 2 * b.len() as u64, "another timezone starts over");

        let saved = dir.path().join("folds.json");
        let text = std::fs::read_to_string(&saved).unwrap();
        assert_eq!(load_from(&saved).len(), 1);
        std::fs::write(&saved, text.replace(&semantics(), "other code")).unwrap();
        assert!(load_from(&saved).is_empty());
        std::fs::write(&saved, &text[..text.len() / 2]).unwrap();
        assert!(load_from(&saved).is_empty());
        assert!(load_from(&dir.path().join("absent.json")).is_empty());
    }

    #[test]
    fn only_recent_transcripts_are_saved_and_no_conversation_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, corpus()).unwrap();
        let slot = || {
            let state = advance(&path, None, "tz").unwrap().0;
            vec![("t".to_string(), Arc::new(Mutex::new(Some(state))))]
        };
        let saved = dir.path().join("folds.json");
        store_to(&saved, slot(), SystemTime::now()).unwrap();
        let text = std::fs::read_to_string(&saved).unwrap();
        assert!(text.contains("标题二") && !text.contains("你好"), "{text}");
        store_to(&saved, slot(), SystemTime::now() + SAVE_MODIFIED_WITHIN * 2).unwrap();
        assert!(load_from(&saved).is_empty());
    }
}
