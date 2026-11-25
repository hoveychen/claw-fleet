//! Rewinding a Claude Code session past turns the safety classifier stopped.
//!
//! Once the classifier flags a turn, the flagged material stays on the
//! session's message chain: every later `claude --resume` re-sends it and is
//! flagged again, so the user cannot even ask for something different. Claude
//! Code can resume from an earlier point of the chain
//! (`claude --resume <id> --resume-session-at <uuid> -p <prompt>`, print mode
//! only): the loaded chain is cut at `<uuid>` (inclusive) and the new turn hangs
//! off it. Nothing is deleted from the file — the flagged records simply fall
//! off the chain, and a later plain `--resume` follows the new branch (both
//! verified by hand against 2.1.323).
//!
//! This module decides *where* to cut. Clients only name the refusal error
//! record the user is looking at; the walk lives here so all three clients
//! (desktop, `fleet serve`, mobile relay) agree on it.
//!
//! ## The shape being walked (Claude Code 2.1.323)
//!
//! ```text
//! assistant  real reply (tool_use)              <- last unflagged assistant
//! user       tool_result (e.g. a card answer)   <- rewind point
//! attachment ...
//! assistant  stop_reason: refusal (1..n records sharing one message.id)
//! user       tool_result "Not run: ... stopped by a safety classifier"
//! system     informational "safeguards stopped the response above"
//! user       isMeta, refusedMessageId          <- CC's automatic retry prompt
//! system     model_refusal_no_fallback
//! assistant  <synthetic>, error invalid_request, stop_reason refusal
//! ...        anything the user typed afterwards, possibly another refusal round
//! ```

use serde_json::Value;
use std::collections::{HashMap, HashSet};

fn str_at<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut cur = v;
    for k in path {
        cur = cur.get(k)?;
    }
    cur.as_str()
}

fn rec_type(v: &Value) -> &str {
    str_at(v, &["type"]).unwrap_or("")
}

/// An assistant record the classifier stopped, or the synthetic error Claude
/// Code writes for it. `refused_ids` holds every `refusedMessageId` in the
/// file: Claude Code names the stopped response there even on builds that do
/// not stamp `stop_reason` on every block.
fn is_flagged_assistant(v: &Value, refused_ids: &HashSet<&str>) -> bool {
    if rec_type(v) != "assistant" {
        return false;
    }
    if str_at(v, &["message", "stop_reason"]) == Some("refusal")
        || str_at(v, &["message", "stop_details", "type"]) == Some("refusal")
    {
        return true;
    }
    if str_at(v, &["message", "id"]).is_some_and(|id| refused_ids.contains(id)) {
        return true;
    }
    // Older builds: a bare `error: "safeguards"` synthetic record.
    str_at(v, &["message", "model"]) == Some("<synthetic>")
        && str_at(v, &["error"]) == Some("safeguards")
}

/// A user record that only exists because of a flagged turn: Claude Code's own
/// retry prompt (`refusedMessageId`), or the tool results it fabricated for the
/// stopped response's tool calls.
fn is_flagged_user(v: &Value, flagged_tool_ids: &HashSet<&str>) -> bool {
    if rec_type(v) != "user" {
        return false;
    }
    if v.get("refusedMessageId").is_some_and(|x| !x.is_null()) {
        return true;
    }
    let Some(blocks) = v.pointer("/message/content").and_then(Value::as_array) else {
        return false;
    };
    let mut any = false;
    for b in blocks {
        if str_at(b, &["type"]) != Some("tool_result") {
            return false;
        }
        match str_at(b, &["tool_use_id"]) {
            Some(id) if flagged_tool_ids.contains(id) => any = true,
            _ => return false,
        }
    }
    any
}

/// A prompt the user typed (not a tool result, not harness meta). Dropped
/// when it directly precedes the first flagged response: the card's purpose is
/// to *rewrite* that request, and keeping the flagged wording on the chain
/// would put it straight back in front of the classifier.
fn is_typed_prompt(v: &Value) -> bool {
    if rec_type(v) != "user" || v.get("isMeta").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    if v.get("isCompactSummary").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    match v.pointer("/message/content") {
        Some(Value::String(_)) => true,
        Some(Value::Array(blocks)) => blocks
            .iter()
            .all(|b| str_at(b, &["type"]) != Some("tool_result")),
        _ => false,
    }
}

