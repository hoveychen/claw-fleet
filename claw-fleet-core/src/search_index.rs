//! Full-text search index for session content using SQLite FTS5.
//!
//! Tracks each JSONL file by `(mtime_ms, byte_offset)` so that:
//! - Unchanged files are skipped entirely (no duplicate indexing).
//! - Appended content is indexed incrementally from the last byte offset.
//! - Truncated/rewritten files are fully re-indexed.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::fts_text::{build_snippet, desegment_cjk, query_terms, sanitize_fts_query, segment_cjk};
use crate::log_debug;

/// Bumped whenever the set of indexed fields changes. On open, a database
/// stamped with an older version has its FTS content + per-file offsets wiped
/// so the next scan fully re-indexes every session under the new rules.
///
/// History:
///   1 — initial (user/assistant message bodies only)
///   2 — also index the `ai-title` line's `aiTitle` field
///   3 — CJK text is stored segmented per character (see [`segment_cjk`]);
///       rows written under v2 hold unsegmented runs and can never match a
///       Chinese substring query, so they must be rebuilt.
///   4 — added the `raw` column holding the author's untouched text, which
///       snippets are cut from; v3 rows have no `raw` to cut.
///   5 — added the `line_no` column (1-based line of the record in its jsonl)
///       so a hit can be read back as one item (`search_scoped` / the
///       `fleet__history` tool); v4 rows cannot be located.
///   6 — Codex rollout `response_item` lines are indexed (user/assistant
///       message text, tool-call names, reasoning summaries). Under v5 every
///       Codex line extracted to "" and was skipped, so Codex sessions have no
///       rows at all and must be rebuilt to become searchable.
const SCHEMA_VERSION: i64 = 6;

// ── SearchHit ────────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone, Debug)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    pub session_id: String,
    pub jsonl_path: String,
    pub snippet: String,
    pub rank: f64,
}

/// One matching *record* from [`SearchIndex::search_scoped`]: unlike
/// [`SearchHit`] it is not collapsed per session and carries the record's line
/// so the caller can read the whole item back.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ScopedHit {
    pub session_id: String,
    pub jsonl_path: String,
    /// 1-based line number of the record within `jsonl_path`.
    pub line_no: i64,
    pub snippet: String,
    pub rank: f64,
}

// ── SearchIndex ──────────────────────────────────────────────────────────────

pub struct SearchIndex {
    conn: Connection,
}

/// What one transcript gained since it was last indexed, read and parsed but
/// not yet written.
struct NewRows {
    jsonl_path: String,
    session_id: String,
    mtime_ms: i64,
    /// The `(byte_offset, line_count)` this was read from; `None` for a
    /// transcript with nothing indexed.
    from: Option<(i64, i64)>,
    byte_offset: i64,
    line_count: i64,
    /// `(text, 1-based line number)`.
    rows: Vec<(String, i64)>,
}

/// How much text one commit may gather, so a first index of every transcript
/// does not hold all of it in memory.
const MAX_COMMIT_TEXT: usize = 4 * 1024 * 1024;

/// Transcripts that changed but are not indexed yet, path → session id.
///
/// Every commit is a new FTS5 segment that later merges rewrite, so committing
/// a line or two at a time wrote about 72 MB per MB of text; 80 lines at a time
/// wrote 14 (2026-12-29, replayed on a copy of a 1 GB index). A long-lived
/// process therefore parks changes here and indexes them every couple of
/// minutes, and whoever searches in that process indexes them first
/// ([`SearchIndex::index_deferred`]).
static DEFERRED: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

/// Park changed transcripts (`(path, session id)`) for the next
/// [`SearchIndex::index_deferred`] in this process.
pub fn defer(sessions: &[(String, String)]) {
    let mut parked = DEFERRED.lock().unwrap_or_else(|e| e.into_inner());
    parked.get_or_insert_default().extend(sessions.iter().cloned());
}

/// Take everything parked by [`defer`].
fn take_deferred() -> Vec<(String, String)> {
    let mut parked = DEFERRED.lock().unwrap_or_else(|e| e.into_inner());
    parked.take().map(|m| m.into_iter().collect()).unwrap_or_default()
}

impl SearchIndex {
    /// Open (or create) the search database at `~/.fleet/fleet-search.db`.
    pub fn open() -> Result<Self, String> {
        let db_path = crate::session::real_home_dir()
            .ok_or_else(|| "cannot determine home dir".to_string())?
            .join(".fleet")
            .join("fleet-search.db");
        Self::open_at(&db_path)
    }

    /// Open (or create) the search database at a custom path.
    pub fn open_at(db_path: &std::path::Path) -> Result<Self, String> {
        // Ensure parent dir exists.
        if let Some(parent) = db_path.parent() {
            let _ = fs::create_dir_all(parent);
        }

        let conn = Connection::open(db_path).map_err(|e| format!("sqlite open: {e}"))?;

        // Pragmas for performance.
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;",
        )
        .map_err(|e| format!("sqlite pragma: {e}"))?;

        // Migration runs BEFORE the CREATEs. `CREATE TABLE IF NOT EXISTS` is a
        // no-op against an existing table, so it can never add a column to one
        // — a v3 database would keep its 3-column `session_fts` and every
        // 4-column INSERT would fail. Dropping first is what actually lets the
        // shape change between versions; clearing rows alone is not enough.
        let db_version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap_or(0);
        if db_version < SCHEMA_VERSION {
            conn.execute_batch(
                "DROP TABLE IF EXISTS session_fts;
                 DROP TABLE IF EXISTS index_meta;
                 DROP TABLE IF EXISTS index_spans;",
            )
            .map_err(|e| format!("sqlite migrate drop: {e}"))?;
        }

