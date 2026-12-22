//! USD cost calculation for Claude API usage.
//!
//! Ported from Claude Code's own implementation at
//! `claude-code-fork/src/utils/modelCost.ts`. Prices are hardcoded from
//! https://platform.claude.com/docs/en/about-claude/pricing and must be
//! kept in sync when new models ship.
//!
//! The formula is:
//!   (input_tokens / 1M)               * inputPrice
//! + (output_tokens / 1M)              * outputPrice
//! + (5m cache-write tokens / 1M)      * promptCacheWritePrice
//! + (1h cache-write tokens / 1M)      * promptCacheWrite1hPrice
//! + (cache_read_input_tokens / 1M)    * promptCacheReadPrice
//! + web_search_requests               * webSearchPrice
//!
//! Cache writes are billed by TTL: a 5-minute (`ephemeral_5m`) write costs
//! 1.25× the model's input rate, a 1-hour (`ephemeral_1h`) write costs 2×.
//! Claude Code opts into the 1-hour TTL, so in practice nearly every cache
//! write in a transcript is the 2× kind — pricing them all at 1.25× undercounts
//! spend. Verified against a real `claude -p --output-format json` probe
//! (2026-07-25): a Haiku 4.5 turn with 30057 `ephemeral_1h_input_tokens`
//! reported `total_cost_usd` exactly matching the 2× rate.

#[derive(Clone, Copy, Debug)]
pub struct ModelCosts {
    /// USD per 1M input tokens.
    pub input: f64,
    /// USD per 1M output tokens.
    pub output: f64,
    /// USD per 1M cache-write (creation) tokens at the 5-minute TTL.
    pub cache_write: f64,
    /// USD per 1M cache-write (creation) tokens at the 1-hour TTL (2× `input`).
    /// Equal to `cache_write` for providers with no TTL tiers (GPT / Codex).
    pub cache_write_1h: f64,
    /// USD per 1M cache-read tokens.
    pub cache_read: f64,
    /// USD per web-search request.
    pub web_search: f64,
}

// Sonnet 5: $2 / $10 per Mtok. Announced as introductory pricing through
// 2026-08-31, then made the standard price — the scheduled rise to $3/$15 never
// happened (Anthropic pricing page, checked 2026-09-22).
pub const COST_TIER_2_10: ModelCosts = ModelCosts {
    input: 2.0,
    output: 10.0,
    cache_write: 2.50,
    cache_write_1h: 4.0,
    cache_read: 0.20,
    web_search: 0.01,
};

// Sonnet 4.6 and earlier: $3 / $15 per Mtok.
pub const COST_TIER_3_15: ModelCosts = ModelCosts {
    input: 3.0,
    output: 15.0,
    cache_write: 3.75,
    cache_write_1h: 6.0,
    cache_read: 0.30,
    web_search: 0.01,
};

// Legacy Opus 4 / 4.1: $15 / $75 per Mtok.
pub const COST_TIER_15_75: ModelCosts = ModelCosts {
    input: 15.0,
    output: 75.0,
    cache_write: 18.75,
    cache_write_1h: 30.0,
    cache_read: 1.5,
    web_search: 0.01,
};

// Opus 5.5: $4 / $20 per Mtok. Cache reads are $0.20, i.e. input/20 rather
// than the input/10 every other tier here uses — the Claude Code catalog names
// this tier `tier_4_20_cache_read_0_20` for exactly that reason (read from the
// 2.1.280 binary, 2026-09-22). Do not "normalise" it to 0.40.
// Sonnet 5.5 / 5.6: Sonnet 5's $2/$10 and cache writes, but cache reads at
// input/20 ($0.10) like Opus 5.5 — the pricing page's footnote 2 (checked
// 2026-12-22). Sonnet 5 itself still reads cache at $0.20.
pub const COST_TIER_2_10_READ_0_10: ModelCosts = ModelCosts {
    cache_read: 0.10,
    ..COST_TIER_2_10
};

pub const COST_TIER_4_20: ModelCosts = ModelCosts {
    input: 4.0,
    output: 20.0,
    cache_write: 5.0,
    cache_write_1h: 8.0,
    cache_read: 0.20,
    web_search: 0.01,
};

// Opus 4.5 / 4.6 / 4.7 / 4.8 and Opus 5: $5 / $25 per Mtok.
pub const COST_TIER_5_25: ModelCosts = ModelCosts {
    input: 5.0,
    output: 25.0,
    cache_write: 6.25,
    cache_write_1h: 10.0,
    cache_read: 0.5,
    web_search: 0.01,
};

// Opus 4.6 "fast mode": $30 / $150 per Mtok.
pub const COST_TIER_30_150: ModelCosts = ModelCosts {
    input: 30.0,
    output: 150.0,
    cache_write: 37.5,
    cache_write_1h: 60.0,
    cache_read: 3.0,
    web_search: 0.01,
};

// Fable 5 / Mythos 5 tier: $10 / $50 per Mtok (per Anthropic's published
// pricing, 2026-06). Shared by `claude-fable-5` and `claude-mythos-5`
// (incl. the invitation-only `-preview`).
pub const COST_TIER_10_50: ModelCosts = ModelCosts {
    input: 10.0,
    output: 50.0,
    cache_write: 12.5,
    cache_write_1h: 20.0,
    cache_read: 1.0,
    web_search: 0.01,
};

// Fable 5.1 / Mythos 5.1: the same $10 / $50 as the 5.0 pair, but cache reads
// are 0.025× input ($0.25) instead of 0.1× (Anthropic pricing page, checked
// 2026-09-22).
pub const COST_TIER_10_50_READ_0_25: ModelCosts = ModelCosts {
    cache_read: 0.25,
    ..COST_TIER_10_50
};

// Fable 5.2 / Mythos 5.2: $8 / $40 per Mtok, a 20% cut from 5.1. Cache reads
// stay at 0.025× input ($0.20); writes keep the 1.25× / 2× TTL multipliers
// (Anthropic pricing page, checked 2026-11-10).
pub const COST_TIER_8_40_READ_0_20: ModelCosts = ModelCosts {
    input: 8.0,
    output: 40.0,
    cache_write: 10.0,
    cache_write_1h: 16.0,
    cache_read: 0.20,
    web_search: 0.01,
};

// Haiku 3.5: $0.80 / $4 per Mtok.
pub const COST_HAIKU_35: ModelCosts = ModelCosts {
    input: 0.80,
    output: 4.0,
    cache_write: 1.0,
    cache_write_1h: 1.6,
    cache_read: 0.08,
    web_search: 0.01,
};

// Haiku 4.5: $1 / $5 per Mtok.
pub const COST_HAIKU_45: ModelCosts = ModelCosts {
    input: 1.0,
    output: 5.0,
    cache_write: 1.25,
    cache_write_1h: 2.0,
    cache_read: 0.10,
    web_search: 0.01,
};

// Haiku 5.5: $0.10 / $0.50 per Mtok for prompts up to 100K tokens. The first
// Claude model priced by prompt length — see `COST_HAIKU_55_LONG_PROMPT`.
pub const COST_HAIKU_55: ModelCosts = ModelCosts {
    input: 0.10,
    output: 0.50,
    cache_write: 0.125,
    cache_write_1h: 0.20,
    cache_read: 0.01,
    web_search: 0.01,
};

