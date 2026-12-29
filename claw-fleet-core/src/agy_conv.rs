//! Decoder for Antigravity CLI (`agy`) per-conversation databases
//! (`~/.gemini/antigravity-cli/conversations/<id>.db`): message bodies from the
//! `steps` table and token usage from `gen_metadata`.
//!
//! # Provenance — read before trusting any field number here
//!
//! agy publishes no schema. Every field number below comes from one of:
//!
//! - **The protobuf descriptors embedded in the agy 1.5.12 binary** (Homebrew
//!   cask `antigravity-cli` 1.5.12): `gemini_coder.Step`, the
//!   `exa.cortex_pb.CortexStep*` messages, `ChatModelMetadata`,
//!   `ModelUsageStats`, `ChatToolCall`. These carry field *names*, so the
//!   mapping is not guessed — but it is pinned to that build.
//! - **The storage layout** of the `steps` table (`step_payload` is a whole
//!   serialized `gemini_coder.Step`; only `step_format = 0` is understood; rows
//!   with `has_subtrajectory` are not) follows the offline exporter of
//!   agy-reader (MIT, Matthew Jacobs), `internal/completeness/sqlite.go`.
//! - **The usage pipeline** — the protobuf wire reader, the `#3 == #9 + #10`
//!   self-check, response-id dedup, the timestamp fallback chain and the
//!   served-model label — is ported from agent-walker
//!   (`src/collector/agy/conv.rs`, Copyright (c) 2026 michisato, dual-licensed
//!   MIT OR Apache-2.0; used here under MIT). One deliberate deviation:
//!   agent-walker reads `ModelUsageStats.#1` as system-prompt tokens and treats
//!   `#9` as answer / `#10` as thinking. The embedded descriptor says `#1` is
//!   the `Model` *enum*, `#9` is `thinking_output_tokens` and `#10`
//!   `response_output_tokens`, so this module follows the descriptor (the same
//!   reading tokscale's current Antigravity parser uses). The self-check is
//!   symmetric in `#9`/`#10`, so it is unaffected.
//!
//! First written without any real conversation to check against (the account
//! then available was refused by agy's region check). On 2026-12-01 it was
//! checked against a real agy 1.5.12 conversation (30 steps, 10 gen rows):
//! usage rows pass the `#3 == #9 + #10` self-check and decode as written, user
//! input / planner thinking / tool calls decode as written, and the generic
//! tool step (#140) layout — which most tools use — was read off that data.
//! The test fixtures are still built by hand, not captured. Treat a mismatch on
//! a real database as a schema drift, not a Fleet bug in disguise.
//!
//! # Reading discipline
//!
//! agy writes these databases in WAL mode while a turn runs. They are opened
//! read-only — never with `immutable=1`, which reads torn pages under a live
//! writer — and a 0-byte file is never opened at all: it is still in
//! rollback-journal mode, where a reader's lock blocks agy's first write.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::{json, Value};

// ── protobuf wire reader (ported from agent-walker) ──────────────────────────

enum Wire<'a> {
    Varint(u64),
    Len(&'a [u8]),
    Fixed,
}

struct ProtoReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ProtoReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_varint(&mut self) -> Option<u64> {
        let mut result = 0u64;
        let mut shift = 0u32;
        loop {
            let byte = *self.buf.get(self.pos)?;
            self.pos += 1;
            result |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(result);
            }
            shift += 7;
            if shift >= 64 {
                return None;
            }
        }
    }

    fn next_field(&mut self) -> Option<(u64, Wire<'a>)> {
        if self.pos >= self.buf.len() {
            return None;
        }
        let tag = self.read_varint()?;
        let wire = match tag & 0x7 {
            0 => Wire::Varint(self.read_varint()?),
            1 => {
                self.pos = self.pos.checked_add(8).filter(|&p| p <= self.buf.len())?;
                Wire::Fixed
            }
            2 => {
                let len = usize::try_from(self.read_varint()?).ok()?;
                let end = self.pos.checked_add(len).filter(|&p| p <= self.buf.len())?;
                let bytes = &self.buf[self.pos..end];
                self.pos = end;
                Wire::Len(bytes)
            }
            5 => {
                self.pos = self.pos.checked_add(4).filter(|&p| p <= self.buf.len())?;
                Wire::Fixed
            }
            _ => return None,
        };
        Some((tag >> 3, wire))
    }
}

/// First length-delimited occurrence of `field`.
fn msg(buf: &[u8], field: u64) -> Option<&[u8]> {
    let mut r = ProtoReader::new(buf);
    while let Some((f, w)) = r.next_field() {
        if f == field {
            if let Wire::Len(b) = w {
                return Some(b);
            }
        }
    }
    None
}

/// Every length-delimited occurrence of `field` (a repeated message/string).
fn msgs(buf: &[u8], field: u64) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut r = ProtoReader::new(buf);
    while let Some((f, w)) = r.next_field() {
        if f == field {
            if let Wire::Len(b) = w {
                out.push(b);
            }
        }
    }
    out
}

fn varint(buf: &[u8], field: u64) -> Option<u64> {
    let mut r = ProtoReader::new(buf);
    while let Some((f, w)) = r.next_field() {
        if f == field {
            if let Wire::Varint(v) = w {
                return Some(v);
            }
        }
    }
    None
}

/// A non-blank UTF-8 string field.
fn text(buf: &[u8], field: u64) -> Option<&str> {
    msg(buf, field)
        .and_then(|b| std::str::from_utf8(b).ok())
        .filter(|s| !s.trim().is_empty())
}

/// `int32` fields are sign-extended to 64 bits on the wire.
fn int32(buf: &[u8], field: u64) -> Option<i64> {
    varint(buf, field).map(|v| v as i64 as i32 as i64)
}

/// `google.protobuf.Timestamp` → ms since epoch; implausible values → `None`.
fn timestamp_ms(ts: &[u8]) -> Option<u64> {
    let seconds = varint(ts, 1)?;
    let nanos = varint(ts, 2).unwrap_or(0);
    let ms = seconds.checked_mul(1000)?.checked_add(nanos / 1_000_000)?;
    // 2000-01-01 .. 2100-01-01
    (946_684_800_000..4_102_444_800_000).contains(&ms).then_some(ms)
}

// ── field numbers (agy 1.5.12 embedded descriptors) ──────────────────────────

mod f {
    // gemini_coder.Step (#1 type is not needed: the oneof body says it)
    pub const STEP_STATUS: u64 = 4;
    pub const STEP_METADATA: u64 = 5;
    pub const STEP_ERROR: u64 = 31;
    pub const USER_INPUT: u64 = 19;
    pub const PLANNER_RESPONSE: u64 = 20;
    pub const FINISH: u64 = 12;
    pub const GREP_SEARCH: u64 = 13;
    pub const VIEW_FILE: u64 = 14;
    pub const LIST_DIRECTORY: u64 = 15;
    pub const WRITE_TO_FILE: u64 = 23;
    pub const ERROR_MESSAGE: u64 = 24;
    pub const RUN_COMMAND: u64 = 28;
    pub const FIND: u64 = 34;
    pub const COMMAND_STATUS: u64 = 37;
    pub const READ_URL_CONTENT: u64 = 40;
    pub const SEARCH_WEB: u64 = 42;
    pub const MCP_TOOL: u64 = 47;
    pub const TASK_BOUNDARY: u64 = 93;
    pub const NOTIFY_USER: u64 = 94;
    pub const FILE_CHANGE: u64 = 98;
    pub const SYSTEM_MESSAGE: u64 = 114;
    pub const GENERIC: u64 = 140;
    pub const INVOKE_SUBAGENT: u64 = 143;
    pub const ASK_QUESTION: u64 = 154;

    // CortexStepMetadata
    pub const META_CREATED_AT: u64 = 1;
    pub const META_TOOL_CALL: u64 = 4;
    pub const META_MODEL_USAGE: u64 = 9;

    // ChatToolCall
    pub const CALL_ID: u64 = 1;
    pub const CALL_NAME: u64 = 2;
    pub const CALL_ARGS: u64 = 3;

    // CortexErrorDetails
    pub const ERR_USER: u64 = 1;
    pub const ERR_SHORT: u64 = 2;
    pub const ERR_FULL: u64 = 3;

    // ModelUsageStats
    pub const USAGE_INPUT: u64 = 2;
    pub const USAGE_OUTPUT: u64 = 3;
    pub const USAGE_CACHE_WRITE: u64 = 4;
    pub const USAGE_CACHE_READ: u64 = 5;
    pub const USAGE_THINKING: u64 = 9;
    pub const USAGE_RESPONSE: u64 = 10;
    pub const USAGE_RESPONSE_ID: u64 = 11;

    // CortexStepGeneratorMetadata / ChatModelMetadata / ChatStartMetadata
    pub const GEN_CHAT_MODEL: u64 = 1;
    pub const GEN_PLANNER_CONFIG: u64 = 3;
    pub const PLANNER_MODEL_NAME: u64 = 28;
    pub const CHAT_USAGE: u64 = 4;
    pub const CHAT_START: u64 = 9;
    pub const CHAT_START_CREATED_AT: u64 = 4;
    pub const CHAT_RESPONSE_MODEL: u64 = 19;
    pub const CHAT_DISPLAY_NAME: u64 = 21;

    // CortexTrajectoryMetadata
    pub const TRAJ_CREATED_AT: u64 = 2;

    // Image / media fields on steps (agy 1.5.12 embedded descriptors)
    // CortexStepUserInput
    pub const USER_IMAGES: u64 = 5; // repeated exa.codeium_common_pb.ImageData
    pub const USER_MEDIA: u64 = 9; // repeated exa.codeium_common_pb.Media
    // CortexStepViewFile
    pub const VIEW_BINARY_DATA: u64 = 14; // optional exa.codeium_common_pb.ImageData
    pub const VIEW_MEDIA_DATA: u64 = 15; // optional exa.codeium_common_pb.Media
    // CortexStepMcpTool
    pub const MCP_IMAGES: u64 = 5; // repeated exa.codeium_common_pb.ImageData
    pub const MCP_MEDIA: u64 = 6; // repeated exa.codeium_common_pb.Media
    // GenericStepResult (CortexStepGeneric.#2)
    pub const GENERIC_RESULT_MEDIA: u64 = 4; // repeated exa.codeium_common_pb.Media

    // exa.codeium_common_pb.ImageData
    pub const IMAGE_BASE64: u64 = 1;
    pub const IMAGE_MIME: u64 = 2;
    pub const IMAGE_URI: u64 = 4;

    // exa.codeium_common_pb.Media
    pub const MEDIA_MIME: u64 = 1;
    pub const MEDIA_INLINE_DATA: u64 = 2;
    pub const MEDIA_URI: u64 = 5;
    pub const MEDIA_THUMBNAIL: u64 = 6;
}

/// CortexStepStatus values for a step that is still being produced. Such a
/// step is not rendered yet: clients dedup the tail by uuid and never replace
/// a message they already hold, so a half-generated step would freeze as-is.
const IN_FLIGHT_STATUSES: [u64; 5] = [
    8,  // GENERATING
    11, // QUEUED
    1,  // PENDING
    2,  // RUNNING
    9,  // WAITING
];
const STATUS_ERROR: u64 = 7;
const STATUS_CANCELED: u64 = 6;

/// Tool output kept per tool_result, in chars. Transport trims further.
const TOOL_OUTPUT_CAP: usize = 50_000;

/// Max raw bytes decoded into a single base64 image block (8 MiB).
const IMAGE_BYTES_CAP: usize = 8 * 1024 * 1024;