        // Create schema if missing.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS index_meta (
                 jsonl_path  TEXT PRIMARY KEY,
                 session_id  TEXT NOT NULL,
                 mtime_ms    INTEGER NOT NULL,
                 byte_offset INTEGER NOT NULL,
                 line_count  INTEGER NOT NULL DEFAULT 0
             );

             CREATE VIRTUAL TABLE IF NOT EXISTS session_fts USING fts5(
                 session_id UNINDEXED,
                 jsonl_path UNINDEXED,
                 content,
                 raw UNINDEXED,
                 line_no UNINDEXED,
                 tokenize='unicode61'
             );

             CREATE TABLE IF NOT EXISTS index_spans (
                 last_rowid  INTEGER PRIMARY KEY,
                 first_rowid INTEGER NOT NULL,
                 jsonl_path  TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS index_spans_path ON index_spans(jsonl_path);",
        )
        .map_err(|e| format!("sqlite schema: {e}"))?;

        if db_version < SCHEMA_VERSION {
            conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))
                .map_err(|e| format!("sqlite migrate stamp: {e}"))?;
        }

        Ok(Self { conn })
    }

    /// Index a single session JSONL file incrementally.
    ///
    /// - If the file hasn't changed (same mtime and size), does nothing.
    /// - If the file has grown, reads only the new bytes from the last offset.
    /// - If the file was truncated, deletes old rows and re-indexes from scratch.
    pub fn index_session(&self, jsonl_path: &str, session_id: &str) -> Result<(), String> {
        match self.read_new(jsonl_path, session_id)? {
            Some(new) => self.write_new(&[new]),
            None => Ok(()),
        }
    }

    /// Read what `jsonl_path` gained since it was last indexed. `None` when
    /// there is nothing to write.
    fn read_new(&self, jsonl_path: &str, session_id: &str) -> Result<Option<NewRows>, String> {
        // Skip non-file paths (e.g. cursor:// URIs).
        if jsonl_path.contains("://") {
            return Ok(None);
        }
        // An incognito transcript is never indexed; rows an older build wrote
        // for one are dropped on the next pass.
        if crate::incognito::is_incognito_path(std::path::Path::new(jsonl_path)) {
            return self.purge_incognito(jsonl_path).map(|()| None);
        }

        let meta = fs::metadata(jsonl_path).map_err(|e| format!("stat {jsonl_path}: {e}"))?;
        let file_size = meta.len() as i64;
        let mtime_ms = meta
            .modified()
            .unwrap_or(UNIX_EPOCH)
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;

        // Look up what we've already indexed.
        let existing: Option<(i64, i64, i64)> = self
            .conn
            .query_row(
                "SELECT mtime_ms, byte_offset, line_count FROM index_meta WHERE jsonl_path = ?1",
                params![jsonl_path],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .ok();

        let from = match existing {
            Some((saved_mtime, saved_offset, saved_lines)) => {
                // Nothing changed — skip.
                if saved_mtime == mtime_ms && saved_offset == file_size {
                    return Ok(None);
                }
                // File was truncated/rewritten — purge and re-index.
                if file_size < saved_offset {
                    self.remove_session(jsonl_path)?;
                    None
                } else {
                    // File grew — read from where we left off.
                    Some((saved_offset, saved_lines))
                }
            }
            // Brand-new file.
            None => None,
        };
        let (start_offset, start_line) = from.unwrap_or((0, 0));

        // Read new content.
        let mut file = fs::File::open(jsonl_path).map_err(|e| format!("open {jsonl_path}: {e}"))?;
        if start_offset > 0 {
            file.seek(SeekFrom::Start(start_offset as u64))
                .map_err(|e| format!("seek {jsonl_path}: {e}"))?;
        }

        let mut buf = Vec::new();
        file.read_to_end(&mut buf)
            .map_err(|e| format!("read {jsonl_path}: {e}"))?;

        // Consume only up to the last newline. We race the CLI's writes, so the
        // tail of a growing transcript is routinely a half-flushed record.
        // Reading to EOF would hand that fragment to serde_json, fail, and still
        // save an offset past it — the record's first half would never be re-read
        // and the line would stay unindexed forever. Leaving the fragment behind
        // lets the next pass index it once it is complete.
        let consumed = match buf.iter().rposition(|b| *b == b'\n') {
            Some(i) => i + 1,
            None => 0,
        };
        let chunk = String::from_utf8_lossy(&buf[..consumed]);

        let mut new_lines = 0i64;
        let mut rows = Vec::new();
        for line in chunk.lines() {
            // `new_lines` counts the lines before this one in the chunk, so the
            // record sits at start_line + new_lines (0-based) — +1 for the
            // 1-based number a reader seeks to.
            let line_no = start_line + new_lines + 1;
            new_lines += 1;
            if line.trim().is_empty() {
                continue;
            }
            let Ok(parsed) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let text = extract_searchable_text(&parsed);
            if !text.is_empty() {
                rows.push((text, line_no));
            }
        }

        Ok(Some(NewRows {
            jsonl_path: jsonl_path.to_string(),
            session_id: session_id.to_string(),
            mtime_ms,
            from,
            // What we actually folded — NOT file_size. A half-flushed tail
            // record leaves this short of the file end on purpose, so the
            // next pass re-reads it once it is terminated.
            byte_offset: start_offset + consumed as i64,
            line_count: start_line + new_lines,
            rows,
        }))
    }

    /// Write several transcripts' new rows in one commit, all or nothing.
    ///
    /// The FTS inserts all come first: SQLite may open a statement savepoint
    /// for a write to the plain tables, and FTS5 answers a savepoint by
    /// flushing what it has gathered into a segment of its own.
    fn write_new(&self, batch: &[NewRows]) -> Result<(), String> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .map_err(|e| format!("tx: {e}"))?;

        // Another process may have indexed the same transcript since it was
        // read (`fleet mcp` does before a search). Its rows are in; adding
        // ours would list them twice.
        let mut current: Vec<&NewRows> = Vec::with_capacity(batch.len());
        for new in batch {
            let stored: Option<(i64, i64)> = tx
                .query_row(
                    "SELECT byte_offset, line_count FROM index_meta WHERE jsonl_path = ?1",
                    params![new.jsonl_path],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|e| format!("meta recheck: {e}"))?;
            if stored == new.from {
                current.push(new);
            }
        }

        if current.iter().any(|new| !new.rows.is_empty()) {
            cover_unlisted_rows(&tx, i64::MAX)?;
        }
        // This holds the write lock and FTS5 hands out max + 1, so each
        // transcript's rows are one unbroken run.
        let mut spans: Vec<(i64, i64, &str)> = Vec::new();
        for new in &current {
            let mut first: Option<i64> = None;
            for (text, line_no) in &new.rows {
                // `content` is segmented so `unicode61` tokenizes CJK per
                // character; `raw` keeps the author's exact text so snippets
                // can be cut from it verbatim (see `build_snippet`).
                tx.execute(
                    "INSERT INTO session_fts(session_id, jsonl_path, content, raw, line_no)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![new.session_id, new.jsonl_path, segment_cjk(text), text, line_no],
                )
                .map_err(|e| format!("fts insert: {e}"))?;
                first.get_or_insert(tx.last_insert_rowid());
            }
            if let Some(first) = first {
                spans.push((first, tx.last_insert_rowid(), &new.jsonl_path));
            }
        }

        for (first, last, path) in spans {
            add_span(&tx, first, last, path)?;
        }
        for new in &current {
            tx.execute(
                "INSERT OR REPLACE INTO index_meta(jsonl_path, session_id, mtime_ms, byte_offset, line_count)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    new.jsonl_path,
                    new.session_id,
                    new.mtime_ms,
                    new.byte_offset,
                    new.line_count,
                ],
            )
            .map_err(|e| format!("meta upsert: {e}"))?;
        }

        tx.commit().map_err(|e| format!("commit: {e}"))
    }

    /// Remove all indexed data for a session.
    ///
    /// The rows are found through `index_spans`. `session_fts.jsonl_path` is
    /// UNINDEXED, so deleting by path alone walks the whole table: about 0.55 GB
    /// read per removed session on a 740 MB index (2026-12-25), and one goes
    /// every few minutes as transcripts age out of the session list.
    pub fn remove_session(&self, jsonl_path: &str) -> Result<(), String> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .map_err(|e| format!("tx: {e}"))?;
        cover_unlisted_rows(&tx, i64::MAX)?;
        let spans: Vec<(i64, i64)> = tx
            .prepare("SELECT first_rowid, last_rowid FROM index_spans WHERE jsonl_path = ?1")
            .and_then(|mut stmt| {
                stmt.query_map(params![jsonl_path], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect()
            })
            .map_err(|e| format!("spans query: {e}"))?;
        for (first, last) in spans {
            tx.execute(DELETE_SPAN_ROWS, params![first, last, jsonl_path])
                .map_err(|e| format!("fts delete: {e}"))?;
        }
        tx.execute(
            "DELETE FROM index_spans WHERE jsonl_path = ?1",
            params![jsonl_path],
        )
        .map_err(|e| format!("spans delete: {e}"))?;
        tx.execute(
            "DELETE FROM index_meta WHERE jsonl_path = ?1",
            params![jsonl_path],
        )
        .map_err(|e| format!("meta delete: {e}"))?;
        tx.commit().map_err(|e| format!("commit: {e}"))
    }

    /// Drop what an older build indexed for an incognito transcript, with
    /// `secure_delete` on so the deleted text is zeroed rather than left in
    /// free pages. An FTS5 delete only appends a tombstone, so the terms stay
    /// in the old index segments until a merge rewrites them; `optimize` does
    /// that now. Keyed on `index_meta` first: nothing indexed (the normal case,
    /// since this build never indexes one) costs one primary-key lookup.
    fn purge_incognito(&self, jsonl_path: &str) -> Result<(), String> {
        let indexed = self
            .conn
            .query_row(
                "SELECT 1 FROM index_meta WHERE jsonl_path = ?1",
                params![jsonl_path],
                |_| Ok(()),
            )
            .optional()
            .map_err(|e| format!("meta lookup: {e}"))?
            .is_some();
        if !indexed {
            return Ok(());
        }
        let previous: i64 = self
            .conn
            .query_row("PRAGMA secure_delete", [], |row| row.get(0))
            .map_err(|e| format!("secure_delete read: {e}"))?;
        self.conn
            .execute_batch("PRAGMA secure_delete = ON;")
            .map_err(|e| format!("secure_delete on: {e}"))?;
        let removed = self.remove_session(jsonl_path).and_then(|()| {
            self.conn
                .execute_batch("INSERT INTO session_fts(session_fts) VALUES('optimize');")
                .map_err(|e| format!("fts optimize: {e}"))
        });
        let _ = self
            .conn
            .execute_batch(&format!("PRAGMA secure_delete = {previous};"));
        removed
    }

    /// Remove index entries for sessions that no longer exist on disk.
    pub fn cleanup_stale(&self, live_paths: &HashSet<String>) -> Result<(), String> {
        let mut stmt = self
            .conn
            .prepare("SELECT jsonl_path FROM index_meta")
            .map_err(|e| format!("prepare: {e}"))?;
        let indexed_paths: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .map_err(|e| format!("query: {e}"))?
            .filter_map(|r| r.ok())
            .collect();

        for path in &indexed_paths {
            if !live_paths.contains(path) {
                self.remove_session(path)?;
            }
        }
        Ok(())
    }

    /// Full-text search. Returns sessions matching the query, with snippets.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>, String> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(vec![]);
        }

        // Escape FTS5 special characters and wrap each token in quotes for safety.
        let fts_query = sanitize_fts_query(query);
        if fts_query.is_empty() {
            return Ok(vec![]);
        }

        let terms = query_terms(query);

        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_id, jsonl_path,
                        snippet(session_fts, 2, '<mark>', '</mark>', '…', 40) as snip,
                        rank, raw
                 FROM session_fts
                 WHERE session_fts MATCH ?1
                 ORDER BY rank
                 LIMIT ?2",
            )
            .map_err(|e| format!("prepare search: {e}"))?;

        // Deduplicate by session — keep best rank per session.
        let mut seen = HashSet::new();
        let mut results = Vec::new();

        let rows = stmt
            .query_map(params![fts_query, limit * 5], |row| {
                let sql_snippet: String = row.get(2)?;
                let raw: String = row.get(4).unwrap_or_default();
                // Preferred: cut the snippet straight out of the author's text,
                // so no indexing artefact can reach the UI. Fall back to the
                // segmented column only when no term is locatable in `raw`.
                let snippet =
                    build_snippet(&raw, &terms).unwrap_or_else(|| desegment_cjk(&sql_snippet));
                Ok(SearchHit {
                    session_id: row.get(0)?,
                    jsonl_path: row.get(1)?,
                    snippet,
                    rank: row.get(3)?,
                })
            })
            .map_err(|e| format!("search query: {e}"))?;

        for hit in rows.flatten() {
            if crate::incognito::is_incognito_path(std::path::Path::new(&hit.jsonl_path)) {
                continue;
            }
            let key = hit.jsonl_path.clone();
            if seen.insert(key) {
                results.push(hit);
                if results.len() >= limit {
                    break;
                }
            }
        }

        Ok(results)
    }

    /// Record-level search restricted to the given transcripts, for an agent
    /// recovering its own history (`fleet__history`). Every matching record is
    /// returned (no per-session collapse) with its line number, best rank
    /// first. `jsonl_paths` empty → no hits.
    pub fn search_scoped(
        &self,
        jsonl_paths: &[String],
        query: &str,
        limit: usize,
    ) -> Result<Vec<ScopedHit>, String> {
        let query = query.trim();
        if query.is_empty() || jsonl_paths.is_empty() {
            return Ok(vec![]);
        }
        let fts_query = sanitize_fts_query(query);
        if fts_query.is_empty() {
            return Ok(vec![]);
        }
        let terms = query_terms(query);

        // One bound placeholder per path; the set is small (a session plus its
        // relay predecessors), so a dynamic IN list is fine.
        let placeholders = (0..jsonl_paths.len())
            .map(|i| format!("?{}", i + 3))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT session_id, jsonl_path, line_no,
                    snippet(session_fts, 2, '<mark>', '</mark>', '…', 40) as snip,
                    rank, raw
             FROM session_fts
             WHERE session_fts MATCH ?1 AND jsonl_path IN ({placeholders})
             ORDER BY rank
             LIMIT ?2"
        );
        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| format!("prepare scoped search: {e}"))?;

        let mut bound: Vec<Box<dyn rusqlite::types::ToSql>> =
            Vec::with_capacity(jsonl_paths.len() + 2);
        bound.push(Box::new(fts_query));
        bound.push(Box::new(limit.max(1) as i64));
        for p in jsonl_paths {
            bound.push(Box::new(p.clone()));
        }
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            bound.iter().map(|b| b.as_ref()).collect();

        let rows = stmt
            .query_map(params_ref.as_slice(), |row| {
                let sql_snippet: String = row.get(3)?;
                let raw: String = row.get(5).unwrap_or_default();
                let snippet =
                    build_snippet(&raw, &terms).unwrap_or_else(|| desegment_cjk(&sql_snippet));
                Ok(ScopedHit {
                    session_id: row.get(0)?,
                    jsonl_path: row.get(1)?,
                    line_no: row.get::<_, i64>(2).unwrap_or(0),
                    snippet,
                    rank: row.get(4)?,
                })
            })
            .map_err(|e| format!("scoped search query: {e}"))?;

        Ok(rows.flatten().collect())
    }

    /// Index a batch of sessions in as few commits as possible.
    pub fn index_batch(&self, sessions: &[(String, String)]) {
        let mut gathered: Vec<NewRows> = Vec::new();
        let mut text = 0usize;
        // Twice in one commit would be read from the same offset both times.
        let mut seen: HashSet<&str> = HashSet::new();
        for (path, id) in sessions {
            if !seen.insert(path) {
                continue;
            }
            match self.read_new(path, id) {
                Ok(Some(new)) => {
                    text += new.rows.iter().map(|(t, _)| t.len()).sum::<usize>();
                    gathered.push(new);
                }
                Ok(None) => {}
                Err(e) => log_debug(&format!("search index error for {path}: {e}")),
            }
            if text >= MAX_COMMIT_TEXT {
                self.write_gathered(&gathered);
                gathered.clear();
                text = 0;
            }
        }
        self.write_gathered(&gathered);
    }

    /// One commit for all of `gathered`; if that fails, one each, so a single
    /// bad transcript does not keep the others out.
    fn write_gathered(&self, gathered: &[NewRows]) {
        if gathered.is_empty() {
            return;
        }
        let Err(e) = self.write_new(gathered) else {
            return;
        };
        log_debug(&format!("search index batch of {} failed: {e}", gathered.len()));
        if gathered.len() == 1 {
            return;
        }
        for new in gathered {
            if let Err(e) = self.write_new(std::slice::from_ref(new)) {
                log_debug(&format!("search index error for {}: {e}", new.jsonl_path));
            }
        }
    }

    /// Index what this process parked with [`defer`]. Call before a search.
    pub fn index_deferred(&self) {
        self.index_batch(&take_deferred());
    }
}