// Haiku 5.5 for prompts over 100K tokens: every rate is 5× the short tier
// ($0.50 / $2.50). Both tiers match the Anthropic pricing page and the
// `haiku_55.long_prompt` entry baked into the Claude Code 2.1.294 catalog
// (2026-10-08).
pub const COST_HAIKU_55_LONG_PROMPT: ModelCosts = ModelCosts {
    input: 0.50,
    output: 2.50,
    cache_write: 0.625,
    cache_write_1h: 1.0,
    cache_read: 0.05,
    web_search: 0.01,
};

/// Prompt size above which Haiku 5.5 bills at its long-prompt tier. Claude
/// Code compares `input + cache_read + cache_creation` against it with a strict
/// `>`, and so do we.
pub const HAIKU_55_LONG_PROMPT_ABOVE: u64 = 100_000;

/// Request input size above which OpenAI GPT models bill at long-context rates
/// ("Short context: ≤272K input tokens. Long context: >272K input tokens.").
pub const OPENAI_LONG_CONTEXT_ABOVE: u64 = 272_000;

/// OpenAI's long-context tier: 2x every input-side rate, 1.5x output.
fn openai_long_context(c: ModelCosts) -> ModelCosts {
    ModelCosts {
        input: c.input * 2.0,
        output: c.output * 1.5,
        cache_write: c.cache_write * 2.0,
        cache_write_1h: c.cache_write_1h * 2.0,
        cache_read: c.cache_read * 2.0,
        web_search: c.web_search,
    }
}

// --- OpenAI GPT / Codex tiers ---------------------------------------------
// Used by Codex CLI sessions (see `codex_source.rs`). Codex rollouts report
// the model as e.g. `gpt-5.6-sol`, `gpt-5.6-terra`, `gpt-5.6-luna`,
// `gpt-5.3-codex`. Prices per 1M tokens from the Standard / short-context
// table at https://developers.openai.com/api/docs/pricing (verified
// 2026-09-22 against the page's embedded price arrays).
// `cache_read` is input * 0.10 (90% cache discount); `cache_write` is
// input * 1.25 (explicit cache-write surcharge) — Codex rollouts don't
// report cache-write tokens so `cache_write` is currently unused for Codex.
// `web_search` is 0 (not applicable to the Codex token accounting we parse).
//
// Long context: a request over `OPENAI_LONG_CONTEXT_ABOVE` input tokens bills
// the *whole request* at 2x input / cache rates and 1.5x output (pricing page,
// verified 2026-10-12: gpt-6.1-sol short $2 / $0.10 / $10, long $4 / $0.20 /
// $15). `get_model_costs_for_prompt` applies it, so callers must price one
// request at a time — Codex rollouts give that per `token_count` delta (see
// `codex_source::codex_token_deltas_from_lines`), never a cumulative total.
// Since 2026-10-12 OpenAI waives it for gpt-6.1-sol under ChatGPT subscription
// quotas; `codex_turn_cost_usd` carries that exemption.

// gpt-6-astra standard short-context pricing: $10 / $50 per Mtok, with
// cached input at $1 and explicit cache writes at $12.50 (verified 2026-09-06).
pub const COST_GPT_ASTRA: ModelCosts = ModelCosts {
    input: 10.0,
    output: 50.0,
    cache_write: 12.50,
    cache_write_1h: 12.50,
    cache_read: 1.0,
    web_search: 0.0,
};

// gpt-6.2-astra: $8 / $40 per Mtok, cached input $0.40, cache writes $10
// (verified 2026-11-18) — cheaper than gpt-6-astra, so it must be matched
// before the generic "astra" branch.
pub const COST_GPT62_ASTRA: ModelCosts = ModelCosts {
    input: 8.0,
    output: 40.0,
    cache_write: 10.0,
    cache_write_1h: 10.0,
    cache_read: 0.40,
    web_search: 0.0,
};

// gpt-6-sol: $2 / $10 per Mtok — cheaper than gpt-5.6-sol, so it must not
// fall through to the 5.6 Sol tier just because both names contain "sol".
pub const COST_GPT6_SOL: ModelCosts = ModelCosts {
    input: 2.0,
    output: 10.0,
    cache_write: 2.50,
    cache_write_1h: 2.50,
    cache_read: 0.20,
    web_search: 0.0,
};

// gpt-6.1-sol: $2 / $10 per Mtok like gpt-6-sol, but cached input is $0.10
// (verified 2026-09-30), so it needs its own tier despite containing "gpt-6".
pub const COST_GPT61_SOL: ModelCosts = ModelCosts {
    input: 2.0,
    output: 10.0,
    cache_write: 2.50,
    cache_write_1h: 2.50,
    cache_read: 0.10,
    web_search: 0.0,
};

// gpt-6-luna: $0.10 / $0.50 per Mtok.
pub const COST_GPT6_LUNA: ModelCosts = ModelCosts {
    input: 0.10,
    output: 0.50,
    cache_write: 0.125,
    cache_write_1h: 0.125,
    cache_read: 0.01,
    web_search: 0.0,
};

// gpt-5.6-sol (and bare gpt-5.6): $4 / $20 per Mtok (was $5 / $30 until the
// 5.6 family's price cut, first seen 2026-09-22).
pub const COST_GPT_SOL: ModelCosts = ModelCosts {
    input: 4.0,
    output: 20.0,
    cache_write: 5.0,
    cache_write_1h: 5.0,
    cache_read: 0.40,
    web_search: 0.0,
};

// gpt-6.1-terra: $1 / $5 per Mtok, cached input $0.05 (verified
// 2026-11-18) — half of gpt-5.6-terra, so the generation is checked before
// the generic "terra" branch.
pub const COST_GPT61_TERRA: ModelCosts = ModelCosts {
    input: 1.0,
    output: 5.0,
    cache_write: 1.25,
    cache_write_1h: 1.25,
    cache_read: 0.05,
    web_search: 0.0,
};

// gpt-5.6-terra: $2 / $12 per Mtok (was $2.50 / $15).
pub const COST_GPT_TERRA: ModelCosts = ModelCosts {
    input: 2.0,
    output: 12.0,
    cache_write: 2.50,
    cache_write_1h: 2.50,
    cache_read: 0.20,
    web_search: 0.0,
};

// gpt-5.6-luna: $0.20 / $1.20 per Mtok (was $1 / $6).
pub const COST_GPT_LUNA: ModelCosts = ModelCosts {
    input: 0.20,
    output: 1.20,
    cache_write: 0.25,
    cache_write_1h: 0.25,
    cache_read: 0.02,
    web_search: 0.0,
};

// gpt-5.5: $5 / $30 per Mtok. It used to share the 5.6 Sol tier by
// coincidence; the 5.6 cut split them. OpenAI lists no cache-write price for
// it, so `cache_write` keeps the input * 1.25 convention (unused for Codex).
pub const COST_GPT_5_5: ModelCosts = ModelCosts {
    input: 5.0,
    output: 30.0,
    cache_write: 6.25,
    cache_write_1h: 6.25,
    cache_read: 0.50,
    web_search: 0.0,
};

// gpt-5.3-codex (and other `*-codex` variants): $1.75 / $14 per Mtok.
pub const COST_GPT_CODEX: ModelCosts = ModelCosts {
    input: 1.75,
    output: 14.0,
    cache_write: 2.1875,
    cache_write_1h: 2.1875,
    cache_read: 0.175,
    web_search: 0.0,
};