// ── opening ──────────────────────────────────────────────────────────────────

/// Open a conversation database read-only. `Ok(None)` for a missing or 0-byte
/// file (see the module docs).
pub fn open_db(db: &Path) -> Result<Option<rusqlite::Connection>, String> {
    match std::fs::metadata(db) {
        Ok(m) if m.len() > 0 => {}
        _ => return Ok(None),
    }
    let conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("open {}: {e}", db.display()))?;
    let _ = conn.busy_timeout(Duration::from_millis(250));
    Ok(Some(conn))
}

fn has_table(conn: &rusqlite::Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |_| Ok(()),
    )
    .is_ok()
}

// ── steps ────────────────────────────────────────────────────────────────────

/// One `steps` row this decoder understands.
#[derive(Clone, Debug, Default)]
pub struct StepRow {
    pub idx: i64,
    pub status: u64,
    /// The serialized `gemini_coder.Step`.
    pub payload: Vec<u8>,
    /// The `metadata` column (a copy of `Step.metadata`), used when the
    /// payload lacks it.
    pub metadata: Vec<u8>,
}

/// Steps read from one database.
#[derive(Clone, Debug, Default)]
pub struct Steps {
    pub rows: Vec<StepRow>,
    /// Rows skipped because their storage shape is not understood
    /// (`step_format != 0`, `has_subtrajectory`, or no payload).
    pub skipped: usize,
}

pub fn read_steps(conn: &rusqlite::Connection) -> Result<Steps, String> {
    let mut out = Steps::default();
    if !has_table(conn, "steps") {
        return Ok(out);
    }
    let mut stmt = conn
        .prepare(
            "SELECT idx, status, has_subtrajectory, step_format, step_payload, metadata \
             FROM steps ORDER BY idx",
        )
        .map_err(|e| format!("query steps: {e}"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                r.get::<_, Option<i64>>(2)?.unwrap_or(0) != 0,
                r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                r.get::<_, Option<Vec<u8>>>(4)?.unwrap_or_default(),
                r.get::<_, Option<Vec<u8>>>(5)?.unwrap_or_default(),
            ))
        })
        .map_err(|e| format!("read steps: {e}"))?;
    for row in rows {
        let Ok((idx, status, sub, format, payload, metadata)) = row else {
            out.skipped += 1;
            continue;
        };
        if sub || format != 0 || payload.is_empty() {
            out.skipped += 1;
            continue;
        }
        out.rows.push(StepRow {
            idx,
            status: status.max(0) as u64,
            payload,
            metadata,
        });
    }
    Ok(out)
}

fn iso(ms: u64) -> String {
    chrono::DateTime::from_timestamp_millis(ms as i64)
        .map(|t| t.to_rfc3339())
        .unwrap_or_default()
}

fn cap(s: &str) -> String {
    if s.chars().count() <= TOOL_OUTPUT_CAP {
        return s.to_string();
    }
    let mut t: String = s.chars().take(TOOL_OUTPUT_CAP).collect();
    t.push_str("\n… [truncated]");
    t
}

fn error_details_text(err: &[u8]) -> Option<String> {
    text(err, f::ERR_USER)
        .or_else(|| text(err, f::ERR_SHORT))
        .or_else(|| text(err, f::ERR_FULL))
        .map(str::to_string)
}

/// A tool step: its display name, the arguments shown when agy's own tool call
/// record is missing, the output text, and any decoded image blocks.
struct ToolStep {
    name: &'static str,
    input: Value,
    output: String,
    images: Vec<Value>,
}

fn is_image_mime(mime: &str) -> bool {
    mime.trim().to_ascii_lowercase().starts_with("image/")
}

fn local_path_from_uri(uri: &str) -> Option<&Path> {
    let trimmed = uri.trim();
    if let Some(rest) = trimmed.strip_prefix("file://") {
        let path = rest.strip_prefix("localhost").unwrap_or(rest);
        if path.starts_with('/') {
            return Some(Path::new(path));
        }
        return None;
    }
    if trimmed.starts_with('/') {
        return Some(Path::new(trimmed));
    }
    None
}

fn infer_image_mime_from_uri(uri: &str) -> Option<&'static str> {
    let path = local_path_from_uri(uri)?;
    let mime = crate::wiki::mime_for_path(path);
    mime.starts_with("image/").then_some(mime)
}

fn read_local_image_base64(uri: &str) -> Option<String> {
    let path = local_path_from_uri(uri)?;
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > IMAGE_BYTES_CAP as u64 {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() || bytes.len() > IMAGE_BYTES_CAP {
        return None;
    }
    Some(base64::engine::general_purpose::STANDARD.encode(bytes))
}

fn image_block(media_type: &str, data: String) -> Value {
    json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": media_type,
            "data": data,
        },
    })
}

/// Decode an `exa.codeium_common_pb.Media` message into a Claude-shaped
/// `{ type: "image", source: { type: "base64", ... } }` block when it carries
/// an image. Non-image media (PDF, audio, video) returns `None`.
fn decode_media_image(m: &[u8]) -> Option<Value> {
    let mime = text(m, f::MEDIA_MIME);
    let uri = text(m, f::MEDIA_URI);
    let media_type = match mime {
        Some(mt) if is_image_mime(mt) => mt.trim(),
        Some(_) => return None,
        None => uri.and_then(infer_image_mime_from_uri)?,
    };
    let encode_raw = |field: u64| -> Option<String> {
        let bytes = msg(m, field)?;
        if bytes.is_empty() || bytes.len() > IMAGE_BYTES_CAP {
            return None;
        }
        Some(base64::engine::general_purpose::STANDARD.encode(bytes))
    };
    let data = encode_raw(f::MEDIA_INLINE_DATA)
        .or_else(|| encode_raw(f::MEDIA_THUMBNAIL))
        .or_else(|| uri.and_then(read_local_image_base64))?;
    Some(image_block(media_type, data))
}

/// Decode an `exa.codeium_common_pb.ImageData` message into a Claude-shaped
/// image block.
fn decode_image_data(m: &[u8]) -> Option<Value> {
    let mime = text(m, f::IMAGE_MIME);
    let uri = text(m, f::IMAGE_URI);
    let raw_b64 = text(m, f::IMAGE_BASE64);
    let media_type = match mime {
        Some(mt) if is_image_mime(mt) => mt.trim(),
        Some(_) => return None,
        None => uri
            .and_then(infer_image_mime_from_uri)
            .or_else(|| raw_b64.map(|_| "image/png"))?,
    };
    let max_b64_len = (IMAGE_BYTES_CAP / 3 + 1) * 4;
    let data = raw_b64
        .map(|s| {
            let trimmed = s.trim();
            if let Some(rest) = trimmed.strip_prefix("data:") {
                rest.split_once(";base64,").map(|(_, b)| b).unwrap_or(trimmed)
            } else {
                trimmed
            }
        })
        .filter(|s| !s.is_empty() && s.len() <= max_b64_len)
        .map(str::to_string)
        .or_else(|| uri.and_then(read_local_image_base64))?;
    Some(image_block(media_type, data))
}

fn collect_step_images(
    buf: &[u8],
    image_data_field: Option<u64>,
    media_field: Option<u64>,
) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(field) = image_data_field {
        for item in msgs(buf, field) {
            if let Some(b) = decode_image_data(item) {
                out.push(b);
            }
        }
    }
    if let Some(field) = media_field {
        for item in msgs(buf, field) {
            if let Some(b) = decode_media_image(item) {
                out.push(b);
            }
        }
    }
    out
}

