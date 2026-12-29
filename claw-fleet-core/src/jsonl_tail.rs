//! Efficient tail-of-file reader for JSONL session files.
//!
//! `Backend::get_messages` historically reads the entire file with
//! `read_to_string` and parses every line. For the SessionDetail UI we only
//! need the most recent N lines to render the conversation, and a 50 MB
//! transcript will lock up the webview. This module provides a reverse-byte
//! scanner that seeks from the end and reads chunks backwards until enough
//! newlines have been accumulated, so we never materialize the whole file.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::Value;

const CHUNK_SIZE: usize = 64 * 1024;

/// Read up to the last `n` non-empty lines of `path` and JSON-parse each one.
/// Lines that fail to parse are silently skipped, matching the existing
/// `get_messages` behavior. Returned values preserve file order (oldest first).
pub fn read_tail_lines_as_json(path: &Path, n: usize) -> std::io::Result<Vec<Value>> {
    read_tail_lines_filtered(path, n, |_| true).map(|(lines, _)| lines)
}

/// [`read_tail_lines_as_json`], JSON-parsing only the lines `keep` accepts —
/// parsing dominates the cost when the caller wants a few small records out of
/// a tail of large ones. Also returns how many non-empty lines the tail held
/// before filtering, so a caller can tell a short file from a full window.
///
/// Lines are walked newest first and each one is filtered and parsed the
/// moment it is complete, so no byte buffer of the window is ever held: peak
/// memory is the values kept plus about twice the longest line (its pieces and
/// their join). The previous version kept every 64 KB chunk *and* their
/// concatenation (and possibly a lossy-UTF-8 copy) alive together — a Codex
/// rollout of 235 lines in 134 MB, whose 400-line window is the whole file,
/// cost ~2-3x the file size per read, which made this reader 256 MB of the
/// desktop's 307 MB cold-scan peak (2026-12 memory diagnosis). With a `keep`
/// that rejects the large lines, those lines are now dropped as soon as read.
///
/// The window counts non-empty lines, as documented; the old version counted
/// blank lines too and so could return fewer than `n` from a longer file.
pub fn read_tail_lines_filtered(
    path: &Path,
    n: usize,
    keep: impl Fn(&str) -> bool,
) -> std::io::Result<(Vec<Value>, usize)> {
    if n == 0 {
        return Ok((Vec::new(), 0));
    }
    let mut seen = 0usize;
    // Newest first while walking; reversed into file order at the end.
    let mut values: Vec<Value> = Vec::new();
    walk_lines_rev(path, None, None, |bytes| {
        let line = String::from_utf8_lossy(bytes);
        if line.trim().is_empty() {
            return false;
        }
        seen += 1;
        if keep(&line) {
            if let Ok(v) = serde_json::from_str(&line) {
                values.push(v);
            }
        }
        seen == n
    })?;
    values.reverse();
    Ok((values, seen))
}

/// [`read_tail_lines_as_json`] of the file as it was when it was `end` bytes
/// long, with image payloads stripped ([`strip_base64_payloads`]).
pub fn read_tail_lines_before(path: &Path, end: u64, n: usize) -> std::io::Result<Vec<Value>> {
    let mut values: Vec<Value> = Vec::new();
    if n == 0 || end == 0 {
        return Ok(values);
    }
    let mut seen = 0usize;
    walk_lines_rev(path, Some(end), None, |bytes| {
        let line = String::from_utf8_lossy(bytes);
        if line.trim().is_empty() {
            return false;
        }
        seen += 1;
        if let Ok(mut v) = serde_json::from_str(&line) {
            strip_base64_payloads(&mut v);
            values.push(v);
        }
        seen == n
    })?;
    values.reverse();
    Ok(values)
}

/// Strings shorter than this are never worth stripping.
const BASE64_PAYLOAD_MIN: usize = 4096;