const DEFAULT_UNKNOWN_COST: ModelCosts = COST_TIER_5_25;

/// Look up pricing for a Claude model name.
///
/// `model` is the raw model string from a JSONL assistant message
/// (e.g. `claude-opus-4-6-20251101`). We do a substring match so that
/// dated aliases and `-thinking` / `-fast` variants all resolve.
///
/// Returns the default (Opus 4.5 tier) if the model is unknown, matching
/// Claude Code's behavior.
pub fn get_model_costs(model: &str) -> ModelCosts {
    let m = model.to_ascii_lowercase();

    // OpenAI GPT / Codex models (Codex CLI sessions). Checked first because
    // no Claude model name contains "gpt", "terra", "luna", or "codex", so
    // these branches never shadow a Claude lookup. Order within the block:
    // most specific tier suffix first, then bare `gpt-*` -> Sol (the
    // conservative, most-expensive gpt-5.6 tier) so an unrecognised gpt
    // model never silently prices below what it likely costs.
    if m.contains("gpt") || m.contains("codex") {
        if m.contains("gpt-6.2") && m.contains("astra") {
            return COST_GPT62_ASTRA;
        }
        if m.contains("astra") {
            return COST_GPT_ASTRA;
        }
        // GPT-6 Sol / Luna share their tier names with 5.6 but not its
        // prices, so the generation has to be decided before the name.
        // gpt-6.2-sol is priced exactly like gpt-6.1-sol (verified 2026-11-18).
        if (m.contains("gpt-6.1") || m.contains("gpt-6.2")) && m.contains("sol") {
            return COST_GPT61_SOL;
        }
        if m.contains("gpt-6") {
            if m.contains("terra") {
                return COST_GPT61_TERRA;
            }
            if m.contains("luna") {
                return COST_GPT6_LUNA;
            }
            if m.contains("sol") {
                return COST_GPT6_SOL;
            }
        }
        if m.contains("gpt-5.5") {
            return COST_GPT_5_5;
        }
        if m.contains("terra") {
            return COST_GPT_TERRA;
        }
        if m.contains("luna") {
            return COST_GPT_LUNA;
        }
        if m.contains("codex") {
            return COST_GPT_CODEX;
        }
        return COST_GPT_SOL;
    }

    // Fable / Mythos 5.x minors. Parsed like `opus-5-` below, so a dated
    // `claude-fable-5-20260601` (where `-2` is a year, not minor 2) stays on
    // the 5.0 tier. 5.1 keeps the $10/$50 rates but reads cache at $0.25;
    // 5.2 drops to $8/$40.
    let fable_minor =
        single_digit_minor(&m, "fable-5-").or_else(|| single_digit_minor(&m, "mythos-5-"));
    match fable_minor {
        Some(2) => return COST_TIER_8_40_READ_0_20,
        Some(1) => return COST_TIER_10_50_READ_0_25,
        _ => {}
    }

    // Fable 5 and Mythos 5 share the $10/$50 tier. Substring match tolerates
    // `claude-fable-5`, the `fable` alias, `claude-mythos-preview`,
    // `claude-mythos-1-20260101`, etc.
    if m.contains("fable") || m.contains("mythos") {
        return COST_TIER_10_50;
    }

    // Opus 4.x tier routing. Substring matching is fragile because
    // "claude-opus-4-7" contains "opus-4" (legacy) but is actually a modern
    // tier. Instead, parse the single-digit minor version after `opus-4-`:
    //   0, 1        -> legacy $15/$75 (Opus 4.0 / 4.1)
    //   2..=9       -> modern $5/$25  (Opus 4.5, 4.6, 4.7, future minors)
    // A bare `opus-4` without a version digit (e.g. the dated 4.0 ID
    // `claude-opus-4-20250514`, where `-2` is the year) falls through to
    // the legacy branch below.
    if let Some(start) = m.find("opus-4-") {
        let rest = &m.as_bytes()[start + "opus-4-".len()..];
        if let Some((&first, tail)) = rest.split_first() {
            let is_single_digit =
                first.is_ascii_digit() && tail.first().map_or(true, |c| !c.is_ascii_digit());
            if is_single_digit {
                return match first {
                    b'0' | b'1' => COST_TIER_15_75,
                    _ => COST_TIER_5_25,
                };
            }
        }
    }
    if m.contains("opus-4") {
        return COST_TIER_15_75;
    }

    // Opus 5.x minor routing, which has to run *before* the major-digit branch
    // below: `claude-opus-5-5` contains `opus-5` and would otherwise be priced
    // at the $5/$25 tier Opus 5 uses, silently overcharging by 25%. Parsed the
    // same way as `opus-4-` above, so the dated `claude-opus-5-5-20260901`
    // still matches while `claude-opus-5-20260801` (where `-2` is a year, not
    // a minor) falls through to the major-digit branch. Opus 5.6 keeps 5.5's
    // rates, cache reads included (verified 2026-12-22).
    if matches!(single_digit_minor(&m, "opus-5-"), Some(5 | 6)) {
        return COST_TIER_4_20;
    }

    // Opus 5 and later majors: the modern $5/$25 tier (`claude-opus-5` is
    // $5/$25, same as the 4.5+ minors). Matched on the major digit so a future
    // `opus-6` is priced deliberately instead of landing on the unknown-model
    // fallback, which happens to be the same tier only by coincidence.
    if let Some(start) = m.find("opus-") {
        let rest = &m.as_bytes()[start + "opus-".len()..];
        if rest.first().is_some_and(|c| (b'5'..=b'9').contains(c)) {
            return COST_TIER_5_25;
        }
    }

    // Sonnet 5.5 / 5.6 share Sonnet 5's $2/$10 but read cache at half its
    // rate, so the minor is decided first. A dated `claude-sonnet-5-20260601`
    // (where `-2` is a year) falls through to the Sonnet 5 branch below.
    if matches!(single_digit_minor(&m, "sonnet-5-"), Some(5 | 6)) {
        return COST_TIER_2_10_READ_0_10;
    }

    // Sonnet 5 is $2/$10. `sonnet-5` followed by anything but another digit,
    // so `claude-sonnet-5`, `-5[1m]` and dated ids match but a hypothetical
    // `sonnet-50` would not.
    if let Some(start) = m.find("sonnet-5") {
        let next = m.as_bytes().get(start + "sonnet-5".len());
        if next.map_or(true, |c| !c.is_ascii_digit()) {
            return COST_TIER_2_10;
        }
    }

    // Sonnet 4.6 and earlier (4.6/4.5/4, 3.7, 3.5 all share $3/$15).
    if m.contains("sonnet") {
        return COST_TIER_3_15;
    }

    // Haiku tiers. 5.5 first: the bare-`haiku` fallback below would otherwise
    // price it as Haiku 3.5, 8× too high. Parsed like `opus-5-` so a dated
    // `claude-haiku-5-5-20261001` still matches.
    if single_digit_minor(&m, "haiku-5-") == Some(5) {
        return COST_HAIKU_55;
    }
    if m.contains("haiku-4-5") || m.contains("haiku-4") {
        return COST_HAIKU_45;
    }
    if m.contains("haiku-3-5") || m.contains("haiku") {
        return COST_HAIKU_35;
    }

    DEFAULT_UNKNOWN_COST
}

