//! Real per-session spend for dsh sessions, read from the provider rather than
//! inferred from token counts.
//!
//! # Why not price the tokens
//!
//! Fleet's own price table ([`crate::model_cost`]) knows Claude and GPT tiers.
//! dsh routes through an open model space — OpenRouter alone fronts dozens of
//! providers — and **the same model costs different amounts through different
//! providers**, so multiplying dsh's token counts by any table Fleet holds would
//! produce a confident wrong number. A wrong number is worse than none.
//!
//! So this asks the provider what it actually charged.
//!
//! # …except where the price list is fixed and public
//!
//! That reasoning turns on the word *different*: it is the open model space that
//! makes a table untrustworthy. dsh's built-in `deepseek-official` route has no
//! such variable — one seller, one published price list — so tokens × rate is
//! exact there, not a guess, and it is the only number available: that adapter
//! emits no replay envelope and keeps no response id on success (verified in
//! dsh's source: `llm-deepseek` contains no `replayState`, and the
//! `x-request-id` it reads is attached to errors only), and DeepSeek publishes
//! no receipt endpoint to ask anyway.
//!
//! So the module has two pricing paths, disjoint by construction — receipts
//! keyed on a generation id, and a table keyed on the provider name — and a
//! session that mixes providers is summed once per call. The note always says
//! which calls came from which, because "an invoice said so" and "we applied a
//! published rate to counted tokens" are different kinds of number.
//!
//! # A price is recorded, not recomputed
//!
//! Both paths write what a call cost to `~/.fleet/dsh-generation-cost.json` and
//! never revise it. For OpenRouter that is free: the receipt is immutable, so
//! caching it is only an optimisation. For the table path it is the whole point.
//!
//! Nothing about a table price is inherently stable. DeepSeek's rates move, and
//! so does the peak schedule — this module has already outlived one retired
//! window (16:30–00:30) and one narrowing (peak became Monday–Friday, which cut
//! every past weekend call in half). Because a session's cost was computed fresh
//! from its stored events on every panel open, each such change silently rewrote
//! the past: a session that cost what it cost in July would answer differently
//! in August, with nothing to show for the difference.
//!
//! So a metered call is priced exactly once, keyed `<session id>:<seq>`, and
//! keeps that figure. The tier is frozen alongside the dollars, since the panel
//! prints both off the same decision.
//!
//! Two honest limits. First, this holds a price still from the moment it is
//! first seen — it cannot recover what a call cost *before* Fleet ever priced
//! it, and a session first opened today freezes at today's rules whatever those
//! were when the call was actually made. Recovering the earlier figure would
//! need dated rate tables, and DeepSeek publishes no effective dates to build
//! one from. Second, an unknown model is not frozen: nothing was priced, so
//! there is nothing to hold still, and a later build that learns the model is
//! pricing it for the first time rather than repricing it.
//!
//! # How a session's calls are found (measured)
//!
//! Every successful model call leaves a durable `assistant/message` event whose
//! `data.message.source` is `{kind: "model", provider, model, replayState}`.
//! Measured against a real 120-event session: three model calls, three distinct
//! `responseId`s of the form `gen-1786757116-pDmWgCIKXi2AWZCPaQTI`, each tagged
//! `provider: "openrouter"`. The same id also rides the preceding
//! `assistant/chunk` `finish` frame; this module reads it off the **message**
//! because that is the durable record and there is exactly one per call.
//!
//! ## Where the id sits: two shapes, both live
//!
//! dsh later wrapped the adapter's response record in a replay *envelope* —
//! `interface ReplayEnvelope { response: unknown; blocks?: readonly unknown[] }`
//! in `@deepseek-ai/dsh-llm/lib/types/types.d.ts` — moving the id one level in:
//!
//! - flat (the payload carries `version: 1`): `replayState.responseId`
//! - envelope (`version: 2`): `replayState.response.responseId`
//!
//! Measured on one real install: 64 sessions, 35 flat and 14 envelope, and the
//! envelope ones were the newest — so reading only the flat path meant every
//! session a user was likely to open reported "no model calls" while its ids sat
//! right there on the wire. Both paths are read, and old sessions keep pricing.
//!
//! A session's real spend is therefore the sum over its `responseId`s.
//!
//! # OpenRouter
//!
//! `GET https://openrouter.ai/api/v1/generation?id=<gen-id>` with a bearer key
//! returns `data.total_cost` in **USD** (not credits). A generation record is
//! immutable once written, which is what makes the on-disk cache sound: an id
//! priced once never needs asking again.
//!
//! Calls made through any other provider are counted but not priced — dsh's
//! other adapters expose no cost endpoint. The panel says how many were left
//! out rather than quietly under-reporting the total.
//!
//! # A fresh generation is not queryable right away (measured)
//!
//! `/generation` answers `404 Generation … not found` for an id that was just
//! produced, and starts answering with the real record some time later.
//! Measured on one pair of ids: still 404 at roughly one minute and again at
//! two and a half minutes after the turn, priced normally when re-queried later
//! in the same working session; ids from two days earlier resolved immediately.
//! The exact window is **not** established — only that it is longer than the
//! ~2.5 minutes observed.
//!
//! (An earlier reading of this blamed interrupted turns. That was wrong: the
//! "control" session was five minutes older and queried at a different moment,
//! so it never controlled for anything. The interrupted session priced fine once
//! enough time had passed.)
//!
//! Consequence for the panel: opening a session's cost immediately after a turn
//! can legitimately show fewer priced calls than it has model messages. Those
//! land in `unpriced_calls` with a note and are never folded into the total as a
//! zero — "we could not price this yet" and "this was free" are different facts.
//! Because the on-disk cache only ever stores successful lookups, a later visit
//! re-asks and fills the gap in.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The provider whose cost API this module speaks.
const OPENROUTER: &str = "openrouter";

const GENERATION_ENDPOINT: &str = "https://openrouter.ai/api/v1/generation";

/// The env var holding the OpenRouter secret when `settings.yaml` does not name
/// one — dsh's own conventional choice, and the key `.credentials.yaml` uses.
const DEFAULT_KEY_ENV: &str = "OPENROUTER_API_KEY";

/// The same for dsh's built-in DeepSeek route — `DEFAULT_API_KEY_ENV` in
/// `@deepseek-ai/dsh-llm-deepseek`.
const DEEPSEEK_KEY_ENV: &str = "DEEPSEEK_API_KEY";

/// The same for a hand-declared Abliteration route under `llm-pi-ai`.
const ABLITERATION_KEY_ENV: &str = "ABLITERATION_API_KEY";

/// Cache file under `~/.fleet`, holding both kinds of frozen price. No entry
/// ever expires: a generation record is immutable, and a metered price is
/// deliberately held still — see the module docs.
const CACHE_FILE: &str = "dsh-generation-cost.json";

/// A single billable model call found in a session's durable log.
#[derive(Clone, Debug, PartialEq)]
pub struct GenerationRef {
    /// The provider's own id for this call (`gen-…` on OpenRouter).
    pub id: String,
    /// `openrouter`, `deepseek-official`, …
    pub provider: String,
    pub model: String,
}

/// What a dsh session actually cost, plus an honest account of what could not
/// be priced.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct DshSessionCost {
    /// Summed `total_cost` over every priced call, in USD. `None` when nothing
    /// could be priced at all — rendered as "unavailable", never as `$0.00`.
    pub total_usd: Option<f64>,
    /// Model calls whose real cost was obtained.
    pub priced_calls: u32,
    /// The subset of `priced_calls` costed from a published rate table rather
    /// than from the provider's own receipt. The panel must say which it is
    /// showing: "the seller told us" and "we applied a published rate to counted
    /// tokens" are both honest, but they are not the same claim.
    pub table_priced_calls: u32,
    /// OpenRouter calls the API would not price (unknown id, request failed).
    pub unpriced_calls: u32,
    /// Calls through a provider with no cost API — counted, never guessed at.
    pub unpriceable_calls: u32,
    /// Why the total is absent or partial, for the panel to show verbatim.
    /// Empty when every call was priced.
    pub note: String,
}

// ── Fixed-price routes ───────────────────────────────────────────────────────

/// dsh's built-in DeepSeek route (plugin `llm-deepseek`), as it names itself in
/// `assistant/message.source.provider`.
const DEEPSEEK_OFFICIAL: &str = "deepseek-official";

/// A hand-declared Abliteration route (`llm-pi-ai.providers.abliteration`).
/// One seller with one published list and no receipt endpoint, so it is
/// table-priced like DeepSeek — but at flat rates, with no peak schedule.
const ABLITERATION: &str = "abliteration";

/// One model call Fleet can price from a published table instead of a receipt.
#[derive(Clone, Debug, PartialEq)]
pub struct MeteredCall {
    pub provider: String,
    pub model: String,
    /// The durable event's `seq`, which identifies this call within its session
    /// and so keys its frozen price. `None` when the event carried no usable
    /// `seq`: such a call is priced live and never cached, because a price that
    /// cannot be addressed again cannot be looked up again either.
    ///
    /// Measured before relying on it: across 79 local sessions every one of the
    /// 238 `assistant/message` events carried an integer `seq`, and the 139
    /// `deepseek-official` calls among them were unique within their session.
    pub seq: Option<i64>,
    /// The durable event's `time`, in ms since the epoch — what decides the tier.
    pub at_ms: i64,
    /// Input tokens that were NOT served from cache. dsh reports the two
    /// separately and they do not overlap (measured: a call with
    /// `inputTokens: 3` alongside `cacheReadTokens: 6756`).
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
}

/// USD per 1M tokens at **peak** rates for one model. Off-peak is exactly half,
/// so only one row per model is stored.
struct PeakRates {
    model: &'static str,
    cache_hit_input: f64,
    cache_miss_input: f64,
    output: f64,
}

/// DeepSeek's published rates, effective 2026-08-16 16:00 UTC (the release that
/// introduced peak/off-peak). Cross-checked against the official pricing page
/// and DeepSeek's own announcement.
///
/// A model absent from this table is **not** priced — see [`price_metered`].
///
/// **Re-read 2026-09-10**, when V4.1 Flash landed. The pricing page now carries
/// exactly two columns — `deepseek-flash` (DeepSeek-V4.1-Flash) and
/// `deepseek-v4-pro` — and its first footnote retires the two older flash ids:
/// they are "still accepted, but the corresponding models have been retired,
/// their requests are served by the DeepSeek-V4.1-Flash model and billed at the
/// Flash price". So the three flash rows below all carry the *same*, and now
/// distinctly cheaper, numbers: 0.006 / 0.30 / 1.20 peak, down from
/// 0.014 / 0.44 / 1.32. Keeping the old numbers on the alias rows would have
/// over-charged every future flash call in the panel by roughly a third.
///
/// Already-priced calls keep the number they were frozen with (see
/// [`MeteredPrice`]) — that is not staleness but the point: those calls really
/// were billed at the rates in force when they ran, and this table only ever
/// decides what a *newly* seen call costs.
///
/// The Pro row is **dated**: see [`PRO_ROUTED_TO_FLASH_MS`] and
/// [`rates_for`]. It bills at its own rates until the published cut-over and at
/// Flash's rates from then on.
const DEEPSEEK_PEAK_RATES: &[PeakRates] = &[
    PeakRates {
        model: "deepseek-flash",
        cache_hit_input: 0.006,
        cache_miss_input: 0.30,
        output: 1.20,
    },
    PeakRates {
        model: "deepseek-v4-pro",
        cache_hit_input: 0.044,
        cache_miss_input: 1.32,
        output: 3.96,
    },
    // Retired aliases: no longer their own column on the pricing page, served by
    // V4.1 Flash and billed at its price. Kept because the ids are still live on
    // the wire (dsh 0.1.5-rc.1 still offers both, and this machine's
    // `agent-default-model` still names `-vision-exp`), and an id missing from
    // this table is not priced at all.
    PeakRates {
        model: "deepseek-v4-flash",
        cache_hit_input: 0.006,
        cache_miss_input: 0.30,
        output: 1.20,
    },
    PeakRates {
        model: "deepseek-v4-flash-vision-exp",
        cache_hit_input: 0.006,
        cache_miss_input: 0.30,
        output: 1.20,
    },
];