fn join_nonempty(parts: &[Option<&str>]) -> String {
    parts
        .iter()
        .flatten()
        .map(|s| s.trim_end())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_step(step: &[u8]) -> Option<ToolStep> {
    if let Some(m) = msg(step, f::RUN_COMMAND) {
        let combined = msg(m, 21).and_then(|o| text(o, 1).or_else(|| text(o, 2)));
        let mut output = match combined {
            Some(c) => c.to_string(),
            None => join_nonempty(&[text(m, 4), text(m, 5)]),
        };
        if let Some(code) = int32(m, 6) {
            output.push_str(&format!("\n[exit code {code}]"));
        }
        return Some(ToolStep {
            name: "run_command",
            input: json!({ "command": text(m, 23).unwrap_or(""), "cwd": text(m, 2) }),
            output,
            images: Vec::new(),
        });
    }
    if let Some(m) = msg(step, f::COMMAND_STATUS) {
        let mut output = text(m, 9)
            .map(str::to_string)
            .unwrap_or_else(|| join_nonempty(&[text(m, 3), text(m, 4)]));
        if let Some(code) = int32(m, 5) {
            output.push_str(&format!("\n[exit code {code}]"));
        }
        return Some(ToolStep {
            name: "command_status",
            input: json!({ "command_id": text(m, 1) }),
            output,
            images: Vec::new(),
        });
    }
    if let Some(m) = msg(step, f::VIEW_FILE) {
        return Some(ToolStep {
            name: "view_file",
            input: json!({ "path": text(m, 1), "start_line": varint(m, 2), "end_line": varint(m, 3) }),
            output: text(m, 4).or_else(|| text(m, 9)).unwrap_or("").to_string(),
            images: collect_step_images(m, Some(f::VIEW_BINARY_DATA), Some(f::VIEW_MEDIA_DATA)),
        });
    }
    if let Some(m) = msg(step, f::WRITE_TO_FILE) {
        let code: Vec<&str> = msgs(m, 2)
            .into_iter()
            .filter_map(|b| std::str::from_utf8(b).ok())
            .collect();
        return Some(ToolStep {
            name: "write_to_file",
            input: json!({ "path": text(m, 1), "content": code.join("\n") }),
            output: if varint(m, 4) == Some(1) { "file created" } else { "file written" }.to_string(),
            images: Vec::new(),
        });
    }
    if let Some(m) = msg(step, f::FILE_CHANGE) {
        return Some(ToolStep {
            name: "file_change",
            input: json!({ "path": text(m, 1), "instruction": text(m, 5) }),
            output: String::new(),
            images: Vec::new(),
        });
    }
    if let Some(m) = msg(step, f::GREP_SEARCH) {
        return Some(ToolStep {
            name: "grep_search",
            input: json!({ "query": text(m, 1), "path": text(m, 11) }),
            output: text(m, 3).or_else(|| text(m, 5)).unwrap_or("").to_string(),
            images: Vec::new(),
        });
    }
    if let Some(m) = msg(step, f::FIND) {
        return Some(ToolStep {
            name: "find",
            input: json!({ "pattern": text(m, 1), "directory": text(m, 10) }),
            output: text(m, 11)
                .or_else(|| text(m, 14))
                .or_else(|| text(m, 8))
                .unwrap_or("")
                .to_string(),
            images: Vec::new(),
        });
    }
    if let Some(m) = msg(step, f::LIST_DIRECTORY) {
        let children: Vec<&str> = msgs(m, 2)
            .into_iter()
            .filter_map(|b| std::str::from_utf8(b).ok())
            .collect();
        return Some(ToolStep {
            name: "list_directory",
            input: json!({ "path": text(m, 1) }),
            output: children.join("\n"),
            images: Vec::new(),
        });
    }
    if let Some(m) = msg(step, f::SEARCH_WEB) {
        return Some(ToolStep {
            name: "search_web",
            input: json!({ "query": text(m, 1), "domain": text(m, 3) }),
            output: text(m, 5).unwrap_or("").to_string(),
            images: Vec::new(),
        });
    }
    if let Some(m) = msg(step, f::READ_URL_CONTENT) {
        return Some(ToolStep {
            name: "read_url_content",
            input: json!({ "url": text(m, 1) }),
            output: text(m, 3).unwrap_or("").to_string(),
            images: Vec::new(),
        });
    }
    if let Some(m) = msg(step, f::MCP_TOOL) {
        let call = msg(m, 2);
        let args = call
            .and_then(|c| text(c, f::CALL_ARGS))
            .and_then(|a| serde_json::from_str::<Value>(a).ok())
            .unwrap_or(Value::Null);
        return Some(ToolStep {
            name: "mcp_tool",
            input: json!({
                "server": text(m, 1),
                "tool": call.and_then(|c| text(c, f::CALL_NAME)),
                "arguments": args,
            }),
            output: text(m, 3).or_else(|| text(m, 8)).unwrap_or("").to_string(),
            images: collect_step_images(m, Some(f::MCP_IMAGES), Some(f::MCP_MEDIA)),
        });
    }
    if let Some(m) = msg(step, f::INVOKE_SUBAGENT) {
        return Some(ToolStep {
            name: "invoke_subagent",
            input: json!({ "subagent": text(m, 1), "prompt": text(m, 2) }),
            output: text(m, 5)
                .map(|c| format!("subagent conversation {c}"))
                .unwrap_or_default(),
            images: Vec::new(),
        });
    }
    if let Some(m) = msg(step, f::GENERIC) {
        // Layout read off real agy 1.5.12 conversations (run_command,
        // read_file, …): `#1` repeats `{1: arg name, 2: arg value}`, `#2.#1` is
        // the tool output as agy showed it to the model, and `#2.#4` repeats
        // attached `Media` (e.g. images read by `read_file`).
        let mut input = serde_json::Map::new();
        for kv in msgs(m, 1) {
            if let Some(k) = text(kv, 1) {
                let v = msg(kv, 2)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .unwrap_or("");
                input.insert(k.to_string(), Value::String(v.to_string()));
            }
        }
        let result = msg(m, 2);
        return Some(ToolStep {
            name: "generic",
            input: Value::Object(input),
            output: result.and_then(|r| text(r, 1)).unwrap_or("").to_string(),
            images: result
                .map(|r| collect_step_images(r, None, Some(f::GENERIC_RESULT_MEDIA)))
                .unwrap_or_default(),
        });
    }
    if msg(step, f::ASK_QUESTION).is_some() {
        return Some(ToolStep {
            name: "ask_question",
            input: json!({}),
            output: String::new(),
            images: Vec::new(),
        });
    }
    None
}

fn user_text(m: &[u8]) -> Option<String> {
    if let Some(q) = text(m, 1) {
        return Some(q.to_string());
    }
    let items: Vec<&str> = msgs(m, 3).into_iter().filter_map(|i| text(i, 1)).collect();
    if !items.is_empty() {
        return Some(items.join(""));
    }
    text(m, 2).map(str::to_string)
}

fn assistant(uuid: String, ts: &str, content: Vec<Value>) -> Value {
    json!({
        "type": "assistant",
        "uuid": uuid,
        "timestamp": ts,
        "message": { "role": "assistant", "content": content },
    })
}

/// Turn decoded steps into Claude-shaped transcript records (`type` user /
/// assistant, `message.content` blocks), which every Fleet client renders.
///
/// uuids are `agy:<conv>:step:<idx>[:…]` — stable across re-reads, which the
/// clients' tail dedup relies on. Decoding stops at a trailing step that is
/// still being produced (other than a user input): rendering it now would
/// freeze a half-written message, and skipping it ahead of a queued user input
/// would reorder the transcript once it lands. However, when agy recovers from
/// an upstream stream interruption it leaves the interrupted step(s) stuck in
/// `PENDING` and continues with later settled steps (system message, planner
/// responses, tools); those abandoned `IN_FLIGHT` rows are skipped so the rest
/// of the conversation is never truncated.
pub fn decode_steps(conv: &str, steps: &[StepRow]) -> Vec<Value> {
    let mut out = Vec::new();
    // Tool-call ids an assistant message already announced as `tool_use`.
    let mut announced: HashSet<String> = HashSet::new();
    for (pos, row) in steps.iter().enumerate() {
        let step = row.payload.as_slice();
        let status = varint(step, f::STEP_STATUS).unwrap_or(row.status);
        let meta = msg(step, f::STEP_METADATA).unwrap_or(row.metadata.as_slice());
        let ts = msg(meta, f::META_CREATED_AT)
            .and_then(timestamp_ms)
            .map(iso)
            .unwrap_or_default();
        let base = format!("agy:{conv}:step:{}", row.idx);

        if let Some(m) = msg(step, f::USER_INPUT) {
            let text_opt = user_text(m);
            let images = collect_step_images(m, Some(f::USER_IMAGES), Some(f::USER_MEDIA));
            if images.is_empty() {
                if let Some(t) = text_opt {
                    out.push(json!({
                        "type": "user",
                        "uuid": base,
                        "timestamp": ts,
                        "message": { "role": "user", "content": t },
                    }));
                }
            } else {
                let mut blocks = Vec::with_capacity(images.len() + usize::from(text_opt.is_some()));
                if let Some(t) = text_opt {
                    blocks.push(json!({ "type": "text", "text": t }));
                }
                blocks.extend(images);
                out.push(json!({
                    "type": "user",
                    "uuid": base,
                    "timestamp": ts,
                    "message": { "role": "user", "content": blocks },
                }));
            }
            continue;
        }
        if IN_FLIGHT_STATUSES.contains(&status) {
            let has_later_settled = steps[pos + 1..].iter().any(|later| {
                let s = later.payload.as_slice();
                let st = varint(s, f::STEP_STATUS).unwrap_or(later.status);
                !IN_FLIGHT_STATUSES.contains(&st) && msg(s, f::USER_INPUT).is_none()
            });
            if has_later_settled {
                continue;
            }
            // For a live tool step at the tail that no earlier planner step
            // announced, emit its synthetic `tool_use` now (uuid `<base>:call`)
            // so clients show the running tool immediately. The `tool_result`
            // (uuid `<base>`) is withheld until the step settles, keeping
            // uuid-based tail dedup intact.
            if let Some(tool) = tool_step(step) {
                let call = msg(meta, f::META_TOOL_CALL);
                let id = call
                    .and_then(|c| text(c, f::CALL_ID))
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{base}:call"));
                if !announced.contains(&id) {
                    let block = match call {
                        Some(c) => tool_use_block(c, &id, tool.name),
                        None => canonical_tool_use_block(&id, tool.name, tool.input),
                    };
                    out.push(assistant(format!("{base}:call"), &ts, vec![block]));
                    announced.insert(id);
                }
            }
            break;
        }

        if let Some(m) = msg(step, f::PLANNER_RESPONSE) {
            let mut content = Vec::new();
            if let Some(t) = text(m, 3) {
                content.push(json!({ "type": "thinking", "thinking": t }));
            }
            if let Some(t) = text(m, 8).or_else(|| text(m, 1)) {
                content.push(json!({ "type": "text", "text": t }));
            }
            for (i, call) in msgs(m, 7).into_iter().enumerate() {
                let id = text(call, f::CALL_ID)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{base}:call:{i}"));
                announced.insert(id.clone());
                content.push(tool_use_block(call, &id, "tool"));
            }
            if !content.is_empty() {
                out.push(assistant(base, &ts, content));
            }
            continue;
        }

        if let Some(tool) = tool_step(step) {
            let call = msg(meta, f::META_TOOL_CALL);
            let raw_name = call
                .and_then(|c| text(c, f::CALL_NAME))
                .unwrap_or(tool.name);
            let subagent_args = (raw_name == "invoke_subagent").then(|| {
                call.and_then(|c| text(c, f::CALL_ARGS))
                    .and_then(|a| serde_json::from_str::<Value>(a).ok())
                    .unwrap_or_else(|| tool.input.clone())
            });
            let id = call
                .and_then(|c| text(c, f::CALL_ID))
                .map(str::to_string)
                .unwrap_or_else(|| format!("{base}:call"));
            if !announced.contains(&id) {
                // No planner step announced this call: synthesize the tool_use
                // so the result has something to attach to.
                let block = match call {
                    Some(c) => tool_use_block(c, &id, tool.name),
                    None => canonical_tool_use_block(&id, tool.name, tool.input),
                };
                out.push(assistant(format!("{base}:call"), &ts, vec![block]));
                announced.insert(id.clone());
            }
            let failed = status == STATUS_ERROR || status == STATUS_CANCELED;
            let mut output = tool.output;
            if let Some(e) = msg(step, f::STEP_ERROR).and_then(error_details_text) {
                output = join_nonempty(&[Some(&output), Some(&e)]);
            } else if status == STATUS_CANCELED && output.is_empty() {
                output = "canceled".to_string();
            }
            let tool_content = if tool.images.is_empty() {
                Value::String(cap(&output))
            } else {
                let mut blocks = Vec::with_capacity(tool.images.len() + 1);
                if !output.is_empty() {
                    blocks.push(json!({ "type": "text", "text": cap(&output) }));
                }
                blocks.extend(tool.images);
                Value::Array(blocks)
            };
            let mut record = json!({
                "type": "user",
                "uuid": base,
                "timestamp": ts,
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": id,
                        "content": tool_content,
                        "is_error": failed,
                    }],
                },
            });
            if let Some(args) = subagent_args {
                record["toolUseResult"] = subagent_tool_use_result(&args, &output, failed);
            }
            out.push(record);
            continue;
        }

        // System messages are harness text, not the model speaking — e.g. the
        // "injected by a SessionStart hook" block carrying Fleet's guidance
        // (observed on agy 1.5.12 as a step whose only payload is #114).
        // Emit them the way Claude's harness-injected records look (a `user`
        // record flagged `isMeta`) so every client folds them into one
        // collapsed card instead of an assistant wall of rules.
        if let Some(t) = msg(step, f::SYSTEM_MESSAGE).and_then(|m| text(m, 1)) {
            out.push(json!({
                "type": "user",
                "uuid": base,
                "timestamp": ts,
                "isMeta": true,
                "message": { "role": "user", "content": [{ "type": "text", "text": t }] },
            }));
            continue;
        }

        // Plain assistant-visible text.
        let said = msg(step, f::NOTIFY_USER)
            .and_then(|m| text(m, 2))
            .map(str::to_string)
            .or_else(|| msg(step, f::FINISH).and_then(|m| text(m, 2)).map(str::to_string))
            .or_else(|| {
                msg(step, f::TASK_BOUNDARY).and_then(|m| {
                    let s = join_nonempty(&[text(m, 1), text(m, 3)]);
                    (!s.is_empty()).then_some(s)
                })
            })
            .or_else(|| {
                msg(step, f::ERROR_MESSAGE)
                    .and_then(|m| msg(m, 3))
                    .and_then(error_details_text)
                    .map(|e| format!("Error: {e}"))
            });
        // Ephemeral messages (Step #103) are reminders agy injects for the
        // model; they are deliberately not shown.
        let said = said.or_else(|| {
            (status == STATUS_ERROR)
                .then(|| msg(step, f::STEP_ERROR).and_then(error_details_text))
                .flatten()
                .map(|e| format!("Error: {e}"))
        });
        if let Some(t) = said {
            out.push(assistant(base, &ts, vec![json!({ "type": "text", "text": t })]));
        }
    }
    out
}