/// Blank out base64 image/document payloads anywhere in `v`, reporting whether
/// anything was removed. Claude Code writes them as `source.data` (message
/// content) and `file.base64` (tool results), ~0.65 MB per screenshot; the
/// surrounding record is kept intact. A long string under one of those keys
/// that is not base64 — a tool argument that happens to be called `data` — is
/// left alone.
pub fn strip_base64_payloads(v: &mut Value) -> bool {
    match v {
        Value::Object(map) => {
            let mut hit = false;
            for (k, x) in map.iter_mut() {
                match x {
                    Value::String(s) => {
                        if (k == "data" || k == "base64")
                            && s.len() >= BASE64_PAYLOAD_MIN
                            && s.bytes().all(|b| {
                                b.is_ascii_alphanumeric()
                                    || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_')
                            })
                        {
                            *s = String::new();
                            hit = true;
                        }
                    }
                    other => hit |= strip_base64_payloads(other),
                }
            }
            hit
        }
        Value::Array(items) => {
            let mut hit = false;
            for x in items {
                hit |= strip_base64_payloads(x);
            }
            hit
        }
        _ => false,
    }
}

/// Walk the last `max_lines` non-empty lines of `path` newest first, handing
/// each to `f` until it returns `Some`, and return that answer.
///
/// For callers after the latest record of some kind: it reads backward one
/// chunk at a time and stops as soon as `f` answers, so it reads and parses
/// only the lines it skips over. [`read_tail_lines_as_json`] reads and parses
/// the whole window first — the sub-task rail asked it for 400 lines per child
/// to look at the last one or two, and that parse was ~60% of a 26 s
/// `subtasks_recovery` (stall sample, 2026-11-01).
pub fn find_map_tail_line<R>(
    path: &Path,
    max_lines: usize,
    mut f: impl FnMut(&str) -> Option<R>,
) -> std::io::Result<Option<R>> {
    let mut seen = 0usize;
    let mut answer: Option<R> = None;
    walk_lines_rev(path, None, None, |bytes| {
        let line = String::from_utf8_lossy(bytes);
        if line.trim().is_empty() {
            return false;
        }
        if seen == max_lines {
            return true;
        }
        seen += 1;
        answer = f(&line);
        answer.is_some()
    })?;
    Ok(answer)
}

/// [`find_map_tail_line`] over every line of `path` whose first `head_len`
/// bytes `accept` takes; the other lines are skipped unseen by `f`.
///
/// For callers after rare small records among large ones (Codex `event_msg`
/// lines between multi-megabyte `response_item` lines): a rejected line that
/// spans chunks costs a read of its head only, where the plain walk would read
/// it again whole — which doubled the bytes read on such rollouts.
pub fn find_map_tail_line_by_head<R>(
    path: &Path,
    head_len: usize,
    accept: impl Fn(&[u8]) -> bool,
    mut f: impl FnMut(&str) -> Option<R>,
) -> std::io::Result<Option<R>> {
    let mut answer: Option<R> = None;
    walk_lines_rev(path, None, Some((head_len, &accept)), |bytes| {
        let line = String::from_utf8_lossy(bytes);
        if line.trim().is_empty() {
            return false;
        }
        answer = f(&line);
        answer.is_some()
    })?;
    Ok(answer)
}