// ── Row spans ────────────────────────────────────────────────────────────────

/// The path test is a safety net: a build without spans may have deleted rows
/// and let their rowids be handed out again.
const DELETE_SPAN_ROWS: &str =
    "DELETE FROM session_fts WHERE rowid BETWEEN ?1 AND ?2 AND jsonl_path = ?3";

/// Record that `jsonl_path` owns the rows `first..=last`, extending its
/// previous span when the two touch.
fn add_span(conn: &Connection, first: i64, last: i64, jsonl_path: &str) -> Result<(), String> {
    let extended = conn
        .execute(
            "UPDATE index_spans SET last_rowid = ?1 WHERE last_rowid = ?2 AND jsonl_path = ?3",
            params![last, first - 1, jsonl_path],
        )
        .map_err(|e| format!("span extend: {e}"))?;
    if extended == 0 {
        conn.execute(
            "INSERT OR REPLACE INTO index_spans(last_rowid, first_rowid, jsonl_path)
             VALUES (?1, ?2, ?3)",
            params![last, first, jsonl_path],
        )
        .map_err(|e| format!("span insert: {e}"))?;
    }
    Ok(())
}

/// List rows below `before` that no span covers: everything in a database from
/// before `index_spans` existed, and whatever a still-running older build has
/// appended since. Rowids only grow, so those all sit above the last span and
/// finding none costs two key lookups.
fn cover_unlisted_rows(conn: &Connection, before: i64) -> Result<(), String> {
    let covered: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(last_rowid), 0) FROM index_spans",
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("spans max: {e}"))?;
    let mut runs: Vec<(i64, i64, String)> = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT rowid, jsonl_path FROM session_fts
                 WHERE rowid > ?1 AND rowid < ?2 ORDER BY rowid",
            )
            .map_err(|e| format!("unlisted prepare: {e}"))?;
        let mut rows = stmt
            .query(params![covered, before])
            .map_err(|e| format!("unlisted query: {e}"))?;
        while let Some(row) = rows.next().map_err(|e| format!("unlisted row: {e}"))? {
            let rowid: i64 = row.get(0).map_err(|e| format!("unlisted rowid: {e}"))?;
            let path: String = row.get(1).map_err(|e| format!("unlisted path: {e}"))?;
            match runs.last_mut() {
                Some((_, last, p)) if *p == path => *last = rowid,
                _ => runs.push((rowid, rowid, path)),
            }
        }
    }
    for (first, last, path) in runs {
        add_span(conn, first, last, &path)?;
    }
    Ok(())
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// Extract all searchable text from a single JSONL line.
///
/// Also what `session_history::read` renders when an agent reads a record back
/// by line, so what is searchable and what is readable stay one definition.
pub(crate) fn extract_searchable_text(val: &Value) -> String {
    let msg_type = val["type"].as_str().unwrap_or("");

    // The session's AI-generated title lives on its own line; index it so a
    // session is findable by its human-readable title, not just transcript body.
    if msg_type == "ai-title" {
        return val["aiTitle"].as_str().unwrap_or("").to_string();
    }

    // Codex rollout line: `{"type":"response_item","payload":{"type":…}}`.
    if msg_type == "response_item" {
        return extract_codex_item_text(&val["payload"]);
    }

    // Otherwise only index user and assistant messages.
    if msg_type != "user" && msg_type != "assistant" {
        return String::new();
    }

    let content = &val["message"]["content"];

    // Content can be a plain string (user messages).
    if let Some(s) = content.as_str() {
        return s.to_string();
    }

    // Or an array of content blocks.
    let blocks = match content.as_array() {
        Some(arr) => arr,
        None => return String::new(),
    };

    let mut parts = Vec::new();
    for block in blocks {
        match block["type"].as_str() {
            Some("text") => {
                if let Some(t) = block["text"].as_str() {
                    parts.push(t);
                }
            }
            Some("thinking") => {
                if let Some(t) = block["thinking"].as_str() {
                    parts.push(t);
                }
            }
            Some("tool_use") => {
                if let Some(name) = block["name"].as_str() {
                    parts.push(name);
                }
            }
            _ => {}
        }
    }

    parts.join(" ")
}