/// When `deepseek-v4-pro` starts billing at V4.1 Flash's rates: **2026-09-14
/// 12:00 Beijing time**, i.e. 04:00 UTC, as ms since the epoch.
///
/// Straight off the pricing page's second footnote: "From 12:00 Beijing Time on
/// September 14, 2026, and until V4.1 Pro is released in the future, requests to
/// `deepseek-v4-pro` will all be routed to V4.1 Flash and billed at the V4.1
/// Flash price."
///
/// The gate is on the **call's timestamp**, never on the model id, and that is
/// the whole reason this can be written down ahead of the date at all. The open
/// question on 2026-09-10 was what a post-cut-over event would *call* itself —
/// still `deepseek-v4-pro`, or already `deepseek-flash`? Keying off `at_ms`
/// makes that question moot: an event that still says `deepseek-v4-pro` gets
/// Flash's rates, which is exactly what DeepSeek says it bills, and one that
/// says `deepseek-flash` hits the Flash row directly. Both roads arrive at the
/// same number, so nothing here is a guess about behaviour we have not seen.
///
/// What it *does* assume is that DeepSeek keeps to its own published date. If
/// the cut-over slips, calls in the gap are under-priced until this constant is
/// moved. That is the trade the boss took on 2026-09-10, against the
/// alternative of over-pricing Pro by ~3× for however long it took someone to
/// notice the date had passed.
const PRO_ROUTED_TO_FLASH_MS: i64 = 1_789_358_400_000;

/// Abliteration's flat rates, USD per 1M tokens, read 2026-10-29 off the
/// `pricing` object each model carries in `GET /v1/models` (`prompt`,
/// `completion`, `input_cache_read`, there quoted per token). There is no
/// off-peak tier, so these are applied unscaled.
const ABLITERATION_RATES: &[PeakRates] = &[
    PeakRates {
        model: "abliterated-model",
        cache_hit_input: 0.10,
        cache_miss_input: 1.00,
        output: 3.00,
    },
    PeakRates {
        model: "abliterated-model-large",
        cache_hit_input: 0.30,
        cache_miss_input: 3.00,
        output: 5.00,
    },
    PeakRates {
        model: "abliterated-model-large-v2",
        cache_hit_input: 0.30,
        cache_miss_input: 3.00,
        output: 5.00,
    },
    PeakRates {
        model: "abliterated-model-large-flash",
        cache_hit_input: 0.10,
        cache_miss_input: 1.00,
        output: 2.00,
    },
];

/// Is `provider` priced from a published table rather than a receipt?
fn is_table_priced(provider: &str) -> bool {
    provider == DEEPSEEK_OFFICIAL || provider == ABLITERATION
}

/// The rate row that applies to `model` at `at_ms`.
///
/// A plain table lookup for everything except `deepseek-v4-pro`, which follows
/// [`PRO_ROUTED_TO_FLASH_MS`] onto the Flash row.
fn rates_for(model: &str, at_ms: i64) -> Option<&'static PeakRates> {
    let effective = if model == "deepseek-v4-pro" && at_ms >= PRO_ROUTED_TO_FLASH_MS {
        "deepseek-flash"
    } else {
        model
    };
    DEEPSEEK_PEAK_RATES.iter().find(|r| r.model == effective)
}

/// Is `at_ms` inside DeepSeek's peak window?
///
/// Peak is 01:00–04:00 and 06:00–10:00 UTC **Monday through Friday** — 7 hours a
/// weekday, 35 a week; every other hour, the whole weekend included, is off-peak
/// at half price. (The 16:30–00:30 window that discounted V3/R1 is retired and
/// must not be used.)
///
/// The weekday is on DeepSeek's own clock, not UTC, so this shifts to UTC+8
/// before splitting the day: the same two windows read 09:00–12:00 and
/// 14:00–18:00 in Beijing time. Taking the weekday in UTC instead would agree at
/// all 168 hours today — both windows end well before 16:00 UTC, which is where
/// a UTC date and a Beijing date begin to disagree — so no test against the
/// published windows could tell the two readings apart. Shifting first makes the
/// right answer structural rather than a coincidence that would break silently
/// if a window ever moved past 16:00 UTC.
fn is_peak(at_ms: i64) -> bool {
    // DeepSeek bills on Beijing time (UTC+8, no DST).
    let local_ms = at_ms + 8 * 3_600_000;
    // 1970-01-01 was a Thursday, so day 0 maps to 4 with Mon = 1 … Sun = 7.
    let weekday = (local_ms.div_euclid(86_400_000) + 3).rem_euclid(7) + 1;
    if weekday > 5 {
        return false;
    }
    let hour = local_ms.div_euclid(3_600_000).rem_euclid(24);
    (9..12).contains(&hour) || (14..18).contains(&hour)
}

/// What one metered call was charged, frozen at the moment it was first priced.
///
/// The tier rides along with the dollars because the panel prints both and they
/// come off the same decision: keeping the money but recomputing the tier would
/// let the "N peak / M off-peak" line contradict the total beside it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub(crate) struct MeteredPrice {
    usd: f64,
    peak: bool,
}

/// Apply the published table to one call. `None` when the model is not on it.
///
/// An unknown model is counted, never estimated — the module's whole reason for
/// asking the provider is that a plausible-looking wrong number is worse than
/// an absent one, and that applies just as much to a stale price table.
fn rate_price(call: &MeteredCall) -> Option<MeteredPrice> {
    let tokens_usd = |rates: &PeakRates| {
        (rates.cache_miss_input * call.input_tokens as f64
            + rates.cache_hit_input * call.cache_read_tokens as f64
            + rates.output * call.output_tokens as f64)
            / 1_000_000.0
    };
    if call.provider == ABLITERATION {
        let rates = ABLITERATION_RATES.iter().find(|r| r.model == call.model)?;
        // `peak` is meaningless here; the ledger reports it as `None`.
        return Some(MeteredPrice {
            usd: tokens_usd(rates),
            peak: false,
        });
    }
    let rates = rates_for(&call.model, call.at_ms)?;
    let peak = is_peak(call.at_ms);
    let scale = if peak { 1.0 } else { 0.5 };
    Some(MeteredPrice {
        usd: scale * tokens_usd(rates),
        peak,
    })
}

/// The cache key for one call: its session and its position within it.
///
/// DeepSeek issues no id of its own for these calls — that absence is why they
/// are table-priced at all — so the key is synthesised from the two things the
/// durable log does guarantee.
fn metered_key(session_id: &str, seq: i64) -> String {
    format!("{session_id}:{seq}")
}

/// Pull the calls that a published table can price out of a session's events.
///
/// Only `deepseek-official`: its adapter emits no replay envelope and keeps no
/// response id on success (verified in dsh's own source — `llm-deepseek` has no
/// `replayState` at all, and the `x-request-id` it reads is attached to errors
/// only), so [`generation_refs`] cannot see these calls and a receipt lookup has
/// nothing to ask for. Its price list, unlike OpenRouter's open model space, is
/// fixed and public, so tokens × rate is exact rather than a guess.
pub fn metered_calls(events: &[Value]) -> Vec<MeteredCall> {
    raw_calls(events)
        .into_iter()
        .filter(|c| c.provider == DEEPSEEK_OFFICIAL)
        .map(|c| MeteredCall {
            provider: c.provider,
            model: c.model,
            seq: c.seq,
            at_ms: c.at_ms,
            input_tokens: c.input_tokens,
            cache_read_tokens: c.cache_read_tokens,
            output_tokens: c.output_tokens,
        })
        .collect()
}

// ── The ledger ───────────────────────────────────────────────────────────────
//
// Everything above prices a *session*. That was the original shape and it is the
// wrong one: a session is not a unit of time, a unit of model, or a unit of
// billing. Its calls can straddle midnight, switch model mid-way, and be priced
// by two different mechanisms — and every consumer downstream (the daily
// receipt's per-day trend, the daily report, the session card) needs the call,
// not the session.
//
// So the extraction below produces one row per model call, and the session
// figure becomes a fold over those rows rather than a thing computed on its own.

/// One model call exactly as its durable `assistant/message` records it, before
/// anything has tried to put a price on it.
///
/// This is the single reading of the event stream. [`metered_calls`] and
/// [`generation_refs`] are both projections of it, so the three cannot drift
/// apart on which events count as a call.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RawCall {
    pub seq: Option<i64>,
    pub at_ms: i64,
    pub provider: String,
    pub model: String,
    /// The provider's receipt id, when the adapter records one. `deepseek-official`
    /// never does — that absence is why it is table-priced.
    pub generation_id: Option<String>,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    /// dsh's per-call meter carries no cache-write bucket on the DeepSeek route
    /// (measured: `totalTokens == inputTokens + cacheReadTokens + outputTokens`
    /// on all 44 calls of a real session), so this is 0 there. Read anyway, for
    /// adapters that do report it.
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
}

/// Read every successful model call out of a session's durable events.
///
/// Order-preserving, and — unlike [`generation_refs`] — **not** deduplicated:
/// dedup is a pricing concern (paying twice for one generation), not a fact
/// about what the session did, and the ledger's consumers count calls.
pub(crate) fn raw_calls(events: &[Value]) -> Vec<RawCall> {
    let mut out = Vec::new();
    for event in events {
        if event.get("type").and_then(Value::as_str) != Some("assistant/message") {
            continue;
        }
        let Some(source) = event.pointer("/data/message/source") else {
            continue;
        };
        if source.get("kind").and_then(Value::as_str) != Some("model") {
            continue;
        }
        let usage = event.pointer("/data/usage");
        let tokens = |name: &str| -> u64 {
            usage
                .and_then(|u| u.get(name))
                .and_then(Value::as_u64)
                .unwrap_or(0)
        };
        // Two shapes, both live on one machine — see [`generation_refs`].
        let generation_id = source
            .pointer("/replayState/response/responseId")
            .or_else(|| source.pointer("/replayState/responseId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        out.push(RawCall {
            seq: event.get("seq").and_then(Value::as_i64),
            at_ms: event.get("time").and_then(Value::as_i64).unwrap_or(0),
            provider: source
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            model: source
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            generation_id,
            input_tokens: tokens("inputTokens"),
            cache_read_tokens: tokens("cacheReadTokens"),
            cache_write_tokens: tokens("cacheWriteTokens"),
            output_tokens: tokens("outputTokens"),
        });
    }
    out
}

/// How one call's price was established — the two disjoint paths this module
/// has always had, now recorded per call instead of counted per session.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub enum PriceBasis {
    /// The provider's own invoice for this generation (OpenRouter).
    Receipt,
    /// A published rate applied to counted tokens (`deepseek-official`).
    Table,
}

/// One model call, with whatever price could be established for it.
///
/// `usd: None` is a first-class state and must survive all the way to the UI:
/// "we could not price this" and "this was free" are different facts, and
/// collapsing the first into `0.0` is exactly how a receipt starts lying.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct PricedCall {
    /// When the call happened, ms since the epoch — what decides its day.
    pub at_ms: i64,
    pub provider: String,
    /// The model *this* call used, not the session's latest route.
    pub model: String,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub usd: Option<f64>,
    pub basis: Option<PriceBasis>,
    /// DeepSeek's peak tier. Only meaningful for [`PriceBasis::Table`].
    pub peak: Option<bool>,
}

impl PricedCall {}

/// Fold a ledger back into the per-session figure the token panel shows.
///
/// The session total is now *derived* from the calls rather than computed
/// alongside them, so the panel and the receipt can no longer disagree.
pub fn fold_session_cost(calls: &[PricedCall]) -> DshSessionCost {
    if calls.is_empty() {
        return DshSessionCost {
            note: "no model calls in this session yet".to_string(),
            ..Default::default()
        };
    }
    let mut total = 0.0f64;
    let (mut priced, mut table_priced, mut peak_n, mut off_peak_n) = (0u32, 0u32, 0u32, 0u32);
    let (mut unpriced, mut unpriceable) = (0u32, 0u32);
    for call in calls {
        match (call.usd, call.basis) {
            (Some(usd), basis) => {
                total += usd;
                priced += 1;
                if basis == Some(PriceBasis::Table) {
                    table_priced += 1;
                    match call.peak {
                        Some(true) => peak_n += 1,
                        Some(false) => off_peak_n += 1,
                        // A flat-rate route (Abliteration) has no tier.
                        None => {}
                    }
                }
            }
            // An OpenRouter call the API would not price yet is *unpriced* — a
            // later visit re-asks. A call through a route with no cost API at all
            // is *unpriceable* and never will be.
            (None, _) if call.provider == OPENROUTER => unpriced += 1,
            (None, _) => unpriceable += 1,
        }
    }
    let mut notes = Vec::new();
    if unpriceable > 0 {
        notes.push(format!(
            "{unpriceable} call(s) went through a provider with no cost API and are not included"
        ));
    }
    if unpriced > 0 {
        notes.push(format!("{unpriced} call(s) could not be priced"));
    }
    let deepseek_priced = peak_n + off_peak_n;
    if deepseek_priced > 0 {
        notes.push(format!(
            "{deepseek_priced} call(s) priced from DeepSeek's published rates \
             ({peak_n} peak / {off_peak_n} off-peak)"
        ));
    }
    let flat_priced = table_priced - deepseek_priced;
    if flat_priced > 0 {
        notes.push(format!(
            "{flat_priced} call(s) priced from Abliteration's published rates"
        ));
    }
    DshSessionCost {
        total_usd: (priced > 0).then_some(total),
        priced_calls: priced,
        table_priced_calls: table_priced,
        unpriced_calls: unpriced,
        unpriceable_calls: unpriceable,
        note: notes.join("; "),
    }
}