/// Pricing for one request of `prompt_tokens` (input + cache writes + cache
/// reads). Identical to [`get_model_costs`] except for models priced by prompt
/// length, where a prompt over the threshold switches every rate to the
/// long-prompt tier.
pub fn get_model_costs_for_prompt(model: &str, prompt_tokens: u64) -> ModelCosts {
    let is_haiku_55 =
        single_digit_minor(&model.to_ascii_lowercase(), "haiku-5-") == Some(5);
    if is_haiku_55 && prompt_tokens > HAIKU_55_LONG_PROMPT_ABOVE {
        return COST_HAIKU_55_LONG_PROMPT;
    }
    if is_openai_gpt(model) && prompt_tokens > OPENAI_LONG_CONTEXT_ABOVE {
        return openai_long_context(get_model_costs(model));
    }
    get_model_costs(model)
}

fn is_openai_gpt(model: &str) -> bool {
    model.to_ascii_lowercase().starts_with("gpt-")
}

/// Whether ChatGPT subscription billing waives the long-context surcharge for
/// `model`. Only gpt-6.1-sol so far (announced 2026-10-12); API-key billing
/// still pays it for every model.
fn long_context_waived_under_subscription(model: &str) -> bool {
    model.to_ascii_lowercase().starts_with("gpt-6.1-sol")
}

/// Price `usage` at the model's base rates, ignoring any prompt-length tier.
/// For usage that aggregates several requests, where the per-request
/// threshold cannot be applied.
pub fn flat_turn_cost_usd(model: &str, usage: &TurnUsage) -> f64 {
    cost_with(&get_model_costs(model), usage)
}

/// [`turn_cost_usd`] for one Codex request, honouring how the account is
/// billed: `chatgpt_billing` (a ChatGPT login rather than an API key) prices a
/// model whose surcharge the subscription waives at its flat rate.
pub fn codex_turn_cost_usd(model: &str, usage: &TurnUsage, chatgpt_billing: bool) -> f64 {
    if chatgpt_billing && long_context_waived_under_subscription(model) {
        return flat_turn_cost_usd(model, usage);
    }
    turn_cost_usd(model, usage)
}

/// The minor version right after `prefix` (e.g. `opus-5-` → `5` for
/// `claude-opus-5-5`), but only when it is a single digit. A multi-digit run
/// is a date stamp (`claude-opus-5-20260801`), not a minor, and yields `None`.
fn single_digit_minor(m: &str, prefix: &str) -> Option<u8> {
    let start = m.find(prefix)?;
    let rest = &m.as_bytes()[start + prefix.len()..];
    let (&first, tail) = rest.split_first()?;
    let single = first.is_ascii_digit() && tail.first().map_or(true, |c| !c.is_ascii_digit());
    single.then(|| first - b'0')
}

/// Raw token counts for one assistant turn.
#[derive(Clone, Copy, Debug, Default)]
pub struct TurnUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// **Total** cache-write tokens, both TTLs (the API's
    /// `cache_creation_input_tokens`).
    pub cache_creation_tokens: u64,
    /// The subset of `cache_creation_tokens` written at the 1-hour TTL (the
    /// API's `cache_creation.ephemeral_1h_input_tokens`). Billed at
    /// `cache_write_1h`; the remainder is billed at `cache_write`. Leaving this
    /// at 0 prices every write at the cheaper 5-minute rate, so callers that
    /// fold real transcripts must populate it.
    pub cache_creation_1h_tokens: u64,
    pub cache_read_tokens: u64,
    pub web_search_requests: u64,
}

/// Extract the 1-hour-TTL slice of a turn's cache writes out of a raw
/// `message.usage` object: `usage.cache_creation.ephemeral_1h_input_tokens`.
///
/// Every folder that reads transcript usage needs this, so it lives here beside
/// the prices rather than being re-derived per call site. A turn with no
/// `cache_creation` sub-object (older transcripts, Codex rollouts) yields 0,
/// which prices its writes at the 5-minute rate — the best available answer for
/// a turn that never recorded its TTL.
pub fn parse_cache_creation_1h(usage: Option<&serde_json::Value>) -> u64 {
    usage
        .and_then(|u| u.get("cache_creation"))
        .and_then(|c| c.get("ephemeral_1h_input_tokens"))
        .and_then(|n| n.as_u64())
        .unwrap_or(0)
}

/// Compute USD cost for one assistant turn under the given model.
pub fn turn_cost_usd(model: &str, usage: &TurnUsage) -> f64 {
    let prompt_tokens =
        usage.input_tokens + usage.cache_creation_tokens + usage.cache_read_tokens;
    cost_with(&get_model_costs_for_prompt(model, prompt_tokens), usage)
}

fn cost_with(c: &ModelCosts, usage: &TurnUsage) -> f64 {
    // `cache_creation_1h_tokens` is a subset of the total; saturating_sub keeps a
    // malformed pair (1h > total) from wrapping into an astronomical 5m figure.
    let write_1h = usage
        .cache_creation_1h_tokens
        .min(usage.cache_creation_tokens);
    let write_5m = usage.cache_creation_tokens.saturating_sub(write_1h);
    (usage.input_tokens as f64 / 1_000_000.0) * c.input
        + (usage.output_tokens as f64 / 1_000_000.0) * c.output
        + (write_5m as f64 / 1_000_000.0) * c.cache_write
        + (write_1h as f64 / 1_000_000.0) * c.cache_write_1h
        + (usage.cache_read_tokens as f64 / 1_000_000.0) * c.cache_read
        + (usage.web_search_requests as f64) * c.web_search
}

// ── Gemini (served through Antigravity CLI) ──────────────────────────────────
//
// Google AI Studio pricing page, Standard tier, checked 2026-11-19; USD per
// 1M tokens (input / output / cache read). No model has a long-context tier.
// Gemini bills context caching as per-hour storage rather than per write, so a
// cache write is priced at the input rate here (Fleet sees no storage time).
// These are API-equivalent figures: a subscription user pays a flat fee, the
// same convention Fleet uses for Claude subscriptions.

const fn gemini(input: f64, output: f64, cache_read: f64) -> ModelCosts {
    ModelCosts {
        input,
        output,
        cache_write: input,
        cache_write_1h: input,
        cache_read,
        web_search: 0.0,
    }
}

/// gemini-4-carbon / gemini-4-argon before their 2026-12-01 price rise.
pub const COST_GEMINI_4_CARBON_ARGON: ModelCosts = gemini(2.0, 10.0, 0.10);
/// gemini-4-carbon / gemini-4-argon from 2026-12-01.
pub const COST_GEMINI_4_CARBON_ARGON_DEC: ModelCosts = gemini(4.0, 20.0, 0.20);
pub const COST_GEMINI_4_NEON: ModelCosts = gemini(3.0, 15.0, 0.15);
pub const COST_GEMINI_4_HYDROGEN: ModelCosts = gemini(1.50, 7.50, 0.075);
/// gemini-3.8-flash before its announced 2027-01-01 doubling.
pub const COST_GEMINI_38_FLASH: ModelCosts = gemini(0.75, 3.75, 0.075);
/// gemini-3.8-flash from 2027-01-01 (announced as a doubling; the cache-read
/// rate is assumed to double with it).
pub const COST_GEMINI_38_FLASH_2027: ModelCosts = gemini(1.50, 7.50, 0.15);