/// Searchable text of one Codex `response_item` payload — the same policy as
/// the Claude branch above: conversation text, tool *names*, reasoning
/// summaries. Developer messages are Codex-/Fleet-injected instructions, not
/// conversation, and tool outputs are read back via `session_history::read`
/// rather than indexed.
pub(crate) fn extract_codex_item_text(payload: &Value) -> String {
    match payload["type"].as_str() {
        Some("message") => {
            let role = payload["role"].as_str().unwrap_or("");
            if role != "user" && role != "assistant" {
                return String::new();
            }
            codex_content_text(&payload["content"])
        }
        Some("reasoning") => payload["summary"]
            .as_array()
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|p| p["text"].as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default(),
        Some("function_call") | Some("custom_tool_call") => {
            payload["name"].as_str().unwrap_or("").to_string()
        }
        _ => String::new(),
    }
}

/// Text of a Codex content array (`input_text` / `output_text` blocks) or a
/// bare string, as both message content and tool outputs use.
pub(crate) fn codex_content_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    content
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|b| match b["type"].as_str() {
                    Some("input_text") | Some("output_text") | Some("text") => b["text"].as_str(),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

// ── Tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_ai_title_text() {
        let line = json!({
            "type": "ai-title",
            "aiTitle": "Continue extracting decision history",
        });
        assert_eq!(
            extract_searchable_text(&line),
            "Continue extracting decision history"
        );
    }

    /// The indexer races the CLI's writes, so it routinely sees a transcript
    /// whose last line is only half-flushed. That fragment must be indexed once
    /// it is complete — not skipped forever.
    ///
    /// The bug: reading to EOF consumed the fragment, `serde_json` rejected it,
    /// and the saved `byte_offset` was still set to the full file size. The next
    /// pass therefore resumed *past* the fragment, so the second half of that
    /// record was never re-read and the line stayed permanently unindexed.
    fn count(idx: &SearchIndex, sql: &str) -> i64 {
        idx.conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn append_turn(path: &std::path::Path, text: &str) {
        use std::io::Write;
        let mut f = fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
        writeln!(f, r#"{{"type":"user","message":{{"content":"{text}"}}}}"#).unwrap();
    }

    #[test]
    fn removing_a_session_takes_only_its_rows_even_when_interleaved() {
        let dir = tempfile::tempdir().unwrap();
        let idx = SearchIndex::open_at(&dir.path().join("i.db")).unwrap();
        let (a, b) = (dir.path().join("a.jsonl"), dir.path().join("b.jsonl"));
        for round in 0..3 {
            append_turn(&a, &format!("apple {round}"));
            append_turn(&a, &format!("apricot {round}"));
            idx.index_session(a.to_str().unwrap(), "a").unwrap();
            append_turn(&b, &format!("banana {round}"));
            idx.index_session(b.to_str().unwrap(), "b").unwrap();
        }
        assert_eq!(count(&idx, "SELECT count(*) FROM session_fts"), 9);

        let live = HashSet::from([b.to_str().unwrap().to_string()]);
        idx.cleanup_stale(&live).unwrap();

        assert!(idx.search("apple", 5).unwrap().is_empty());
        assert_eq!(count(&idx, "SELECT count(*) FROM session_fts"), 3);
        assert_eq!(count(&idx, "SELECT count(*) FROM index_meta"), 1);
        assert_eq!(count(&idx, "SELECT count(*) FROM index_spans"), 3);
        // A returning transcript is indexed again from the top.
        idx.index_session(a.to_str().unwrap(), "a").unwrap();
        assert_eq!(count(&idx, "SELECT count(*) FROM session_fts"), 9);
    }

    #[test]
    fn a_batch_is_one_commit_and_one_segment() {
        let dir = tempfile::tempdir().unwrap();
        let idx = SearchIndex::open_at(&dir.path().join("i.db")).unwrap();
        let paths: Vec<_> = (0..6).map(|i| dir.path().join(format!("{i}.jsonl"))).collect();
        let pairs: Vec<(String, String)> = paths
            .iter()
            .enumerate()
            .map(|(i, p)| (p.to_str().unwrap().to_string(), format!("s{i}")))
            .collect();
        for round in 0..2 {
            for (i, p) in paths.iter().enumerate() {
                append_turn(p, &format!("word{i} round{round}"));
                append_turn(p, &format!("more{i}"));
            }
            idx.index_batch(&pairs);
            assert_eq!(
                count(&idx, "SELECT count(DISTINCT segid) FROM session_fts_idx"),
                round + 1,
                "each batch must add exactly one FTS segment"
            );
        }
        assert_eq!(count(&idx, "SELECT count(*) FROM session_fts"), 24);
        assert_eq!(count(&idx, "SELECT sum(line_count) FROM index_meta"), 24);
        let hits = idx.search("word3", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, "s3");

        // Spans stay right when several transcripts share a commit.
        idx.remove_session(&pairs[2].0).unwrap();
        assert_eq!(count(&idx, "SELECT count(*) FROM session_fts"), 20);
        assert!(idx.search("word2", 10).unwrap().is_empty());
        assert_eq!(idx.search("word4", 10).unwrap().len(), 1);
    }

    #[test]
    fn rows_another_process_indexed_first_are_not_added_twice() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("i.db");
        let (mine, theirs) =
            (SearchIndex::open_at(&db).unwrap(), SearchIndex::open_at(&db).unwrap());
        let (a, b) = (dir.path().join("a.jsonl"), dir.path().join("b.jsonl"));
        append_turn(&a, "apple");
        append_turn(&b, "banana");
        let batch: Vec<NewRows> = [(&a, "a"), (&b, "b")]
            .iter()
            .map(|(p, id)| mine.read_new(p.to_str().unwrap(), id).unwrap().unwrap())
            .collect();
        theirs.index_session(a.to_str().unwrap(), "a").unwrap();
        mine.write_new(&batch).unwrap();
        assert_eq!(count(&mine, "SELECT count(*) FROM session_fts"), 2);
        assert_eq!(mine.search("banana", 5).unwrap().len(), 1);
    }

    #[test]
    fn a_missing_transcript_does_not_keep_the_rest_of_a_batch_out() {
        let dir = tempfile::tempdir().unwrap();
        let idx = SearchIndex::open_at(&dir.path().join("i.db")).unwrap();
        let a = dir.path().join("a.jsonl");
        append_turn(&a, "apple");
        let gone = dir.path().join("gone.jsonl");
        idx.index_batch(&[
            (gone.to_str().unwrap().to_string(), "gone".into()),
            (a.to_str().unwrap().to_string(), "a".into()),
            // Listed twice, indexed once.
            (a.to_str().unwrap().to_string(), "a".into()),
        ]);
        assert_eq!(count(&idx, "SELECT count(*) FROM session_fts"), 1);
        assert_eq!(idx.search("apple", 5).unwrap().len(), 1);
    }

    #[test]
    fn consecutive_appends_to_one_transcript_share_a_span() {
        let dir = tempfile::tempdir().unwrap();
        let idx = SearchIndex::open_at(&dir.path().join("i.db")).unwrap();
        let a = dir.path().join("a.jsonl");
        for round in 0..5 {
            append_turn(&a, &format!("apple {round}"));
            idx.index_session(a.to_str().unwrap(), "a").unwrap();
        }
        assert_eq!(count(&idx, "SELECT count(*) FROM index_spans"), 1);
    }

    /// A database from before `index_spans`, and rows an older build appends
    /// while this one runs, must still be removable.
    #[test]
    fn rows_written_without_a_span_are_still_removed() {
        let dir = tempfile::tempdir().unwrap();
        let idx = SearchIndex::open_at(&dir.path().join("i.db")).unwrap();
        let paths: Vec<_> = ["a", "b", "c"]
            .iter()
            .map(|n| dir.path().join(format!("{n}.jsonl")))
            .collect();
        for p in &paths[..2] {
            append_turn(p, "legacy");
            idx.index_session(p.to_str().unwrap(), "s").unwrap();
        }
        idx.conn.execute_batch("DELETE FROM index_spans;").unwrap();
        // A new write above the unlisted rows must not hide them.
        append_turn(&paths[2], "fresh");
        idx.index_session(paths[2].to_str().unwrap(), "s").unwrap();
        // An older build adds one more, again without a span.
        idx.conn
            .execute(
                "INSERT INTO session_fts(session_id, jsonl_path, content, raw, line_no)
                 VALUES ('s', ?1, 'legacy', 'legacy', 2)",
                params![paths[0].to_str().unwrap()],
            )
            .unwrap();

        idx.remove_session(paths[0].to_str().unwrap()).unwrap();
        assert_eq!(count(&idx, "SELECT count(*) FROM session_fts"), 2);
        idx.remove_session(paths[1].to_str().unwrap()).unwrap();
        assert_eq!(count(&idx, "SELECT count(*) FROM session_fts"), 1);
        assert_eq!(idx.search("fresh", 5).unwrap().len(), 1);
    }

    /// A span left behind by a build that does not know spans may point at
    /// rowids since handed to another transcript.
    #[test]
    fn an_outdated_span_does_not_take_another_transcripts_rows() {
        let dir = tempfile::tempdir().unwrap();
        let idx = SearchIndex::open_at(&dir.path().join("i.db")).unwrap();
        let b = dir.path().join("b.jsonl");
        append_turn(&b, "banana");
        idx.index_session(b.to_str().unwrap(), "b").unwrap();
        idx.conn
            .execute_batch("INSERT INTO index_spans VALUES (50, 1, '/gone.jsonl');")
            .unwrap();
        idx.remove_session("/gone.jsonl").unwrap();
        assert_eq!(idx.search("banana", 5).unwrap().len(), 1);
    }

    #[test]
    fn a_half_written_line_is_indexed_once_it_is_complete() {
        use std::io::Write;

        let dir = std::env::temp_dir().join("fleet-search-partial-test");
        let _ = fs::create_dir_all(&dir);
        let jsonl = dir.join("partial.jsonl");
        let _ = fs::remove_file(&jsonl);

        let complete = r#"{"type":"user","message":{"content":"first message"}}"#;
        let racy = r#"{"type":"user","message":{"content":"zqunique partial phrase"}}"#;
        let split = racy.len() / 2;

        // The CLI has flushed one whole record plus half of the next.
        fs::write(&jsonl, format!("{complete}\n{}", &racy[..split])).unwrap();

        let db = dir.join("idx-partial.db");
        let _ = fs::remove_file(&db);
        let idx = SearchIndex::open_at(&db).unwrap();
        idx.index_session(jsonl.to_str().unwrap(), "sess-p")
            .unwrap();

        // The CLI finishes writing that record.
        let mut f = fs::OpenOptions::new().append(true).open(&jsonl).unwrap();
        f.write_all(format!("{}\n", &racy[split..]).as_bytes())
            .unwrap();
        drop(f);

        idx.index_session(jsonl.to_str().unwrap(), "sess-p")
            .unwrap();

        let hits = idx.search("zqunique", 10).unwrap();
        assert_eq!(
            hits.len(),
            1,
            "a line that was half-written during an earlier pass must still be \
             indexed once complete"
        );

        let _ = fs::remove_file(&jsonl);
        let _ = fs::remove_file(&db);
    }

    #[test]
    fn rows_an_older_build_indexed_for_an_incognito_transcript_are_zeroed_on_delete() {
        let h = crate::paths::fleet_home_guard_with(|| {
            let d = std::env::temp_dir().join(format!("fleet-search-incog-purge-{}", std::process::id()));
            let _ = fs::create_dir_all(&d);
            d
        });
        let dir = crate::incognito::register_new("inc-old").unwrap().join("projects/-w");
        fs::create_dir_all(&dir).unwrap();
        let jsonl = dir.join("inc-old.jsonl");
        fs::write(&jsonl, "{}\n").unwrap();
        let path = jsonl.to_str().unwrap();
        let db = h.home().join("idx.db");
        let idx = SearchIndex::open_at(&db).unwrap();
        // What an older build left behind.
        let text = "zqvelvetcanary ".repeat(400);
        idx.conn
            .execute(
                "INSERT INTO session_fts (session_id, jsonl_path, content, raw, line_no) VALUES ('inc-old', ?1, ?2, ?2, 1)",
                params![path, text],
            )
            .unwrap();
        idx.conn
            .execute(
                "INSERT INTO index_meta (jsonl_path, session_id, mtime_ms, byte_offset, line_count) VALUES (?1, 'inc-old', 0, 0, 1)",
                params![path],
            )
            .unwrap();
        idx.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();

        idx.index_session(path, "inc-old").unwrap();
        idx.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        let bytes = fs::read(&db).unwrap();
        let needle = b"zqvelvetcanary";
        assert!(!bytes.windows(needle.len()).any(|w| w == needle), "deleted text left in the db file");
        assert!(idx.search("zqvelvetcanary", 10).unwrap().is_empty());
        let mode: i64 = idx.conn.query_row("PRAGMA secure_delete", [], |r| r.get(0)).unwrap();
        assert_eq!(mode, 0, "secure_delete must be restored after the purge");
        let _ = fs::remove_dir_all(h.home());
    }

    #[test]
    fn an_incognito_transcript_is_never_indexed() {
        let h = crate::paths::fleet_home_guard_with(|| {
            let d = std::env::temp_dir().join(format!("fleet-search-incognito-{}", std::process::id()));
            let _ = fs::create_dir_all(&d);
            d
        });
        let dir = crate::incognito::register_new("inc-1").unwrap().join("projects/-w");
        fs::create_dir_all(&dir).unwrap();
        let jsonl = dir.join("inc-1.jsonl");
        fs::write(&jsonl, "{\"type\":\"user\",\"message\":{\"content\":\"zqcanary private\"}}\n").unwrap();

        let idx = SearchIndex::open_at(&h.home().join("idx.db")).unwrap();
        idx.index_session(jsonl.to_str().unwrap(), "inc-1").unwrap();
        assert!(idx.search("zqcanary", 10).unwrap().is_empty());
        let _ = fs::remove_dir_all(h.home());
    }

    #[test]
    fn search_finds_title_only_session() {
        // A session whose distinctive phrase appears ONLY in its ai-title line,
        // never in any user/assistant message body.
        let dir = std::env::temp_dir().join("fleet-search-title-test");
        let _ = fs::create_dir_all(&dir);
        let jsonl = dir.join("title-only.jsonl");
        let body = "{\"type\":\"ai-title\",\"aiTitle\":\"Continue extracting decision history\"}\n\
                    {\"type\":\"user\",\"message\":{\"content\":\"hello world\"}}\n";
        fs::write(&jsonl, body).unwrap();

        let db = dir.join("idx.db");
        let _ = fs::remove_file(&db);
        let idx = SearchIndex::open_at(&db).unwrap();
        idx.index_session(jsonl.to_str().unwrap(), "sess-1")
            .unwrap();

        let hits = idx.search("Continue extracting", 10).unwrap();
        assert_eq!(hits.len(), 1, "title-only phrase should be findable");
        assert_eq!(hits[0].session_id, "sess-1");

        let _ = fs::remove_file(&jsonl);
        let _ = fs::remove_file(&db);
    }

    #[test]
    fn stale_version_db_is_rebuilt_on_open() {
        let dir = std::env::temp_dir().join("fleet-search-rebuild-test");
        let _ = fs::create_dir_all(&dir);
        let jsonl = dir.join("rebuild.jsonl");
        fs::write(
            &jsonl,
            "{\"type\":\"ai-title\",\"aiTitle\":\"unique rebuild phrase\"}\n",
        )
        .unwrap();

        let db = dir.join("rebuild.db");
        let _ = fs::remove_file(&db);

        // Simulate a DB indexed under the old (v1) schema: index, then stamp
        // an older user_version so the next open triggers a rebuild.
        {
            let idx = SearchIndex::open_at(&db).unwrap();
            idx.index_session(jsonl.to_str().unwrap(), "sess-r")
                .unwrap();
            idx.conn.execute_batch("PRAGMA user_version = 1;").unwrap();
        }

        // Reopen: migration must clear index_meta so the file re-indexes.
        let idx = SearchIndex::open_at(&db).unwrap();
        let remaining: i64 = idx
            .conn
            .query_row("SELECT COUNT(*) FROM index_meta", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, 0, "stale-version DB should be wiped on open");

        // After re-indexing, the title is findable.
        idx.index_session(jsonl.to_str().unwrap(), "sess-r")
            .unwrap();
        let hits = idx.search("unique rebuild phrase", 10).unwrap();
        assert_eq!(hits.len(), 1);

        let _ = fs::remove_file(&jsonl);
        let _ = fs::remove_file(&db);
    }

    /// FTS5's `unicode61` tokenizer does not segment CJK: a run of Chinese
    /// characters becomes **one** token, so only a query equal to that whole
    /// run matches and every substring query silently returns nothing.
    ///
    /// Measured on the real 194 MB index before the fix: `worktree` hit 4,364
    /// rows while `决策` hit 4 — and `决策` scored *fewer* hits than the longer
    /// `决策卡`, which is the tell. Chinese search was broken at every entry
    /// point (desktop box, `fleet search`, mobile relay, `mcp_inspect`).
    #[test]
    fn cjk_substring_queries_match() {
        let dir = std::env::temp_dir().join("fleet-search-cjk-test");
        let _ = fs::create_dir_all(&dir);
        let jsonl = dir.join("cjk.jsonl");
        fs::write(
            &jsonl,
            "{\"type\":\"user\",\"message\":{\"content\":\"这条会话讨论了决策卡的实现细节\"}}\n",
        )
        .unwrap();

        let db = dir.join("cjk.db");
        let _ = fs::remove_file(&db);
        let idx = SearchIndex::open_at(&db).unwrap();
        idx.index_session(jsonl.to_str().unwrap(), "sess-cjk")
            .unwrap();

        // Two-character word — the most common shape in Chinese, and the case
        // an ngram tokenizer of size 3 would still miss.
        assert_eq!(
            idx.search("决策", 10).unwrap().len(),
            1,
            "a two-character Chinese substring must be findable"
        );
        // Three-character substring taken from the middle of the run.
        assert_eq!(
            idx.search("决策卡", 10).unwrap().len(),
            1,
            "a three-character Chinese substring must be findable"
        );
        // A word at the very end of the run.
        assert_eq!(
            idx.search("细节", 10).unwrap().len(),
            1,
            "a Chinese word at the end of the run must be findable"
        );
        // Mixed CJK + ASCII must keep working in the same query.
        assert_eq!(
            idx.search("实现", 10).unwrap().len(),
            1,
            "an interior Chinese word must be findable"
        );
        // A phrase that is absent must still miss — the fix must not make
        // everything match everything.
        assert_eq!(
            idx.search("永动机", 10).unwrap().len(),
            0,
            "an absent Chinese phrase must not match"
        );

        let _ = fs::remove_file(&jsonl);
        let _ = fs::remove_file(&db);
    }

    /// A database whose `session_fts` predates the `raw` column must have the
    /// table **dropped**, not just emptied — `CREATE TABLE IF NOT EXISTS` will
    /// not widen an existing table, so a 4-column INSERT against the old shape
    /// fails with "table session_fts has 3 columns but 4 values were supplied".
    #[test]
    fn a_db_with_the_old_column_set_is_rebuilt_not_just_emptied() {
        let dir = std::env::temp_dir().join("fleet-search-oldcols-test");
        let _ = fs::create_dir_all(&dir);
        let jsonl = dir.join("oldcols.jsonl");
        fs::write(
            &jsonl,
            "{\"type\":\"user\",\"message\":{\"content\":\"决策卡与工具\"}}\n",
        )
        .unwrap();

        let db = dir.join("oldcols.db");
        let _ = fs::remove_file(&db);

        // Hand-build a pre-`raw` (v3-shaped) database.
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE index_meta (
                     jsonl_path TEXT PRIMARY KEY, session_id TEXT NOT NULL,
                     mtime_ms INTEGER NOT NULL, byte_offset INTEGER NOT NULL,
                     line_count INTEGER NOT NULL DEFAULT 0);
                 CREATE VIRTUAL TABLE session_fts USING fts5(
                     session_id UNINDEXED, jsonl_path UNINDEXED, content,
                     tokenize='unicode61');
                 PRAGMA user_version = 3;",
            )
            .unwrap();
        }

        // Opening must rebuild the table with the new shape, and indexing must
        // then succeed rather than erroring on the column count.
        let idx = SearchIndex::open_at(&db).unwrap();
        idx.index_session(jsonl.to_str().unwrap(), "sess-old")
            .expect("indexing must succeed after the table is rebuilt");
        assert_eq!(idx.search("决策卡", 10).unwrap().len(), 1);

        let _ = fs::remove_file(&jsonl);
        let _ = fs::remove_file(&db);
    }

    /// The content column is stored segmented, so `snippet()` hands back text
    /// with a space between every CJK character. That is an index-side detail
    /// and must never reach the UI.
    #[test]
    fn cjk_snippets_are_restored_for_display() {
        let dir = std::env::temp_dir().join("fleet-search-cjk-snippet-test");
        let _ = fs::create_dir_all(&dir);
        let jsonl = dir.join("snip.jsonl");
        fs::write(
            &jsonl,
            "{\"type\":\"user\",\"message\":{\"content\":\"决策卡走 fleet__ask 工具\"}}\n",
        )
        .unwrap();

        let db = dir.join("snip.db");
        let _ = fs::remove_file(&db);
        let idx = SearchIndex::open_at(&db).unwrap();
        idx.index_session(jsonl.to_str().unwrap(), "sess-s")
            .unwrap();

        let hits = idx.search("决策卡", 10).unwrap();
        assert_eq!(hits.len(), 1);
        let snip = &hits[0].snippet;
        assert!(
            snip.contains("<mark>决策卡</mark>"),
            "the matched term must be highlighted contiguously, got: {snip}"
        );
        assert!(
            !snip.contains("决 策"),
            "snippet must not leak the segmented form, got: {snip}"
        );
        assert!(
            snip.contains("fleet__ask"),
            "ASCII text must survive, got: {snip}"
        );
        // Snippets are now cut from `raw`, so the text is byte-for-byte what
        // the author wrote once the <mark> wrappers are removed.
        assert_eq!(
            snip.replace("<mark>", "").replace("</mark>", ""),
            "决策卡走 fleet__ask 工具",
            "snippet must reproduce the original text exactly"
        );

        let _ = fs::remove_file(&jsonl);
        let _ = fs::remove_file(&db);
    }

    /// The whole point of the `raw` column: a CJK↔ASCII boundary must come back
    /// exactly as written, with no separator the indexer introduced.
    #[test]
    fn cjk_ascii_boundary_survives_verbatim() {
        let dir = std::env::temp_dir().join("fleet-search-boundary-test");
        let _ = fs::create_dir_all(&dir);
        let jsonl = dir.join("boundary.jsonl");
        // Both spacing conventions in one line: no space around `main`, and a
        // conventional space around `fleet`.
        let original = "已合并，main全绿，使用 fleet 工具。下一步";
        fs::write(
            &jsonl,
            format!("{{\"type\":\"user\",\"message\":{{\"content\":\"{original}\"}}}}\n"),
        )
        .unwrap();

        let db = dir.join("boundary.db");
        let _ = fs::remove_file(&db);
        let idx = SearchIndex::open_at(&db).unwrap();
        idx.index_session(jsonl.to_str().unwrap(), "sess-b")
            .unwrap();

        // `main` is searchable even though it is welded between CJK…
        assert_eq!(idx.search("main", 10).unwrap().len(), 1);
        let hits = idx.search("已合并", 10).unwrap();
        assert_eq!(hits.len(), 1);
        let plain = hits[0].snippet.replace("<mark>", "").replace("</mark>", "");
        // …and the snippet is the author's text, both conventions intact.
        assert_eq!(plain, original, "snippet must be verbatim");
        assert!(
            plain.contains("已合并，main全绿"),
            "no space may be introduced at a CJK↔ASCII boundary: {plain}"
        );
        assert!(
            plain.contains("使用 fleet 工具"),
            "a space the author typed must be preserved: {plain}"
        );

        let _ = fs::remove_file(&jsonl);
        let _ = fs::remove_file(&db);
    }

    /// `search_scoped` is the agent-facing query: it must stay inside the given
    /// transcripts, return every matching record (not one per session), and
    /// carry a line number that points at the record — including for records
    /// folded in a later incremental pass, where the number must continue from
    /// the saved `line_count` rather than restart at 1.
    #[test]
    fn scoped_search_returns_every_record_with_its_line_number() {
        use std::io::Write;

        let dir = std::env::temp_dir().join("fleet-search-scoped-test");
        let _ = fs::create_dir_all(&dir);
        let own = dir.join("own.jsonl");
        let other = dir.join("other.jsonl");
        fs::write(
            &own,
            "{\"type\":\"user\",\"message\":{\"content\":\"zqscoped first\"}}\n\
             {\"type\":\"progress\"}\n\
             {\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"zqscoped third\"}]}}\n",
        )
        .unwrap();
        fs::write(
            &other,
            "{\"type\":\"user\",\"message\":{\"content\":\"zqscoped elsewhere\"}}\n",
        )
        .unwrap();

        let db = dir.join("scoped.db");
        let _ = fs::remove_file(&db);
        let idx = SearchIndex::open_at(&db).unwrap();
        idx.index_session(own.to_str().unwrap(), "sess-own")
            .unwrap();
        idx.index_session(other.to_str().unwrap(), "sess-other")
            .unwrap();

        // A second, incremental pass: the line number must be 4, not 1.
        let mut f = fs::OpenOptions::new().append(true).open(&own).unwrap();
        f.write_all(b"{\"type\":\"user\",\"message\":{\"content\":\"zqscoped fourth\"}}\n")
            .unwrap();
        drop(f);
        idx.index_session(own.to_str().unwrap(), "sess-own")
            .unwrap();

        let mut hits = idx
            .search_scoped(&[own.to_str().unwrap().to_string()], "zqscoped", 10)
            .unwrap();
        hits.sort_by_key(|h| h.line_no);
        let lines: Vec<i64> = hits.iter().map(|h| h.line_no).collect();
        assert_eq!(
            lines,
            vec![1, 3, 4],
            "every record, located, none from `other`: {hits:?}"
        );
        assert!(hits.iter().all(|h| h.session_id == "sess-own"));

        // The unscoped search still collapses to one hit per session.
        assert_eq!(idx.search("zqscoped", 10).unwrap().len(), 2);
        // Empty scope → nothing, rather than everything.
        assert!(idx.search_scoped(&[], "zqscoped", 10).unwrap().is_empty());

        let _ = fs::remove_file(&own);
        let _ = fs::remove_file(&other);
        let _ = fs::remove_file(&db);
    }

    /// Codex rollouts are a different shape from Claude transcripts: every model
    /// item is a `response_item` whose `payload.type` says what it is. The
    /// index must read user/assistant messages, tool names and reasoning
    /// summaries out of them — and must NOT index developer messages (they are
    /// Fleet/Codex-injected instructions, not conversation) or the event /
    /// token-usage bookkeeping lines. Before this, `extract_searchable_text`
    /// returned "" for every Codex line, so Codex sessions were silently
    /// unsearchable in the desktop search box too.
    #[test]
    fn codex_rollout_items_are_indexed() {
        let dir = std::env::temp_dir().join("fleet-search-codex-test");
        let _ = fs::create_dir_all(&dir);
        let jsonl = dir.join("rollout.jsonl");
        fs::write(
            &jsonl,
            concat!(
                r#"{"type":"session_meta","payload":{"id":"t1","cwd":"/ws"}}"#, "\n",
                r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"zqdev injected skills instructions"}]}}"#, "\n",
                r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"zquser please fix the 分词器"}]}}"#, "\n",
                r#"{"type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"zqreason planning the fix"}],"encrypted_content":"gAAAA"}}"#, "\n",
                r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"zqassistant on it"}]}}"#, "\n",
                r#"{"type":"response_item","payload":{"type":"custom_tool_call","name":"zqexec","input":"const x = 1;","call_id":"c1"}}"#, "\n",
                r#"{"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"c1","output":[{"type":"input_text","text":"zqoutput secret build log"}]}}"#, "\n",
                r#"{"type":"response_item","payload":{"type":"function_call","name":"zqwait","arguments":"{\"cell_id\":\"1\"}","call_id":"c2"}}"#, "\n",
                r#"{"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"zqevent done"}}"#, "\n",
                r#"{"type":"token_usage_record","payload":{"thread_id":"t1"}}"#, "\n",
            ),
        )
        .unwrap();

        let db = dir.join("codex.db");
        let _ = fs::remove_file(&db);
        let idx = SearchIndex::open_at(&db).unwrap();
        idx.index_session(jsonl.to_str().unwrap(), "t1").unwrap();
        let paths = vec![jsonl.to_str().unwrap().to_string()];
        let line_of = |q: &str| -> Vec<i64> {
            idx.search_scoped(&paths, q, 10)
                .unwrap()
                .iter()
                .map(|h| h.line_no)
                .collect()
        };

        assert_eq!(
            line_of("zquser"),
            vec![3],
            "user input_text must be indexed"
        );
        assert_eq!(
            line_of("分词器"),
            vec![3],
            "CJK inside a Codex user message must be indexed"
        );
        assert_eq!(
            line_of("zqassistant"),
            vec![5],
            "assistant output_text must be indexed"
        );
        assert_eq!(
            line_of("zqreason"),
            vec![4],
            "reasoning summary must be indexed"
        );
        assert_eq!(
            line_of("zqexec"),
            vec![6],
            "custom_tool_call name must be indexed"
        );
        assert_eq!(
            line_of("zqwait"),
            vec![8],
            "function_call name must be indexed"
        );
        // Same policy as Claude: tool outputs are read via `read`, not indexed.
        assert!(
            line_of("zqoutput").is_empty(),
            "tool output must not be indexed"
        );
        assert!(
            line_of("zqdev").is_empty(),
            "developer (injected) messages must not be indexed"
        );
        assert!(
            line_of("zqevent").is_empty(),
            "event_msg bookkeeping must not be indexed"
        );

        let _ = fs::remove_file(&jsonl);
        let _ = fs::remove_file(&db);
    }

    /// Round-trip guard: desegmentation must not eat spaces that were in the
    /// original text, and must be a no-op for pure ASCII.
    #[test]
    fn segment_roundtrip_preserves_meaningful_spaces() {
        assert_eq!(segment_cjk("hello world"), "hello world");
        assert_eq!(desegment_cjk("hello world"), "hello world");
        assert_eq!(desegment_cjk(&segment_cjk("决策卡")), "决策卡");
        assert_eq!(
            desegment_cjk(&segment_cjk("决策卡 walks fleet")),
            "决策卡 walks fleet"
        );
        // A space the user actually typed between two Chinese words is the one
        // case we cannot distinguish; document the known behaviour.
        assert_eq!(desegment_cjk(&segment_cjk("决策 卡")), "决策卡");
        // Punctuation inside a Chinese run restores cleanly.
        assert_eq!(desegment_cjk(&segment_cjk("完成。下一步")), "完成。下一步");
        assert_eq!(
            desegment_cjk(&segment_cjk("决策卡，工具，面板")),
            "决策卡，工具，面板"
        );

        // At a CJK↔ASCII boundary `desegment_cjk` cannot restore the original:
        // `unicode61` does not split there either (indexing `已合并main全绿` as
        // one run makes even `main` unsearchable), so `segment_cjk` *must* put
        // a separator in, and afterwards it is indistinguishable from a space
        // the author typed.
        //
        // This is why snippets are cut from the `raw` column instead — see
        // `cjk_ascii_boundary_survives_verbatim`. The lossy round-trip below is
        // only the fallback path's behaviour, pinned here so it stays known.
        assert_eq!(
            desegment_cjk(&segment_cjk("已合并，main全绿")),
            "已合并， main 全绿"
        );
    }
}