// ── Extraction ───────────────────────────────────────────────────────────────

/// Pull one [`GenerationRef`] per successful model call out of a session's
/// durable events (the array [`crate::dsh_source`] gets from `session.history`).
///
/// Pure and order-preserving so it can be tested against a recorded log. Ids
/// repeat across a retried step, so duplicates collapse to the first sighting —
/// paying twice for one generation would inflate the total.
pub fn generation_refs(events: &[Value]) -> Vec<GenerationRef> {
    // Two shapes of the id, both live on one machine — [`raw_calls`] reads both.
    let mut seen = std::collections::HashSet::new();
    raw_calls(events)
        .into_iter()
        .filter_map(|c| {
            let id = c.generation_id?;
            seen.insert(id.clone()).then_some(GenerationRef {
                id,
                provider: c.provider,
                model: c.model,
            })
        })
        .collect()
}

// ── Credentials ──────────────────────────────────────────────────────────────

/// Resolve the OpenRouter key **the way dsh itself resolves it**, so a user who
/// already configured dsh does not configure Fleet a second time.
///
/// dsh's config (see [`plugin_config`] for where it lives) declares the
/// provider under `llm-pi-ai.providers.openrouter`,
/// either as an inline `apiKey` or — the shape on a real install — as
/// `apiKeyEnv: OPENROUTER_API_KEY`, *naming the variable that holds the secret*.
/// That name is the lookup key everywhere else:
///
/// 1. the process environment, and
/// 2. `$DSH_HOME/.credentials.yaml` — **keyed by env-var name, not by provider
///    name** (see [`credential_from_store`] for the document's layout).
///
/// Measured against a real `dsh web`: with `OPENROUTER_API_KEY: sk-…` in that
/// file, `credentials/describe` answers
/// `{configured: true, source: "file", writable: true}` with no env var set.
/// An `openrouter: sk-…` entry is *accepted* by the file (a valid POSIX
/// identifier, so the server still boots) but no provider ever looks that name
/// up — the key silently does nothing. This function used to read exactly that
/// wrong name, which is why it is now derived from `apiKeyEnv`.
///
/// The env layer wins over the file, matching dsh's own documented precedence
/// (a per-run `VAR=… dsh` is operator intent for that run).
///
/// Returns `None` when no key is configured, which is a normal state (the user
/// may not use OpenRouter at all), not an error.
pub fn openrouter_api_key() -> Option<String> {
    pi_ai_provider_api_key("openrouter", DEFAULT_KEY_ENV)
}

/// Resolve the key for a hand-declared `abliteration` route, the same way as
/// [`openrouter_api_key`].
pub fn abliteration_api_key() -> Option<String> {
    pi_ai_provider_api_key("abliteration", ABLITERATION_KEY_ENV)
}

/// Shared lookup for any provider declared under `llm-pi-ai.providers.<id>`.
fn pi_ai_provider_api_key(provider_id: &str, default_var: &str) -> Option<String> {
    let dsh_home = crate::session::get_dsh_dir()?;

    let provider = plugin_config(&dsh_home, "llm-pi-ai")
        .and_then(|c| c.pointer(&format!("/providers/{provider_id}")).cloned())
        .unwrap_or(Value::Null);

    // The variable that holds the secret. `default_var` is the conventional
    // name, but honour whatever the user pointed `apiKeyEnv` at.
    let var = provider
        .get("apiKeyEnv")
        .and_then(Value::as_str)
        .unwrap_or(default_var);

    if let Some(key) = non_empty(std::env::var(var).ok()) {
        return Some(key);
    }
    if let Some(key) = non_empty(
        provider
            .get("apiKey")
            .and_then(Value::as_str)
            .map(str::to_string),
    ) {
        return Some(key);
    }

    credential_from_store(&dsh_home, var)
}

/// Resolve the key for dsh's built-in `deepseek-official` route.
///
/// Same three layers as [`openrouter_api_key`], one level up in the settings
/// document: DeepSeek is a top-level plugin (`llm-deepseek`) rather than one
/// provider inside `llm-pi-ai`'s catalog, so its `apiKeyEnv` lives there. Read
/// off `@deepseek-ai/dsh-llm-deepseek` 0.1.2-rc.1: `DEFAULT_API_KEY_ENV =
/// "DEEPSEEK_API_KEY"`, overridable per-install via `Config.apiKeyEnv`.
pub fn deepseek_api_key() -> Option<String> {
    let dsh_home = crate::session::get_dsh_dir()?;

    let plugin = plugin_config(&dsh_home, "llm-deepseek").unwrap_or(Value::Null);

    let var = plugin
        .get("apiKeyEnv")
        .and_then(Value::as_str)
        .unwrap_or(DEEPSEEK_KEY_ENV);

    if let Some(key) = non_empty(std::env::var(var).ok()) {
        return Some(key);
    }
    if let Some(key) = non_empty(
        plugin
            .get("apiKey")
            .and_then(Value::as_str)
            .map(str::to_string),
    ) {
        return Some(key);
    }
    credential_from_store(&dsh_home, var)
}

/// The profile whose patch layer Fleet reads plugin config from: Fleet talks to
/// `dsh web`, which boots the `web` profile.
const DSH_PROFILE: &str = "web";

/// The user-level config of one dsh plugin (`llm-deepseek`, `llm-pi-ai`, …).
///
/// dsh 0.2.x moved user config out of `$DSH_HOME/settings.yaml` into each
/// profile's patch layer, `$DSH_HOME/profiles/<profile>/cordis.patch.yml`: a
/// top-level array of `{id, name, config}` entries applied in order. Measured
/// 2026-10-19 on 0.2.1-rc.2: the first boot imports `settings.yaml` into that
/// file (each top-level key becomes an entry with the same `id`) and deletes
/// the original, leaving only `settings.yaml.imported`. So the patch layer is
/// read first — the last entry with a matching id and a `config` wins, as later
/// entries override earlier ones — and the old file is the fallback for an
/// install that has not booted 0.2.x yet.
fn plugin_config(dsh_home: &std::path::Path, id: &str) -> Option<Value> {
    let patch_path = dsh_home
        .join("profiles")
        .join(DSH_PROFILE)
        .join("cordis.patch.yml");
    let from_patch = read_yaml(&patch_path).and_then(|patch| {
        patch
            .as_array()?
            .iter()
            .rev()
            .filter(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
            .find_map(|entry| entry.get("config").cloned())
    });
    from_patch.or_else(|| {
        read_yaml(&dsh_home.join("settings.yaml")).and_then(|s| s.get(id).cloned())
    })
}

/// Read one credential out of `$DSH_HOME/.credentials.yaml` by its env-var name.
///
/// The document is **versioned**, and the shape matters because the key sits one
/// level down from where a naive lookup would look:
///
/// ```yaml
/// version: 1
/// refs:
///   OPENROUTER_API_KEY: sk-or-…
///   DEEPSEEK_API_KEY: sk-…
/// records:
///   client-connection/browser-session: { kind: grant, … }
/// ```
///
/// Read off `@deepseek-ai/dsh-credentials-local` 0.1.2-rc.1 (the build installed
/// on this machine, 2026-09-06): its parser **rejects** a flat document outright
/// — *"uses the pre-release flat layout. Add `version: 1` and nest the existing
/// entries under `refs:`"* — and rewrites it in place on load. So every live
/// install has the nested form, and the flat lookup this function replaced found
/// nothing on any of them: `dsh_session_cost` reported OpenRouter calls as
/// unpriced on a machine whose key was configured all along.
///
/// The flat form is still accepted here as a fallback. It costs one `get` and
/// covers a document that predates the migration (or one hand-written from the
/// old docs) — dsh will migrate it on its next load anyway, and reading it
/// early is strictly better than refusing a key that is plainly there.
///
/// `records` is deliberately not consulted: those are per-plugin durable grants
/// addressed `<owner>/<id>`, not credential refs.
fn credential_from_store(dsh_home: &std::path::Path, var: &str) -> Option<String> {
    let creds = read_yaml(&dsh_home.join(".credentials.yaml"))?;
    let from_refs = creds
        .pointer("/refs")
        .and_then(|refs| refs.get(var))
        .and_then(Value::as_str)
        .map(str::to_string);
    non_empty(from_refs)
        .or_else(|| non_empty(creds.get(var).and_then(Value::as_str).map(str::to_string)))
}

fn non_empty(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Read a YAML file into a `serde_json::Value`, or `None` when absent/unparseable.
fn read_yaml(path: &std::path::Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_yaml::from_str::<Value>(&text).ok()
}

// ── Cost cache ───────────────────────────────────────────────────────────────

fn cache_path() -> Option<PathBuf> {
    crate::session::get_fleet_dir().map(|d| d.join(CACHE_FILE))
}

#[derive(Serialize, Deserialize, Default)]
struct CostCache {
    /// generation id → cost in USD.
    #[serde(default)]
    costs: BTreeMap<String, f64>,
    /// `<session id>:<seq>` → the price that call was first given.
    ///
    /// A separate map rather than more keys in `costs`: these are Fleet's own
    /// synthesised keys, not the provider's ids, and the two must not be able to
    /// collide. `serde(default)` so a cache written before this existed loads.
    #[serde(default)]
    metered: BTreeMap<String, MeteredPrice>,
    /// session id → what that whole session has cost so far.
    ///
    /// A **derived** map: everything in it can be recomputed by re-walking the
    /// session's history. It exists because the session roster is polled every
    /// few seconds for every session, and a history walk per session per poll is
    /// not a thing the session list can afford. Written whenever the ledger is
    /// computed for any other reason; read by the roster with no RPC at all.
    #[serde(default)]
    sessions: BTreeMap<String, SessionSpend>,
}

/// What one dsh session has cost, cheap enough for the session roster to read.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionSpend {
    /// USD over every call that could be priced. `None` when none could be —
    /// never `0.0`, which would read as "this session was free".
    pub usd: Option<f64>,
    pub priced_calls: u32,
    pub unpriced_calls: u32,
    /// The roster's `updatedAt` at the moment this was computed.
    ///
    /// This is half the staleness marker, and it has to come from the roster
    /// rather than from the ledger: the roster is the only clock the *scan* can
    /// read without an RPC, so comparing like with like is what makes "has this
    /// session moved since we priced it?" answerable for free. Comparing against
    /// the last call's own timestamp would mark every session stale forever,
    /// since a session is always persisted after its last call.
    pub priced_at_updated_ms: i64,
    /// The roster's cumulative output-token count at the same moment.
    ///
    /// The other half, and the one that makes a *running* session's price move.
    /// `updatedAt` is a persistence clock: dsh stamps it when a prompt goes in
    /// and does not touch it again until the turn settles. So a session priced
    /// at the instant its turn started — which is exactly when the roster first
    /// sees it move — was priced across zero model calls, and on `updatedAt`
    /// alone it stays "current" at `usd: None` for the entire turn. Measured
    /// 2026-09-13 on two live sessions: both cached as `usd: null,
    /// pricedCalls: 0` while a direct re-price of the same ids answered $0.154
    /// over 36 calls and $0.593 over 85.
    ///
    /// Output tokens are the cheapest signal that says "more has been generated
    /// since": the roster already carries them, and unlike `updatedAt` they
    /// advance with every assembled message inside the turn.
    ///
    /// `#[serde(default)]` so an entry written before this field existed reads
    /// back as 0 — which makes it stale against any session that has generated
    /// anything, and re-prices it once. That is the intended migration.
    #[serde(default)]
    pub priced_at_output_tokens: u64,
}

/// What identifies one on-disk version of the cost cache: its path (tests point
/// `FLEET_HOME` at scratch dirs), modification time and length.
type CacheStamp = (PathBuf, std::time::SystemTime, u64);

/// Process-local memo of the parsed cost cache, keyed on [`CacheStamp`].
///
/// The usage warmer re-prices a dsh session every time its token counters move,
/// and each pricing used to deserialize the whole file — 1.2 MB of receipts and
/// frozen prices on a busy box, ~9% of the desktop's busy samples on 2026-12-07
/// while the file itself had not been written for ten days. A pricing that finds
/// every call already frozen writes nothing, so the file is almost always the
/// same version the previous pricing read.
///
/// [`store_cache`] clears the memo after its own write; a write by another Fleet
/// process is caught by the stamp (an atomic rename gives a new mtime).
static CACHE_MEMO: std::sync::Mutex<Option<(CacheStamp, std::sync::Arc<CostCache>)>> =
    std::sync::Mutex::new(None);

fn cache_stamp(path: &std::path::Path) -> Option<CacheStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some((path.to_path_buf(), meta.modified().ok()?, meta.len()))
}