/// The uuid to pass as `--resume-session-at` so the new turn continues from the
/// last state the classifier did not flag.
///
/// Walks `parentUuid` back from `error_uuid` (the refusal error record a card
/// shows) until it reaches a real assistant record that is not part of a
/// flagged turn. Everything in between — refusals, Claude Code's retry
/// prompts, and anything the user typed after the refusal — is the flagged
/// stretch. The rewind point is the nearest `user`/`assistant` record before
/// the stretch's earliest flagged record, so tool results and card answers
/// that preceded the refusal stay on the chain (a `tool_use` without its
/// result would be a broken transcript). `attachment` / `system` records are
/// skipped: Claude Code regenerates them for the next turn.
pub fn rewind_point(records: &[Value], error_uuid: &str) -> Result<String, String> {
    let by_uuid: HashMap<&str, &Value> = records
        .iter()
        .filter_map(|r| Some((str_at(r, &["uuid"])?, r)))
        .collect();
    let refused_ids: HashSet<&str> = records
        .iter()
        .filter_map(|r| str_at(r, &["refusedMessageId"]))
        .collect();
    let flagged_tool_ids: HashSet<&str> = records
        .iter()
        .filter(|r| is_flagged_assistant(r, &refused_ids))
        .filter_map(|r| r.pointer("/message/content").and_then(Value::as_array))
        .flatten()
        .filter(|b| str_at(b, &["type"]) == Some("tool_use"))
        .filter_map(|b| str_at(b, &["id"]))
        .collect();
    let flagged =
        |v: &Value| is_flagged_assistant(v, &refused_ids) || is_flagged_user(v, &flagged_tool_ids);
    let parent = |v: &Value| str_at(v, &["parentUuid"]).and_then(|p| by_uuid.get(p).copied());

    let start = by_uuid
        .get(error_uuid)
        .copied()
        .ok_or_else(|| format!("record {error_uuid} not found in the transcript"))?;
    if !flagged(start) {
        return Err(format!(
            "record {error_uuid} is not a safety-classifier refusal"
        ));
    }

    // Walk back to the last unflagged assistant, remembering the earliest
    // flagged record on the way.
    let mut earliest = start;
    let mut cur = parent(start);
    while let Some(r) = cur {
        if flagged(r) {
            earliest = r;
        } else if rec_type(r) == "assistant"
            && str_at(r, &["message", "model"]) != Some("<synthetic>")
        {
            break;
        }
        cur = parent(r);
    }

    // The nearest user/assistant record before the flagged stretch; a typed
    // prompt that triggered the refusal goes with it.
    let mut cur = parent(earliest);
    let mut dropped_prompt = false;
    while let Some(r) = cur {
        match rec_type(r) {
            "user" if !dropped_prompt && is_typed_prompt(r) => dropped_prompt = true,
            "user" | "assistant" => {
                return str_at(r, &["uuid"])
                    .map(str::to_string)
                    .ok_or_else(|| "rewind point has no uuid".to_string());
            }
            _ => {}
        }
        cur = parent(r);
    }
    Err("nothing before the flagged turn to rewind to — start a new session instead".to_string())
}