fn tool_use_block(call: &[u8], id: &str, fallback_name: &str) -> Value {
    let name = text(call, f::CALL_NAME).unwrap_or(fallback_name);
    let input = text(call, f::CALL_ARGS)
        .map(|a| serde_json::from_str::<Value>(a).unwrap_or_else(|_| json!({ "raw": a })))
        .unwrap_or_else(|| json!({}));
    canonical_tool_use_block(id, name, input)
}

fn canonical_tool_use_block(id: &str, raw_name: &str, raw_input: Value) -> Value {
    let (name, input) = normalize_tool_use(raw_name, raw_input);
    json!({ "type": "tool_use", "id": id, "name": name, "input": input })
}

/// Extract the child conversation id from an `invoke_subagent` tool output:
/// either the JSON object agy emits on `GENERIC` steps (`{"conversationId": …}`)
/// or the `"subagent conversation <id>"` text from `INVOKE_SUBAGENT` steps.
fn extract_subagent_conversation_id(output: &str) -> Option<String> {
    if let Some(pos) = output.find("\"conversationId\"") {
        let start = output[..pos].rfind('{')?;
        let rest = &output[start..];
        let mut depth = 0usize;
        let mut in_str = false;
        let mut escaped = false;
        for (i, ch) in rest.char_indices() {
            if in_str {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_str = false;
                }
                continue;
            }
            match ch {
                '"' => in_str = true,
                '{' => depth += 1,
                '}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        if let Ok(v) = serde_json::from_str::<Value>(&rest[..=i]) {
                            if let Some(id) = v
                                .get("conversationId")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                return Some(id.to_string());
                            }
                        }
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    output
        .trim()
        .strip_prefix("subagent conversation ")
        .and_then(|s| s.split_whitespace().next())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Build the Claude-shaped `toolUseResult` sidecar that desktop `AgentBody`
/// reads to render status chips and the "open subagent →" navigation button.
fn subagent_tool_use_result(raw_input: &Value, output: &str, failed: bool) -> Value {
    let mut out = json!({
        "status": if failed { "error" } else { "completed" },
        "content": cap(output),
    });
    if let Some(id) = extract_subagent_conversation_id(output) {
        out["agentId"] = Value::String(id);
    }
    if let Some(obj) = raw_input.as_object() {
        let get_str = |keys: &[&str]| {
            keys.iter()
                .find_map(|k| obj.get(*k).and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        if let Some(ty) = get_str(&["TypeName", "subagent", "subagent_type"]) {
            out["agentType"] = Value::String(ty.to_string());
        }
        if let Some(prompt) = get_str(&["Prompt", "prompt"]) {
            out["prompt"] = Value::String(prompt.to_string());
        }
    }
    out
}

/// Normalize an agy tool call into Claude's `tool_use` naming and argument
/// conventions (same seam as `dsh_messages::canonical_tool_name` /
/// `rekeyed_tool_call`).
///
/// Downstream desktop, mobile, audit, and relay tables all key off Claude's
/// tool names (`Read`, `Edit`, `Write`, `Bash`, `Agent`, `mcp__<srv>__<tool>`)
/// and lowercase argument keys (`file_path`, `command`, `description`,
/// `old_string`, `new_string`). Without this translation every agy call falls
/// back to a generic wrench icon above raw PascalCase JSON, and lazy MCP calls
/// wrapped in `call_mcp_tool` fail to match `DecisionToolCard` / `FleetToolCard`.
fn normalize_tool_use(raw_name: &str, raw_input: Value) -> (String, Value) {
    let obj = raw_input.as_object();
    let get_str = |keys: &[&str]| -> Option<&str> {
        let map = obj?;
        keys.iter()
            .find_map(|k| map.get(*k).and_then(Value::as_str))
            .filter(|s| !s.is_empty())
    };
    let get_u64 = |keys: &[&str]| -> Option<u64> {
        let map = obj?;
        keys.iter().find_map(|k| {
            map.get(*k).and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
            })
        })
    };

    match raw_name {
        "run_command" => {
            let mut out = serde_json::Map::new();
            if let Some(cmd) = get_str(&["CommandLine", "command"]) {
                out.insert("command".into(), Value::String(cmd.to_string()));
            }
            if let Some(desc) = get_str(&["toolSummary", "description"]) {
                out.insert("description".into(), Value::String(desc.to_string()));
            }
            if let Some(cwd) = get_str(&["cwd", "Cwd"]) {
                out.insert("cwd".into(), Value::String(cwd.to_string()));
            }
            if let Some(map) = obj {
                for (k, v) in map {
                    if !matches!(
                        k.as_str(),
                        "CommandLine" | "command" | "toolSummary" | "description" | "cwd" | "Cwd"
                    ) && !v.is_null()
                    {
                        out.insert(k.clone(), v.clone());
                    }
                }
            }
            ("Bash".to_string(), Value::Object(out))
        }
        "read_file" | "view_file" => {
            let mut out = serde_json::Map::new();
            if let Some(path) = get_str(&["Path", "path", "file_path"]) {
                out.insert("file_path".into(), Value::String(path.to_string()));
            }
            let start = get_u64(&["StartLine", "start_line", "offset"]);
            let end = get_u64(&["EndLine", "end_line"]);
            if let Some(s) = start {
                out.insert("offset".into(), json!(s));
            }
            if let Some(e) = end {
                if let Some(s) = start.filter(|&s| e >= s) {
                    out.insert("limit".into(), json!(e - s + 1));
                } else {
                    out.insert("end_line".into(), json!(e));
                }
            }
            if let Some(bo) = get_u64(&["ByteOffset", "byte_offset"]) {
                out.insert("byte_offset".into(), json!(bo));
            }
            ("Read".to_string(), Value::Object(out))
        }
        "edit_file" | "file_change" => {
            let mut out = serde_json::Map::new();
            if let Some(path) = get_str(&["Path", "path", "file_path"]) {
                out.insert("file_path".into(), Value::String(path.to_string()));
            }
            if let Some(map) = obj {
                if let Some(v) = map.get("Target").or_else(|| map.get("old_string")) {
                    out.insert("old_string".into(), v.clone());
                }
                if let Some(v) = map.get("Replacement").or_else(|| map.get("new_string")) {
                    out.insert("new_string".into(), v.clone());
                }
                if let Some(v) = map.get("instruction").filter(|v| !v.is_null()) {
                    out.insert("instruction".into(), v.clone());
                }
            }
            ("Edit".to_string(), Value::Object(out))
        }
        "write_file" | "write_to_file" => {
            let mut out = serde_json::Map::new();
            if let Some(path) = get_str(&["Path", "path", "file_path"]) {
                out.insert("file_path".into(), Value::String(path.to_string()));
            }
            if let Some(map) = obj {
                if let Some(v) = map.get("Content").or_else(|| map.get("content")) {
                    out.insert("content".into(), v.clone());
                }
                if let Some(v) = map.get("Overwrite").or_else(|| map.get("overwrite")) {
                    out.insert("overwrite".into(), v.clone());
                }
                if let Some(v) = map.get("Append").or_else(|| map.get("append")) {
                    out.insert("append".into(), v.clone());
                }
            }
            ("Write".to_string(), Value::Object(out))
        }
        "call_mcp_tool" | "mcp_tool" => {
            let server = get_str(&["ServerName", "server"]);
            let tool = get_str(&["ToolName", "tool"]);
            match (server, tool) {
                (Some(srv), Some(t)) => {
                    let wire_name = if t.starts_with("mcp__") {
                        t.to_string()
                    } else {
                        format!("mcp__{srv}__{t}")
                    };
                    let args_val = obj
                        .and_then(|m| m.get("Arguments").or_else(|| m.get("arguments")))
                        .cloned();
                    let unwrapped = match args_val {
                        Some(Value::Object(m)) => Value::Object(m),
                        Some(Value::String(s)) => serde_json::from_str::<Value>(&s)
                            .ok()
                            .filter(Value::is_object)
                            .unwrap_or_else(|| json!({ "raw": s })),
                        Some(Value::Null) | None => json!({}),
                        Some(other) => json!({ "value": other }),
                    };
                    (wire_name, unwrapped)
                }
                _ => (raw_name.to_string(), raw_input),
            }
        }
        "manage_task" => {
            let mut out = serde_json::Map::new();
            if let Some(act) = get_str(&["Action", "action"]) {
                out.insert("action".into(), Value::String(act.to_string()));
            }
            if let Some(tid) = get_str(&["TaskId", "task_id"]) {
                out.insert("task_id".into(), Value::String(tid.to_string()));
            }
            if let Some(inp) = get_str(&["Input", "input"]) {
                out.insert("input".into(), Value::String(inp.to_string()));
            }
            (raw_name.to_string(), Value::Object(out))
        }
        "search_web" => ("WebSearch".to_string(), raw_input),
        "read_url_content" => ("WebFetch".to_string(), raw_input),
        "grep_search" => {
            let mut out = serde_json::Map::new();
            if let Some(q) = get_str(&["query", "pattern"]) {
                out.insert("pattern".into(), Value::String(q.to_string()));
            }
            if let Some(p) = get_str(&["path", "Path"]) {
                out.insert("path".into(), Value::String(p.to_string()));
            }
            ("Grep".to_string(), Value::Object(out))
        }
        "find" => {
            let mut out = serde_json::Map::new();
            if let Some(pat) = get_str(&["pattern", "Pattern"]) {
                out.insert("pattern".into(), Value::String(pat.to_string()));
            }
            if let Some(dir) = get_str(&["directory", "path", "Path"]) {
                out.insert("path".into(), Value::String(dir.to_string()));
            }
            ("Glob".to_string(), Value::Object(out))
        }
        "invoke_subagent" => {
            let mut out = serde_json::Map::new();
            if let Some(role) = get_str(&["Role", "description"]) {
                out.insert("description".into(), Value::String(role.to_string()));
            }
            if let Some(prompt) = get_str(&["Prompt", "prompt"]) {
                out.insert("prompt".into(), Value::String(prompt.to_string()));
            }
            if let Some(ty) = get_str(&["TypeName", "subagent", "subagent_type"]) {
                out.insert("subagent_type".into(), Value::String(ty.to_string()));
            }
            if let Some(model) = get_str(&["Model", "model"]) {
                out.insert("model".into(), Value::String(model.to_string()));
            }
            if let Some(ws) = get_str(&["Workspace", "workspace"]) {
                out.insert("workspace".into(), Value::String(ws.to_string()));
            }
            ("Agent".to_string(), Value::Object(out))
        }
        "ask_question" => {
            let Some(questions) = obj.and_then(|m| m.get("questions")).and_then(Value::as_array)
            else {
                return ("AskUserQuestion".to_string(), raw_input);
            };
            let mapped: Vec<Value> = questions
                .iter()
                .map(|q| {
                    let Some(qm) = q.as_object() else {
                        return q.clone();
                    };
                    let mut nq = serde_json::Map::new();
                    if let Some(v) = qm.get("question") {
                        nq.insert("question".into(), v.clone());
                    }
                    if let Some(v) = qm.get("header") {
                        nq.insert("header".into(), v.clone());
                    }
                    if let Some(v) = qm.get("multiSelect").or_else(|| qm.get("is_multi_select")) {
                        nq.insert("multiSelect".into(), v.clone());
                    }
                    if let Some(opts) = qm.get("options").and_then(Value::as_array) {
                        let mapped_opts: Vec<Value> = opts
                            .iter()
                            .map(|o| match o.as_str() {
                                Some(s) => json!({ "label": s, "description": "" }),
                                None => o.clone(),
                            })
                            .collect();
                        nq.insert("options".into(), Value::Array(mapped_opts));
                    }
                    Value::Object(nq)
                })
                .collect();
            ("AskUserQuestion".to_string(), json!({ "questions": mapped }))
        }
        "run_workflow" => {
            let mut out = serde_json::Map::new();
            if let Some(desc) = get_str(&["Description", "description"]) {
                out.insert("description".into(), Value::String(desc.to_string()));
            }
            if let Some(script) = get_str(&["Script", "script"]) {
                out.insert("script".into(), Value::String(script.to_string()));
            }
            if let Some(sp) = get_str(&["ScriptPath", "script_path"]) {
                out.insert("script_path".into(), Value::String(sp.to_string()));
            }
            if let Some(cwd) = get_str(&["Cwd", "cwd"]) {
                out.insert("cwd".into(), Value::String(cwd.to_string()));
            }
            if let Some(args) = obj.and_then(|m| m.get("Args").or_else(|| m.get("args"))) {
                out.insert("args".into(), args.clone());
            }
            ("workflow".to_string(), Value::Object(out))
        }
        "schedule" => {
            let mut out = serde_json::Map::new();
            if let Some(prompt) = get_str(&["Prompt", "prompt"]) {
                out.insert("prompt".into(), Value::String(prompt.to_string()));
            }
            if let Some(cron) = get_str(&["CronExpression", "cron_expression"]) {
                out.insert("cron_expression".into(), Value::String(cron.to_string()));
            }
            if let Some(dur) = get_u64(&["DurationSeconds", "duration_seconds"]) {
                out.insert("duration_seconds".into(), json!(dur));
            }
            if let Some(map) = obj {
                for (k, v) in map {
                    if !matches!(
                        k.as_str(),
                        "Prompt"
                            | "prompt"
                            | "CronExpression"
                            | "cron_expression"
                            | "DurationSeconds"
                            | "duration_seconds"
                    ) && !v.is_null()
                    {
                        out.insert(k.clone(), v.clone());
                    }
                }
            }
            ("schedule_create".to_string(), Value::Object(out))
        }
        "read_resource" => {
            let mut out = serde_json::Map::new();
            if let Some(srv) = get_str(&["ServerName", "server"]) {
                out.insert("server".into(), Value::String(srv.to_string()));
            }
            if let Some(uri) = get_str(&["Uri", "uri", "url"]) {
                out.insert("url".into(), Value::String(uri.to_string()));
            }
            (raw_name.to_string(), Value::Object(out))
        }
        other => (other.to_string(), raw_input),
    }
}

// ── gen_metadata (usage) ─────────────────────────────────────────────────────

/// One model generation's usage.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Generation {
    /// Dedup key: the response id, else `<conv>#<idx>`.
    pub key: String,
    pub timestamp_ms: u64,
    pub model: Option<String>,
    /// Uncached input (`ModelUsageStats.input_tokens`).
    pub input_tokens: u64,
    /// Total output, thinking included (`output_tokens`).
    pub output_tokens: u64,
    pub thinking_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_read_tokens: u64,
}