fn load_cache() -> std::sync::Arc<CostCache> {
    let Some(path) = cache_path() else {
        return Default::default();
    };
    let stamp = cache_stamp(&path);
    let mut memo = CACHE_MEMO
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let (Some(stamp), Some((seen, cache))) = (&stamp, memo.as_ref()) {
        if seen == stamp {
            return cache.clone();
        }
    }
    let cache = std::sync::Arc::new(match crate::atomic_json::load_preserving(&path) {
        crate::atomic_json::JsonLoad::Loaded(c) => c,
        _ => CostCache::default(),
    });
    // Only a version we could stamp is memoised: an absent file has nothing to
    // compare against next time, and re-checking it costs one failed stat.
    *memo = stamp.map(|s| (s, cache.clone()));
    cache
}

fn forget_cache_memo() {
    *CACHE_MEMO
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

/// Merge both kinds of fresh entry into the on-disk cache under the
/// cross-process file lock, so a second Fleet process pricing another session
/// cannot drop these entries.
///
/// Receipts and metered prices are written together under one lock: a session
/// that mixes routes produces both, and two separate locked writes would leave
/// a window where only half of it had been recorded.
fn store_cache(
    fresh: &BTreeMap<String, f64>,
    fresh_metered: &BTreeMap<String, MeteredPrice>,
    fresh_session: Option<(&str, SessionSpend)>,
) {
    if fresh.is_empty() && fresh_metered.is_empty() && fresh_session.is_none() {
        return;
    }
    let Some(path) = cache_path() else { return };
    crate::atomic_json::with_file_lock(&path, || {
        let mut cache: CostCache = match crate::atomic_json::load_preserving(&path) {
            crate::atomic_json::JsonLoad::Loaded(c) => c,
            crate::atomic_json::JsonLoad::Unreadable => return,
            _ => CostCache::default(),
        };
        cache
            .costs
            .extend(fresh.iter().map(|(k, v)| (k.clone(), *v)));
        cache
            .metered
            .extend(fresh_metered.iter().map(|(k, v)| (k.clone(), *v)));
        if let Some((id, spend)) = fresh_session {
            // Unlike the two maps above this is an overwrite, not a merge: a
            // session's total is a fact about the whole session, and the newer
            // reading supersedes the older one.
            cache.sessions.insert(id.to_string(), spend);
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(&cache) {
            if let Err(e) = crate::atomic_json::write_atomic(&path, &bytes) {
                crate::log_debug(&format!("dsh cost cache: write: {e}"));
            }
        }
        // Belt and braces next to the stamp: a rewrite inside the mtime
        // granularity that happens to keep the length would otherwise be
        // invisible to this process.
        forget_cache_memo();
    });
}

// ── OpenRouter ───────────────────────────────────────────────────────────────

/// Parse `data.total_cost` (USD) out of a `/generation` answer.
///
/// Split from the HTTP call so the contract is testable without a key: the
/// endpoint's own shape is the thing most likely to drift.
fn parse_total_cost(body: &str) -> Result<f64, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("bad JSON: {e}"))?;
    v.pointer("/data/total_cost")
        .and_then(Value::as_f64)
        .ok_or_else(|| "no data.total_cost in response".to_string())
}

fn fetch_generation_cost(key: &str, id: &str) -> Result<f64, String> {
    // Off the async runtime for the same reason as `DshClient`: this runs
    // inside `get_dsh_session_cost`, a tauri `(async)` command on a tokio
    // worker, where reqwest::blocking panics and the panic is swallowed.
    crate::off_runtime::off_runtime(|| {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| format!("http client: {e}"))?;
        let resp = client
            .get(GENERATION_ENDPOINT)
            .query(&[("id", id)])
            .bearer_auth(key)
            .send()
            .map_err(|e| format!("{id}: {e}"))?;
        let status = resp.status();
        let body = resp.text().map_err(|e| format!("{id} body: {e}"))?;
        if !status.is_success() {
            return Err(format!("{id}: HTTP {status}"));
        }
        parse_total_cost(&body)
    })?
}

// ── Public entry point ───────────────────────────────────────────────────────

/// The priced ledger for a `dsh://` session URI — one row per model call.
///
/// This is the module's real entry point now. Every consumer that used to ask
/// for a session scalar (the token panel, the daily receipt, the daily report,
/// the session card) is asking a question about calls, and answering them from
/// one ledger is what keeps them agreeing.
///
/// Needs the full `session.history` — the generation ids and per-call timestamps
/// live in the events, not in the `session/list` projections — and it may go to
/// the network, so callers fetch it separately from the (cheap, local) token
/// counts rather than making the token view wait on it.
pub fn dsh_session_calls(uri: &str) -> Result<Vec<PricedCall>, String> {
    session_calls_from(uri, crate::dsh_source::session_events(uri)?)
}

/// [`dsh_session_calls`] for the background re-pricing walk, which must not sit
/// on the interactive history-cursor budget — see
/// `dsh_source::session_events_for_pricing`.
fn dsh_session_calls_for_pricing(uri: &str) -> Result<Vec<PricedCall>, String> {
    session_calls_from(uri, crate::dsh_source::session_events_for_pricing(uri)?)
}

/// Price the calls in `events` as calls of the session at `uri`, without
/// reading its history: for a caller that already holds the events (the
/// `session_explain` fork tapped them off the follow stream) and must not
/// price the fork-inherited prefix the history would also contain.
pub(crate) fn price_events(uri: &str, events: &[serde_json::Value]) -> Vec<PricedCall> {
    session_calls_from(uri, events.to_vec()).unwrap_or_default()
}

fn session_calls_from(
    uri: &str,
    events: Vec<serde_json::Value>,
) -> Result<Vec<PricedCall>, String> {
    // The session's own id namespaces the metered keys, so two sessions cannot
    // collide on a `seq` they both happen to use. Absent (a URI shape this
    // module does not recognise) means nothing is cacheable — an empty id would
    // pool every such session into one keyspace.
    let session_id = crate::dsh_source::DshSource::session_id_of(uri).unwrap_or_default();
    Ok(price_ledger(session_id, &raw_calls(&events)))
}

/// Put a price on every call in `raw`, consulting the frozen-price cache first
/// and writing back only what it priced for the first time.
///
/// Split from [`dsh_session_calls`] so the network and the dsh server are the
/// only things a caller has to stand up; the accounting itself is exercised by
/// [`price_ledger_with`].
fn price_ledger(session_id: &str, raw: &[RawCall]) -> Vec<PricedCall> {
    let cache = load_cache();
    let key = openrouter_api_key();
    let (calls, fresh_receipts, fresh_metered) =
        price_ledger_with(session_id, raw, &cache, |id| match key.as_deref() {
            Some(key) => fetch_generation_cost(key, id),
            None => Err("no OpenRouter API key configured".to_string()),
        });
    // Both kinds of fresh entry go down under one lock: a session that mixes
    // routes produces both, and two separate locked writes would leave a window
    // where only half of it had been recorded.
    store_cache(&fresh_receipts, &fresh_metered, None);
    calls
}

/// Pure core of [`price_ledger`]: the pricing decision for each call, with the
/// receipt lookup injected so the accounting is testable without a network.
///
/// Two rules carried over from the session-scalar era, both load-bearing:
///
/// * **A repeated generation id is one call, not two.** dsh re-emits the same
///   `responseId` across a retried step; paying twice for one generation would
///   inflate the total, so a duplicate is dropped from the ledger outright
///   rather than priced at zero (which would misreport it as free).
/// * **A price is recorded, not recomputed.** A call already in the cache keeps
///   the figure it was first given, whatever today's table says — see the module
///   docs on why the past must not be revalued.
fn price_ledger_with(
    session_id: &str,
    raw: &[RawCall],
    cache: &CostCache,
    mut receipt: impl FnMut(&str) -> Result<f64, String>,
) -> (
    Vec<PricedCall>,
    BTreeMap<String, f64>,
    BTreeMap<String, MeteredPrice>,
) {
    let mut fresh_receipts = BTreeMap::new();
    let mut fresh_metered = BTreeMap::new();
    let mut seen_ids = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(raw.len());

    for call in raw {
        if let Some(id) = &call.generation_id {
            if !seen_ids.insert(id.clone()) {
                continue;
            }
        }
        let (usd, basis, peak) = if is_table_priced(&call.provider) {
            // No session id and no seq are the same fact: this call has no
            // stable address, so it is priced live and never written down.
            let cache_key = (!session_id.is_empty())
                .then(|| call.seq.map(|seq| metered_key(session_id, seq)))
                .flatten();
            let frozen = cache_key
                .as_ref()
                .and_then(|k| cache.metered.get(k))
                .copied();
            let price = frozen.or_else(|| {
                let price = rate_price(&MeteredCall {
                    provider: call.provider.clone(),
                    model: call.model.clone(),
                    seq: call.seq,
                    at_ms: call.at_ms,
                    input_tokens: call.input_tokens,
                    cache_read_tokens: call.cache_read_tokens,
                    output_tokens: call.output_tokens,
                })?;
                // Unknown models are deliberately not frozen: nothing was
                // priced, so there is nothing to hold still.
                if let Some(k) = cache_key {
                    fresh_metered.insert(k, price);
                }
                Some(price)
            });
            // Only DeepSeek has a peak schedule; a flat-rate route has no tier.
            let tier = |p: MeteredPrice| (call.provider == DEEPSEEK_OFFICIAL).then_some(p.peak);
            match price {
                Some(p) => (Some(p.usd), Some(PriceBasis::Table), tier(p)),
                None => (None, None, None),
            }
        } else if call.provider == OPENROUTER {
            match call.generation_id.as_deref() {
                Some(id) => match cache.costs.get(id) {
                    Some(usd) => (Some(*usd), Some(PriceBasis::Receipt), None),
                    None => match receipt(id) {
                        Ok(usd) => {
                            fresh_receipts.insert(id.to_string(), usd);
                            (Some(usd), Some(PriceBasis::Receipt), None)
                        }
                        // A fresh generation 404s for some minutes before the
                        // record exists; only successes are cached, so a later
                        // visit re-asks and fills the gap in.
                        Err(_) => (None, None, None),
                    },
                },
                None => (None, None, None),
            }
        } else {
            // A route with no cost API and no published list. Counted, never
            // guessed at.
            (None, None, None)
        };

        out.push(PricedCall {
            at_ms: call.at_ms,
            provider: call.provider.clone(),
            model: call.model.clone(),
            input_tokens: call.input_tokens,
            cache_read_tokens: call.cache_read_tokens,
            cache_write_tokens: call.cache_write_tokens,
            output_tokens: call.output_tokens,
            usd,
            basis,
            peak,
        });
    }
    (out, fresh_receipts, fresh_metered)
}

// ── Per-session spend, for the roster ────────────────────────────────────────
//
// The session list polls every few seconds and asks nothing of the network. So
// the card's cost figure cannot be computed on demand — it is *looked up*, from
// a total the ledger wrote down the last time anything else had reason to price
// the session. The trade is explicit: the number on a card is what the session
// had cost as of the last pricing, and a session that just ran a turn shows its
// previous figure until one refresh catches up.