/// [`rewind_point`] over a session's transcript on disk.
pub fn rewind_point_for_session(session_id: &str, error_uuid: &str) -> Result<String, String> {
    let path = crate::session::find_session_jsonl(session_id)
        .ok_or_else(|| format!("transcript for session {session_id} not found"))?;
    let raw =
        std::fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let records: Vec<Value> = raw
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    rewind_point(&records, error_uuid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const REFUSAL: &str = "refusal";

    fn rec(uuid: &str, parent: Option<&str>, body: Value) -> Value {
        let mut v = body;
        v["uuid"] = json!(uuid);
        v["parentUuid"] = json!(parent);
        v
    }
    fn assistant(uuid: &str, parent: &str, msg_id: &str, content: Value) -> Value {
        rec(
            uuid,
            Some(parent),
            json!({"type":"assistant","message":{"id":msg_id,"model":"claude-x","stop_reason":"tool_use","content":content}}),
        )
    }
    fn refused(uuid: &str, parent: &str, msg_id: &str, content: Value) -> Value {
        rec(
            uuid,
            Some(parent),
            json!({"type":"assistant","message":{"id":msg_id,"model":"claude-x","stop_reason":REFUSAL,
                "stop_details":{"type":REFUSAL,"category":"cyber"},"content":content}}),
        )
    }
    fn tool_result(uuid: &str, parent: &str, tool_id: &str) -> Value {
        rec(
            uuid,
            Some(parent),
            json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":tool_id,"content":"ok"}]}}),
        )
    }
    fn typed(uuid: &str, parent: Option<&str>, text: &str) -> Value {
        rec(
            uuid,
            parent,
            json!({"type":"user","message":{"role":"user","content":text}}),
        )
    }
    fn other(uuid: &str, parent: &str, ty: &str) -> Value {
        rec(
            uuid,
            Some(parent),
            json!({"type":ty,"subtype":"informational","content":"x"}),
        )
    }
    fn meta_retry(uuid: &str, parent: &str, refused_id: &str) -> Value {
        rec(
            uuid,
            Some(parent),
            json!({"type":"user","isMeta":true,"refusedMessageId":refused_id,"message":{"role":"user","content":"stopped"}}),
        )
    }
    fn synthetic_error(uuid: &str, parent: &str, refused_id: &str) -> Value {
        rec(
            uuid,
            Some(parent),
            json!({"type":"assistant","error":"invalid_request","isApiErrorMessage":true,"refusedMessageId":refused_id,
                "message":{"id":"syn","model":"<synthetic>","stop_reason":REFUSAL,"stop_details":{"type":REFUSAL},
                "content":[{"type":"text","text":"API Error: safeguards flagged this session"}]}}),
        )
    }

    /// The structure of the real 2.1.323 transcript this feature was built
    /// from, content replaced: a card answer, one refused response (thinking +
    /// text + tool_use), Claude Code's retry and synthetic error, then a typed
    /// message from the user and a second refusal round.
    fn sample() -> Vec<Value> {
        vec![
            typed("u-first", None, "hello"),
            assistant(
                "a-ask",
                "u-first",
                "msg-ok",
                json!([{"type":"tool_use","id":"tu-ask","name":"ask","input":{}}]),
            ),
            tool_result("u-answer", "a-ask", "tu-ask"),
            other("att-1", "u-answer", "attachment"),
            refused(
                "r-think",
                "att-1",
                "msg-bad",
                json!([{"type":"thinking","thinking":""}]),
            ),
            refused(
                "r-text",
                "r-think",
                "msg-bad",
                json!([{"type":"text","text":"..."}]),
            ),
            refused(
                "r-tool",
                "r-text",
                "msg-bad",
                json!([{"type":"tool_use","id":"tu-bad","name":"Bash","input":{}}]),
            ),
            tool_result("u-cancelled", "r-tool", "tu-bad"),
            other("sys-1", "u-cancelled", "system"),
            meta_retry("u-retry", "sys-1", "msg-bad"),
            other("sys-2", "u-retry", "system"),
            synthetic_error("err-1", "sys-2", "msg-retry-1"),
            other("att-2", "err-1", "attachment"),
            typed("u-typed", Some("att-2"), "try again please"),
            other("att-3", "u-typed", "attachment"),
            other("sys-3", "att-3", "system"),
            meta_retry("u-retry-2", "sys-3", "msg-unpersisted"),
            other("sys-4", "u-retry-2", "system"),
            synthetic_error("err-2", "sys-4", "msg-retry-2"),
        ]
    }

    #[test]
    fn first_refusal_rewinds_to_the_card_answer() {
        assert_eq!(rewind_point(&sample(), "err-1").unwrap(), "u-answer");
    }

    #[test]
    fn later_refusal_drops_everything_typed_after_the_first() {
        assert_eq!(rewind_point(&sample(), "err-2").unwrap(), "u-answer");
    }

    #[test]
    fn a_typed_prompt_that_triggered_the_refusal_is_dropped_too() {
        let recs = vec![
            typed("u-1", None, "hi"),
            rec(
                "a-1",
                Some("u-1"),
                json!({"type":"assistant","message":{"id":"m1","model":"claude-x","stop_reason":"end_turn","content":[{"type":"text","text":"hello"}]}}),
            ),
            typed("u-2", Some("a-1"), "flagged wording"),
            other("att", "u-2", "attachment"),
            refused("r-1", "att", "m2", json!([{"type":"text","text":""}])),
            synthetic_error("err", "r-1", "m2"),
        ];
        assert_eq!(rewind_point(&recs, "err").unwrap(), "a-1");
    }

    #[test]
    fn flagged_by_refused_message_id_alone() {
        // A response whose blocks carry no stop_reason, named only by the
        // retry prompt's `refusedMessageId`.
        let recs = vec![
            typed("u-1", None, "hi"),
            assistant(
                "a-1",
                "u-1",
                "m-ok",
                json!([{"type":"tool_use","id":"t1","name":"x","input":{}}]),
            ),
            tool_result("u-2", "a-1", "t1"),
            assistant("a-bad", "u-2", "m-bad", json!([{"type":"text","text":""}])),
            meta_retry("u-retry", "a-bad", "m-bad"),
            synthetic_error("err", "u-retry", "m-x"),
        ];
        assert_eq!(rewind_point(&recs, "err").unwrap(), "u-2");
    }

    #[test]
    fn refuses_a_record_that_is_not_a_refusal() {
        let err = rewind_point(&sample(), "u-answer").unwrap_err();
        assert!(err.contains("not a safety-classifier refusal"), "{err}");
        assert!(rewind_point(&sample(), "missing").is_err());
    }

    #[test]
    fn refuses_when_the_session_starts_with_the_flagged_prompt() {
        let recs = vec![
            typed("u-1", None, "flagged wording"),
            refused("r-1", "u-1", "m1", json!([{"type":"text","text":""}])),
            synthetic_error("err", "r-1", "m1"),
        ];
        assert!(rewind_point(&recs, "err").is_err());
    }
}