/// Generations read from one database.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Generations {
    pub rows: Vec<Generation>,
    /// Rows dropped by the `#3 == #9 + #10` self-check (layout drift).
    pub drifted: usize,
}

impl Generations {
    pub fn totals(&self) -> (u64, u64) {
        self.rows.iter().fold((0, 0), |(i, o), g| {
            (
                i.saturating_add(g.input_tokens)
                    .saturating_add(g.cache_read_tokens)
                    .saturating_add(g.cache_write_tokens),
                o.saturating_add(g.output_tokens),
            )
        })
    }

    /// The model of the most recent generation.
    pub fn last_model(&self) -> Option<&str> {
        self.rows
            .iter()
            .max_by_key(|g| g.timestamp_ms)
            .and_then(|g| g.model.as_deref())
    }
}

enum ParseGen {
    Row(Generation),
    Empty,
    Drift,
}

/// `fallback_ms` dates a row that carries no time of its own and matches no
/// step (agent-walker's chain: row → step → conversation start → file mtime;
/// the caller passes the file mtime).
pub fn read_generations(
    conn: &rusqlite::Connection,
    conv: &str,
    fallback_ms: u64,
) -> Result<Generations, String> {
    let mut out = Generations::default();
    if !has_table(conn, "gen_metadata") {
        return Ok(out);
    }
    let blobs: Vec<(i64, Vec<u8>)> = {
        let mut stmt = conn
            .prepare("SELECT idx, data FROM gen_metadata ORDER BY idx")
            .map_err(|e| format!("query gen_metadata: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<Vec<u8>>>(1)?.unwrap_or_default()))
            })
            .map_err(|e| format!("read gen_metadata: {e}"))?;
        rows.filter_map(Result::ok).collect()
    };
    let fallback = conversation_start_ms(conn).unwrap_or(fallback_ms);
    let step_times = step_times_by_response(conn);
    let selected = selected_models(&blobs);
    let mut seen: HashSet<String> = HashSet::new();
    for (idx, blob) in &blobs {
        match parse_gen(blob, *idx, conv, fallback, &step_times, &selected) {
            ParseGen::Row(g) => {
                if seen.insert(g.key.clone()) {
                    out.rows.push(g);
                }
            }
            ParseGen::Empty => {}
            ParseGen::Drift => out.drifted += 1,
        }
    }
    Ok(out)
}

fn parse_gen(
    blob: &[u8],
    idx: i64,
    conv: &str,
    fallback_ms: u64,
    step_times: &HashMap<String, u64>,
    selected: &[String],
) -> ParseGen {
    let Some(chat) = msg(blob, f::GEN_CHAT_MODEL) else {
        return ParseGen::Empty;
    };
    let Some(usage) = msg(chat, f::CHAT_USAGE) else {
        return ParseGen::Empty;
    };
    let v = |field| varint(usage, field).unwrap_or(0).min(i64::MAX as u64);
    let input = v(f::USAGE_INPUT);
    let cache_write = v(f::USAGE_CACHE_WRITE);
    let cache_read = v(f::USAGE_CACHE_READ);
    let thinking = v(f::USAGE_THINKING);
    let response = v(f::USAGE_RESPONSE);
    let output = match varint(usage, f::USAGE_OUTPUT) {
        Some(total) if total.min(i64::MAX as u64) == thinking.saturating_add(response) => {
            thinking.saturating_add(response)
        }
        Some(_) => return ParseGen::Drift,
        None => return ParseGen::Empty,
    };
    if input == 0 && output == 0 && cache_read == 0 && cache_write == 0 {
        return ParseGen::Empty;
    }
    let response_id = text(usage, f::USAGE_RESPONSE_ID);
    let key = response_id
        .map(str::to_string)
        .unwrap_or_else(|| format!("{conv}#{idx}"));
    let timestamp_ms = msg(chat, f::CHAT_START)
        .and_then(|s| msg(s, f::CHAT_START_CREATED_AT))
        .and_then(timestamp_ms)
        .or_else(|| response_id.and_then(|id| step_times.get(id).copied()))
        .unwrap_or(fallback_ms);
    let model = text(chat, f::CHAT_DISPLAY_NAME)
        .map(str::to_string)
        .or_else(|| {
            text(chat, f::CHAT_RESPONSE_MODEL).map(|s| served_model_label(s, selected).to_string())
        });
    ParseGen::Row(Generation {
        key,
        timestamp_ms,
        model,
        input_tokens: input,
        output_tokens: output,
        thinking_tokens: thinking,
        cache_write_tokens: cache_write,
        cache_read_tokens: cache_read,
    })
}

/// The selected model minus its last segment (the mode: `-high`, …), taken
/// only when the served id is that base or the base plus one segment.
/// Ported from agent-walker.
fn served_model_label<'a>(served: &'a str, selected: &[String]) -> &'a str {
    let selection_base = |base: &str| selected.iter().any(|id| parent_id(id) == Some(base));
    if selection_base(served) {
        return served;
    }
    match parent_id(served) {
        Some(base) if selection_base(base) => base,
        _ => served,
    }
}

fn parent_id(id: &str) -> Option<&str> {
    id.rsplit_once('-').map(|(head, _)| head)
}

fn selected_models(blobs: &[(i64, Vec<u8>)]) -> Vec<String> {
    let mut models: Vec<String> = blobs
        .iter()
        .filter_map(|(_, b)| msg(b, f::GEN_PLANNER_CONFIG))
        .filter_map(|c| text(c, f::PLANNER_MODEL_NAME))
        .map(str::to_string)
        .collect();
    models.sort_unstable();
    models.dedup();
    models
}

/// Keyed by response id: some conversations hold more planner steps than gen
/// rows, so the n-th step is not the n-th row.
fn step_times_by_response(conn: &rusqlite::Connection) -> HashMap<String, u64> {
    let mut times = HashMap::new();
    if !has_table(conn, "steps") {
        return times;
    }
    let Ok(mut stmt) = conn.prepare("SELECT metadata FROM steps ORDER BY idx") else {
        return times;
    };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, Option<Vec<u8>>>(0)) else {
        return times;
    };
    for meta in rows.flatten().flatten() {
        let Some(id) = msg(&meta, f::META_MODEL_USAGE).and_then(|u| text(u, f::USAGE_RESPONSE_ID))
        else {
            continue;
        };
        let Some(ms) = msg(&meta, f::META_CREATED_AT).and_then(timestamp_ms) else {
            continue;
        };
        times.entry(id.to_string()).or_insert(ms);
    }
    times
}

fn conversation_start_ms(conn: &rusqlite::Connection) -> Option<u64> {
    if !has_table(conn, "trajectory_metadata_blob") {
        return None;
    }
    let blob: Vec<u8> = conn
        .query_row("SELECT data FROM trajectory_metadata_blob LIMIT 1", [], |r| r.get(0))
        .ok()?;
    msg(&blob, f::TRAJ_CREATED_AT).and_then(timestamp_ms)
}

// ── one-shot conversation read ───────────────────────────────────────────────

/// If the very last step in `steps` is a settled terminal assistant turn
/// (`PLANNER_RESPONSE` with no pending tool calls, or `FINISH`), return its
/// timestamp in ms (falling back to `fallback_ms` when > 0). Returns `None`
/// while any step at the tail is still in flight, errored/canceled, a tool
/// call/result, or a user/system message.
pub fn tail_turn_ended_ms(steps: &[StepRow], fallback_ms: u64) -> Option<u64> {
    let last = steps.last()?;
    let step = last.payload.as_slice();
    let status = varint(step, f::STEP_STATUS).unwrap_or(last.status);
    if IN_FLIGHT_STATUSES.contains(&status) || status == STATUS_ERROR || status == STATUS_CANCELED {
        return None;
    }
    let is_terminal = msg(step, f::FINISH).is_some()
        || msg(step, f::PLANNER_RESPONSE).is_some_and(|m| msgs(m, 7).is_empty());
    if !is_terminal {
        return None;
    }
    let meta = msg(step, f::STEP_METADATA).unwrap_or(last.metadata.as_slice());
    msg(meta, f::META_CREATED_AT)
        .and_then(timestamp_ms)
        .or_else(|| (fallback_ms > 0).then_some(fallback_ms))
}

/// Everything Fleet reads from one conversation database.
#[derive(Clone, Debug, Default)]
pub struct Conversation {
    pub messages: Vec<Value>,
    pub steps_seen: usize,
    pub steps_skipped: usize,
    pub generations: Generations,
    /// Epoch ms when the last step settled as a terminal assistant turn (no
    /// pending tool calls), or `None` if the conversation is still mid-turn.
    pub tail_turn_ended_ms: Option<u64>,
}

