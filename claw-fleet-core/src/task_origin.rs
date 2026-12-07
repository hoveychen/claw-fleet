//! The words that opened a task: the first real user message of the first hop
//! of a conversation line.
//!
//! A task's written goal (`task_profile`) is the finish line every relay hop is
//! judged against. When nobody has written one yet, the next best anchor is
//! what the boss actually said when the task began — not a later hop's
//! restatement, which is how a task got quietly narrowed to one stage on
//! 2026-12-06 (esp-os, chain `9bdcf716`): the first hop's `--goal` named the
//! first stage the boss picked, it was mirrored into the task's profile, and
//! three more hops optimised that stage alone.
//!
//! For a sub-task line the "opening words" are the brief its parent wrote when
//! spawning it, which is equally the right anchor for that line.
//!
//! Read straight off the transcript's head on each call: the first prompt sits
//! within the first few lines, so this costs one short buffered read.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

/// How much of the opening message the per-turn injection and the gates quote.
pub const ORIGIN_CHARS: usize = 300;

/// Transcript lines scanned for the first prompt before giving up. A Claude
/// transcript opens with a handful of meta/hook records; a codex rollout with
/// its session meta and injected context.
const MAX_LINES: usize = 400;

/// The opening user message of `session_id`'s transcript, cleaned of Fleet's
/// own wrappers, collapsed to one line and clipped to [`ORIGIN_CHARS`]. `None`
/// when the transcript cannot be found or holds no typed prompt (dsh sessions,
/// whose transcripts live inside the dsh server, are not read).
pub fn first_user_words(session_id: &str) -> Option<String> {
    let (path, codex) = transcript_of(session_id)?;
    let raw = if codex {
        crate::codex_source::first_user_prompt_in_rollout(&path, MAX_LINES)?
    } else {
        first_claude_prompt(&path)?
    };
    let words = clean(&raw);
    (!words.is_empty()).then(|| clip(&words, ORIGIN_CHARS))
}

/// Where `session_id`'s transcript is, and whether it is a codex rollout.
fn transcript_of(session_id: &str) -> Option<(PathBuf, bool)> {
    let spec = crate::launch_spec::get(session_id);
    let source = spec.as_ref().and_then(|s| s.source.clone()).unwrap_or_default();
    if source == "dsh" {
        return None;
    }
    let recorded = spec
        .and_then(|s| s.transcript)
        .map(PathBuf::from)
        .filter(|p| p.is_file());
    if source == "codex" {
        return recorded.map(|p| (p, true));
    }
    recorded
        .or_else(|| crate::session::find_session_jsonl(session_id))
        .map(|p| (p, false))
}

fn first_claude_prompt(path: &Path) -> Option<String> {
    let reader = BufReader::new(File::open(path).ok()?);
    reader
        .lines()
        .take(MAX_LINES)
        .map_while(Result::ok)
        .find_map(|line| crate::decision_history::user_prompt_text(line.trim()))
}

/// Strip Fleet's prompt wrappers (session-reference blocks, attached-file
/// lists) and collapse whitespace so the quote fits on one line.
fn clean(raw: &str) -> String {
    let without_refs = crate::session_refs::strip_block(raw);
    let body = crate::session_refs::strip_refs_list(&without_refs);
    let body = crate::context_files::split(body).0;
    body.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip(s: &str, limit: usize) -> String {
    match s.char_indices().nth(limit) {
        None => s.to_string(),
        Some((byte, _)) => format!("{}…", &s[..byte]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_first_typed_prompt_and_skips_meta_and_tool_results() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let lines = [
            r#"{"type":"summary","summary":"x"}"#,
            r#"{"type":"user","isMeta":true,"uuid":"m","message":{"role":"user","content":"<local-command-caveat>"}}"#,
            r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"统一四档设备的系统架构：\n1. 内存分 zone\n2. Flash 只读"}}"#,
            r#"{"type":"user","uuid":"u2","message":{"role":"user","content":"later"}}"#,
        ];
        std::fs::write(&path, lines.join("\n")).unwrap();
        let raw = first_claude_prompt(&path).unwrap();
        assert!(raw.starts_with("统一四档设备"), "{raw}");
        assert_eq!(clean(&raw), "统一四档设备的系统架构： 1. 内存分 zone 2. Flash 只读");
    }

    #[test]
    fn clip_marks_the_cut_on_a_char_boundary() {
        assert_eq!(clip("老板原话", 2), "老板…");
        assert_eq!(clip("短", 5), "短");
    }
}