/// Hand every line of `path` (blank ones included, without the `\n`) to
/// `visit`, newest first, until it returns `true` or the file runs out.
///
/// One chunk buffer is reused for the whole walk. A line inside the current
/// chunk is handed over as a slice of it; a line that spans chunks is read
/// again, whole, from its now-known byte range into one reused buffer. So the
/// walk holds at most the longest line plus a chunk — never the pieces of a
/// line *and* their join, which on a rollout with 8 MB lines kept ~44 MB
/// resident against ~10 MB this way (measured, 2026-12-09). Spanning lines are
/// read twice, from the page cache.
///
/// With a `head` filter `(len, accept)`, a line whose first `len` bytes
/// `accept` rejects is skipped without being visited, and a spanning one
/// without being read whole.
///
/// `end` walks only the first `end` bytes of the file, as if it stopped there.
fn walk_lines_rev(
    path: &Path,
    end: Option<u64>,
    head: Option<(usize, &dyn Fn(&[u8]) -> bool)>,
    mut visit: impl FnMut(&[u8]) -> bool,
) -> std::io::Result<()> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut pos = end.map_or(file_len, |e| e.min(file_len));
    let mut chunk = vec![0u8; CHUNK_SIZE.min(pos as usize)];
    let mut long: Vec<u8> = Vec::new();
    // Exclusive end of the line still open towards the start of the file.
    let mut line_end = pos;
    // Visit the line `[start, end)`, the current chunk covering `[pos, pos + len)`.
    let mut emit = |file: &mut File,
                    chunk: &[u8],
                    pos: u64,
                    start: u64,
                    end: u64|
     -> std::io::Result<bool> {
        if end <= pos + chunk.len() as u64 {
            let line = &chunk[(start - pos) as usize..(end - pos) as usize];
            if let Some((len, accept)) = head {
                if !accept(&line[..line.len().min(len)]) {
                    return Ok(false);
                }
            }
            return Ok(visit(line));
        }
        if let Some((len, accept)) = head {
            long.clear();
            long.resize(len.min((end - start) as usize), 0);
            file.seek(SeekFrom::Start(start))?;
            file.read_exact(&mut long)?;
            if !accept(&long) {
                return Ok(false);
            }
        }
        long.clear();
        long.resize((end - start) as usize, 0);
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut long)?;
        Ok(visit(&long))
    };
    while pos > 0 {
        let read_len = std::cmp::min(CHUNK_SIZE as u64, pos) as usize;
        pos -= read_len as u64;
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut chunk[..read_len])?;
        let mut upto = read_len;
        while let Some(nl) = chunk[..upto].iter().rposition(|&b| b == b'\n') {
            let nl_at = pos + nl as u64;
            if emit(&mut file, &chunk[..read_len], pos, nl_at + 1, line_end)? {
                return Ok(());
            }
            line_end = nl_at;
            upto = nl;
        }
        if pos == 0 {
            // At the start of the file the open line is complete: it is the first.
            emit(&mut file, &chunk[..read_len], 0, 0, line_end)?;
        }
    }
    Ok(())
}