pub fn read_conversation(db: &Path, conv: &str) -> Result<Conversation, String> {
    let Some(conn) = open_db(db)? else {
        return Ok(Conversation::default());
    };
    let steps = read_steps(&conn)?;
    let fallback = newest_mtime_ms(db).unwrap_or(0);
    let generations = read_generations(&conn, conv, fallback)?;
    let tail_turn_ended_ms = tail_turn_ended_ms(&steps.rows, fallback);
    Ok(Conversation {
        messages: decode_steps(conv, &steps.rows),
        steps_seen: steps.rows.len(),
        steps_skipped: steps.skipped,
        generations,
        tail_turn_ended_ms,
    })
}

/// Newest mtime across the database and its WAL sidecars, ms.
pub fn newest_mtime_ms(db: &Path) -> Option<u64> {
    ["", "-wal", "-shm"]
        .iter()
        .filter_map(|suffix| {
            let mut name = db.as_os_str().to_owned();
            name.push(suffix);
            let t = std::fs::metadata(Path::new(&name)).ok()?.modified().ok()?;
            Some(t.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64)
        })
        .max()
}

#[cfg(test)]
pub(crate) mod fixture {
    //! Protobuf encoders for tests. Fixtures are built from the field numbers
    //! in the embedded descriptor — they are not captured agy data.