/// 2026-12-01T00:00:00Z — gemini-4-carbon / argon price change.
const GEMINI_4_CARBON_ARGON_RISE_MS: u64 = 1_796_083_200_000;
/// 2027-01-01T00:00:00Z — gemini-3.8-flash price change.
const GEMINI_38_FLASH_RISE_MS: u64 = 1_798_761_600_000;

/// Normalise an agy model label — an id (`gemini-4-neon-high`,
/// `agy:claude-opus-5-5`) or a display name (`Gemini 4 Neon (High)`,
/// `Claude Sonnet 5.5`) — to a dashed lowercase id (`gemini-4-neon-high`,
/// `claude-opus-5-5`, `claude-sonnet-5-5`).
fn agy_model_id(model: &str) -> String {
    let trimmed = model.trim();
    let stripped = if trimmed.len() >= 4 && trimmed[..4].eq_ignore_ascii_case("agy:") {
        trimmed[4..].trim()
    } else {
        trimmed
    };
    let mut out = String::with_capacity(stripped.len());
    for c in stripped.chars() {
        match c {
            ' ' | '_' | '.' => out.push('-'),
            '(' | ')' => {}
            c => out.push(c.to_ascii_lowercase()),
        }
    }
    while out.contains("--") {
        out = out.replace("--", "-");
    }
    out.trim_matches('-').to_string()
}

/// The Gemini model an agy Orchestrator id is billed as. Google sells no
/// Orchestrator model on the API (checked 2026-12-01 against
/// aistudio.google.com/docs/pricing, which only says Antigravity inference is
/// charged at standard Gemini rates), so each is priced as the model its name
/// carries: `gemini-pro-orchestrator-neon` / `Orchestrator (Neon)` → Neon,
/// `-argon` → Argon, and the bare id (`Orchestrator (Carbon)`) → Carbon.
fn orchestrator_base(id: &str) -> Option<&'static str> {
    if !(id.starts_with("gemini-pro-orchestrator") || id.starts_with("orchestrator")) {
        return None;
    }
    Some(if id.contains("neon") {
        "gemini-4-neon"
    } else if id.contains("argon") {
        "gemini-4-argon"
    } else {
        "gemini-4-carbon"
    })
}

/// Pricing for a Gemini model at `at_ms`; `None` for an id Fleet has no
/// price for. Never falls back to [`DEFAULT_UNKNOWN_COST`] — that is a Claude
/// tier and would misprice Gemini by several times.
pub fn gemini_costs(model: &str, at_ms: u64) -> Option<ModelCosts> {
    let id = agy_model_id(model);
    let m = orchestrator_base(&id).unwrap_or(&id);
    if !m.starts_with("gemini-") {
        return None;
    }
    if m.starts_with("gemini-4-carbon") || m.starts_with("gemini-4-argon") {
        return Some(if at_ms >= GEMINI_4_CARBON_ARGON_RISE_MS {
            COST_GEMINI_4_CARBON_ARGON_DEC
        } else {
            COST_GEMINI_4_CARBON_ARGON
        });
    }
    if m.starts_with("gemini-4-neon") {
        return Some(COST_GEMINI_4_NEON);
    }
    if m.starts_with("gemini-4-hydrogen") {
        return Some(COST_GEMINI_4_HYDROGEN);
    }
    // "gemini-3-8-flash" after normalisation turned the dot into a dash.
    if m.starts_with("gemini-3-8-flash") {
        return Some(if at_ms >= GEMINI_38_FLASH_RISE_MS {
            COST_GEMINI_38_FLASH_2027
        } else {
            COST_GEMINI_38_FLASH
        });
    }
    None
}

/// USD cost of one agy generation, `None` when the model is unpriced. agy also
/// serves Claude models; those take the Claude price list. Anything else
/// (`gpt-oss-*`, unknown Gemini ids) is unpriced, never $0 and never the
/// Claude default tier.
///
/// `input_tokens` is uncached input; `output_tokens` already includes thinking.
pub fn agy_generation_cost_usd(
    model: &str,
    at_ms: u64,
    input_tokens: u64,
    output_tokens: u64,
    cache_write_tokens: u64,
    cache_read_tokens: u64,
) -> Option<f64> {
    let usage = TurnUsage {
        input_tokens,
        output_tokens,
        cache_creation_tokens: cache_write_tokens,
        cache_read_tokens,
        ..Default::default()
    };
    if let Some(c) = gemini_costs(model, at_ms) {
        return Some(cost_with(&c, &usage));
    }
    let id = agy_model_id(model);
    if id.starts_with("claude-") {
        return Some(turn_cost_usd(&id, &usage));
    }
    None
}