/// Process-local memo of the `sessions` map, reloaded only when the cache file
/// changes on disk.
///
/// Without this the roster reads (and parses) the whole cost cache — receipts,
/// frozen metered prices and all — every few seconds, to use a few dozen bytes
/// of it. The mtime gate makes a poll free when nothing has been priced since
/// the last one, which is the overwhelmingly common case.
static SPEND_MEMO: std::sync::Mutex<
    Option<(std::time::SystemTime, BTreeMap<String, SessionSpend>)>,
> = std::sync::Mutex::new(None);

/// Every session's recorded spend. No RPC, no network, usually no file read.
pub fn all_session_spend() -> BTreeMap<String, SessionSpend> {
    let Some(path) = cache_path() else {
        return BTreeMap::new();
    };
    let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
    let mut memo = SPEND_MEMO
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let (Some(mtime), Some((seen, map))) = (mtime, memo.as_ref()) {
        if *seen == mtime {
            return map.clone();
        }
    }
    let map = load_cache().sessions.clone();
    if let Some(mtime) = mtime {
        *memo = Some((mtime, map.clone()));
    }
    map
}

/// Re-price one session and write its total down.
///
/// This is the expensive half — a full history walk, and possibly receipt
/// lookups — so callers are expected to invoke it for **one** session at a time
/// and only when [`spend_is_current`] says the session has moved since it was
/// last priced.
///
/// `updated_ms` and `output_tokens` are the roster's two readings at the moment
/// of the call; they are written down alongside the figure so the next scan can
/// tell whether anything has happened since — see
/// [`SessionSpend::priced_at_output_tokens`].
pub fn refresh_session_spend(
    uri: &str,
    updated_ms: i64,
    output_tokens: u64,
) -> Result<SessionSpend, String> {
    let calls = dsh_session_calls_for_pricing(uri)?;
    let cost = fold_session_cost(&calls);
    let spend = SessionSpend {
        usd: cost.total_usd,
        priced_calls: cost.priced_calls,
        // Both kinds of gap are "money we know is missing from this figure";
        // the card has one line to say so, and the panel has the detail.
        unpriced_calls: cost.unpriced_calls + cost.unpriceable_calls,
        priced_at_updated_ms: updated_ms,
        priced_at_output_tokens: output_tokens,
    };
    if let Some(id) = crate::dsh_source::DshSource::session_id_of(uri) {
        store_cache(&BTreeMap::new(), &BTreeMap::new(), Some((id, spend)));
    }
    Ok(spend)
}

/// Is `spend` still current for a session the roster reports at `updated_ms`
/// with `output_tokens` generated so far?
///
/// Both readings have to be unmoved. `updatedAt` alone misses everything that
/// happens *inside* a turn (it is stamped once, when the prompt goes in), and
/// output tokens alone would miss a turn that generated nothing at all.
///
/// Absent means never priced, which is stale by definition.
pub fn spend_is_current(spend: Option<&SessionSpend>, updated_ms: i64, output_tokens: u64) -> bool {
    spend.is_some_and(|s| {
        s.priced_at_updated_ms >= updated_ms && s.priced_at_output_tokens >= output_tokens
    })
}