    pub fn enc(mut v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                return out;
            }
        }
    }
    pub fn vf(field: u64, value: u64) -> Vec<u8> {
        let mut out = enc(field << 3);
        out.extend(enc(value));
        out
    }
    pub fn lf(field: u64, payload: &[u8]) -> Vec<u8> {
        let mut out = enc((field << 3) | 2);
        out.extend(enc(payload.len() as u64));
        out.extend_from_slice(payload);
        out
    }
    pub fn sf(field: u64, s: &str) -> Vec<u8> {
        lf(field, s.as_bytes())
    }
    pub fn ts(field: u64, ms: u64) -> Vec<u8> {
        let mut t = vf(1, ms / 1000);
        t.extend(vf(2, (ms % 1000) * 1_000_000));
        lf(field, &t)
    }
    pub fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
        parts.concat()
    }

    /// A `steps` / `gen_metadata` database with agy 1.5.12's schema.
    pub fn conversation_db(
        path: &std::path::Path,
        steps: &[(i64, u64, Vec<u8>)],
        gens: &[Vec<u8>],
    ) {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE `steps` (`idx` integer,`step_type` integer NOT NULL DEFAULT 0,`status` integer NOT NULL DEFAULT 0,`has_subtrajectory` numeric NOT NULL DEFAULT false,`metadata` blob,`error_details` blob,`permissions` blob,`task_details` blob,`render_info` blob,`step_payload` blob,`step_format` integer NOT NULL DEFAULT 0,PRIMARY KEY (`idx`));
             CREATE TABLE `gen_metadata` (`idx` integer,`data` blob,`size` integer NOT NULL DEFAULT 0,PRIMARY KEY (`idx`));
             CREATE TABLE `trajectory_metadata_blob` (`id` text DEFAULT \"main\",`data` blob,PRIMARY KEY (`id`));",
        )
        .unwrap();
        for (idx, status, payload) in steps {
            conn.execute(
                "INSERT INTO steps (idx, status, step_payload) VALUES (?1, ?2, ?3)",
                rusqlite::params![idx, *status as i64, payload],
            )
            .unwrap();
        }
        for (i, g) in gens.iter().enumerate() {
            conn.execute(
                "INSERT INTO gen_metadata (idx, data, size) VALUES (?1, ?2, ?3)",
                rusqlite::params![i as i64, g, g.len() as i64],
            )
            .unwrap();
        }
    }

    /// A `gemini_coder.Step`.
    pub fn step(status: u64, created_ms: u64, body_field: u64, body: &[u8], extra_meta: &[u8]) -> Vec<u8> {
        let mut meta = ts(1, created_ms);
        meta.extend_from_slice(extra_meta);
        cat(&[vf(4, status), lf(5, &meta), lf(body_field, body)])
    }

    /// A `ChatToolCall`.
    pub fn tool_call(id: &str, name: &str, args: &str) -> Vec<u8> {
        cat(&[sf(1, id), sf(2, name), sf(3, args)])
    }

    /// A gen_metadata row.
    pub fn generation(
        model_display: Option<&str>,
        served: Option<&str>,
        input: u64,
        thinking: u64,
        response: u64,
        total_out: u64,
        cache_read: u64,
        response_id: &str,
        created_ms: Option<u64>,
    ) -> Vec<u8> {
        let usage = cat(&[
            vf(1, 1017), // Model enum — must NOT count as tokens
            vf(2, input),
            vf(3, total_out),
            vf(5, cache_read),
            vf(9, thinking),
            vf(10, response),
            sf(11, response_id),
        ]);
        let mut chat = lf(4, &usage);
        if let Some(ms) = created_ms {
            chat.extend(lf(9, &ts(4, ms)));
        }
        if let Some(m) = served {
            chat.extend(sf(19, m));
        }
        if let Some(m) = model_display {
            chat.extend(sf(21, m));
        }
        lf(1, &chat)
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::*;
    use super::*;

    const DONE: u64 = 3;

    #[test]
    fn system_messages_fold_as_meta_records() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("c2.db");
        let user = step(DONE, 1_795_000_000_000, 19, &sf(1, "which model?"), &[]);
        let injected = step(
            DONE,
            1_795_000_000_500,
            f::SYSTEM_MESSAGE,
            &sf(1, "The following system message was injected by a SessionStart hook:\n# Rules"),
            &[],
        );
        let reply = step(DONE, 1_795_000_001_000, 20, &sf(1, "Gemini."), &[]);
        conversation_db(&db, &[(0, DONE, user), (1, DONE, injected), (2, DONE, reply)], &[]);
        let m = read_conversation(&db, "c2").unwrap().messages;
        assert_eq!(m.len(), 3, "{m:#?}");
        assert!(m[0].get("isMeta").is_none(), "the real prompt stays a bubble");
        assert_eq!(m[1]["type"], "user");
        assert_eq!(m[1]["isMeta"], true, "harness text must fold: {:#}", m[1]);
        assert!(m[1]["message"]["content"][0]["text"].as_str().unwrap().contains("SessionStart"));
        assert_eq!(m[2]["type"], "assistant");
    }

    #[test]
    fn decodes_a_turn_with_thinking_tool_call_and_result() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("c1.db");
        let user = step(DONE, 1_795_000_000_000, 19, &sf(1, "list files"), &[]);
        let planner = step(
            DONE,
            1_795_000_001_000,
            20,
            &cat(&[
                sf(3, "I should run ls"),
                sf(1, "Listing."),
                lf(7, &tool_call("call-1", "run_command", r#"{"CommandLine":"ls"}"#)),
            ]),
            &[],
        );
        let run = step(
            DONE,
            1_795_000_002_000,
            28,
            &cat(&[sf(23, "ls"), lf(21, &sf(1, "a.txt\nb.txt")), vf(6, 0)]),
            &lf(4, &tool_call("call-1", "run_command", "{}")),
        );
        let reply = step(DONE, 1_795_000_003_000, 20, &sf(1, "Two files."), &[]);
        conversation_db(
            &db,
            &[(0, DONE, user), (1, DONE, planner), (2, DONE, run), (3, DONE, reply)],
            &[],
        );
        let conv = read_conversation(&db, "c1").unwrap();
        let m = &conv.messages;
        assert_eq!(m.len(), 4, "{m:#?}");
        assert_eq!(m[0]["type"], "user");
        assert_eq!(m[0]["message"]["content"], "list files");
        assert_eq!(m[0]["uuid"], "agy:c1:step:0");
        assert!(m[0]["timestamp"].as_str().unwrap().starts_with("2026-"));
        let blocks = m[1]["message"]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[1]["text"], "Listing.");
        assert_eq!(blocks[2]["type"], "tool_use");
        assert_eq!(blocks[2]["id"], "call-1");
        assert_eq!(blocks[2]["name"], "Bash");
        assert_eq!(blocks[2]["input"]["command"], "ls");
        let result = &m[2]["message"]["content"][0];
        assert_eq!(result["type"], "tool_result");
        assert_eq!(result["tool_use_id"], "call-1");
        assert!(result["content"].as_str().unwrap().contains("b.txt"));
        assert!(result["content"].as_str().unwrap().contains("[exit code 0]"));
        assert_eq!(result["is_error"], false);
        assert_eq!(m[3]["message"]["content"][0]["text"], "Two files.");
    }

    /// agy 1.5.12 runs most tools (run_command, read_file, …) as a generic
    /// step (#140); this mirrors the layout of a captured run_command step.
    #[test]
    fn generic_tool_steps_carry_their_arguments_and_output() {
        let kv = |k: &str, v: &str| lf(1, &cat(&[sf(1, k), sf(2, v)]));
        let body = cat(&[
            kv("CommandLine", "ls -la"),
            kv("WaitMsBeforeAsync", "5000"),
            lf(
                2,
                &cat(&[
                    sf(1, "Command exited with code 0.\n\nCommand output:\na.txt\n"),
                    lf(3, &cat(&[sf(5, "Ran"), sf(6, "terminal")])),
                ]),
            ),
        ]);
        let planner = step(
            DONE,
            1_795_000_001_000,
            20,
            &lf(7, &tool_call("call_1", "run_command", r#"{"CommandLine":"ls -la"}"#)),
            &[],
        );
        let run = step(DONE, 1_795_000_002_000, 140, &body, &lf(4, &tool_call("call_1", "run_command", "{}")));
        let msgs = decode_steps(
            "c",
            &[
                StepRow { idx: 1, status: DONE, payload: planner, ..Default::default() },
                StepRow { idx: 2, status: DONE, payload: run.clone(), ..Default::default() },
            ],
        );
        assert_eq!(msgs.len(), 2, "{msgs:#?}");
        let r = &msgs[1]["message"]["content"][0];
        assert_eq!(r["tool_use_id"], "call_1");
        assert!(r["content"].as_str().unwrap().contains("a.txt"), "{r}");

        // Without the announcing planner step, the synthetic tool_use carries
        // the step's own normalized name.
        let alone = decode_steps("c", &[StepRow { idx: 2, status: DONE, payload: run, ..Default::default() }]);
        assert_eq!(alone[0]["message"]["content"][0]["name"], "Bash");
    }

    #[test]
    fn a_tool_step_without_an_announcing_planner_gets_a_synthetic_tool_use() {
        let run = step(
            7, // ERROR
            1_795_000_000_000,
            28,
            &cat(&[sf(23, "false"), vf(6, 1)]),
            &[],
        );
        let mut with_err = run.clone();
        with_err.extend(lf(31, &sf(1, "command failed")));
        let msgs = decode_steps("c", &[StepRow { idx: 5, status: 7, payload: with_err, ..Default::default() }]);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["message"]["content"][0]["type"], "tool_use");
        assert_eq!(msgs[0]["message"]["content"][0]["name"], "Bash");
        assert_eq!(msgs[0]["message"]["content"][0]["input"]["command"], "false");
        let r = &msgs[1]["message"]["content"][0];
        assert_eq!(r["tool_use_id"], "agy:c:step:5:call");
        assert_eq!(r["is_error"], true);
        assert!(r["content"].as_str().unwrap().contains("command failed"));
    }

    #[test]
    fn decoding_stops_at_the_first_step_still_being_generated() {
        let user = step(DONE, 1, 19, &sf(1, "hi"), &[]);
        let generating = step(8, 2, 20, &sf(1, "Hel"), &[]);
        let later_user = step(DONE, 3, 19, &sf(1, "again"), &[]);
        let rows: Vec<StepRow> = [user, generating, later_user]
            .into_iter()
            .enumerate()
            .map(|(i, p)| StepRow { idx: i as i64, payload: p, ..Default::default() })
            .collect();
        let msgs = decode_steps("c", &rows);
        assert_eq!(msgs.len(), 1, "the half-written reply and everything after wait");
        assert_eq!(msgs[0]["message"]["content"], "hi");
    }

    #[test]
    fn abandoned_pending_step_after_stream_interrupt_does_not_truncate_later_steps() {
        // Mirrors real agy stream-interruption recovery: interrupted tool calls
        // remain in PENDING (1) while agy injects a system message and finishes
        // later steps up to a DONE planner response.
        let user = step(DONE, 1_796_000_000_000, 19, &sf(1, "do task"), &[]);
        let abandoned_tool = step(1, 1_796_000_010_000, 23, &sf(1, "a.rs"), &[]);
        let sys_recover = step(
            DONE,
            1_796_000_020_000,
            114,
            &sf(1, "The stream was interrupted. Please continue."),
            &[],
        );
        let final_reply = step(DONE, 1_796_000_050_000, 20, &sf(1, "all done"), &[]);
        let rows: Vec<StepRow> = [user, abandoned_tool, sys_recover, final_reply]
            .into_iter()
            .enumerate()
            .map(|(i, p)| StepRow { idx: i as i64, payload: p, ..Default::default() })
            .collect();
        let msgs = decode_steps("c", &rows);
        assert_eq!(msgs.len(), 3, "abandoned PENDING step is skipped without dropping later steps");
        assert_eq!(msgs[0]["message"]["content"], "do task");
        assert_eq!(msgs[1]["isMeta"], true);
        assert_eq!(msgs[2]["message"]["content"][0]["text"], "all done");
        assert_eq!(tail_turn_ended_ms(&rows, 0), Some(1_796_000_050_000));
    }

    #[test]
    fn tail_turn_ended_ms_distinguishes_terminal_reply_from_tool_calls_and_in_flight() {
        let reply = StepRow {
            idx: 0,
            payload: step(DONE, 1_796_000_100_000, 20, &sf(1, "done"), &[]),
            ..Default::default()
        };
        assert_eq!(tail_turn_ended_ms(&[reply], 0), Some(1_796_000_100_000));

        // Planner response announcing a tool call is mid-turn, not finished.
        let call = cat(&[sf(1, "call_1"), sf(2, "run_command"), sf(3, "{}")]);
        let planner_with_tool = StepRow {
            idx: 1,
            payload: step(DONE, 1_796_000_100_000, 20, &cat(&[sf(1, "running"), lf(7, &call)]), &[]),
            ..Default::default()
        };
        assert_eq!(tail_turn_ended_ms(&[planner_with_tool], 0), None);

        // Generating planner response is still in flight.
        let generating = StepRow {
            idx: 2,
            payload: step(8, 1_796_000_100_000, 20, &sf(1, "half"), &[]),
            ..Default::default()
        };
        assert_eq!(tail_turn_ended_ms(&[generating], 0), None);

        // Running tool step is in flight.
        let running_tool = StepRow {
            idx: 3,
            payload: step(2, 1_796_000_100_000, 28, &sf(1, "cargo test"), &[]),
            ..Default::default()
        };
        assert_eq!(tail_turn_ended_ms(&[running_tool], 0), None);

        // Explicit FINISH step ends the turn.
        let finish = StepRow {
            idx: 4,
            payload: step(DONE, 1_796_000_200_000, 12, &sf(2, "finished"), &[]),
            ..Default::default()
        };
        assert_eq!(tail_turn_ended_ms(&[finish], 0), Some(1_796_000_200_000));
    }

    #[test]
    fn in_flight_tool_step_emits_tool_use_without_freezing_tool_result() {
        let running = StepRow {
            idx: 7,
            payload: step(2, 1_796_000_300_000, 28, &sf(1, "cargo test"), &[]),
            ..Default::default()
        };
        let live_msgs = decode_steps("c", &[running]);
        assert_eq!(live_msgs.len(), 1, "running tool emits only synthetic tool_use");
        assert_eq!(live_msgs[0]["uuid"], "agy:c:step:7:call");
        assert_eq!(live_msgs[0]["message"]["content"][0]["type"], "tool_use");
        assert_eq!(live_msgs[0]["message"]["content"][0]["name"], "Bash");

        // Once the same step finishes, the tool_use uuid stays identical and
        // the tool_result arrives under its own uuid.
        let done = StepRow {
            idx: 7,
            payload: step(DONE, 1_796_000_300_000, 28, &cat(&[sf(1, "cargo test"), sf(7, "ok")]), &[]),
            ..Default::default()
        };
        let done_msgs = decode_steps("c", &[done]);
        assert_eq!(done_msgs.len(), 2);
        assert_eq!(done_msgs[0]["uuid"], "agy:c:step:7:call");
        assert_eq!(done_msgs[1]["uuid"], "agy:c:step:7");
        assert_eq!(done_msgs[1]["message"]["content"][0]["type"], "tool_result");
    }

    #[test]
    fn user_input_falls_back_to_items() {
        let body = cat(&[lf(3, &sf(1, "from ")), lf(3, &sf(1, "items")), sf(19, "client-msg")]);
        let msgs = decode_steps(
            "c",
            &[StepRow { idx: 0, payload: step(DONE, 1, 19, &body, &[]), ..Default::default() }],
        );
        assert_eq!(msgs[0]["message"]["content"], "from items");
    }

    #[test]
    fn unsupported_storage_shapes_are_skipped_and_counted() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("c.db");
        conversation_db(&db, &[(0, DONE, step(DONE, 1, 19, &sf(1, "ok"), &[]))], &[]);
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO steps (idx, status, step_format, step_payload) VALUES (1, 3, 2, x'00')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO steps (idx, status, has_subtrajectory, step_payload) VALUES (2, 3, 1, x'00')",
            [],
        )
        .unwrap();
        drop(conn);
        let conv = read_conversation(&db, "c").unwrap();
        assert_eq!(conv.steps_seen, 1);
        assert_eq!(conv.steps_skipped, 2);
    }

    #[test]
    fn empty_and_missing_databases_are_never_opened() {
        let tmp = tempfile::tempdir().unwrap();
        let empty = tmp.path().join("e.db");
        std::fs::write(&empty, b"").unwrap();
        assert!(open_db(&empty).unwrap().is_none());
        assert_eq!(std::fs::metadata(&empty).unwrap().len(), 0);
        assert!(open_db(&tmp.path().join("missing.db")).unwrap().is_none());
        let conv = read_conversation(&empty, "e").unwrap();
        assert!(conv.messages.is_empty());
    }

    #[test]
    fn usage_follows_the_embedded_descriptor() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("u.db");
        let gens = vec![
            generation(Some("Gemini 4 Neon (High)"), None, 1000, 30, 70, 100, 500, "resp-1", Some(1_795_000_000_000)),
            // Retried generation: same response id → counted once.
            generation(Some("Gemini 4 Neon (High)"), None, 1000, 30, 70, 100, 500, "resp-1", Some(1_795_000_000_000)),
            // Drifted layout: #3 != #9 + #10.
            generation(None, Some("gemini-4-neon"), 10, 1, 1, 5, 0, "resp-2", None),
            // No time of its own → file mtime fallback.
            generation(None, Some("gemini-4-carbon-x"), 200, 0, 20, 20, 0, "resp-3", None),
        ];
        conversation_db(&db, &[], &gens);
        let conv = read_conversation(&db, "u").unwrap();
        let g = &conv.generations;
        assert_eq!(g.rows.len(), 2);
        assert_eq!(g.drifted, 1);
        let first = &g.rows[0];
        assert_eq!(first.input_tokens, 1000, "#1 is the Model enum, not tokens");
        assert_eq!(first.output_tokens, 100);
        assert_eq!(first.thinking_tokens, 30, "#9 is thinking per the descriptor");
        assert_eq!(first.cache_read_tokens, 500);
        assert_eq!(first.timestamp_ms, 1_795_000_000_000);
        assert_eq!(first.model.as_deref(), Some("Gemini 4 Neon (High)"));
        assert!(g.rows[1].timestamp_ms > 1_700_000_000_000, "falls back to the file mtime");
        assert_eq!(g.totals(), (1000 + 500 + 200, 120));
    }

    #[test]
    fn served_model_label_drops_routing_tags_against_the_selection() {
        let sel = vec!["gemini-3.8-flash-high".to_string()];
        assert_eq!(served_model_label("gemini-3.8-flash-n", &sel), "gemini-3.8-flash");
        assert_eq!(served_model_label("gemini-3.8-flash", &sel), "gemini-3.8-flash");
        assert_eq!(served_model_label("claude-x-y", &sel), "claude-x-y");
    }

    #[test]
    fn negative_int32_exit_codes_decode() {
        // int32 -1 is a 10-byte varint on the wire.
        let body = cat(&[sf(23, "x"), vf(6, u64::MAX)]);
        let msgs = decode_steps("c", &[StepRow { idx: 0, payload: step(DONE, 1, 28, &body, &[]), ..Default::default() }]);
        assert!(msgs[1]["message"]["content"][0]["content"]
            .as_str()
            .unwrap()
            .contains("[exit code -1]"));
    }

    #[test]
    fn user_input_decodes_media_and_image_data_blocks() {
        let png_bytes: &[u8] = &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
        let expected_b64 = base64::engine::general_purpose::STANDARD.encode(png_bytes);

        let img_data = cat(&[
            sf(f::IMAGE_BASE64, &format!("data:image/jpeg;base64,{expected_b64}")),
            sf(f::IMAGE_MIME, "image/jpeg"),
        ]);
        let media_png = cat(&[sf(f::MEDIA_MIME, "image/png"), lf(f::MEDIA_INLINE_DATA, png_bytes)]);
        let media_pdf = cat(&[sf(f::MEDIA_MIME, "application/pdf"), lf(f::MEDIA_INLINE_DATA, b"%PDF")]);

        // Text + ImageData + image Media + non-image Media (ignored).
        let with_text = cat(&[
            sf(1, "look at this"),
            lf(f::USER_IMAGES, &img_data),
            lf(f::USER_MEDIA, &media_png),
            lf(f::USER_MEDIA, &media_pdf),
        ]);
        // Image-only user input (no text).
        let image_only = cat(&[lf(f::USER_MEDIA, &media_png)]);

        let rows = vec![
            StepRow { idx: 0, payload: step(DONE, 1, f::USER_INPUT, &with_text, &[]), ..Default::default() },
            StepRow { idx: 1, payload: step(DONE, 2, f::USER_INPUT, &image_only, &[]), ..Default::default() },
        ];
        let out = decode_steps("c", &rows);
        assert_eq!(out.len(), 2);

        let c0 = out[0]["message"]["content"].as_array().unwrap();
        assert_eq!(c0.len(), 3, "non-image PDF media must be skipped: {c0:?}");
        assert_eq!(c0[0], json!({ "type": "text", "text": "look at this" }));
        assert_eq!(c0[1]["type"], "image");
        assert_eq!(c0[1]["source"]["media_type"], "image/jpeg");
        assert_eq!(c0[1]["source"]["data"], expected_b64);
        assert_eq!(c0[2]["type"], "image");
        assert_eq!(c0[2]["source"]["media_type"], "image/png");
        assert_eq!(c0[2]["source"]["data"], expected_b64);

        let c1 = out[1]["message"]["content"].as_array().unwrap();
        assert_eq!(c1.len(), 1);
        assert_eq!(c1[0]["type"], "image");
        assert_eq!(c1[0]["source"]["data"], expected_b64);
    }

    #[test]
    fn generic_view_file_and_mcp_tool_results_decode_images() {
        let tmp = tempfile::tempdir().unwrap();
        let disk_png = tmp.path().join("shot.png");
        let png_bytes: &[u8] = &[0x89, 0x50, 0x4e, 0x47, 0x01, 0x02];
        std::fs::write(&disk_png, png_bytes).unwrap();
        let expected_b64 = base64::engine::general_purpose::STANDARD.encode(png_bytes);

        // 1. Generic step (read_file) returning text + inline media + uri-only media.
        let inline_media = cat(&[sf(f::MEDIA_MIME, "image/png"), lf(f::MEDIA_INLINE_DATA, png_bytes)]);
        let uri_media = cat(&[sf(f::MEDIA_URI, &format!("file://{}", disk_png.display()))]);
        let generic_result = cat(&[
            sf(1, "Read image"),
            lf(f::GENERIC_RESULT_MEDIA, &inline_media),
            lf(f::GENERIC_RESULT_MEDIA, &uri_media),
        ]);
        let generic_body = cat(&[
            lf(1, &cat(&[sf(1, "Path"), sf(2, &disk_png.display().to_string())])),
            lf(2, &generic_result),
        ]);

        // 2. Legacy VIEW_FILE step returning #14 binary_data.
        let view_body = cat(&[
            sf(1, "/tmp/a.png"),
            lf(f::VIEW_BINARY_DATA, &cat(&[sf(f::IMAGE_BASE64, &expected_b64)])),
        ]);

        // 3. MCP tool step returning #6 media.
        let mcp_body = cat(&[
            sf(1, "fleet"),
            sf(3, "ok"),
            lf(f::MCP_MEDIA, &inline_media),
        ]);

        let rows = vec![
            StepRow { idx: 0, payload: step(DONE, 1, f::GENERIC, &generic_body, &[]), ..Default::default() },
            StepRow { idx: 1, payload: step(DONE, 2, f::VIEW_FILE, &view_body, &[]), ..Default::default() },
            StepRow { idx: 2, payload: step(DONE, 3, f::MCP_TOOL, &mcp_body, &[]), ..Default::default() },
        ];
        let out = decode_steps("c", &rows);
        // Each unannounced tool step emits [synthesized assistant tool_use, user tool_result].
        assert_eq!(out.len(), 6);

        let r0 = out[1]["message"]["content"][0]["content"].as_array().unwrap();
        assert_eq!(r0.len(), 3);
        assert_eq!(r0[0], json!({ "type": "text", "text": "Read image" }));
        assert_eq!(r0[1]["source"]["data"], expected_b64);
        assert_eq!(r0[2]["source"]["media_type"], "image/png");
        assert_eq!(r0[2]["source"]["data"], expected_b64);

        let r1 = out[3]["message"]["content"][0]["content"].as_array().unwrap();
        assert_eq!(r1.len(), 1);
        assert_eq!(r1[0]["source"]["media_type"], "image/png");
        assert_eq!(r1[0]["source"]["data"], expected_b64);

        let r2 = out[5]["message"]["content"][0]["content"].as_array().unwrap();
        assert_eq!(r2.len(), 2);
        assert_eq!(r2[0], json!({ "type": "text", "text": "ok" }));
        assert_eq!(r2[1]["source"]["data"], expected_b64);
    }

    #[test]
    fn agy_tool_calls_are_canonicalised_and_mcp_unwrapped() {
        // run_command -> Bash
        let (name, input) = normalize_tool_use(
            "run_command",
            json!({ "CommandLine": "git status", "toolSummary": "Git status check", "WaitMsBeforeAsync": 5000 }),
        );
        assert_eq!(name, "Bash");
        assert_eq!(input["command"], "git status");
        assert_eq!(input["description"], "Git status check");
        assert!(input.get("CommandLine").is_none());

        // read_file -> Read
        let (name, input) = normalize_tool_use(
            "read_file",
            json!({ "Path": "/ws/foo.rs", "StartLine": 10, "EndLine": 59 }),
        );
        assert_eq!(name, "Read");
        assert_eq!(input["file_path"], "/ws/foo.rs");
        assert_eq!(input["offset"], 10);
        assert_eq!(input["limit"], 50);

        // edit_file -> Edit
        let (name, input) = normalize_tool_use(
            "edit_file",
            json!({ "Path": "/ws/foo.rs", "Target": "old", "Replacement": "new" }),
        );
        assert_eq!(name, "Edit");
        assert_eq!(input["file_path"], "/ws/foo.rs");
        assert_eq!(input["old_string"], "old");
        assert_eq!(input["new_string"], "new");

        // write_file -> Write
        let (name, input) = normalize_tool_use(
            "write_file",
            json!({ "Path": "/ws/bar.rs", "Content": "fn main() {}", "Overwrite": true }),
        );
        assert_eq!(name, "Write");
        assert_eq!(input["file_path"], "/ws/bar.rs");
        assert_eq!(input["content"], "fn main() {}");
        assert_eq!(input["overwrite"], true);

        // call_mcp_tool -> mcp__<server>__<tool> with unwrapped Arguments
        let (name, input) = normalize_tool_use(
            "call_mcp_tool",
            json!({
                "ServerName": "fleet",
                "ToolName": "fleet__ask",
                "Arguments": { "questions": [{ "header": "模型", "question": "q" }] }
            }),
        );
        assert_eq!(name, "mcp__fleet__fleet__ask");
        assert_eq!(input["questions"][0]["header"], "模型");

        // call_mcp_tool with JSON-encoded string Arguments
        let (name, input) = normalize_tool_use(
            "call_mcp_tool",
            json!({
                "ServerName": "fleet",
                "ToolName": "fleet__plan",
                "Arguments": r#"{"action":"list"}"#
            }),
        );
        assert_eq!(name, "mcp__fleet__fleet__plan");
        assert_eq!(input["action"], "list");

        // incomplete call_mcp_tool stays honest
        let (name, input) = normalize_tool_use("call_mcp_tool", json!({ "Arguments": {} }));
        assert_eq!(name, "call_mcp_tool");
        assert!(input.get("Arguments").is_some());

        // manage_task
        let (name, input) = normalize_tool_use(
            "manage_task",
            json!({ "Action": "status", "TaskId": "t-1" }),
        );
        assert_eq!(name, "manage_task");
        assert_eq!(input["action"], "status");
        assert_eq!(input["task_id"], "t-1");

        // invoke_subagent -> Agent
        let (name, input) = normalize_tool_use(
            "invoke_subagent",
            json!({ "TypeName": "research", "Role": "Codebase Researcher", "Prompt": "check x" }),
        );
        assert_eq!(name, "Agent");
        assert_eq!(input["description"], "Codebase Researcher");
        assert_eq!(input["prompt"], "check x");
        assert_eq!(input["subagent_type"], "research");

        // ask_question -> AskUserQuestion
        let (name, input) = normalize_tool_use(
            "ask_question",
            json!({ "questions": [{ "question": "Pick one", "is_multi_select": true, "options": ["A", "B"] }] }),
        );
        assert_eq!(name, "AskUserQuestion");
        assert_eq!(input["questions"][0]["multiSelect"], true);
        assert_eq!(input["questions"][0]["options"][0]["label"], "A");

        // search_web, run_workflow, schedule, read_resource, legacy grep_search/find/read_url_content
        assert_eq!(normalize_tool_use("search_web", json!({ "query": "rust" })).0, "WebSearch");
        assert_eq!(normalize_tool_use("run_workflow", json!({ "Description": "fan out" })).0, "workflow");
        assert_eq!(normalize_tool_use("schedule", json!({ "Prompt": "ping", "DurationSeconds": 60 })).0, "schedule_create");
        let (name, input) = normalize_tool_use("read_resource", json!({ "ServerName": "s", "Uri": "file:///a" }));
        assert_eq!(name, "read_resource");
        assert_eq!(input["url"], "file:///a");
        assert_eq!(normalize_tool_use("grep_search", json!({ "query": "foo", "path": "src" })).0, "Grep");
        assert_eq!(normalize_tool_use("find", json!({ "pattern": "*.rs", "directory": "src" })).0, "Glob");
        assert_eq!(normalize_tool_use("read_url_content", json!({ "url": "https://x" })).0, "WebFetch");

        // unmapped tool passes through untouched
        let (name, input) = normalize_tool_use("swarm", json!({ "action": "status" }));
        assert_eq!(name, "swarm");
        assert_eq!(input["action"], "status");
    }

    #[test]
    fn garbage_payloads_do_not_panic() {
        let rows: Vec<StepRow> = [vec![0xff; 16], vec![0x0a, 0xff, 0xff], vec![]]
            .into_iter()
            .enumerate()
            .map(|(i, p)| StepRow { idx: i as i64, payload: p, ..Default::default() })
            .collect();
        let _ = decode_steps("c", &rows);
        assert!(matches!(
            parse_gen(&[0x0a, 0x05, 0x22], 0, "c", 0, &HashMap::new(), &[]),
            ParseGen::Empty
        ));
    }

    #[test]
    fn invoke_subagent_tool_result_populates_agent_id_for_navigation() {
        let generic_output = "Created the following subagent:\n{\n  \"conversationId\":  \"17131358-c23a-450a-baf4-2bc405bbfe9c\",\n  \"workspaceUris\": [\"file:///tmp/ws\"]\n}\nThe subagent will send you a message.";
        assert_eq!(
            extract_subagent_conversation_id(generic_output).as_deref(),
            Some("17131358-c23a-450a-baf4-2bc405bbfe9c")
        );
        assert_eq!(
            extract_subagent_conversation_id("subagent conversation sub-42").as_deref(),
            Some("sub-42")
        );

        // End-to-end step decode for a GENERIC invoke_subagent step.
        let args_json = r#"{"TypeName":"research","Role":"Probe","Prompt":"check db"}"#;
        let call = [
            sf(f::CALL_ID, "call-sub-1"),
            sf(f::CALL_NAME, "invoke_subagent"),
            sf(f::CALL_ARGS, args_json),
        ]
        .concat();
        let meta = lf(f::META_TOOL_CALL, &call);
        let gen_out = sf(1, generic_output);
        let generic = lf(2, &gen_out);
        let step = [
            vf(f::STEP_STATUS, 3), // DONE
            lf(f::STEP_METADATA, &meta),
            lf(f::GENERIC, &generic),
        ]
        .concat();
        let rows = vec![StepRow { idx: 0, payload: step, ..Default::default() }];
        let msgs = decode_steps("main-conv", &rows);
        let result_msg = msgs
            .iter()
            .find(|m| m["type"] == "user" && m["message"]["content"][0]["type"] == "tool_result")
            .expect("tool_result record");
        let tur = &result_msg["toolUseResult"];
        assert_eq!(tur["status"], "completed");
        assert_eq!(tur["agentId"], "17131358-c23a-450a-baf4-2bc405bbfe9c");
        assert_eq!(tur["agentType"], "research");
        assert_eq!(tur["prompt"], "check db");
    }
}