/// Parse a *forward* incremental tail buffer read from a saved byte offset to
/// EOF, returning the JSON-parsed complete lines plus the number of bytes that
/// were definitively consumed — the length up to and including the last `\n` in
/// `buf`.
///
/// A trailing fragment with no newline is a record still being flushed by the
/// writer; it is left **unconsumed** so the caller re-reads it once the write
/// finishes. Callers MUST advance their saved offset by the returned `consumed`
/// (i.e. `offset + consumed`), never to EOF — advancing past a partial line
/// skips its bytes, and when the rest lands the next read starts mid-record,
/// so that record (often the first thinking/tool_use block of a resumed turn,
/// written in a burst) is malformed forever and permanently lost.
///
/// Complete-but-malformed lines are counted as consumed (re-reading can't help)
/// but dropped from the parsed output, matching `read_tail_lines_as_json`.
pub fn parse_incremental_tail(buf: &str) -> (Vec<Value>, usize) {
    // Consume only through the last newline; a trailing fragment with no `\n`
    // is a half-written record left for the next read (a `\n` is one byte, so
    // `idx + 1` is a valid char boundary right after it).
    let consumed = buf.rfind('\n').map_or(0, |idx| idx + 1);
    let complete = &buf[..consumed];
    let lines = complete
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    (lines, consumed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn write_tmp(name: &str, content: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "jsonl_tail_test_{}_{}.jsonl",
            name,
            std::process::id()
        ));
        let mut f = File::create(&path).unwrap();
        f.write_all(content).unwrap();
        path
    }

    /// Every line `find_map_tail_line` visits, newest first.
    fn walk(path: &Path, max_lines: usize) -> Vec<String> {
        let mut seen = Vec::new();
        let none = find_map_tail_line(path, max_lines, |l| {
            seen.push(l.to_string());
            None::<()>
        })
        .unwrap();
        assert!(none.is_none());
        seen
    }

    #[test]
    fn tail_walk_matches_the_lines_across_chunk_boundaries() {
        // Lines of every size around the chunk: short ones, one straddling a
        // boundary, one spanning several chunks, blank lines, no final newline.
        let lines: Vec<String> = vec![
            "first".into(),
            "x".repeat(CHUNK_SIZE - 3),
            String::new(),
            "y".repeat(CHUNK_SIZE * 3 + 17),
            "a".into(),
            "b".into(),
            "z".repeat(CHUNK_SIZE / 2),
            "last".into(),
        ];
        let p = write_tmp("walk_chunks", lines.join("\n").as_bytes());
        let want: Vec<String> = lines
            .iter()
            .rev()
            .filter(|l| !l.is_empty())
            .cloned()
            .collect();
        assert_eq!(walk(&p, 100), want);
        assert_eq!(walk(&p, 3), want[..3].to_vec());
        std::fs::remove_file(p).ok();

        let p = write_tmp("walk_trailing_nl", b"one\ntwo\n\n");
        assert_eq!(walk(&p, 10), vec!["two", "one"]);
        std::fs::remove_file(p).ok();
    }

    #[test]
    fn head_filtered_walk_visits_only_accepted_lines_whole() {
        // Kept lines start with "K", dropped ones with "D"; some of each span
        // several chunks, so both the in-chunk and the head-read paths run.
        let lines: Vec<String> = vec![
            format!("K{}", "1".repeat(CHUNK_SIZE * 2 + 5)),
            "D short".into(),
            format!("D{}", "2".repeat(CHUNK_SIZE * 3)),
            "K mid".into(),
            String::new(),
            format!("D{}", "3".repeat(CHUNK_SIZE - 1)),
            "K last".into(),
            format!("D{}", "4".repeat(CHUNK_SIZE + 9)),
        ];
        let p = write_tmp("walk_by_head", lines.join("\n").as_bytes());
        let mut seen = Vec::new();
        let none = find_map_tail_line_by_head(&p, 4, |h| h.starts_with(b"K"), |l| {
            seen.push(l.to_string());
            None::<()>
        })
        .unwrap();
        assert!(none.is_none());
        let want: Vec<String> =
            lines.iter().rev().filter(|l| l.starts_with('K')).cloned().collect();
        assert_eq!(seen, want);

        // Stops at the first answer.
        let first = find_map_tail_line_by_head(&p, 4, |h| h.starts_with(b"K"), |l| {
            (l == "K mid").then_some(l.len())
        })
        .unwrap();
        assert_eq!(first, Some(5));
        std::fs::remove_file(p).ok();
    }

    #[test]
    fn tail_walk_stops_at_the_first_answer() {
        let p = write_tmp("walk_stop", b"1\n2\n3\n4\n");
        let mut visited = 0;
        let hit = find_map_tail_line(&p, 10, |l| {
            visited += 1;
            (l == "3").then(|| l.to_string())
        })
        .unwrap();
        assert_eq!((hit.as_deref(), visited), (Some("3"), 2));
        // Out of window before the match.
        let miss = find_map_tail_line(&p, 1, |l| (l == "3").then_some(())).unwrap();
        assert!(miss.is_none());
        std::fs::remove_file(p).ok();
    }

    #[test]
    fn empty_file_returns_empty() {
        let p = write_tmp("empty", b"");
        let out = read_tail_lines_as_json(&p, 10).unwrap();
        assert!(out.is_empty());
        std::fs::remove_file(p).ok();
    }

    #[test]
    fn n_zero_returns_empty() {
        let p = write_tmp("zero", b"{\"a\":1}\n{\"a\":2}\n");
        let out = read_tail_lines_as_json(&p, 0).unwrap();
        assert!(out.is_empty());
        std::fs::remove_file(p).ok();
    }

    #[test]
    fn returns_last_n_in_file_order() {
        let p = write_tmp(
            "tail3",
            b"{\"i\":1}\n{\"i\":2}\n{\"i\":3}\n{\"i\":4}\n{\"i\":5}\n",
        );
        let out = read_tail_lines_as_json(&p, 3).unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["i"], 3);
        assert_eq!(out[1]["i"], 4);
        assert_eq!(out[2]["i"], 5);
        std::fs::remove_file(p).ok();
    }

    #[test]
    fn n_larger_than_file_returns_all() {
        let p = write_tmp("small", b"{\"i\":1}\n{\"i\":2}\n");
        let out = read_tail_lines_as_json(&p, 100).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["i"], 1);
        assert_eq!(out[1]["i"], 2);
        std::fs::remove_file(p).ok();
    }

    #[test]
    fn no_trailing_newline() {
        let p = write_tmp("no_nl", b"{\"i\":1}\n{\"i\":2}");
        let out = read_tail_lines_as_json(&p, 5).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[1]["i"], 2);
        std::fs::remove_file(p).ok();
    }

    #[test]
    fn malformed_lines_are_skipped() {
        let p = write_tmp("bad", b"{\"i\":1}\nnot json\n{\"i\":3}\n   \n{\"i\":5}\n");
        let out = read_tail_lines_as_json(&p, 10).unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["i"], 1);
        assert_eq!(out[1]["i"], 3);
        assert_eq!(out[2]["i"], 5);
        std::fs::remove_file(p).ok();
    }

    #[test]
    fn window_counts_non_empty_lines_only() {
        let p = write_tmp("blank_window", b"{\"i\":1}\n{\"i\":2}\n\n  \n{\"i\":3}\n\n");
        let out = read_tail_lines_as_json(&p, 2).unwrap();
        assert_eq!(out, vec![json!({"i":2}), json!({"i":3})]);
        std::fs::remove_file(p).ok();
    }

    #[test]
    fn filtered_counts_lines_before_the_filter_across_chunks() {
        // Big unkept lines spanning chunks around small kept ones: only the
        // kept ones come back, in file order, and `seen` counts all of them.
        let big = format!("{{\"big\":\"{}\"}}", "b".repeat(CHUNK_SIZE * 2 + 5));
        let mut content = String::new();
        for i in 0..6 {
            content.push_str(&big);
            content.push('\n');
            content.push_str(&format!("{{\"keep\":{i}}}\n"));
        }
        let p = write_tmp("filtered", content.as_bytes());
        let (out, seen) = read_tail_lines_filtered(&p, 5, |l| l.contains("keep")).unwrap();
        assert_eq!(seen, 5);
        assert_eq!(out, vec![json!({"keep":3}), json!({"keep":4}), json!({"keep":5})]);
        let (all, seen) = read_tail_lines_filtered(&p, 100, |l| l.contains("keep")).unwrap();
        assert_eq!((all.len(), seen), (6, 12));
        assert_eq!(all[0], json!({"keep":0}));
        std::fs::remove_file(p).ok();
    }

    // ── parse_incremental_tail (forward incremental readers) ─────────────────

    #[test]
    fn incremental_leaves_trailing_partial_line_unconsumed() {
        // Simulates the watcher firing mid-burst: "A\n" is fully flushed, but
        // the next record is only partially written (no trailing newline yet).
        // The partial fragment must NOT be consumed — its bytes have to be
        // re-read once the writer finishes, or the record is lost forever.
        let buf = "{\"i\":1}\n{\"i\":2,\"partia";
        let (lines, consumed) = parse_incremental_tail(buf);
        assert_eq!(lines.len(), 1, "only the complete line parses");
        assert_eq!(lines[0]["i"], 1);
        // "{\"i\":1}\n" is 8 bytes; the 13-byte partial fragment stays unconsumed.
        assert_eq!(consumed, 8, "offset must stop at the last newline, not EOF");
    }

    #[test]
    fn incremental_resumes_partial_line_next_tick() {
        // First tick sees the partial; second tick reads from `consumed` and
        // must recover the record that was mid-flight before.
        let first = "{\"i\":1}\n{\"i\":2,\"partia";
        let (l1, consumed1) = parse_incremental_tail(first);
        assert_eq!(l1.len(), 1);
        // The rest of record 2 plus a full record 3 land next.
        let full = "{\"i\":1}\n{\"i\":2,\"partial\":true}\n{\"i\":3}\n";
        let (l2, _) = parse_incremental_tail(&full[consumed1..]);
        assert_eq!(l2.len(), 2, "record 2 recovered, record 3 read");
        assert_eq!(l2[0]["i"], 2);
        assert_eq!(l2[0]["partial"], true);
        assert_eq!(l2[1]["i"], 3);
    }

    #[test]
    fn incremental_no_complete_line_consumes_nothing() {
        let (lines, consumed) = parse_incremental_tail("{\"i\":1,\"still_wr");
        assert!(lines.is_empty());
        assert_eq!(consumed, 0);
    }

    #[test]
    fn incremental_complete_lines_all_consumed() {
        let buf = "{\"i\":1}\n{\"i\":2}\n";
        let (lines, consumed) = parse_incremental_tail(buf);
        assert_eq!(lines.len(), 2);
        assert_eq!(
            consumed,
            buf.len(),
            "a clean newline-terminated buffer is fully consumed"
        );
    }

    #[test]
    fn incremental_malformed_complete_line_consumed_but_dropped() {
        // A complete (newline-terminated) but unparseable line can't be helped
        // by re-reading, so it is consumed yet omitted from the parsed output.
        let buf = "not json\n{\"i\":2}\n";
        let (lines, consumed) = parse_incremental_tail(buf);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["i"], 2);
        assert_eq!(consumed, buf.len());
    }

    #[test]
    fn spans_multiple_chunks() {
        // Build a payload larger than two CHUNK_SIZE windows so the loop has
        // to iterate at least twice, exercising the chunk-stitching path.
        let line = format!("{{\"x\":\"{}\"}}", "a".repeat(1024));
        let mut content = String::new();
        for _ in 0..200 {
            content.push_str(&line);
            content.push('\n');
        }
        let p = write_tmp("big", content.as_bytes());
        let out = read_tail_lines_as_json(&p, 5).unwrap();
        assert_eq!(out.len(), 5);
        for v in &out {
            assert!(v["x"].as_str().unwrap().starts_with('a'));
        }
        std::fs::remove_file(p).ok();
    }

    /// The multi-iteration path, which nothing covered before.
    ///
    /// `spans_multiple_chunks` above asks for `n = 5`: the very first 64 KB
    /// chunk already holds far more than 6 newlines, so the loop breaks after
    /// one iteration and the stitching it means to exercise never runs. A tail
    /// wide enough to need *many* chunks is the shape the detail pane actually
    /// asked for (`tail = 4513` on a live session), and it is the shape whose
    /// cost this reader used to square.
    #[test]
    fn wide_tail_spans_many_chunks_in_file_order() {
        // ~1 KB per line × 4000 lines ≈ 4 MB — roughly 64 chunks.
        let mut content = String::new();
        for i in 0..4000 {
            content.push_str(&format!("{{\"i\":{i},\"pad\":\"{}\"}}\n", "p".repeat(1000)));
        }
        let p = write_tmp("wide", content.as_bytes());

        let out = read_tail_lines_as_json(&p, 3000).unwrap();
        assert_eq!(out.len(), 3000, "must return exactly the requested tail");
        // File order, oldest first, and the right slice of it: the last 3000 of
        // 4000 lines starts at i = 1000.
        assert_eq!(out[0]["i"], json!(1000));
        assert_eq!(out[2999]["i"], json!(3999));
        for (k, v) in out.iter().enumerate() {
            assert_eq!(v["i"], json!(1000 + k as i64), "line {k} out of order");
        }

        // A tail wider than the file still yields the whole file, not a partial
        // one — the loop has to run to BOF without miscounting.
        let all = read_tail_lines_as_json(&p, 99_999).unwrap();
        assert_eq!(all.len(), 4000);
        assert_eq!(all[0]["i"], json!(0));

        std::fs::remove_file(p).ok();
    }
}