/// Real spend for a `dsh://` session URI — the ledger, folded.
pub fn dsh_session_cost(uri: &str) -> Result<DshSessionCost, String> {
    let calls = dsh_session_calls(uri)?;
    let mut cost = fold_session_cost(&calls);
    // Name the exact line to write when the only thing standing between the user
    // and a number is an unconfigured key. A desktop-launched dsh inherits the
    // app's environment, which has no shell profile in it, so the file is the
    // option that actually works there — and it is keyed by the env-var name,
    // not by "openrouter".
    if cost.unpriced_calls > 0 && openrouter_api_key().is_none() {
        let hint = "no OpenRouter API key configured — add a line \
                    `OPENROUTER_API_KEY: <key>` to ~/.dsh/.credentials.yaml \
                    (or export that variable before launching)";
        cost.note = if cost.note.is_empty() {
            hint.to_string()
        } else {
            format!("{}; {hint}", cost.note)
        };
    }
    Ok(cost)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Two model calls plus noise, shaped like the real log: the `assistant/chunk`
    /// finish frame carries the same id as its `assistant/message`, and a step can
    /// repeat an id.
    fn recorded_events() -> Vec<Value> {
        vec![
            json!({"type": "user/message", "data": {"message": {"role": "user"}}}),
            json!({"type": "assistant/chunk", "data": {"chunk": {
                "type": "finish",
                "replayState": {"provider": "openrouter", "responseId": "gen-1"}
            }}}),
            json!({"type": "assistant/message", "data": {"message": {
                "role": "assistant",
                "source": {
                    "kind": "model",
                    "provider": "openrouter",
                    "model": "anthropic/claude-haiku-4.5",
                    "replayState": {"responseId": "gen-1"}
                }
            }}}),
            // A duplicate of the same generation — must not be counted twice.
            json!({"type": "assistant/message", "data": {"message": {
                "source": {
                    "kind": "model",
                    "provider": "openrouter",
                    "model": "anthropic/claude-haiku-4.5",
                    "replayState": {"responseId": "gen-1"}
                }
            }}}),
            json!({"type": "assistant/message", "data": {"message": {
                "source": {
                    "kind": "model",
                    "provider": "deepseek-official",
                    "model": "deepseek-chat",
                    "replayState": {"responseId": "gen-2"}
                }
            }}}),
            // A Fleet-injected instruction message: durable, but not a model call.
            json!({"type": "user/message", "data": {"message": {
                "source": {"kind": "agent-instructions"}
            }}}),
        ]
    }

    #[test]
    fn extracts_one_ref_per_model_call_and_dedupes() {
        let refs = generation_refs(&recorded_events());
        assert_eq!(
            refs,
            vec![
                GenerationRef {
                    id: "gen-1".into(),
                    provider: "openrouter".into(),
                    model: "anthropic/claude-haiku-4.5".into(),
                },
                GenerationRef {
                    id: "gen-2".into(),
                    provider: "deepseek-official".into(),
                    model: "deepseek-chat".into(),
                },
            ],
            "one ref per distinct responseId, chunk frames and non-model sources ignored"
        );
    }

    /// One `assistant/message` source copied verbatim off the wire from a
    /// current dsh session (`session-edde1334-…`, read through
    /// `POST /api/session.history`).
    ///
    /// dsh wrapped the adapter's response record in a replay *envelope*: what
    /// used to sit directly on `replayState` now sits on `replayState.response`,
    /// alongside a `blocks` array. The installed package types it as
    /// `interface ReplayEnvelope { response: unknown; blocks?: readonly unknown[] }`
    /// (`@deepseek-ai/dsh-llm/lib/types/types.d.ts`), and the payload inside
    /// carries `version: 2` where the old flat one carried `version: 1`.
    fn v2_envelope_event() -> Value {
        json!({"type": "assistant/message", "data": {
            "turn": 1,
            "step": 1,
            "usage": {"inputTokens": 3, "outputTokens": 14, "cacheWriteTokens": 15069},
            "message": {
                "role": "assistant",
                "id": "msg-v2",
                "source": {
                    "kind": "model",
                    "provider": "openrouter",
                    "model": "anthropic/claude-haiku-4.5",
                    "replayState": {
                        "response": {
                            "kind": "pi-ai",
                            "version": 2,
                            "api": "openai-completions",
                            "provider": "openrouter",
                            "model": "anthropic/claude-haiku-4.5",
                            "responseId": "gen-1787026253-Te7maM1es7yqmeDdhUS6",
                            "stopReason": "stop"
                        },
                        "blocks": [{"type": "text"}]
                    }
                }
            }
        }})
    }

    /// The regression: every session dsh writes now uses the v2 envelope, so
    /// reading only the flat v1 path priced nothing and the panel said "no model
    /// calls" for all of them.
    ///
    /// Measured on a real install: of 64 sessions, 35 were v1 (priced fine — one
    /// summed to $0.0048613 through the live OpenRouter API) and 14 were v2 with
    /// a real `gen-…` id that Fleet could not see. The v2 ones were the newest,
    /// which is why every session the user opened looked unpriced.
    #[test]
    fn extracts_the_id_from_the_v2_replay_envelope() {
        let refs = generation_refs(&[v2_envelope_event()]);
        assert_eq!(
            refs,
            vec![GenerationRef {
                id: "gen-1787026253-Te7maM1es7yqmeDdhUS6".into(),
                provider: "openrouter".into(),
                model: "anthropic/claude-haiku-4.5".into(),
            }],
            "a current dsh session's generation id lives at \
             replayState.response.responseId"
        );
    }

    /// Both shapes coexist on one machine — a fix that only reads v2 would stop
    /// pricing the sessions that used to work.
    #[test]
    fn extracts_ids_from_both_replay_shapes_in_one_log() {
        let mut events = recorded_events();
        events.push(v2_envelope_event());
        let ids: Vec<String> = generation_refs(&events).into_iter().map(|r| r.id).collect();
        assert_eq!(
            ids,
            vec!["gen-1", "gen-2", "gen-1787026253-Te7maM1es7yqmeDdhUS6"],
            "old flat sessions must keep pricing alongside the new envelope"
        );
    }

    /// One `deepseek-official` `assistant/message`, verbatim off the wire (the
    /// probe session run against dsh's built-in route). Note what is *not* here:
    /// no `replayState`, so no id — which is why these calls need a table rather
    /// than a receipt.
    fn official_event(at_ms: i64, model: &str, input: u64, cache_read: u64, output: u64) -> Value {
        json!({
            "type": "assistant/message",
            "seq": 20,
            "time": at_ms,
            "data": {
                "turn": 1,
                "step": 1,
                "usage": {
                    "inputTokens": input,
                    "outputTokens": output,
                    "cacheReadTokens": cache_read
                },
                "message": {
                    "role": "assistant",
                    "id": "msg-official",
                    "source": {
                        "kind": "model",
                        "provider": "deepseek-official",
                        "model": model
                    }
                }
            }
        })
    }

    /// The session id the metered tests price against, so their frozen keys are
    /// namespaced the same way the real entry point namespaces them.
    const TEST_SESSION: &str = "session-test";

    /// A [`MeteredCall`] as the ledger sees it, so the published-rate tests can
    /// keep expressing themselves in the rate table's own vocabulary.
    fn raw_of(c: &MeteredCall) -> RawCall {
        RawCall {
            seq: c.seq,
            at_ms: c.at_ms,
            provider: c.provider.clone(),
            model: c.model.clone(),
            // The absence of a receipt id is what makes these table-priced.
            generation_id: None,
            input_tokens: c.input_tokens,
            cache_read_tokens: c.cache_read_tokens,
            cache_write_tokens: 0,
            output_tokens: c.output_tokens,
        }
    }

    /// Price against `cache` with no network available: the table path never
    /// needs one, and a test that quietly reached for it would not be measuring
    /// what it claims to.
    fn ledger(
        session: &str,
        cache: &CostCache,
        calls: &[MeteredCall],
    ) -> (Vec<PricedCall>, BTreeMap<String, MeteredPrice>) {
        let raw: Vec<RawCall> = calls.iter().map(raw_of).collect();
        let (out, _, fresh) = price_ledger_with(session, &raw, cache, |id| {
            panic!("the table path must not reach for a receipt: {id}")
        });
        (out, fresh)
    }

    /// `(total, peak calls, off-peak calls, unpriced calls)` with a cold cache —
    /// what most of these tests want, since they are checking the published-rate
    /// arithmetic rather than the freeze.
    fn priced(calls: &[MeteredCall]) -> (f64, u32, u32, u32) {
        let (out, _) = ledger(TEST_SESSION, &CostCache::default(), calls);
        let total: f64 = out.iter().filter_map(|c| c.usd).sum();
        let count = |f: fn(&PricedCall) -> bool| out.iter().filter(|c| f(c)).count() as u32;
        (
            total,
            count(|c| c.peak == Some(true)),
            count(|c| c.peak == Some(false)),
            count(|c| c.usd.is_none()),
        )
    }

    /// 2026-08-18 19:47:32 UTC, a Tuesday — the probe call's real timestamp.
    /// Off-peak.
    const OFF_PEAK_MS: i64 = 1_787_082_452_518;
    /// Same Tuesday, 03:00 UTC. Inside the 01:00–04:00 peak window.
    const PEAK_MS: i64 = 1_787_022_000_000;

    #[test]
    fn extracts_official_calls_with_their_tokens_and_timestamp() {
        let calls = metered_calls(&[
            official_event(OFF_PEAK_MS, "deepseek-v4-flash", 12938, 0, 1),
            // Another provider's call must not be swept in — it is priced by
            // receipt, and counting it here would double-charge the session.
            v2_envelope_event(),
        ]);
        assert_eq!(
            calls,
            vec![MeteredCall {
                provider: "deepseek-official".into(),
                model: "deepseek-v4-flash".into(),
                seq: Some(20),
                at_ms: OFF_PEAK_MS,
                input_tokens: 12938,
                cache_read_tokens: 0,
                output_tokens: 1,
            }],
            "only the fixed-price route's calls, with the event's own timestamp"
        );
    }

    #[test]
    fn prices_off_peak_at_half_the_peak_rate() {
        // 1M cache-miss input + 1M output on flash, so the arithmetic is the
        // published rate itself: peak 0.30 + 1.20 = 1.50, off-peak half of that.
        let call = |at_ms| MeteredCall {
            provider: "deepseek-official".into(),
            model: "deepseek-flash".into(),
            seq: Some(20),
            at_ms,
            input_tokens: 1_000_000,
            cache_read_tokens: 0,
            output_tokens: 1_000_000,
        };
        let (peak_total, peak_n, off_n, unknown) = priced(&[call(PEAK_MS)]);
        assert!(
            (peak_total - 1.50).abs() < 1e-9,
            "peak flash 1M in + 1M out must be $1.50, got {peak_total}"
        );
        assert_eq!((peak_n, off_n, unknown), (1, 0, 0));

        let (off_total, peak_n, off_n, _) = priced(&[call(OFF_PEAK_MS)]);
        assert!(
            (off_total - 0.75).abs() < 1e-9,
            "off-peak is exactly half — $0.75 expected, got {off_total}"
        );
        assert_eq!((peak_n, off_n), (0, 1));
    }

    #[test]
    fn prices_the_three_token_classes_separately() {
        // Cache hits are an order of magnitude cheaper than misses, so folding
        // them together would overstate a cache-heavy session by ~30×.
        let (total, _, off_n, _) = priced(&[MeteredCall {
            provider: "deepseek-official".into(),
            model: "deepseek-v4-pro".into(),
            seq: Some(20),
            at_ms: OFF_PEAK_MS,
            input_tokens: 1_000_000,
            cache_read_tokens: 1_000_000,
            output_tokens: 1_000_000,
        }]);
        // Off-peak pro: 0.66 miss + 0.022 hit + 1.98 out.
        assert!(
            (total - 2.662).abs() < 1e-9,
            "expected 0.66 + 0.022 + 1.98 = $2.662, got {total}"
        );
        assert_eq!(off_n, 1);
    }

    /// The cut-over constant sits exactly on 12:00 Beijing time, on a Monday.
    ///
    /// Checked through `is_peak`, which already owns the UTC+8 shift, rather
    /// than by re-deriving the arithmetic: the last instant before the constant
    /// is inside the 09:00–12:00 Beijing weekday peak and the constant itself is
    /// not, which can only be true if the local clock ticks from 11:59:59.999 to
    /// 12:00:00.000 right there — and being in a *weekday* window at all pins
    /// the day to Mon–Fri. An off-by-one-hour constant (a forgotten DST fudge,
    /// say) fails both halves.
    #[test]
    fn the_pro_cutover_lands_on_1200_beijing_on_a_weekday() {
        assert!(
            is_peak(PRO_ROUTED_TO_FLASH_MS - 1),
            "the instant before the cut-over must still be inside the 09:00–12:00 \
             Beijing weekday peak"
        );
        assert!(
            !is_peak(PRO_ROUTED_TO_FLASH_MS),
            "12:00 Beijing is the first off-peak millisecond of the midday break"
        );
        // Mon = 1 … Sun = 7, on DeepSeek's own clock — same shift `is_peak` uses.
        let local_ms = PRO_ROUTED_TO_FLASH_MS + 8 * 3_600_000;
        let weekday = (local_ms.div_euclid(86_400_000) + 3).rem_euclid(7) + 1;
        assert_eq!(weekday, 1, "2026-09-14 is a Monday");
    }

    /// Pro's rate row follows the published date, and only Pro's does.
    ///
    /// The gate is on the timestamp rather than the model id on purpose, so
    /// this holds whichever name a post-cut-over event reports itself under.
    #[test]
    fn only_pro_switches_rows_at_the_cutover() {
        let row = |m, t| rates_for(m, t).expect("rated").model;
        assert_eq!(
            row("deepseek-v4-pro", PRO_ROUTED_TO_FLASH_MS - 1),
            "deepseek-v4-pro"
        );
        assert_eq!(
            row("deepseek-v4-pro", PRO_ROUTED_TO_FLASH_MS),
            "deepseek-flash"
        );
        // Everything else is date-independent: the flash ids were already
        // aligned when V4.1 landed, and an unknown id stays unknown.
        for id in [
            "deepseek-flash",
            "deepseek-v4-flash",
            "deepseek-v4-flash-vision-exp",
        ] {
            assert_eq!(
                row(id, PRO_ROUTED_TO_FLASH_MS - 1),
                row(id, PRO_ROUTED_TO_FLASH_MS)
            );
        }
        assert!(rates_for("deepseek-v5-unreleased", PRO_ROUTED_TO_FLASH_MS).is_none());
    }

    /// The money actually moves at the cut-over: the same Pro call costs 3.5×
    /// less the day after.
    ///
    /// Both instants are 12:00 Beijing and both are off-peak — the day before is
    /// a Sunday (the whole weekend is off-peak) and the cut-over itself is the
    /// first off-peak millisecond of Monday's midday break — so the only thing
    /// that differs between them is the rate row, not the peak multiplier.
    #[test]
    fn a_pro_call_after_the_cutover_is_billed_at_flash_rates() {
        let call = |at_ms| MeteredCall {
            provider: "deepseek-official".into(),
            model: "deepseek-v4-pro".into(),
            seq: Some(20),
            at_ms,
            input_tokens: 1_000_000,
            cache_read_tokens: 1_000_000,
            output_tokens: 1_000_000,
        };

        // Sunday 2026-09-13 12:00 Beijing, one day before the cut-over.
        let (before, _, off_n, _) = priced(&[call(PRO_ROUTED_TO_FLASH_MS - 86_400_000)]);
        assert_eq!(off_n, 1, "the weekend is off-peak");
        // Off-peak pro: 0.66 miss + 0.022 hit + 1.98 out.
        assert!(
            (before - 2.662).abs() < 1e-9,
            "before the cut-over Pro is still Pro: expected $2.662, got {before}"
        );

        let (after, _, off_n, _) = priced(&[call(PRO_ROUTED_TO_FLASH_MS)]);
        assert_eq!(off_n, 1, "12:00 Beijing is off-peak");
        // Off-peak flash: 0.15 miss + 0.003 hit + 0.60 out.
        assert!(
            (after - 0.753).abs() < 1e-9,
            "from the cut-over Pro bills at Flash rates: expected $0.753, got {after}"
        );
    }

    #[test]
    fn an_unknown_model_is_counted_not_estimated() {
        let (total, peak_n, off_n, unknown) = priced(&[MeteredCall {
            provider: "deepseek-official".into(),
            model: "deepseek-v5-unreleased".into(),
            seq: Some(20),
            at_ms: OFF_PEAK_MS,
            input_tokens: 1_000_000,
            cache_read_tokens: 0,
            output_tokens: 1_000_000,
        }]);
        assert_eq!(
            (total, peak_n, off_n, unknown),
            (0.0, 0, 0, 1),
            "a model the table does not know must not be guessed at"
        );
    }

    /// The two retired flash aliases price identically to `deepseek-flash`.
    ///
    /// Dropping them from the table would be safe (they would land in `unknown`
    /// rather than be guessed at) but would under-report every session that used
    /// them — and this machine's dsh default still names `-vision-exp`. Holding
    /// them at their *old*, dearer numbers would be worse still: DeepSeek serves
    /// both names off V4.1 Flash now and bills them at the Flash price, so the
    /// panel would overstate them by about a third.
    #[test]
    fn the_retired_flash_aliases_are_priced_at_v41_flash_rates() {
        for model in ["deepseek-v4-flash", "deepseek-v4-flash-vision-exp"] {
            let (total, peak_n, off_n, unknown) = priced(&[MeteredCall {
                provider: "deepseek-official".into(),
                model: model.into(),
                seq: Some(20),
                at_ms: PEAK_MS,
                input_tokens: 1_000_000,
                cache_read_tokens: 1_000_000,
                output_tokens: 1_000_000,
            }]);
            // Peak flash: 0.30 miss + 0.006 hit + 1.20 out.
            assert!(
                (total - 1.506).abs() < 1e-9,
                "{model}: expected 0.30 + 0.006 + 1.20 = $1.506, got {total}"
            );
            assert_eq!((peak_n, off_n, unknown), (1, 0, 0), "{model}");
        }
    }

    /// The window boundaries themselves, since an off-by-one hour would misprice
    /// every call in a whole hour by 2×.
    #[test]
    fn peak_window_covers_exactly_0104_and_0610_utc() {
        let at = |hour: i64| hour * 3_600_000;
        for h in [1, 2, 3, 6, 7, 8, 9] {
            assert!(is_peak(at(h)), "{h:02}:00 UTC is peak");
        }
        for h in [0, 4, 5, 10, 11, 16, 23] {
            assert!(!is_peak(at(h)), "{h:02}:00 UTC is off-peak");
        }
    }

    /// The published window is Monday–Friday, so the same clock hour on a
    /// Saturday is off-peak. Reading the hour alone bills 14 hours a week at
    /// 2× the real rate, and miscounts the same calls in the peak/off-peak
    /// tally the panel prints.
    #[test]
    fn the_weekend_is_off_peak_at_every_hour() {
        // Saturday 2026-08-22 02:00 UTC — inside the 01:00–04:00 hour band.
        assert!(
            !is_peak(1_787_364_000_000),
            "Saturday 02:00 UTC is off-peak: the window is Mon–Fri"
        );
        // Saturday 2026-08-22 07:00 UTC — inside the 06:00–10:00 hour band.
        assert!(
            !is_peak(1_787_382_000_000),
            "Saturday 07:00 UTC is off-peak"
        );
        // Sunday 2026-08-23 09:00 UTC.
        assert!(!is_peak(1_787_475_600_000), "Sunday 09:00 UTC is off-peak");
        // The bracketing weekdays must stay peak, or the fix has over-reached:
        // Friday 2026-08-21 09:00 UTC and Monday 2026-08-24 01:00 UTC.
        assert!(is_peak(1_787_302_800_000), "Friday 09:00 UTC is peak");
        assert!(is_peak(1_787_533_200_000), "Monday 01:00 UTC is peak");
    }

    /// A cache file written before the metered map existed must still load, or
    /// the upgrade throws away every OpenRouter receipt the user had paid to
    /// look up — and `load_cache` treats an unreadable file as empty, so the
    /// loss would be silent.
    #[test]
    fn a_cache_file_predating_the_metered_map_still_loads() {
        let cache: CostCache =
            serde_json::from_str(r#"{"costs":{"gen-1":0.5}}"#).expect("old shape must parse");
        assert_eq!(cache.costs.get("gen-1"), Some(&0.5));
        assert!(cache.metered.is_empty(), "absent map reads as empty");
    }

    /// Both maps survive a write/read round trip under their own keys. They are
    /// deliberately separate: Fleet's synthesised `session:seq` keys and the
    /// provider's own `gen-…` ids must not be able to collide.
    #[test]
    fn both_cache_maps_round_trip_under_separate_keys() {
        let mut cache = CostCache::default();
        cache.costs.insert("gen-1".into(), 0.5);
        cache.metered.insert(
            metered_key(TEST_SESSION, 20),
            MeteredPrice {
                usd: 1.76,
                peak: true,
            },
        );
        let text = serde_json::to_string(&cache).expect("serialize");
        let back: CostCache = serde_json::from_str(&text).expect("deserialize");
        assert_eq!(back.costs, cache.costs);
        assert_eq!(back.metered, cache.metered);
    }

    /// One flash call, 1M cache-miss input + 1M output, on Saturday
    /// 2026-08-22 02:00 UTC. Today's table prices it off-peak at $0.75; the
    /// same call was priced at peak, and at the dearer pre-V4.1 rates, $1.76,
    /// before the Mon–Fri rule and the V4.1 price cut landed.
    fn weekend_call(seq: Option<i64>) -> MeteredCall {
        MeteredCall {
            provider: "deepseek-official".into(),
            model: "deepseek-flash".into(),
            seq,
            at_ms: 1_787_364_000_000,
            input_tokens: 1_000_000,
            cache_read_tokens: 0,
            output_tokens: 1_000_000,
        }
    }

    /// The freeze contract. A call priced once keeps that price when the rates
    /// or the peak schedule move under it.
    ///
    /// Without this the panel is not reporting what a session cost — it is
    /// revaluing it at today's prices every time it is opened, which is exactly
    /// what the Mon–Fri weekend fix silently did to every past weekend session
    /// the moment it landed. The receipt half of this module has always behaved
    /// this way (an invoice does not change); this is the table half catching up.
    #[test]
    fn a_priced_call_keeps_the_price_it_was_first_given() {
        let mut cache = CostCache::default();
        cache.metered.insert(
            metered_key(TEST_SESSION, 20),
            MeteredPrice {
                usd: 1.76,
                peak: true,
            },
        );
        let (out, fresh) = ledger(TEST_SESSION, &cache, &[weekend_call(Some(20))]);
        let usd = out[0].usd.expect("frozen price");
        assert!(
            (usd - 1.76).abs() < 1e-9,
            "the frozen price must survive a rule change: expected $1.76, got \
             {usd} (today's table would say $0.75)"
        );
        assert_eq!(
            out[0].peak,
            Some(true),
            "the tier freezes with the money — recomputing it would let the \
             panel's peak/off-peak line contradict the total beside it"
        );
        assert!(
            fresh.is_empty(),
            "nothing was priced anew, so nothing is owed to the cache"
        );
    }

    /// A first pricing must come back out to be written down, or the freeze
    /// never takes hold and every visit re-prices from scratch.
    #[test]
    fn a_first_pricing_is_handed_back_to_be_written_down() {
        let (out, fresh) = ledger(
            TEST_SESSION,
            &CostCache::default(),
            &[weekend_call(Some(20))],
        );
        assert!(
            (out[0].usd.expect("priced") - 0.75).abs() < 1e-9,
            "priced at today's table"
        );
        assert_eq!(
            fresh.get(&metered_key(TEST_SESSION, 20)),
            Some(&MeteredPrice {
                usd: 0.75,
                peak: false
            }),
            "the computed price is owed to the cache under its session:seq key"
        );
    }

    /// A call with no `seq` has no stable address, so it is priced live and
    /// never written down — a cache entry nothing could ever look up again is
    /// worse than none, since the next session's `seq` would collide with it.
    #[test]
    fn a_call_with_no_seq_is_priced_but_not_cached() {
        let (out, fresh) = ledger(TEST_SESSION, &CostCache::default(), &[weekend_call(None)]);
        assert!((out[0].usd.expect("priced") - 0.75).abs() < 1e-9);
        assert_eq!(out[0].peak, Some(false));
        assert!(fresh.is_empty(), "unaddressable, so uncacheable");
    }

    /// The same guard for the other half of the key: an unrecognised URI yields
    /// no session id, and an empty one would pool unrelated sessions together.
    #[test]
    fn an_empty_session_id_caches_nothing() {
        let (out, fresh) = ledger("", &CostCache::default(), &[weekend_call(Some(20))]);
        assert!((out[0].usd.expect("priced") - 0.75).abs() < 1e-9);
        assert!(fresh.is_empty(), "no session id, no keyspace");
    }

    /// A weekend call must be charged the off-peak half, not just counted as
    /// off-peak — the tally and the dollar figure come off the same flag.
    #[test]
    fn a_weekend_call_is_billed_at_the_off_peak_half() {
        let (total, peak_n, off_n, _) = priced(&[MeteredCall {
            provider: "deepseek-official".into(),
            model: "deepseek-flash".into(),
            seq: Some(20),
            // Saturday 2026-08-22 02:00 UTC.
            at_ms: 1_787_364_000_000,
            input_tokens: 1_000_000,
            cache_read_tokens: 0,
            output_tokens: 1_000_000,
        }]);
        assert!(
            (total - 0.75).abs() < 1e-9,
            "weekend flash 1M in + 1M out is off-peak $0.75, got {total}"
        );
        assert_eq!((peak_n, off_n), (0, 1));
    }

    /// A priced ledger row, for the fold's arithmetic.
    fn row(
        provider: &str,
        usd: Option<f64>,
        basis: Option<PriceBasis>,
        peak: Option<bool>,
    ) -> PricedCall {
        PricedCall {
            at_ms: OFF_PEAK_MS,
            provider: provider.into(),
            model: "m".into(),
            input_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
            usd,
            basis,
            peak,
        }
    }

    /// A session that used both routes must have its two totals added, each
    /// counted once — the failure this guards is a double charge or a lost half.
    #[test]
    fn folding_sums_both_routes_without_double_counting() {
        let cost = fold_session_cost(&[
            row(OPENROUTER, Some(0.02), Some(PriceBasis::Receipt), None),
            row(OPENROUTER, Some(0.03), Some(PriceBasis::Receipt), None),
            row(OPENROUTER, None, None, None),
            row(
                DEEPSEEK_OFFICIAL,
                Some(0.10),
                Some(PriceBasis::Table),
                Some(true),
            ),
            row(
                DEEPSEEK_OFFICIAL,
                Some(0.09),
                Some(PriceBasis::Table),
                Some(false),
            ),
            row(
                DEEPSEEK_OFFICIAL,
                Some(0.06),
                Some(PriceBasis::Table),
                Some(false),
            ),
        ]);
        let total = cost.total_usd.expect("both routes priced something");
        assert!(
            (total - 0.30).abs() < 1e-9,
            "0.05 receipt + 0.25 table, got {total}"
        );
        assert_eq!(cost.priced_calls, 5, "2 by receipt + 3 by table");
        assert_eq!(cost.table_priced_calls, 3);
        assert_eq!(cost.unpriced_calls, 1, "the receipt gap is untouched");
        assert!(
            cost.note.contains("could not be priced") && cost.note.contains("1 peak / 2 off-peak"),
            "both stories must survive the fold: {}",
            cost.note
        );
    }

    /// The common case for a DeepSeek-official-only session: there is no receipt
    /// total at all, so the table total must become the total rather than being
    /// dropped next to a `None`.
    #[test]
    fn a_table_only_session_gets_a_total() {
        let cost = fold_session_cost(&[row(
            DEEPSEEK_OFFICIAL,
            Some(0.017),
            Some(PriceBasis::Table),
            Some(false),
        )]);
        assert_eq!(cost.total_usd, Some(0.017));
        assert_eq!(cost.priced_calls, 1);
        assert!(cost.note.contains("published rates"), "{}", cost.note);
    }

    /// A receipt-only session must not acquire a table story it does not have.
    #[test]
    fn a_receipt_only_session_says_nothing_about_the_table() {
        let cost = fold_session_cost(&[
            row(OPENROUTER, Some(0.05), Some(PriceBasis::Receipt), None),
            row("some-other-route", None, None, None),
        ]);
        assert_eq!(cost.total_usd, Some(0.05));
        assert_eq!(cost.table_priced_calls, 0);
        assert_eq!(
            cost.unpriceable_calls, 1,
            "a route with no cost API is unpriceable, not merely unpriced"
        );
        assert!(!cost.note.contains("published rates"), "{}", cost.note);
    }

    /// Nothing priced means no total — never `$0.00`, which would read as "this
    /// session was free" and is the whole failure this module exists to avoid.
    #[test]
    fn nothing_priced_yields_no_total_rather_than_zero() {
        let cost = fold_session_cost(&[row(OPENROUTER, None, None, None)]);
        assert_eq!(cost.total_usd, None);
        assert_eq!(cost.unpriced_calls, 1);
    }

    #[test]
    fn extraction_tolerates_a_log_with_nothing_to_price() {
        assert!(generation_refs(&[]).is_empty());
        assert!(generation_refs(&[json!({"type": "assistant/message", "data": {}})]).is_empty());
        assert!(
            generation_refs(&[json!({"type": "assistant/message", "data": {"message": {
                "source": {"kind": "model", "provider": "openrouter", "replayState": {}}
            }}})])
            .is_empty(),
            "a model message with no responseId is not billable to anything"
        );
    }

    #[test]
    fn total_cost_is_read_from_the_documented_field_in_usd() {
        let body = r#"{"data":{"id":"gen-1","total_cost":0.00123,"tokens_prompt":10}}"#;
        assert_eq!(parse_total_cost(body).unwrap(), 0.00123);
    }

    #[test]
    fn a_response_without_total_cost_is_an_error_not_a_zero() {
        // Pricing a call at $0 because the field moved would silently under-report
        // the session — the whole failure this module exists to avoid.
        assert!(parse_total_cost(r#"{"data":{"id":"gen-1"}}"#).is_err());
        assert!(parse_total_cost("not json").is_err());
    }

    #[test]
    fn the_ledger_prices_the_receipt_call_and_counts_the_rest() {
        let raw = raw_calls(&recorded_events());
        let (out, fresh, _) = price_ledger_with(TEST_SESSION, &raw, &CostCache::default(), |id| {
            assert_eq!(id, "gen-1", "only the openrouter call is priced");
            Ok(0.25)
        });
        assert_eq!(out.len(), 2, "the repeated gen-1 is one call, not two");
        let cost = fold_session_cost(&out);
        assert_eq!(cost.total_usd, Some(0.25));
        assert_eq!(cost.priced_calls, 1);
        assert_eq!(
            cost.unpriceable_calls, 1,
            "the deepseek call is on no published table — counted, not guessed"
        );
        assert_eq!(cost.unpriced_calls, 0);
        assert!(
            cost.note.contains("no cost API"),
            "the excluded call must be visible in the note: {}",
            cost.note
        );
        assert_eq!(fresh.get("gen-1"), Some(&0.25), "the new price is cached");
    }

    #[test]
    fn the_ledger_reuses_a_cached_receipt_and_never_refetches() {
        let raw = raw_calls(&recorded_events());
        let mut cache = CostCache::default();
        cache.costs.insert("gen-1".to_string(), 0.5);
        let (out, fresh, _) = price_ledger_with(TEST_SESSION, &raw, &cache, |id| {
            panic!("must not fetch a cached id: {id}");
        });
        assert_eq!(fold_session_cost(&out).total_usd, Some(0.5));
        assert!(fresh.is_empty(), "nothing new to write back");
    }

    /// A `/generation` lookup that fails leaves the call **unpriced**, not free:
    /// a fresh id 404s for some minutes, so only successes are cached and a later
    /// visit fills the gap in.
    #[test]
    fn a_failed_receipt_lookup_leaves_the_call_unpriced_not_zero() {
        let raw = vec![RawCall {
            seq: Some(1),
            at_ms: OFF_PEAK_MS,
            provider: OPENROUTER.into(),
            model: "m".into(),
            generation_id: Some("gen-x".into()),
            input_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
        }];
        let (out, fresh, _) = price_ledger_with(TEST_SESSION, &raw, &CostCache::default(), |_| {
            Err("HTTP 404".into())
        });
        assert_eq!(out[0].usd, None, "nothing priced → no number, not $0");
        let cost = fold_session_cost(&out);
        assert_eq!(cost.total_usd, None);
        assert_eq!(cost.unpriced_calls, 1);
        assert!(fresh.is_empty(), "only successful lookups are cached");
    }

    // --- cost cache memo, against a temp FLEET_HOME ---

    fn with_temp_fleet_home<T>(f: impl FnOnce(&PathBuf) -> T) -> T {
        let _guard = crate::session::fleet_home_lock();
        let base =
            std::env::temp_dir().join(format!("fleet-dsh-cost-memo-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join(".fleet")).unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        std::env::set_var("FLEET_HOME", &base);
        forget_cache_memo();
        let out = f(&base.join(".fleet").join(CACHE_FILE));
        match prev {
            Some(v) => std::env::set_var("FLEET_HOME", v),
            None => std::env::remove_var("FLEET_HOME"),
        }
        forget_cache_memo();
        let _ = std::fs::remove_dir_all(&base);
        out
    }

    #[test]
    fn unchanged_cost_cache_is_parsed_once() {
        with_temp_fleet_home(|path| {
            std::fs::write(path, r#"{"costs":{"gen-1":0.5}}"#).unwrap();
            let a = load_cache();
            let b = load_cache();
            assert_eq!(a.costs.get("gen-1"), Some(&0.5));
            assert!(
                std::sync::Arc::ptr_eq(&a, &b),
                "a second load of an unchanged file must reuse the first parse"
            );
        });
    }

    #[test]
    fn own_write_is_seen_by_the_next_load() {
        with_temp_fleet_home(|path| {
            std::fs::write(path, r#"{"costs":{"gen-1":0.5}}"#).unwrap();
            let _ = load_cache();
            let fresh = BTreeMap::from([("gen-2".to_string(), 0.25)]);
            store_cache(&fresh, &BTreeMap::new(), None);
            let after = load_cache();
            assert_eq!(after.costs.get("gen-1"), Some(&0.5));
            assert_eq!(after.costs.get("gen-2"), Some(&0.25));
        });
    }

    #[test]
    fn another_process_rewrite_is_seen_by_the_next_load() {
        with_temp_fleet_home(|path| {
            std::fs::write(path, r#"{"costs":{"gen-1":0.5}}"#).unwrap();
            let _ = load_cache();
            // A different length, so the stamp moves even if the mtime lands
            // in the same tick as the first write.
            std::fs::write(path, r#"{"costs":{"gen-1":0.5,"gen-3":1.0}}"#).unwrap();
            assert_eq!(load_cache().costs.get("gen-3"), Some(&1.0));
            std::fs::remove_file(path).unwrap();
            assert!(load_cache().costs.is_empty(), "a deleted file reads as empty");
        });
    }

    // --- key resolution, against a temp DSH_HOME ---

    fn with_temp_dsh_home<T>(f: impl FnOnce(&PathBuf) -> T) -> T {
        let _guard = crate::session::fleet_home_lock();
        let base = std::env::temp_dir().join(format!("fleet-dsh-cost-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let prev = std::env::var_os("DSH_HOME");
        std::env::set_var("DSH_HOME", &base);
        let out = f(&base);
        match prev {
            Some(v) => std::env::set_var("DSH_HOME", v),
            None => std::env::remove_var("DSH_HOME"),
        }
        let _ = std::fs::remove_dir_all(&base);
        out
    }

    #[test]
    fn key_comes_from_the_env_var_settings_yaml_names() {
        with_temp_dsh_home(|base| {
            // The shape on a real install.
            std::fs::write(
                base.join("settings.yaml"),
                "llm-pi-ai:\n  providers:\n    openrouter:\n      apiKeyEnv: FLEET_TEST_OR_KEY\n",
            )
            .unwrap();
            std::env::remove_var("FLEET_TEST_OR_KEY");
            assert_eq!(openrouter_api_key(), None, "named var unset → no key");

            std::env::set_var("FLEET_TEST_OR_KEY", "sk-or-test");
            assert_eq!(openrouter_api_key().as_deref(), Some("sk-or-test"));
            std::env::remove_var("FLEET_TEST_OR_KEY");
        });
    }

    /// The credential store is keyed by **environment-variable name**, not by
    /// provider name. Measured against a real `dsh web`: with
    /// `OPENROUTER_API_KEY: sk-…` in `$DSH_HOME/.credentials.yaml`,
    /// `credentials/describe` reports `{configured: true, source: "file"}`.
    /// A `openrouter: sk-…` entry is accepted by the file (it is a valid POSIX
    /// identifier) but nothing ever looks it up — measured too: the server still
    /// boots, the key is simply never used.
    #[test]
    fn key_comes_from_the_credentials_file_under_its_env_var_name() {
        with_temp_dsh_home(|base| {
            std::fs::write(
                base.join("settings.yaml"),
                "llm-pi-ai:\n  providers:\n    openrouter:\n      apiKeyEnv: FLEET_TEST_CRED_VAR\n",
            )
            .unwrap();
            std::env::remove_var("FLEET_TEST_CRED_VAR");

            // The provider-named form dsh never reads must NOT be picked up.
            std::fs::write(base.join(".credentials.yaml"), "openrouter: wrong-form\n").unwrap();
            assert_eq!(
                openrouter_api_key(),
                None,
                "a provider-named entry is not a credential dsh would use"
            );

            // The real form: the env-var name settings.yaml points at.
            std::fs::write(
                base.join(".credentials.yaml"),
                "FLEET_TEST_CRED_VAR: sk-from-file\n",
            )
            .unwrap();
            assert_eq!(openrouter_api_key().as_deref(), Some("sk-from-file"));
        });
    }

    /// The shipped credential document is **versioned**: `version: 1` with the
    /// keys nested under `refs:` (and durable plugin records under `records:`).
    /// Read off `@deepseek-ai/dsh-credentials-local` 0.1.2-rc.1 on 2026-09-06:
    /// its parser *rejects* the old flat layout outright — "uses the pre-release
    /// flat layout. Add `version: 1` and nest the existing entries under
    /// `refs:`" — and migrates the file in place on load. So on any live install
    /// the key is one level down, and a top-level lookup finds nothing.
    #[test]
    fn key_comes_from_the_versioned_refs_section() {
        with_temp_dsh_home(|base| {
            std::fs::write(
                base.join("settings.yaml"),
                "llm-pi-ai:\n  providers:\n    openrouter:\n      apiKeyEnv: FLEET_TEST_REFS_VAR\n",
            )
            .unwrap();
            std::env::remove_var("FLEET_TEST_REFS_VAR");

            // Exactly the shape dsh writes: version stamp, refs section, and a
            // records section it also keeps in the same document.
            std::fs::write(
                base.join(".credentials.yaml"),
                "version: 1\nrefs:\n  FLEET_TEST_REFS_VAR: sk-from-refs\n\
                 records:\n  client-connection/browser-session:\n    kind: grant\n",
            )
            .unwrap();
            assert_eq!(openrouter_api_key().as_deref(), Some("sk-from-refs"));
        });
    }

    #[test]
    fn key_falls_back_to_inline_settings_then_credentials() {
        with_temp_dsh_home(|base| {
            std::fs::write(
                base.join("settings.yaml"),
                "llm-pi-ai:\n  providers:\n    openrouter:\n      apiKey: inline-key\n",
            )
            .unwrap();
            assert_eq!(openrouter_api_key().as_deref(), Some("inline-key"));

            // No provider block at all: the lookup falls back to the
            // conventional env-var name, which is also the credential-file key.
            std::fs::write(base.join("settings.yaml"), "llm-pi-ai: {}\n").unwrap();
            std::fs::write(
                base.join(".credentials.yaml"),
                "OPENROUTER_API_KEY: cred-key\n",
            )
            .unwrap();
            assert_eq!(openrouter_api_key().as_deref(), Some("cred-key"));
        });
    }

    /// dsh 0.2.x keeps plugin config in the web profile's patch layer and
    /// deletes `settings.yaml` on first boot. The layer also carries entries
    /// with `!!js` expressions (the composed tree has them, e.g.
    /// `root: !!js dshHomePath('sessions')`), which must not sink the parse.
    #[test]
    fn key_env_name_comes_from_the_profile_patch_layer() {
        with_temp_dsh_home(|base| {
            let web = base.join("profiles").join("web");
            std::fs::create_dir_all(&web).unwrap();
            std::fs::write(
                web.join("cordis.patch.yml"),
                "# Your patch layer for this dsh profile\n\
                 - id: session-persistence-jsonl\n  config:\n    root: !!js dshHomePath('sessions')\n\
                 - id: llm-deepseek\n  name: \"@deepseek-ai/dsh-llm-deepseek-api-key\"\n  config:\n    apiKeyEnv: FLEET_TEST_PATCH_DS\n\
                 - id: llm-pi-ai\n  config:\n    providers:\n      openrouter:\n        apiKeyEnv: FLEET_TEST_PATCH_OR\n",
            )
            .unwrap();
            std::env::set_var("FLEET_TEST_PATCH_DS", "sk-ds-patch");
            std::env::set_var("FLEET_TEST_PATCH_OR", "sk-or-patch");
            assert_eq!(deepseek_api_key().as_deref(), Some("sk-ds-patch"));
            assert_eq!(openrouter_api_key().as_deref(), Some("sk-or-patch"));
            std::env::remove_var("FLEET_TEST_PATCH_DS");
            std::env::remove_var("FLEET_TEST_PATCH_OR");
        });
    }

    /// When both exist (a leftover `settings.yaml` from before the import),
    /// the patch layer is what dsh actually runs with, so it wins; a later
    /// entry with the same id overrides an earlier one.
    #[test]
    fn profile_patch_wins_over_a_leftover_settings_yaml() {
        with_temp_dsh_home(|base| {
            std::fs::write(base.join("settings.yaml"), "llm-deepseek:\n  apiKey: from-settings\n")
                .unwrap();
            let web = base.join("profiles").join("web");
            std::fs::create_dir_all(&web).unwrap();
            std::fs::write(
                web.join("cordis.patch.yml"),
                "- id: llm-deepseek\n  config:\n    apiKey: earlier-entry\n\
                 - id: llm-deepseek\n  config:\n    apiKey: from-patch\n",
            )
            .unwrap();
            std::env::remove_var("DEEPSEEK_API_KEY");
            assert_eq!(deepseek_api_key().as_deref(), Some("from-patch"));

            // A patch layer without the plugin falls through to the old file.
            std::fs::write(web.join("cordis.patch.yml"), "- id: locale\n  config: {}\n").unwrap();
            assert_eq!(deepseek_api_key().as_deref(), Some("from-settings"));
        });
    }

    #[test]
    fn an_unconfigured_install_yields_no_key_rather_than_an_error() {
        with_temp_dsh_home(|base| {
            // Exactly what ships: an empty credentials map, no provider settings.
            std::fs::write(base.join(".credentials.yaml"), "{}\n").unwrap();
            assert_eq!(openrouter_api_key(), None);
        });
    }

    fn abliteration_call(seq: i64, at_ms: i64, model: &str) -> MeteredCall {
        // Token split from a real `dsh headless` run on large-v2 (2026-10-29).
        MeteredCall {
            provider: ABLITERATION.into(),
            model: model.into(),
            seq: Some(seq),
            at_ms,
            input_tokens: 107,
            cache_read_tokens: 5440,
            output_tokens: 36,
        }
    }

    /// Flat rates, no off-peak halving, and no tier reported.
    #[test]
    fn abliteration_calls_are_priced_at_flat_rates_with_no_tier() {
        let (out, fresh) = ledger(
            TEST_SESSION,
            &CostCache::default(),
            &[
                abliteration_call(1, OFF_PEAK_MS, "abliterated-model-large-v2"),
                abliteration_call(2, PEAK_MS, "abliterated-model-large-v2"),
            ],
        );
        // 107 × $3 + 5440 × $0.30 + 36 × $5, per 1M tokens.
        let expected = (107.0 * 3.0 + 5440.0 * 0.30 + 36.0 * 5.0) / 1_000_000.0;
        for call in &out {
            assert!((call.usd.unwrap() - expected).abs() < 1e-12);
            assert_eq!(call.basis, Some(PriceBasis::Table));
            assert_eq!(call.peak, None);
        }
        assert_eq!(fresh.len(), 2, "table prices are frozen like DeepSeek's");

        let cost = fold_session_cost(&out);
        assert_eq!(cost.table_priced_calls, 2);
        assert_eq!(cost.note, "2 call(s) priced from Abliteration's published rates");
    }

    /// A model missing from the table is counted, never estimated.
    #[test]
    fn an_unknown_abliteration_model_is_not_priced() {
        let (total, _, _, unpriced) =
            priced(&[abliteration_call(1, OFF_PEAK_MS, "abliterated-model-xl")]);
        assert_eq!(total, 0.0);
        assert_eq!(unpriced, 1);
    }

    /// A session mixing routes keeps DeepSeek's tier counts honest.
    #[test]
    fn mixed_deepseek_and_abliteration_notes_stay_separate() {
        let mut deepseek = abliteration_call(2, PEAK_MS, "deepseek-flash");
        deepseek.provider = DEEPSEEK_OFFICIAL.into();
        let (out, _) = ledger(
            TEST_SESSION,
            &CostCache::default(),
            &[
                abliteration_call(1, OFF_PEAK_MS, "abliterated-model-large-flash"),
                deepseek,
            ],
        );
        let cost = fold_session_cost(&out);
        assert_eq!(cost.table_priced_calls, 2);
        assert_eq!(
            cost.note,
            "1 call(s) priced from DeepSeek's published rates (1 peak / 0 off-peak); \
             1 call(s) priced from Abliteration's published rates"
        );
    }
}