/// Reference $/M rates shown beside an agy receipt line: today's Gemini
/// price, the Claude list for `claude-*`, all-zero for an unpriced model.
pub fn agy_reference_costs(model: &str) -> ModelCosts {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    if let Some(c) = gemini_costs(model, now) {
        return c;
    }
    let id = agy_model_id(model);
    if id.starts_with("claude-") {
        return get_model_costs(&id);
    }
    gemini(0.0, 0.0, 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agy_gemini_prices_never_fall_back_to_the_claude_default() {
        let jan = 1_795_000_000_000; // 2026-11-18
        let dec = GEMINI_4_CARBON_ARGON_RISE_MS + 1;
        // Ids and display names resolve alike.
        for m in ["gemini-4-neon-high", "Gemini 4 Neon (High)", "gemini-4-neon"] {
            let c = gemini_costs(m, jan).unwrap();
            assert_eq!((c.input, c.output, c.cache_read), (3.0, 15.0, 0.15), "{m}");
        }
        assert_eq!(gemini_costs("gemini-4-carbon-low", jan).unwrap().input, 2.0);
        assert_eq!(gemini_costs("gemini-4-argon", dec).unwrap().input, 4.0);
        assert_eq!(gemini_costs("Gemini 3.8 Flash (Low)", jan).unwrap().output, 3.75);
        assert_eq!(
            gemini_costs("gemini-3.8-flash-high", GEMINI_38_FLASH_RISE_MS).unwrap().input,
            1.50
        );
        assert_eq!(gemini_costs("gemini-4-hydrogen", jan).unwrap().cache_read, 0.075);
        // Unknown Gemini / gpt-oss are unpriced rather than $5/$25.
        assert!(gemini_costs("gemini-9-unknown", jan).is_none());
        assert!(agy_generation_cost_usd("gemini-9-unknown", jan, 1, 1, 0, 0).is_none());
        assert!(agy_generation_cost_usd("gpt-oss-120b-medium", jan, 1, 1, 0, 0).is_none());
        // 1M in + 1M out on neon = $3 + $15.
        let usd = agy_generation_cost_usd("gemini-4-neon-high", jan, 1_000_000, 1_000_000, 0, 0).unwrap();
        assert!((usd - 18.0).abs() < 1e-9, "{usd}");
        // Claude through agy takes the Claude list (sonnet 5.5 display name and prefixed picker ids).
        let claude = agy_generation_cost_usd("Claude Sonnet 5.5", jan, 1_000_000, 0, 0, 0).unwrap();
        assert!((claude - get_model_costs("claude-sonnet-5-5").input).abs() < 1e-9);
        let opus_prefixed = agy_generation_cost_usd("agy:claude-opus-5-5", jan, 1_000_000, 0, 0, 0).unwrap();
        assert!((opus_prefixed - get_model_costs("claude-opus-5-5").input).abs() < 1e-9);
        let neon_prefixed = gemini_costs("agy:gemini-4-neon", jan).unwrap();
        assert_eq!(neon_prefixed.input, 3.0);
    }

    #[test]
    fn agy_orchestrator_models_take_the_price_of_the_model_they_name() {
        let dec = GEMINI_4_CARBON_ARGON_RISE_MS + 1;
        let input = |m: &str| gemini_costs(m, dec).map(|c| c.input);
        assert_eq!(input("gemini-pro-orchestrator-neon"), Some(3.0));
        assert_eq!(input("Orchestrator (Neon)"), Some(3.0));
        assert_eq!(input("gemini-pro-orchestrator-argon"), Some(4.0));
        assert_eq!(input("Orchestrator (Argon)"), Some(4.0));
        assert_eq!(input("gemini-pro-orchestrator"), Some(4.0));
        assert_eq!(input("Orchestrator (Carbon)"), Some(4.0));
        assert!(gemini_costs("orchestrator-neon", 0).is_some());
        assert!(agy_generation_cost_usd("Orchestrator (Neon)", dec, 1, 1, 0, 0).is_some());
    }

    #[test]
    fn gpt_long_context_tier_starts_above_272k() {
        // gpt-6.1-sol on the pricing page: short $2 / $0.10 / $10, long $4 /
        // $0.20 / $15. 272K itself is still short.
        let at = |input: u64, cached: u64, output: u64| {
            turn_cost_usd(
                "gpt-6.1-sol",
                &TurnUsage {
                    input_tokens: input,
                    cache_read_tokens: cached,
                    output_tokens: output,
                    ..Default::default()
                },
            )
        };
        let short = at(172_000, 100_000, 1_000_000);
        assert!((short - (0.172 * 2.0 + 0.1 * 0.10 + 10.0)).abs() < 1e-9);
        let long = at(172_001, 100_000, 1_000_000);
        assert!((long - (0.172001 * 4.0 + 0.1 * 0.20 + 15.0)).abs() < 1e-9);
    }

    #[test]
    fn subscription_waives_long_context_only_for_gpt_61_sol() {
        let usage = TurnUsage {
            input_tokens: 1_000_000,
            ..Default::default()
        };
        assert!((codex_turn_cost_usd("gpt-6.1-sol", &usage, true) - 2.0).abs() < 1e-9);
        assert!((codex_turn_cost_usd("gpt-6.1-sol", &usage, false) - 4.0).abs() < 1e-9);
        // gpt-6-sol keeps the surcharge even on a ChatGPT login.
        assert!((codex_turn_cost_usd("gpt-6-sol", &usage, true) - 4.0).abs() < 1e-9);
    }

    #[test]
    fn sonnet_pricing() {
        // 1M input + 1M output on Sonnet = $3 + $15 = $18.
        let usage = TurnUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..Default::default()
        };
        let cost = turn_cost_usd("claude-sonnet-4-6-20251101", &usage);
        assert!((cost - 18.0).abs() < 1e-9);
    }

    #[test]
    fn opus_46_default_tier() {
        // Opus 4.6 default pricing = $5/$25.
        let usage = TurnUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..Default::default()
        };
        let cost = turn_cost_usd("claude-opus-4-6-20251101", &usage);
        assert!((cost - 30.0).abs() < 1e-9);
    }

    /// Anthropic's cache-write surcharges are multiples of the model's input
    /// rate: 1.25× for a 5-minute TTL, 2× for a 1-hour TTL. Pin that on every
    /// Claude tier so a future tier added with a hand-typed `cache_write_1h`
    /// can't quietly drift.
    #[test]
    fn claude_cache_write_tiers_are_input_multiples() {
        for c in [
            COST_TIER_2_10,
            COST_TIER_3_15,
            COST_TIER_15_75,
            COST_TIER_4_20,
            COST_TIER_5_25,
            COST_TIER_30_150,
            COST_TIER_10_50,
            COST_TIER_10_50_READ_0_25,
            COST_HAIKU_35,
            COST_HAIKU_45,
            COST_HAIKU_55,
            COST_HAIKU_55_LONG_PROMPT,
        ] {
            assert!((c.cache_write - c.input * 1.25).abs() < 1e-9, "5m: {c:?}");
            assert!((c.cache_write_1h - c.input * 2.0).abs() < 1e-9, "1h: {c:?}");
        }
    }

    /// A 1h write costs 2× input, a 5m write 1.25×, and the 1h figure is a
    /// *subset* of the total — never additive on top of it.
    #[test]
    fn one_hour_subset_is_not_double_charged() {
        let all_1h = TurnUsage {
            cache_creation_tokens: 1_000_000,
            cache_creation_1h_tokens: 1_000_000,
            ..Default::default()
        };
        // Sonnet 4.6: 1M of pure 1h writes = $6.00, not $6.00 + $3.75.
        assert!((turn_cost_usd("claude-sonnet-4-6", &all_1h) - 6.0).abs() < 1e-9);

        // A malformed pair (1h > total) clamps instead of wrapping into an
        // astronomical 5m remainder.
        let malformed = TurnUsage {
            cache_creation_tokens: 1_000_000,
            cache_creation_1h_tokens: 9_000_000,
            ..Default::default()
        };
        assert!((turn_cost_usd("claude-sonnet-4-6", &malformed) - 6.0).abs() < 1e-9);
    }

    #[test]
    fn sonnet_5_is_cheaper_than_sonnet_4_6() {
        // Sonnet 5's $2/$10 became its standard price; 1M in + 1M out = $12.
        let usage = TurnUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..Default::default()
        };
        for model in [
            "claude-sonnet-5",
            "Claude-Sonnet-5",
            "claude-sonnet-5[1m]",
            "claude-sonnet-5-20260601",
            // Sonnet 5.5 / 5.6 share Sonnet 5's input/output price.
            "claude-sonnet-5-5",
            "claude-sonnet-5-5[1m]",
            "claude-sonnet-5-6",
            "claude-sonnet-5-6[1m]",
            "claude-sonnet-5-6-20261201",
        ] {
            let cost = turn_cost_usd(model, &usage);
            assert!((cost - 12.0).abs() < 1e-9, "{model} -> {cost}, want 12.0");
        }
        // Earlier Sonnets keep $3/$15.
        assert!((turn_cost_usd("claude-sonnet-4-6", &usage) - 18.0).abs() < 1e-9);
    }

    #[test]
    fn sonnet_5_5_and_5_6_read_cache_at_half_sonnet_5() {
        let reads = TurnUsage {
            cache_read_tokens: 1_000_000,
            ..Default::default()
        };
        for model in ["claude-sonnet-5-5", "claude-sonnet-5-6", "claude-sonnet-5-6[1m]"] {
            let cost = turn_cost_usd(model, &reads);
            assert!((cost - 0.10).abs() < 1e-9, "{model} cache read -> {cost}, want 0.10");
        }
        for model in ["claude-sonnet-5", "claude-sonnet-5-20260601"] {
            let cost = turn_cost_usd(model, &reads);
            assert!((cost - 0.20).abs() < 1e-9, "{model} cache read -> {cost}, want 0.20");
        }
    }

    #[test]
    fn cache_and_websearch() {
        // Sonnet: 100k cache-read ($0.30/M * 0.1 = $0.03) + 10 web searches ($0.01 = $0.10).
        let usage = TurnUsage {
            input_tokens: 0,
            output_tokens: 0,
            cache_creation_tokens: 0,
            cache_creation_1h_tokens: 0,
            cache_read_tokens: 100_000,
            web_search_requests: 10,
        };
        let cost = turn_cost_usd("claude-sonnet-4-5", &usage);
        assert!((cost - 0.13).abs() < 1e-9);
    }

    #[test]
    fn mythos_pricing_and_preview_variants() {
        // Mythos 5 is officially $10/$50 per Mtok (same tier as Fable 5).
        // 1M input + 1M output = $10 + $50 = $60.
        let usage = TurnUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..Default::default()
        };
        for model in [
            "claude-mythos-preview",
            "claude-mythos-5",
            "claude-mythos-1-20260101",
            "mythos",
            "Claude-Mythos-Preview-20260101",
        ] {
            let cost = turn_cost_usd(model, &usage);
            assert!(
                (cost - 60.0).abs() < 1e-9,
                "model {model} priced wrong: {cost}"
            );
        }
    }

    #[test]
    fn fable_pricing() {
        // Claude Fable 5 / 5.1: $10/$50 per Mtok. 1M input + 1M output = $60.
        // `claude-fable-5-1` is covered by the same substring branch as its
        // predecessor — it ships at the same price, so there is nothing to
        // route separately, but the id must not fall through to a default tier.
        let usage = TurnUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..Default::default()
        };
        for model in [
            "claude-fable-5",
            "claude-fable-5-1",
            "fable",
            "Claude-Fable-5",
        ] {
            let cost = turn_cost_usd(model, &usage);
            assert!(
                (cost - 60.0).abs() < 1e-9,
                "model {model} priced wrong: {cost} (expected 60.0 @ $10/$50 tier)"
            );
        }
    }

    #[test]
    fn fable_and_mythos_5_1_read_cache_at_a_quarter_dollar() {
        let reads = TurnUsage {
            cache_read_tokens: 1_000_000,
            ..Default::default()
        };
        for model in [
            "claude-fable-5-1",
            "claude-fable-5-1[1m]",
            "claude-mythos-5-1",
        ] {
            let cost = turn_cost_usd(model, &reads);
            assert!((cost - 0.25).abs() < 1e-9, "{model} -> {cost}, want 0.25");
        }
        // The 5.0 generation (and a dated 5.0 id) still reads at $1.
        for model in [
            "claude-fable-5",
            "claude-fable-5-20260601",
            "claude-mythos-5",
        ] {
            let cost = turn_cost_usd(model, &reads);
            assert!((cost - 1.0).abs() < 1e-9, "{model} -> {cost}, want 1.0");
        }
    }

    #[test]
    fn fable_and_mythos_5_2_use_the_8_40_tier() {
        // $8 in + $40 out + $10 (5m write) + $16 (1h write) + $0.20 (read)
        // per 1M of each = $74.20. `cache_creation_1h_tokens` is a subset of
        // `cache_creation_tokens`, so 2M written = 1M at 5m + 1M at 1h.
        let usage = TurnUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            cache_creation_tokens: 2_000_000,
            cache_creation_1h_tokens: 1_000_000,
            cache_read_tokens: 1_000_000,
            ..Default::default()
        };
        for model in [
            "claude-fable-5-2",
            "claude-fable-5-2[1m]",
            "claude-fable-5-2-20261101",
            "Claude-Fable-5-2",
            "claude-mythos-5-2",
        ] {
            let cost = turn_cost_usd(model, &usage);
            assert!((cost - 74.2).abs() < 1e-9, "{model} -> {cost}, want 74.2");
        }
        // A dated 5.0 id whose year starts with `2` must not read as minor 2.
        let io = TurnUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..Default::default()
        };
        let cost = turn_cost_usd("claude-fable-5-20260601", &io);
        assert!((cost - 60.0).abs() < 1e-9, "dated 5.0 -> {cost}, want 60.0");
    }

    #[test]
    fn opus_47_uses_modern_tier() {
        // Regression: substring match against "opus-4" used to mis-route
        // Opus 4.7 into the legacy $15/$75 tier, tripling the cost.
        let usage = TurnUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..Default::default()
        };
        for model in [
            "claude-opus-4-7",
            "claude-opus-4-7-20260401",
            "Claude-Opus-4-7",
        ] {
            let cost = turn_cost_usd(model, &usage);
            assert!(
                (cost - 30.0).abs() < 1e-9,
                "model {model} priced wrong: {cost} (expected 30.0 @ $5/$25 tier)"
            );
        }
    }

    #[test]
    fn opus_5_uses_modern_tier() {
        // Opus 5 is $5/$25 per Mtok. The explicit branch pins that instead of
        // leaning on DEFAULT_UNKNOWN_COST, which is the same tier today but is
        // a fallback, not a statement about Opus 5.
        let usage = TurnUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..Default::default()
        };
        for model in ["claude-opus-5", "Claude-Opus-5", "claude-opus-5-20260801"] {
            let cost = turn_cost_usd(model, &usage);
            assert!(
                (cost - 30.0).abs() < 1e-9,
                "model {model} priced wrong: {cost} (expected 30.0 @ $5/$25 tier)"
            );
        }
    }

    #[test]
    fn opus_5_5_is_cheaper_than_opus_5() {
        // Opus 5.5 is $4/$20, a 20% cut from Opus 5's $5/$25. The regression
        // this pins: `claude-opus-5-5` contains `opus-5`, so without the minor
        // branch it lands on the $5/$25 tier and every turn is overcharged.
        let usage = TurnUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..Default::default()
        };
        for model in [
            "claude-opus-5-5",
            "Claude-Opus-5-5",
            "claude-opus-5-5[1m]",
            "claude-opus-5-5-20260901",
            // Opus 5.6 keeps 5.5's price.
            "claude-opus-5-6",
            "claude-opus-5-6[1m]",
            "claude-opus-5-6-20261201",
        ] {
            let cost = turn_cost_usd(model, &usage);
            assert!(
                (cost - 24.0).abs() < 1e-9,
                "model {model} priced wrong: {cost} (expected 24.0 @ $4/$20 tier)"
            );
        }

        // Cache reads are input/20 on this tier, not the input/10 every other
        // Claude tier uses.
        let reads = TurnUsage {
            cache_read_tokens: 1_000_000,
            ..Default::default()
        };
        let cost = turn_cost_usd("claude-opus-5-5", &reads);
        assert!(
            (cost - 0.20).abs() < 1e-9,
            "cache read priced wrong: {cost}"
        );
    }

    #[test]
    fn opus_4_original_still_legacy() {
        // The bare Opus 4 ID has no minor version in the string
        // (e.g. "claude-opus-4-20250514" — the trailing digits are the date).
        // It must remain on the legacy $15/$75 tier.
        let usage = TurnUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..Default::default()
        };
        let cost_40 = turn_cost_usd("claude-opus-4-20250514", &usage);
        assert!(
            (cost_40 - 90.0).abs() < 1e-9,
            "opus-4.0 priced wrong: {cost_40}"
        );
        let cost_41 = turn_cost_usd("claude-opus-4-1-20250805", &usage);
        assert!(
            (cost_41 - 90.0).abs() < 1e-9,
            "opus-4.1 priced wrong: {cost_41}"
        );
    }

    #[test]
    fn gpt_codex_tiers() {
        // 1M input + 1M output per tier.
        let usage = TurnUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..Default::default()
        };
        // 5.6 Sol: $4 + $20 = $24. Bare gpt-5.6 also routes to Sol.
        for model in ["gpt-5.6-sol", "gpt-5.6", "GPT-5.6-Sol"] {
            let cost = flat_turn_cost_usd(model, &usage);
            assert!((cost - 24.0).abs() < 1e-9, "{model} -> {cost}, want 24.0");
        }
        // 5.6 Terra: $2 + $12 = $14.
        assert!((flat_turn_cost_usd("gpt-5.6-terra", &usage) - 14.0).abs() < 1e-9);
        // 5.6 Luna: $0.20 + $1.20 = $1.40.
        assert!((flat_turn_cost_usd("gpt-5.6-luna", &usage) - 1.40).abs() < 1e-9);
        // GPT-6 Sol: $2 + $10 = $12 — not the 5.6 Sol tier.
        assert!((flat_turn_cost_usd("gpt-6-sol", &usage) - 12.0).abs() < 1e-9);
        // GPT-6.1 Sol: same $2 + $10 = $12.
        assert!((flat_turn_cost_usd("GPT-6.1-Sol", &usage) - 12.0).abs() < 1e-9);
        // GPT-6 Luna: $0.10 + $0.50 = $0.60 — not the 5.6 Luna tier.
        assert!((flat_turn_cost_usd("GPT-6-Luna", &usage) - 0.60).abs() < 1e-9);
        // gpt-5.5 kept its $5 + $30 = $35 when 5.6 was cut.
        assert!((flat_turn_cost_usd("gpt-5.5", &usage) - 35.0).abs() < 1e-9);
        // Codex tier: $1.75 + $14 = $15.75.
        assert!((flat_turn_cost_usd("gpt-5.3-codex", &usage) - 15.75).abs() < 1e-9);
    }

    #[test]
    fn gpt_astra_uses_its_own_standard_short_context_pricing() {
        let costs = get_model_costs("gpt-6-astra");
        assert_eq!(costs.input, 10.0);
        assert_eq!(costs.cache_read, 1.0);
        assert_eq!(costs.cache_write, 12.50);
        assert_eq!(costs.cache_write_1h, 12.50);
        assert_eq!(costs.output, 50.0);

        let usage = TurnUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            cache_read_tokens: 1_000_000,
            ..Default::default()
        };
        assert!((flat_turn_cost_usd("GPT-6-Astra", &usage) - 61.0).abs() < 1e-9);
    }

    /// GPT-6.2 Astra is cheaper than 6 Astra and must not fall into its tier
    /// via the "astra" substring; 6.2 Sol is priced like 6.1 Sol.
    #[test]
    fn gpt_6_2_pricing() {
        let costs = get_model_costs("gpt-6.2-astra");
        assert_eq!(costs.input, 8.0);
        assert_eq!(costs.cache_read, 0.40);
        assert_eq!(costs.cache_write, 10.0);
        assert_eq!(costs.output, 40.0);

        let usage = TurnUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            cache_read_tokens: 1_000_000,
            ..Default::default()
        };
        // $8 + $40 + $0.40.
        assert!((flat_turn_cost_usd("GPT-6.2-Astra", &usage) - 48.40).abs() < 1e-9);
        // $2 + $10 + $0.10.
        assert!((flat_turn_cost_usd("gpt-6.2-sol", &usage) - 12.10).abs() < 1e-9);
        // 6.1 Terra must not fall into 5.6 Terra's tier: $1 + $5 + $0.05.
        assert!((flat_turn_cost_usd("gpt-6.1-terra", &usage) - 6.05).abs() < 1e-9);
    }

    #[test]
    fn gpt_cached_input_discount() {
        // 1M cache-read tokens at 90% off input.
        let usage = TurnUsage {
            cache_read_tokens: 1_000_000,
            ..Default::default()
        };
        assert!((flat_turn_cost_usd("gpt-5.6-sol", &usage) - 0.40).abs() < 1e-9);
        assert!((flat_turn_cost_usd("gpt-6-sol", &usage) - 0.20).abs() < 1e-9);
        // 6.1 Sol halves 6 Sol's cached-input price.
        assert!((flat_turn_cost_usd("gpt-6.1-sol", &usage) - 0.10).abs() < 1e-9);
        assert!((flat_turn_cost_usd("gpt-6-luna", &usage) - 0.01).abs() < 1e-9);
    }

    /// Haiku 5.5 must not fall through to the bare-`haiku` (3.5) branch, and
    /// its dated form must resolve too.
    #[test]
    fn haiku_5_5_short_prompt_tier() {
        let usage = TurnUsage {
            input_tokens: 50_000,
            output_tokens: 1_000_000,
            ..Default::default()
        };
        // 50K × $0.10/M + 1M × $0.50/M.
        for model in ["claude-haiku-5-5", "claude-haiku-5-5-20261001"] {
            assert!((turn_cost_usd(model, &usage) - 0.505).abs() < 1e-9, "{model}");
        }
        // Haiku 4.5 is untouched.
        assert!((turn_cost_usd("claude-haiku-4-5", &usage) - 5.05).abs() < 1e-9);
    }

    /// The tier switch counts input + cache writes + cache reads, with a strict
    /// `>` — exactly 100K stays on the short tier, one more token flips every
    /// rate in the turn to the long tier.
    #[test]
    fn haiku_5_5_long_prompt_threshold() {
        let at = TurnUsage {
            input_tokens: 10_000,
            cache_creation_tokens: 40_000,
            cache_creation_1h_tokens: 40_000,
            cache_read_tokens: 50_000,
            output_tokens: 1_000,
            ..Default::default()
        };
        // 10K×0.10 + 40K×0.20 + 50K×0.01 + 1K×0.50, per M.
        let short = turn_cost_usd("claude-haiku-5-5", &at);
        assert!((short - 0.0100).abs() < 1e-9, "short={short}");

        let over = TurnUsage {
            input_tokens: 10_001,
            ..at
        };
        // 10001×0.50 + 40K×1.00 + 50K×0.05 + 1K×2.50, per M.
        let long = turn_cost_usd("claude-haiku-5-5", &over);
        assert!((long - 0.0500005).abs() < 1e-9, "long={long}");

        // Other models never switch tiers.
        assert!((turn_cost_usd("claude-sonnet-5-5", &over)
            - turn_cost_usd("claude-sonnet-5-5", &at)
            - 0.000002)
            .abs()
            < 1e-9);
    }

    #[test]
    fn unknown_model_falls_back() {
        let usage = TurnUsage {
            input_tokens: 1_000_000,
            output_tokens: 0,
            ..Default::default()
        };
        // Unknown falls back to $5/$25 tier.
        let cost = turn_cost_usd("some-future-model", &usage);
        assert!((cost - 5.0).abs() < 1e-9);
    }
}
