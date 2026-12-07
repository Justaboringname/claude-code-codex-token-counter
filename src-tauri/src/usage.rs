use chrono::{DateTime, Datelike, Days, Duration, Local, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::claude_limits::{ProductShare, WeekBreakdown, WeekMeters};
use crate::prices::PriceTable;

#[derive(Debug, Deserialize)]
struct LogLine {
    #[serde(rename = "type")]
    ty: Option<String>,
    timestamp: Option<String>,
    message: Option<MessageField>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    // Top-level request id — half of ccusage's dedup key. The same message.id
    // can recur under a new request id when /btw replays a parent message.
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    // Marks subagent / sidechain rows. ccusage prefers the non-sidechain copy
    // when a message is replayed across a sidechain.
    #[serde(rename = "isSidechain")]
    is_sidechain: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum MessageField {
    Obj(MessageObj),
    #[allow(dead_code)]
    Other(serde_json::Value),
}

#[derive(Debug, Deserialize)]
struct MessageObj {
    id: Option<String>,
    model: Option<String>,
    usage: Option<UsageObj>,
    content: Option<serde_json::Value>,
    // Null on partial streaming rows; set on the row with the final usage.
    #[serde(default)]
    stop_reason: Option<String>,
}

// The API types usage counters as integer|null. A null must read as 0: a
// failed field would turn the whole message into MessageField::Other and drop
// the row.
fn null_as_zero<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    Ok(Option::<u64>::deserialize(d)?.unwrap_or(0))
}

#[derive(Debug, Deserialize)]
struct UsageObj {
    #[serde(default, deserialize_with = "null_as_zero")]
    input_tokens: u64,
    #[serde(default, deserialize_with = "null_as_zero")]
    output_tokens: u64,
    #[serde(default, deserialize_with = "null_as_zero")]
    cache_creation_input_tokens: u64,
    #[serde(default, deserialize_with = "null_as_zero")]
    cache_read_input_tokens: u64,
    #[serde(default)]
    speed: Option<String>,
    #[serde(default)]
    service_tier: Option<String>,
    // Breakdown of cache_creation_input_tokens by TTL. 5m-TTL cache writes
    // are billed at 1.25× base input, 1h-TTL at 2× — so we must split them
    // to price correctly. Older JSONL lines omit this object; we then treat
    // all cache creation as 5m (the historical behaviour).
    #[serde(default)]
    cache_creation: Option<CacheCreation>,
    // Per-call breakdown of one request. Kept as raw JSON so an unexpected item
    // shape can't make the whole line fail to parse (see advisor_calls).
    #[serde(default)]
    iterations: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct CacheCreation {
    #[serde(default, deserialize_with = "null_as_zero")]
    ephemeral_1h_input_tokens: u64,
}

/// One `advisor_message` iteration: the call the advisor tool made inside a
/// request, on its own model. The row's top-level usage is the sum of the
/// `message` iterations only (checked on every row with iterations,
/// 2026-10-19), so these are billed on top without double counting.
#[derive(Debug, Clone, PartialEq)]
struct AdvisorCall {
    model: String,
    input: u64,
    output: u64,
    cache_write: u64,
    cache_write_1h: u64,
    cache_read: u64,
}

/// The advisor calls in a row's `usage.iterations`. Other iteration types are
/// ignored: `message` is already the top-level usage, and the one
/// `fallback_message` row on record carries the top-level usage itself.
fn advisor_calls(iterations: Option<&serde_json::Value>, parent_model: &str) -> Vec<AdvisorCall> {
    let Some(items) = iterations.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let num = |it: &serde_json::Value, k: &str| it.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
    items
        .iter()
        .filter(|it| it.get("type").and_then(|v| v.as_str()) == Some("advisor_message"))
        .map(|it| AdvisorCall {
            // Billed as its own model at standard speed; the parent's `-fast`
            // tag isn't inherited. A missing/unknown id falls back to the parent.
            model: it
                .get("model")
                .and_then(|v| v.as_str())
                .and_then(normalize_model)
                .unwrap_or_else(|| parent_model.trim_end_matches("-fast").to_string()),
            input: num(it, "input_tokens"),
            output: num(it, "output_tokens"),
            cache_write: num(it, "cache_creation_input_tokens"),
            cache_write_1h: it
                .get("cache_creation")
                .map(|c| num(c, "ephemeral_1h_input_tokens"))
                .unwrap_or(0),
            cache_read: num(it, "cache_read_input_tokens"),
        })
        .collect()
}

#[derive(Debug, Serialize, Clone, Default)]
pub struct ModelUsage {
    #[serde(rename = "in")]
    pub input: f64,
    pub out: f64,
    #[serde(rename = "cacheWrite")]
    pub cache_write: f64,
    // The 1h-TTL subset of `cache_write` (which is the 5m+1h total). Carried
    // separately only so cost can reprice it at 2× — token displays and
    // total_tokens keep using `cache_write` and must NOT add this, or the 1h
    // tokens would be double-counted.
    #[serde(rename = "cacheWrite1h")]
    pub cache_write_1h: f64,
    #[serde(rename = "cacheRead")]
    pub cache_read: f64,
    // Dollar cost, computed by the backend so the frontend doesn't need
    // to keep a parallel pricing table. Kept as Option<> so older cached
    // payloads deserialize cleanly in the browser preview path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    #[serde(rename = "priceSource", skip_serializing_if = "Option::is_none")]
    pub price_source: Option<PriceSource>,
    // Estimated output (k tokens) of requests whose final usage line was never
    // written (see EstInputs), and its dollar cost. Already INCLUDED in `out`
    // and `cost` (fold_output_estimate); reported for transparency only.
    #[serde(rename = "outEst", skip_serializing_if = "is_zero")]
    pub out_est: f64,
    #[serde(rename = "costEst", skip_serializing_if = "Option::is_none")]
    pub cost_est: Option<f64>,
    #[serde(skip)]
    est: EstInputs,
}

fn is_zero(x: &f64) -> bool {
    *x == 0.0
}

#[derive(Debug, Serialize, Clone, Default)]
pub struct ToolUsage {
    pub name: String,
    pub calls: u64,
    pub tokens: u64,
}

#[derive(Debug, Serialize, Clone, Default)]
pub struct Usage {
    #[serde(rename = "byModel")]
    pub by_model: HashMap<String, ModelUsage>,
    #[serde(rename = "byTool")]
    pub by_tool: Vec<ToolUsage>,
    // Two spend series over the same buckets: `sparkline` stays Claude-only
    // (its historical meaning, so cached frontend payloads keep rendering)
    // and `sparklineCodex` carries the Codex overlay line.
    #[serde(rename = "sparkline")]
    pub sparkline: Vec<f64>,
    #[serde(rename = "sparklineCodex")]
    pub sparkline_codex: Vec<f64>,
    // Official Codex rolling-window quota (5h + weekly used_percent straight
    // from the newest token_count event) — None when ~/.codex is absent.
    #[serde(rename = "codexQuota", skip_serializing_if = "Option::is_none")]
    pub codex_quota: Option<crate::codex::CodexQuota>,
    #[serde(rename = "sparkLeft")]
    pub spark_left: String,
    #[serde(rename = "sparkRight")]
    pub spark_right: String,
    #[serde(rename = "rangeLabel")]
    pub range_label: String,
    #[serde(rename = "totalCost")]
    pub total_cost: f64,
    // Sum of ModelUsage.cost_est — the estimated part already INCLUDED in total_cost.
    #[serde(rename = "totalCostEst")]
    pub total_cost_est: f64,
    #[serde(rename = "totalTokens")]
    pub total_tokens: f64,
    #[serde(rename = "deltaPct")]
    pub delta_pct: Option<f64>,
    // Rolling-window credit meters. Always computed regardless of selected
    // range, so the UI can show subscription-quota progress.
    #[serde(rename = "creditUsed5h")]
    pub credit_used_5h: f64,
    #[serde(rename = "creditUsedWeek")]
    pub credit_used_week: f64,
    #[serde(rename = "creditLimit5h")]
    pub credit_limit_5h: f64,
    #[serde(rename = "creditLimitWeek")]
    pub credit_limit_week: f64,
    #[serde(rename = "planLabel")]
    pub plan_label: String,
    #[serde(rename = "planId")]
    pub plan_id: String,
    #[serde(rename = "sessionStart")]
    pub session_start: Option<String>,
    // Raw-token rollups — ccusage-style. Useful as a second reference
    // against the derived "credit" number, since Anthropic has never
    // publicly defined the token↔credit ratio.
    #[serde(rename = "tokens5h")]
    pub tokens_5h: f64,
    #[serde(rename = "tokensWeek")]
    pub tokens_week: f64,
    // Number of events in the current 5h window whose service_tier was
    // "priority" (or legacy speed=="fast"). Zero on this user's data
    // today but we surface it for observability.
    #[serde(rename = "priorityEvents5h")]
    pub priority_events_5h: u64,
    // ISO timestamp of when the current 5h block started. Defined as
    // the earliest event within the last 5 hours; becomes None if there
    // has been no activity in the last 5 hours.
    #[serde(rename = "activeBlockStart")]
    pub active_block_start: Option<String>,
    // ccusage-compatible raw-token limit for the 5h block, empirically
    // observed as ~58.6M tokens for Max 5x (the historical 100% ceiling).
    // Surfaced alongside the credit-based limit so the UI can show both.
    #[serde(rename = "tokenLimit5h")]
    pub token_limit_5h: f64,
    // Age/error state of the price table that priced this scan, so the UI can
    // flag a LiteLLM table that silently stopped updating.
    #[serde(rename = "priceHealth", skip_serializing_if = "Option::is_none")]
    pub price_health: Option<crate::prices::PriceHealth>,
}

fn normalize_model(raw: &str) -> Option<String> {
    let r = raw.to_lowercase();
    if r.contains("synthetic") {
        return None;
    }
    // Any claude-* id counts, so a new family (e.g. Mythos) shows up flagged as
    // an estimate instead of silently vanishing from the totals.
    if !(r.starts_with("claude-") || is_claude_model(&r)) {
        return None;
    }
    // Strip trailing -YYYYMMDD date suffix
    let canonical = match r.rsplit_once('-') {
        Some((head, tail)) if tail.len() == 8 && tail.chars().all(|c| c.is_ascii_digit()) => {
            head.to_string()
        }
        _ => r.clone(),
    };
    Some(canonical)
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
struct Pricing {
    input: f64,
    output: f64,
    // 5m-TTL cache write = 1.25× base input.
    cache_write: f64,
    // 1h-TTL cache write = 2× base input. ccusage splits these; lumping 1h
    // into the 5m rate undercounts heavy cache users (deep research) ~10%.
    cache_write_1h: f64,
    cache_read: f64,
}

/// Where a model's rates came from. `Estimate` means no published price was
/// found for that exact id, so a family fallback was used; the UI flags it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PriceSource {
    Litellm,
    Builtin,
    Estimate,
}

// Ids whose built-in row was checked against an official price (2026-10-16).
// Every other id the built-in table reaches gets a family guess → Estimate.
const BUILTIN_VERIFIED: &[&str] = &[
    "claude-fable-5-1",
    "claude-fable-5",
    "claude-mythos-5-1",
    "claude-mythos-5",
    "claude-opus-5-5",
    "claude-opus-5",
    "claude-opus-4-8",
    "claude-opus-4-7",
    "claude-opus-4-6",
    "claude-opus-4-5",
    "claude-sonnet-5-5",
    "claude-sonnet-5",
    "claude-sonnet-4-6",
    "claude-sonnet-4-5",
    "claude-haiku-5-5",
    "claude-haiku-4-5",
    "gpt-6-astra",
    "gpt-6.1-sol",
    "gpt-6-sol",
    "gpt-6-luna",
    "gpt-5.6",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-5.6-cyber",
    "gpt-5.5",
    "gpt-5.5-pro",
    "gpt-5.5-cyber",
    "gpt-5.4",
    "gpt-5.4-pro",
    "gpt-5.4-mini",
    "gpt-5.4-nano",
    "gpt-5.3-codex",
    "gpt-5.2",
    "gpt-5.2-pro",
    "gpt-5.2-codex",
    "gpt-5.1",
    "gpt-5.1-codex",
    "gpt-5.1-codex-max",
    "gpt-5.1-codex-mini",
    "gpt-5",
    "gpt-5-codex",
    "gpt-5-mini",
    "gpt-5-nano",
    "gpt-5-pro",
    "codex-mini-latest",
];

fn is_claude_model(m: &str) -> bool {
    m.starts_with("claude")
        || ["opus", "sonnet", "haiku", "fable"]
            .iter()
            .any(|f| m.contains(f))
}

/// Split a usage id into (model, tier suffix, long-context). Claude ids only
/// ever carry "-fast" (fast mode); Codex ids (codex.rs) may carry "-long" (a
/// prompt over 272K) followed by the requested tier: "-fast" (priority),
/// "-flex" or "-ultrafast".
fn split_billing_id(m: &str) -> (&str, Option<&'static str>, bool) {
    let (rest, tier) = ["-ultrafast", "-flex", "-fast"]
        .into_iter()
        .find_map(|t| m.strip_suffix(t).map(|r| (r, Some(t))))
        .unwrap_or((m, None));
    match rest.strip_suffix("-long") {
        Some(base) if !is_claude_model(base) => (base, tier, true),
        _ => (rest, tier, false),
    }
}

/// Rates for a usage id: the LiteLLM table first (exact model id), then the
/// built-in table. Tier and long-context suffixes multiply whichever base wins.
fn pricing_with(model: &str, table: Option<&PriceTable>) -> (Pricing, PriceSource) {
    let m = model.to_lowercase();
    let (base, tier, long) = split_billing_id(&m);
    let claude = is_claude_model(base);
    let builtin = if claude {
        claude_pricing(base)
    } else {
        codex_pricing(base)
    };
    let verified = BUILTIN_VERIFIED.contains(&base);
    let remote = table.and_then(|t| t.get(base)).map(|r| Pricing {
        input: r.input,
        output: r.output,
        // Missing cache reads fall back to the verified built-in row, then to
        // 0.1× of the remote input.
        cache_read: r.cache_read.unwrap_or(if verified {
            builtin.cache_read
        } else {
            r.input * 0.1
        }),
        // Codex has one cache-write rate (no TTLs); rows without one bill
        // writes like the built-in table does.
        cache_write: r.cache_write.unwrap_or(
            r.input
                * if claude {
                    1.25
                } else {
                    codex_write_factor(base)
                },
        ),
        cache_write_1h: if claude {
            r.cache_write_1h.unwrap_or(r.input * 2.0)
        } else {
            r.cache_write.unwrap_or(r.input * codex_write_factor(base))
        },
    });
    let (p, mut source) = match remote {
        // A remote row that disagrees >2× with an officially verified built-in
        // row is more likely an upstream typo than a price change, and it would
        // reprice all history at once. Keep the verified rate and flag the row
        // so the conflict is visible.
        Some(r) if verified && !roughly_agrees(&r, &builtin) => (builtin, PriceSource::Estimate),
        Some(r) => (r, PriceSource::Litellm),
        None if verified => (builtin, PriceSource::Builtin),
        None => (builtin, PriceSource::Estimate),
    };
    let (f_in, f_out) = if claude {
        // Fast mode is 2× on Opus 4.8 / 5 / 5.5 ($10/$50, $10/$50, $8/$40);
        // Opus 4.6's retired fast mode was 6×. Other families have no
        // published fast price, so their 6× is a guess and the row is
        // flagged. Cache multipliers stack on top.
        let f = if tier != Some("-fast") {
            1.0
        } else if base.contains("opus-5") || base.contains("opus-4-8") {
            2.0
        } else {
            if !base.contains("opus-4-6") {
                source = PriceSource::Estimate;
            }
            6.0
        };
        (f, f)
    } else {
        // OpenAI tiers, uniform across input, cached, cache-write and output
        // (LiteLLM *_priority / *_flex / *_ultrafast rows, 2026-10-20):
        // priority ("Fast" in Codex) 2×, 2.5× on GPT-5.5; flex 0.5×;
        // ultrafast 6×, published only for GPT-6 Astra and GPT-6.1 Sol. A
        // prompt over 272K bills 2× input (all kinds) and 1.5× output, and
        // stacks with the tier.
        let t = match tier {
            Some("-fast") if base.starts_with("gpt-5.5") => 2.5,
            Some("-fast") => 2.0,
            Some("-flex") => 0.5,
            Some(_) => {
                if !(base.starts_with("gpt-6-astra") || base.starts_with("gpt-6.1-sol")) {
                    source = PriceSource::Estimate;
                }
                6.0
            }
            None => 1.0,
        };
        if tier.is_some() && !base.starts_with("gpt-") {
            source = PriceSource::Estimate;
        }
        let (l_in, l_out) = if long { (2.0, 1.5) } else { (1.0, 1.0) };
        (t * l_in, t * l_out)
    };
    (
        Pricing {
            input: p.input * f_in,
            output: p.output * f_out,
            cache_write: p.cache_write * f_in,
            cache_write_1h: p.cache_write_1h * f_in,
            cache_read: p.cache_read * f_in,
        },
        source,
    )
}

// Input, output and cache-read rates each within 2× of the reference.
fn roughly_agrees(a: &Pricing, b: &Pricing) -> bool {
    let close = |x: f64, y: f64| {
        if x == 0.0 || y == 0.0 {
            x == y
        } else {
            (0.5..=2.0).contains(&(x / y))
        }
    };
    close(a.input, b.input) && close(a.output, b.output) && close(a.cache_read, b.cache_read)
}

#[cfg(test)]
fn pricing(model: &str) -> Pricing {
    pricing_with(model, None).0
}

fn claude_pricing(m: &str) -> Pricing {
    // (input, output, cache read) per MTok from the Anthropic pricing page,
    // verified 2026-10-16. Versioned rows must precede their family fallback
    // ("opus-5-5" before "opus", "sonnet-5-5" before "sonnet-5"). Cache writes
    // are a uniform 1.25× (5m) / 2× (1h) of base input; cache reads are not
    // (0.1× standard, 0.05× Opus/Sonnet 5.5, 0.025× Fable 5.1), so they're
    // listed per model. Opus 4/4.1 ($15/$75) predate any retained transcript.
    let (input, output, cache_read) = if m.contains("fable-5-1") || m.contains("mythos-5-1") {
        (10.0, 50.0, 0.25)
    } else if m.contains("fable") || m.contains("mythos") {
        (10.0, 50.0, 1.0)
    } else if m.contains("opus-5-5") {
        (4.0, 20.0, 0.2)
    } else if m.contains("opus") {
        // Opus 4.5 through Opus 5.
        (5.0, 25.0, 0.5)
    } else if m.contains("haiku-5-5") {
        // Prompts ≤100K tokens. Longer prompts bill at 5× per request, which
        // the per-day rollups can't reconstruct, so they're underestimated.
        (0.1, 0.5, 0.01)
    } else if m.contains("haiku") {
        (1.0, 5.0, 0.1)
    } else if m.contains("sonnet-5-5") {
        (2.0, 10.0, 0.1)
    } else if m.contains("sonnet-5") {
        (2.0, 10.0, 0.2)
    } else {
        // Sonnet 4.x and fallback
        (3.0, 15.0, 0.3)
    };
    Pricing {
        input,
        output,
        cache_write: input * 1.25,
        cache_write_1h: input * 2.0,
        cache_read,
    }
}

// OpenAI GPT-5/GPT-6 families, API-equivalent standard-tier rates per MTok,
// verified 2026-10-16 against developers.openai.com/api/docs/pricing; delisted
// models retain their last published rates. GPT-6 rows match by prefix because
// "gpt-5.6-sol" contains "6-sol".
// Codex entries carry cached input in `cache_read` and
// `cache_write_input_tokens` in `cache_write` (see codex_write_factor). The
// requested service tier and the >272K long-context tier arrive as id
// suffixes and are applied in pricing_with; the default 272K context window
// stays below the long-context threshold, but model_context_window can raise
// it to 872K.
fn codex_pricing(m: &str) -> Pricing {
    let (input, cache_read, output) = if m.starts_with("gpt-6-astra") {
        (10.0, 1.0, 50.0)
    } else if m.starts_with("gpt-daybreak-red") {
        // Preview models; rates from LiteLLM, not yet checked officially.
        (12.5, 1.25, 75.0)
    } else if m.starts_with("gpt-daybreak-blue") {
        (4.0, 0.4, 20.0)
    } else if m.starts_with("gpt-6.1-sol") {
        (2.0, 0.1, 10.0)
    } else if m.starts_with("gpt-6-sol") {
        (2.0, 0.2, 10.0)
    } else if m.starts_with("gpt-6-luna") {
        (0.1, 0.01, 0.5)
    } else if m.contains("-cyber") {
        (12.5, 1.25, 75.0)
    } else if m.contains("5.6-terra") {
        (2.0, 0.2, 12.0)
    } else if m.contains("5.6-luna") {
        (0.2, 0.02, 1.2)
    } else if m == "gpt-5.6" || m.contains("5.6-sol") {
        // The unsuffixed gpt-5.6 alias routes to GPT-5.6 Sol. Promotional
        // rate "at least through 2026-11-21"; the list rate was $5/$0.5/$30.
        (4.0, 0.4, 20.0)
    } else if m.contains("5.5-pro") || m.contains("5.4-pro") {
        // Pro models do not publish a cached-input rate.
        (30.0, 0.0, 180.0)
    } else if m.contains("5.5") {
        (5.0, 0.5, 30.0)
    } else if m.contains("5.4-mini") {
        (0.75, 0.075, 4.5)
    } else if m.contains("5.4-nano") {
        (0.2, 0.02, 1.25)
    } else if m.contains("5.4") {
        (2.5, 0.25, 15.0)
    } else if m.contains("5.2-pro") {
        (21.0, 0.0, 168.0)
    } else if m.contains("5.2") || m.contains("5.3") {
        (1.75, 0.175, 14.0)
    } else if m.starts_with("gpt-5.1-codex-mini") {
        (0.25, 0.025, 2.0)
    } else if m == "codex-mini-latest" {
        (1.5, 0.375, 6.0)
    } else if m.starts_with("gpt-5-pro") {
        (15.0, 0.0, 120.0)
    } else if m.starts_with("gpt-5-mini") {
        (0.25, 0.025, 2.0)
    } else if m.starts_with("gpt-5-nano") {
        (0.05, 0.005, 0.4)
    } else if m == "gpt-5"
        || m.starts_with("gpt-5-")
        || m == "gpt-5.1"
        || m.starts_with("gpt-5.1-")
        || m == "codex"
        || m == "codex-auto-review"
    {
        // GPT-5 / GPT-5.1 family and the internal automatic approval reviewer.
        // No public billable model mapping is documented for
        // `codex-auto-review`, so its legacy rate remains an estimate.
        (1.25, 0.125, 10.0)
    } else {
        // Unknown future GPT/Codex slugs use the latest known flagship price
        // (GPT-6 Astra) as a conservative estimate instead of silently falling
        // back to a cheaper legacy rate.
        (10.0, 1.0, 50.0)
    };
    Pricing {
        input,
        output,
        cache_write: input * codex_write_factor(m),
        cache_write_1h: input * codex_write_factor(m),
        cache_read,
    }
}

// GPT-6, GPT-6.1, GPT-5.6 and the daybreak previews bill cache writes at 1.25×
// input. Older models publish no write price, so their writes bill as input.
fn codex_write_factor(m: &str) -> f64 {
    if m.starts_with("gpt-6") || m.contains("5.6") || m.starts_with("gpt-daybreak") {
        1.25
    } else {
        1.0
    }
}

fn cost_k(u: &ModelUsage, p: &Pricing) -> f64 {
    // cache_write is the 5m+1h total; the 5m portion is the remainder after
    // peeling off the 1h subset (clamped so a stray 1h>total can't go negative).
    let cw_5m = (u.cache_write - u.cache_write_1h).max(0.0);
    (u.input * p.input
        + u.out * p.output
        + cw_5m * p.cache_write
        + u.cache_write_1h * p.cache_write_1h
        + u.cache_read * p.cache_read)
        / 1000.0
}

/// Adds the estimated unlogged output to `u.out` (so `cost_k` bills it at the
/// output rate) and records the added part in out_est/cost_est. Returns its cost.
fn fold_output_estimate(u: &mut ModelUsage, p: &Pricing, c: OutCoef) -> f64 {
    u.out_est = u.est.out_k(c);
    if u.out_est <= 0.0 {
        return 0.0;
    }
    let ce = u.out_est * p.output / 1000.0;
    u.out += u.out_est;
    u.cost_est = Some(ce);
    ce
}

fn calc_cost_k_with(u: &ModelUsage, model: &str, table: Option<&PriceTable>) -> f64 {
    cost_k(u, &pricing_with(model, table).0)
}

#[cfg(test)]
fn calc_cost_k(u: &ModelUsage, model: &str) -> f64 {
    calc_cost_k_with(u, model, None)
}

/// Effective rates that differ between two price tables, for every id given.
/// Because history is repriced at the current table, each of these is a step
/// in all-time spend.
fn price_changes<'a>(
    ids: impl IntoIterator<Item = &'a String>,
    old: Option<&PriceTable>,
    new: &PriceTable,
) -> Vec<serde_json::Value> {
    ids.into_iter()
        .filter_map(|id| {
            let (o, os) = pricing_with(id, old);
            let (n, ns) = pricing_with(id, Some(new));
            (o != n).then(|| {
                serde_json::json!({
                    "model": id,
                    "old": { "rates": o, "source": os },
                    "new": { "rates": n, "source": ns },
                })
            })
        })
        .collect()
}

/// Append one JSON line per stored model whose effective rates changed with a
/// price-table refresh, to `price_changes.jsonl` next to the store. Returns
/// how many models changed.
pub fn log_price_changes(old: Option<&PriceTable>, new: &PriceTable) -> usize {
    let store = {
        let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        load_store()
    };
    let ids: std::collections::BTreeSet<String> =
        store.values().flat_map(|d| d.keys().cloned()).collect();
    let changes = price_changes(&ids, old, new);
    if changes.is_empty() {
        return 0;
    }
    let Some(path) = store_path().map(|p| p.with_file_name("price_changes.jsonl")) else {
        return changes.len();
    };
    let at = chrono::Utc::now().to_rfc3339();
    let mut text = String::new();
    for mut c in changes.iter().cloned() {
        c["at"] = serde_json::Value::String(at.clone());
        text.push_str(&c.to_string());
        text.push('\n');
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = f.write_all(text.as_bytes());
    }
    changes.len()
}

// Subscription plan limits. Each Claude Code subscription tier has two
// rolling quota windows: a 5-hour rolling window and a 7-day rolling window.
// Numbers verified 2026-04 from the Claude Max help-center docs.
//
//   Pro       $20/mo   5h:    550_000  week:   5_000_000
//   Max 5x   $100/mo   5h:  3_300_000  week:  41_670_000
//   Max 20x  $200/mo   5h: 11_000_000  week:  83_330_000
#[derive(Debug, Clone, Copy)]
pub struct Plan {
    pub id: &'static str,
    pub label: &'static str,
    // Credit-based limits (est., from third-party community sources).
    pub limit_5h: f64,
    pub limit_week: f64,
    // Raw-token 5h limit — ccusage-compatible. Max 5x's ~58.6M figure is
    // derived empirically from historical 100% blocks; Pro and Max 20x
    // scale proportionally to the credit ratio until we can verify
    // them directly.
    pub token_limit_5h: f64,
}

// Plan limits are in *weighted-credits* (priority-tier burndown units).
//
// CALIBRATION (2026-04-23): Cross-referenced against the Anthropic
// Settings → Usage page, which reports "Current session: 17% used"
// for a Max 5x user whose weighted_credits 5h sum was ~10M. That
// pins the actual 5h cap at ≈ 60M weighted credits (10M / 0.17).
// Earlier we derived 10M from ccusage's 58.6M raw-token empirical
// observation — but ccusage's own label says "assuming 58,642,988
// token limit", which is just the historical max of this user's
// blocks, not a documented cap. Anthropic's 17% is the ground truth.
//
// Pro and Max 20x scale from Max 5x using the third-party credit
// ratios (Pro ≈ 1/6 of 5x, Max 20x ≈ 10/3 of 5x). Weekly caps use
// the same ~12.6× week-to-5h ratio from the third-party numbers.
pub const PLAN_PRO: Plan = Plan {
    id: "pro",
    label: "Pro",
    limit_5h: 10_000_000.0,       // 60M × (550K / 3.3M)
    limit_week: 126_000_000.0,    // 10M × 12.6
    token_limit_5h: 58_000_000.0, // raw-token ceiling, proportional
};
pub const PLAN_MAX_5X: Plan = Plan {
    id: "max5x",
    label: "Max 5x",
    limit_5h: 60_000_000.0,        // calibrated from Anthropic Settings 17%
    limit_week: 756_000_000.0,     // 60M × 12.6
    token_limit_5h: 350_000_000.0, // ≈ 58.6M / 0.17
};
pub const PLAN_MAX_20X: Plan = Plan {
    id: "max20",
    label: "Max 20x",
    limit_5h: 200_000_000.0,         // 60M × (11M / 3.3M)
    limit_week: 2_520_000_000.0,     // 200M × 12.6
    token_limit_5h: 1_166_000_000.0, // proportional
};

pub fn plan_from_id(id: &str) -> Plan {
    match id {
        "pro" => PLAN_PRO,
        "max20" | "max-20x" | "max_20x" => PLAN_MAX_20X,
        _ => PLAN_MAX_5X,
    }
}

// Credit conversion.
//
// Anthropic does NOT publicly document the Max-subscription credit
// formula. The nearest public analogue is the Priority-tier burndown
// formula (platform.claude.com/docs/en/api/service-tiers), which we
// adopt as a defensible public heuristic:
//
//   credit = input + output + 0.1 × cache_read + 1.25 × cache_write_5m
//
// No model multiplier, no 5× on output. Those are our adjustments
// from an earlier cost-based formula; the priority-tier doc treats
// input and output equally and doesn't weight by family.
//
// Caveats: (1) cache_creation_input_tokens lumps both 5m and 1h TTLs;
// we treat it as 5m (1.25×) since 5m is the common case. (2) Max
// subscription quota probably follows a related but non-identical
// formula — treat this as an informed estimate.
fn weighted_credits(u: &UsageObj) -> f64 {
    credits_of(
        u.input_tokens,
        u.output_tokens,
        u.cache_read_input_tokens,
        u.cache_creation_input_tokens,
    )
}

fn credits_of(input: u64, output: u64, cache_read: u64, cache_write: u64) -> f64 {
    input as f64 + output as f64 + 0.1 * cache_read as f64 + 1.25 * cache_write as f64
}

// ---- Output estimate for requests without a final usage line --------------
//
// Workflow subagent transcripts (subagents/workflows/wf_*/agent-*.jsonl) often
// keep only a request's partial streaming rows: stop_reason null and
// output_tokens stuck at the 3–9 of the first chunk. The real output,
// thinking included, is logged nowhere else. Such a request's output is
// estimated from what its rows did record:
//
//   out ≈ visible × visible_bytes + signature × signature_bytes
//
// visible = text + thinking text + compact tool_use input JSON, signature =
// thinking signature (the encrypted thinking, which tracks its hidden length).
// Lengths are UTF-8 bytes. The coefficients are refit each scan per model
// family on every complete request on disk (OutCoefs::fit).

/// How long a request with no stop_reason must be quiet before it counts as
/// abandoned rather than still streaming. The final row is written right after
/// the last content block, so a live request never sits this long; without the
/// guard the max-merge store would keep an in-flight estimate after the real
/// usage arrives and count it twice.
const EST_SETTLE_MINUTES: i64 = 15;

/// The estimate's inputs, summed over requests. Persisted as raw features
/// rather than estimated tokens so a refit reprices every day the same way
/// (like the price table) instead of ratcheting through the store's max-merge.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct EstInputs {
    // Visible and signature bytes / 1000.
    visible_k: f64,
    signature_k: f64,
    // Output tokens (k) the rows did record; already counted in `out`.
    logged_k: f64,
}

impl EstInputs {
    fn add(&mut self, o: &EstInputs) {
        self.visible_k += o.visible_k;
        self.signature_k += o.signature_k;
        self.logged_k += o.logged_k;
    }

    /// Unlogged output (k tokens). Applied to per-day sums instead of per
    /// request: the two differed by ≤0.02% on 2026-10-16..19 real data, since
    /// recorded output is a few tokens against thousands estimated.
    fn out_k(&self, c: OutCoef) -> f64 {
        (c.visible * self.visible_k + c.signature * self.signature_k - self.logged_k).max(0.0)
    }
}

/// Output tokens per byte of visible content and of thinking signature.
#[derive(Debug, Clone, Copy, PartialEq)]
struct OutCoef {
    visible: f64,
    signature: f64,
}

// Fewer complete requests than this, or a non-positive coefficient, keeps the
// fallback for that family.
const MIN_FIT_SAMPLES: usize = 200;

// 2026-10-19 fits on this machine's complete requests (bytes): Opus n=15.8k,
// Fable n=357. Other families use Opus's.
const OUT_COEF_OPUS: OutCoef = OutCoef {
    visible: 0.44,
    signature: 0.27,
};
const OUT_COEF_FABLE: OutCoef = OutCoef {
    visible: 0.42,
    signature: 0.31,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Family {
    Opus,
    Fable,
    Sonnet,
    Haiku,
}

fn family_of(model: &str) -> Family {
    if model.contains("fable") {
        Family::Fable
    } else if model.contains("sonnet") {
        Family::Sonnet
    } else if model.contains("haiku") {
        Family::Haiku
    } else {
        Family::Opus
    }
}

/// Two-variable least squares through the origin: y ≈ a·x1 + c·x2.
fn fit_out_coef(samples: &[(f64, f64, f64)]) -> Option<OutCoef> {
    if samples.len() < MIN_FIT_SAMPLES {
        return None;
    }
    let (mut s11, mut s22, mut s12, mut s1y, mut s2y) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for &(x1, x2, y) in samples {
        s11 += x1 * x1;
        s22 += x2 * x2;
        s12 += x1 * x2;
        s1y += x1 * y;
        s2y += x2 * y;
    }
    let det = s11 * s22 - s12 * s12;
    if det.abs() < f64::EPSILON * s11 * s22 {
        return None;
    }
    let a = (s1y * s22 - s2y * s12) / det;
    let c = (s11 * s2y - s12 * s1y) / det;
    (a > 0.0 && c > 0.0 && a.is_finite() && c.is_finite()).then_some(OutCoef {
        visible: a,
        signature: c,
    })
}

/// Per-family coefficients for one scan.
#[derive(Debug, Clone, Default)]
struct OutCoefs {
    fitted: HashMap<Family, OutCoef>,
}

impl OutCoefs {
    /// Fit each family on its complete requests (bytes in, final
    /// output_tokens out). Opus's estimate predicted complete workflow
    /// requests within 1% on 2026-10-19, so main-session requests are pooled.
    fn fit(groups: &ReqGroups) -> Self {
        let mut samples: HashMap<Family, Vec<(f64, f64, f64)>> = HashMap::new();
        for g in groups.values() {
            if g.stopped {
                let (v, s) = g.lengths();
                samples
                    .entry(g.family)
                    .or_default()
                    .push((v as f64, s as f64, g.final_out as f64));
            }
        }
        OutCoefs {
            fitted: samples
                .into_iter()
                .filter_map(|(f, s)| fit_out_coef(&s).map(|c| (f, c)))
                .collect(),
        }
    }

    fn for_model(&self, model: &str) -> OutCoef {
        let fam = family_of(model);
        if let Some(c) = self.fitted.get(&fam) {
            return *c;
        }
        match fam {
            Family::Fable => OUT_COEF_FABLE,
            _ => self
                .fitted
                .get(&Family::Opus)
                .copied()
                .unwrap_or(OUT_COEF_OPUS),
        }
    }
}

/// One content block's lengths, keyed so a block logged on several rows
/// (resumed-session copies, /btw replays) counts once.
#[derive(Debug, Clone, Copy, PartialEq)]
struct BlockLen {
    key: u64,
    visible: u64,
    signature: u64,
}

// io::Write sink that only counts bytes, to measure tool input JSON without
// allocating it.
struct ByteCount(u64);

impl std::io::Write for ByteCount {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0 += b.len() as u64;
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn block_key(tag: &str, id: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    // DefaultHasher::new() is fixed-key, so keys agree across rows and files.
    let mut h = std::collections::hash_map::DefaultHasher::new();
    tag.hash(&mut h);
    id.hash(&mut h);
    h.finish()
}

/// Lengths of the text, thinking and tool_use blocks in one row's content.
/// Server-side blocks (server_tool_use, advisor_tool_result) are not the
/// model's own output and are skipped, as in the fit.
fn content_blocks(content: &serde_json::Value) -> Vec<BlockLen> {
    let Some(items) = content.as_array() else {
        return Vec::new();
    };
    fn s<'a>(b: &'a serde_json::Value, k: &str) -> &'a str {
        b.get(k).and_then(|v| v.as_str()).unwrap_or("")
    }
    let mut out = Vec::new();
    for b in items {
        match b.get("type").and_then(|v| v.as_str()) {
            Some("text") => {
                let t = s(b, "text");
                out.push(BlockLen {
                    key: block_key("text", t),
                    visible: t.len() as u64,
                    signature: 0,
                });
            }
            Some("thinking") => {
                let (t, sig) = (s(b, "thinking"), s(b, "signature"));
                out.push(BlockLen {
                    key: block_key("thinking", if sig.is_empty() { t } else { sig }),
                    visible: t.len() as u64,
                    signature: sig.len() as u64,
                });
            }
            Some("redacted_thinking") => {
                let d = s(b, "data");
                out.push(BlockLen {
                    key: block_key("redacted", d),
                    visible: 0,
                    signature: d.len() as u64,
                });
            }
            Some("tool_use") => {
                let mut n = ByteCount(0);
                if let Some(input) = b.get("input") {
                    let _ = serde_json::to_writer(&mut n, input);
                }
                out.push(BlockLen {
                    key: block_key("tool_use", s(b, "id")),
                    visible: n.0,
                    signature: 0,
                });
            }
            _ => {}
        }
    }
    out
}

/// Every row of one (message.id, requestId) request. Streaming logs one
/// content block per row and dedup keeps a single row, so the estimate's
/// inputs are collected across the whole group.
#[derive(Debug, Clone, PartialEq)]
struct ReqGroup {
    family: Family,
    stopped: bool,
    // output_tokens of the row that carried stop_reason (the fit's target).
    final_out: u64,
    last_ts: Option<DateTime<Utc>>,
    blocks: Vec<BlockLen>,
}

impl ReqGroup {
    fn lengths(&self) -> (u64, u64) {
        self.blocks
            .iter()
            .fold((0, 0), |(v, s), b| (v + b.visible, s + b.signature))
    }

    fn settled_without_usage(&self, now: DateTime<Utc>) -> bool {
        !self.stopped
            && self
                .last_ts
                .is_some_and(|t| now - t >= Duration::minutes(EST_SETTLE_MINUTES))
    }
}

type ReqGroups = HashMap<(String, Option<String>), ReqGroup>;

/// `$CLAUDE_CONFIG_DIR/projects` when set (Claude Code's own override, one
/// directory), else ~/.claude/projects. A Finder-launched app only sees
/// CLAUDE_CONFIG_DIR if it is set for launchd.
pub(crate) fn projects_root() -> Option<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(v) if !v.is_empty() => Some(PathBuf::from(v).join("projects")),
        _ => dirs::home_dir().map(|h| h.join(".claude").join("projects")),
    }
}

fn list_jsonl_files() -> Vec<PathBuf> {
    let Some(root) = projects_root() else {
        return Vec::new();
    };
    let pattern = format!(
        "{}/**/*.jsonl",
        glob::Pattern::escape(&root.to_string_lossy())
    );
    glob::glob(&pattern)
        .map(|it| it.filter_map(Result::ok).collect())
        .unwrap_or_default()
}

// ---- All-time persistence -------------------------------------------------
//
// Claude Code prunes transcripts older than `cleanupPeriodDays` (default 30),
// so summing the on-disk JSONL only yields a rolling ~30-day window — the
// "All-time" total silently shrinks as old days age out. To make All-time
// genuinely cumulative we persist a per-day, per-model token tally to the OS
// app-data dir and overlay the live (still-on-disk) days on top each poll.
// Pruned days survive in the store; present days keep growing.

#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq)]
struct TokenTally {
    #[serde(default)]
    input: f64,
    #[serde(default)]
    out: f64,
    #[serde(default, rename = "cacheWrite")]
    cache_write: f64,
    // 1h-TTL subset of cache_write. Defaults to 0 for store files written
    // before this field existed; max-merge backfills it for any day still
    // on disk on the next poll (pruned-pre-fix days stay at 0 — they predate
    // the data and are a negligible tail).
    #[serde(default, rename = "cacheWrite1h")]
    cache_write_1h: f64,
    #[serde(default, rename = "cacheRead")]
    cache_read: f64,
    // EstInputs of the day's requests that lost their final usage line: raw
    // features, so the estimate is recomputed with the current coefficients
    // at read time. Absent (0) in files from before 2026-10-19.
    #[serde(default, rename = "estVisible", skip_serializing_if = "is_zero")]
    est_visible: f64,
    #[serde(default, rename = "estSignature", skip_serializing_if = "is_zero")]
    est_signature: f64,
    #[serde(default, rename = "estLogged", skip_serializing_if = "is_zero")]
    est_logged: f64,
}

impl TokenTally {
    fn est_inputs(&self) -> EstInputs {
        EstInputs {
            visible_k: self.est_visible,
            signature_k: self.est_signature,
            logged_k: self.est_logged,
        }
    }
}

fn usage_from_tally(tw: &TokenTally) -> ModelUsage {
    ModelUsage {
        input: tw.input,
        out: tw.out,
        cache_write: tw.cache_write,
        cache_write_1h: tw.cache_write_1h,
        cache_read: tw.cache_read,
        est: tw.est_inputs(),
        ..Default::default()
    }
}

// date (YYYY-MM-DD, local) -> model -> token tally. BTreeMap so serialization
// is deterministic (stable key order) — that's what makes the "save only if
// changed" diff below reliable, and keeps the on-disk file human-diffable.
type DailyStore = BTreeMap<String, BTreeMap<String, TokenTally>>;

// Serialize access to the on-disk store so the 15s poll, the file-watcher
// refresh, and the background range-warmer can't interleave a read-modify-write.
static STORE_LOCK: Mutex<()> = Mutex::new(());

fn store_path() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("claude-code-token-counter").join("daily_usage.json"))
}

fn load_store_at(p: &std::path::Path) -> DailyStore {
    let Ok(text) = std::fs::read_to_string(p) else {
        return DailyStore::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

fn save_store_at(p: &std::path::Path, store: &DailyStore) {
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(json) = serde_json::to_string(store) else {
        return;
    };
    // tmp + rename so a crash mid-write can't corrupt the live file.
    let _ = crate::write_atomic(p, json.as_bytes());
}

/// An advisory lock on a side file, held until the returned File drops.
/// STORE_LOCK only serializes threads of one process; this also covers a
/// second Token Counter process (the background app and a dev build) doing
/// the same read-modify-write of the store. None if the file can't be opened
/// or locked (the caller then goes on unlocked, as before).
fn lock_store_file(store: &std::path::Path) -> Option<std::fs::File> {
    let path = store.with_file_name("daily_usage.lock");
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .ok()?;
    file.lock().ok()?;
    Some(file)
}

fn load_store() -> DailyStore {
    match store_path() {
        Some(p) => load_store_at(&p),
        None => DailyStore::new(),
    }
}

fn save_store(store: &DailyStore) {
    if let Some(p) = store_path() {
        save_store_at(&p, store);
    }
}

// Overlay freshly-computed live days onto the persisted store using an
// elementwise MAX per (date, model, field) — NOT overwrite.
//
// Why max: `cleanupPeriodDays` prunes per *file* (by mtime), and one calendar
// day's events can span several session files (a session resumed across
// midnight, subagent/workflow logs). So a day passes through a window where
// it's *partially* pruned — one file gone, another still present — and during
// that window `live[date]` is smaller than the day's true total. Overwrite
// would replace the good stored value with the diminished one and silently
// lose spend (the very bug we're fixing, in miniature). Max dominates
// overwrite: equal for a fully-present day, and only differs when live < stored
// (i.e. data loss), which is exactly when we want to keep the stored value.
// Consequence by design: if a transcript is ever rewritten *downward*, max
// keeps the higher figure — correct for a spend counter (the spend happened).
fn merge_live(store: &mut DailyStore, live: &DailyStore) {
    for (date, models) in live {
        let day = store.entry(date.clone()).or_default();
        for (model, t) in models {
            let e = day.entry(model.clone()).or_default();
            e.input = e.input.max(t.input);
            e.out = e.out.max(t.out);
            e.cache_write = e.cache_write.max(t.cache_write);
            e.cache_write_1h = e.cache_write_1h.max(t.cache_write_1h);
            e.cache_read = e.cache_read.max(t.cache_read);
            e.est_visible = e.est_visible.max(t.est_visible);
            e.est_signature = e.est_signature.max(t.est_signature);
            e.est_logged = e.est_logged.max(t.est_logged);
        }
    }
}

// Collapse the per-day store into a single cumulative per-model tally.
#[cfg(test)]
fn sum_store(store: &DailyStore) -> HashMap<String, TokenTally> {
    sum_store_since(store, None)
}

// Per-model tally of the days on or after `since` (local date; keys are
// YYYY-MM-DD, so the string order is the date order), or of every day.
fn sum_store_since(
    store: &DailyStore,
    since: Option<chrono::NaiveDate>,
) -> HashMap<String, TokenTally> {
    let since = since.map(|d| d.to_string());
    let mut out: HashMap<String, TokenTally> = HashMap::new();
    for (date, models) in store {
        if since.as_deref().is_some_and(|s| date.as_str() < s) {
            continue;
        }
        for (model, t) in models {
            let e = out.entry(model.clone()).or_default();
            e.input += t.input;
            e.out += t.out;
            e.cache_write += t.cache_write;
            e.cache_write_1h += t.cache_write_1h;
            e.cache_read += t.cache_read;
            e.est_visible += t.est_visible;
            e.est_signature += t.est_signature;
            e.est_logged += t.est_logged;
        }
    }
    out
}

// Bumped when the Codex parser changes what it counts or the ids it bills
// under. 2 (2026-10-21): archived/compressed rollouts, per-response usage
// records, fork dedup, tier and long-context suffixes ("gpt-6-sol" usage can
// now be "gpt-6-sol-fast").
const CODEX_STORE_VERSION: &str = "2";

// Codex never prunes its rollouts, so a day whose Codex usage is still on disk
// can be re-derived. After a parser change its stored Codex tallies are
// replaced once instead of max-merged; otherwise the old figures under old ids
// would stay next to the new ones and inflate All-time.
fn reset_rederivable_codex_days(store: &mut DailyStore, live: &DailyStore) {
    for (date, models) in live {
        if models.keys().any(|m| !is_claude_model(m)) {
            if let Some(day) = store.get_mut(date) {
                day.retain(|m, _| is_claude_model(m));
            }
        }
    }
}

/// The codex_store_version marker for a scan: the version plus the exec log
/// sources (codex_exec.rs) the Codex days were derived with, so changing a
/// source or its model re-derives them too. None when the scan couldn't read
/// those sources — it must neither re-derive nor rewrite the marker.
fn codex_store_marker(exec_sources: Option<&str>) -> Option<String> {
    exec_sources.map(|fp| {
        if fp.is_empty() {
            CODEX_STORE_VERSION.to_string()
        } else {
            format!("{CODEX_STORE_VERSION}\n{fp}")
        }
    })
}

// Merge the live days into the persisted store (saving only if something grew)
// and return the merged store. Returns None when the store path/IO is
// unavailable so the caller falls back to window-only data.
fn persist_and_cumulative(live: &DailyStore, exec_sources: Option<&str>) -> Option<DailyStore> {
    let _guard = STORE_LOCK.lock().ok()?;
    let _other_processes = store_path().and_then(|p| lock_store_file(&p));
    let mut store = load_store();
    let before = serde_json::to_string(&store).unwrap_or_default();
    let marker = store_path().map(|p| p.with_file_name("codex_store_version"));
    let want = codex_store_marker(exec_sources);
    let migrate = match (&marker, &want) {
        (Some(m), Some(w)) => std::fs::read_to_string(m).ok().as_deref() != Some(w.as_str()),
        _ => false,
    };
    if migrate {
        reset_rederivable_codex_days(&mut store, live);
    }
    merge_live(&mut store, live);
    let after = serde_json::to_string(&store).unwrap_or_default();
    if before != after {
        save_store(&store);
    }
    if let (true, Some(m), Some(w)) = (migrate, marker, want) {
        let _ = std::fs::write(m, w);
    }
    Some(store)
}

// ---- Products without local logs -------------------------------------------
//
// Chats, Cowork and Claude Duet use the same limits as Claude Code but leave no
// transcript on this Mac, so their tokens are unknown. The official weekly
// breakdown gives each product's percentage of the week. Since 2026-12-02 their
// spend is folded into the Claude model rows (no rows of their own), so a
// model's row is what the whole subscription spent on it:
//
//   other $ = Claude Code $ × (100 − Claude Code %) / Claude Code %
//
// spread over the models in Claude Code's own mix. When the week's meters were
// read (weekly %, and the Fable-tier usage as a % of the week), the other
// products' quota is split by tier instead: the tier's share of the week, less
// what Claude Code's scoped models used, is theirs on the scoped model; the
// rest of their quota went to the unscoped ones (Opus). A scoped API $ costs
// SCOPED_QUOTA_PER_DOLLAR times the quota of an unscoped one, so this split
// moves dollars, not just labels. Shares are whole numbers: a 2% row is ±25%.
// A week the app never read officially adds nothing.

/// Fable-tier (Fable, Mythos) API $ use this many times the weekly quota of
/// Opus API $. Measured 2.6 on 2026-10-21 (Max: Opus $16.4 per weekly point,
/// Fable 5.1 $6.4); the scoped half of an Ultra week holds about $800 of the
/// tier against $2,000 of Opus for the other half, i.e. 2.5.
const SCOPED_QUOTA_PER_DOLLAR: f64 = 2.5;
/// Under this weekly %, whole-number shares are too coarse to split by tier.
const MIN_WEEKLY_PCT_FOR_TIER_SPLIT: f64 = 5.0;

/// Ignored real-data tests may read the price table and the week files
/// (read-only inputs) with TC_TEST_REAL_INPUTS set; the store stays off in
/// every test.
fn test_reads_real_inputs() -> bool {
    cfg!(test) && std::env::var_os("TC_TEST_REAL_INPUTS").is_some()
}

/// Models that count against the model-scoped (Fable-tier) weekly meter.
fn is_scoped_model(m: &str) -> bool {
    m.contains("fable") || m.contains("mythos")
}

/// Week start (RFC 3339, minute-snapped) -> the latest breakdown read for it.
type WeekShares = BTreeMap<String, Vec<ProductShare>>;
/// Same keys -> the latest meters read for that week.
type WeekMetersByStart = BTreeMap<String, WeekMeters>;

fn week_shares_path() -> Option<PathBuf> {
    store_path().map(|p| p.with_file_name("week_breakdowns.json"))
}

fn week_meters_path() -> Option<PathBuf> {
    store_path().map(|p| p.with_file_name("week_meters.json"))
}

fn load_json_at<T: serde::de::DeserializeOwned + Default>(p: &std::path::Path) -> T {
    std::fs::read_to_string(p)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// The week a breakdown read belongs to (minute-snapped `window_started_at`,
/// the key of both week files), or None when the read was not fetched inside
/// that window. A read can only describe the window it was taken in; one that
/// names a window already over (or not begun) when it was fetched is wrong.
/// On 2026-12-06 such a read, carrying the current week's figures (weekly
/// 61.2%, Fable meter 82%), was filed under the week before and replaced that
/// finished week's final figures.
fn breakdown_week_key(window_start: &str, fetched_at: &str) -> Option<String> {
    let start = DateTime::parse_from_rfc3339(window_start)
        .ok()?
        .with_timezone(&Utc);
    let fetched = DateTime::parse_from_rfc3339(fetched_at)
        .ok()?
        .with_timezone(&Utc);
    // window_started_at jitters by a second or so.
    let key = week_start_from_reset(start, start);
    let inside = fetched >= key - Duration::minutes(1) && fetched < key + Duration::days(7);
    inside.then(|| key.to_rfc3339())
}

/// Keeps the latest breakdown (and meters) per week. `fetched_at` is when the
/// read came from the endpoint (a cached read keeps its original time).
pub fn record_week_breakdown(b: &WeekBreakdown, fetched_at: &str) {
    let Some(key) = breakdown_week_key(&b.window_start, fetched_at) else {
        return;
    };
    if let Some(p) = week_shares_path() {
        let mut weeks: WeekShares = load_json_at(&p);
        if weeks.get(&key) != Some(&b.rows) {
            weeks.insert(key.clone(), b.rows.clone());
            if let Ok(json) = serde_json::to_string(&weeks) {
                let _ = crate::write_atomic(&p, json.as_bytes());
            }
        }
    }
    if let (Some(m), Some(p)) = (b.meters, week_meters_path()) {
        let mut weeks: WeekMetersByStart = load_json_at(&p);
        if weeks.get(&key) != Some(&m) {
            weeks.insert(key, m);
            if let Ok(json) = serde_json::to_string(&weeks) {
                let _ = crate::write_atomic(&p, json.as_bytes());
            }
        }
    }
}

/// The other products' $ per Claude Code $ in one week, at Claude Code's mix.
fn other_per_code(rows: &[ProductShare]) -> f64 {
    let code = rows
        .iter()
        .find(|r| r.key == "claude_code")
        .map_or(0.0, |r| r.percent);
    if code <= 0.0 {
        return 0.0;
    }
    rows.iter()
        .filter(|r| r.key != "claude_code" && r.percent > 0.0)
        .map(|r| r.percent)
        .sum::<f64>()
        / code
}

/// One officially read week.
#[derive(Debug, Clone, PartialEq)]
struct ProductWeek {
    start: DateTime<Utc>,
    other_per_code: f64,
    meters: Option<WeekMeters>,
}

fn product_weeks(shares: &WeekShares, meters: &WeekMetersByStart) -> Vec<ProductWeek> {
    shares
        .iter()
        .filter_map(|(start, rows)| {
            let other_per_code = other_per_code(rows);
            (other_per_code > 0.0).then_some(())?;
            Some(ProductWeek {
                start: DateTime::parse_from_rfc3339(start)
                    .ok()?
                    .with_timezone(&Utc),
                other_per_code,
                meters: meters.get(start).copied(),
            })
        })
        .collect()
}

fn load_product_weeks() -> Vec<ProductWeek> {
    match (week_shares_path(), week_meters_path()) {
        (Some(s), Some(m)) => product_weeks(&load_json_at(&s), &load_json_at(&m)),
        _ => Vec::new(),
    }
}

/// Claude Code spend (incl. the output estimate) and tokens of one model, in
/// one week or overall. Tokens in thousands, like ModelUsage.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct ModelSpend {
    cost: f64,
    input: f64,
    out: f64,
    cache_write: f64,
    cache_write_1h: f64,
    cache_read: f64,
    last: Option<DateTime<Utc>>,
}

impl ModelSpend {
    fn add_entry(&mut self, e: &Entry, cost: f64, t: DateTime<Utc>) {
        self.cost += cost;
        self.input += e.in_k;
        self.out += e.out_k;
        self.cache_write += e.cw_k;
        self.cache_write_1h += e.cw1h_k;
        self.cache_read += e.cr_k;
        self.last = self.last.max(Some(t));
    }

    fn merge(&mut self, o: &ModelSpend) {
        self.cost += o.cost;
        self.input += o.input;
        self.out += o.out;
        self.cache_write += o.cache_write;
        self.cache_write_1h += o.cache_write_1h;
        self.cache_read += o.cache_read;
        self.last = self.last.max(o.last);
    }

    /// This spend's token mix, sized to `cost` dollars.
    fn sized_to(&self, cost: f64) -> ModelSpend {
        let k = if self.cost > 0.0 {
            cost / self.cost
        } else {
            0.0
        };
        ModelSpend {
            cost,
            input: self.input * k,
            out: self.out * k,
            cache_write: self.cache_write * k,
            cache_write_1h: self.cache_write_1h * k,
            cache_read: self.cache_read * k,
            last: None,
        }
    }
}

/// The other products' dollars of one whole week, by model. `week` is Claude
/// Code's spend that week; `fallback(scoped)` names a model of that tier when
/// Claude Code used none that week.
fn split_week(
    week: &HashMap<String, ModelSpend>,
    other_per_code: f64,
    meters: Option<WeekMeters>,
    fallback: impl Fn(bool) -> Option<String>,
) -> Vec<(String, f64)> {
    let code: f64 = week.values().map(|s| s.cost).sum();
    if code <= 0.0 || other_per_code <= 0.0 {
        return Vec::new();
    }
    // `usd` over the week's models (of one tier, or all), by their spend.
    let by_mix = |usd: f64, tier: Option<bool>| -> Vec<(String, f64)> {
        let pool: Vec<(&String, f64)> = week
            .iter()
            .filter(|(m, s)| s.cost > 0.0 && tier.is_none_or(|t| is_scoped_model(m) == t))
            .map(|(m, s)| (m, s.cost))
            .collect();
        let sum: f64 = pool.iter().map(|(_, c)| c).sum();
        if sum <= 0.0 {
            return Vec::new();
        }
        pool.into_iter()
            .map(|(m, c)| (m.clone(), usd * c / sum))
            .collect()
    };
    let Some(m) = meters.filter(|m| m.weekly_pct >= MIN_WEEKLY_PCT_FOR_TIER_SPLIT) else {
        return by_mix(code * other_per_code, None);
    };
    let k = SCOPED_QUOTA_PER_DOLLAR;
    let code_scoped: f64 = week
        .iter()
        .filter(|(m, _)| is_scoped_model(m))
        .map(|(_, s)| s.cost)
        .sum();
    // Quota in units of one unscoped API $.
    let code_units = (code - code_scoped) + k * code_scoped;
    let other_units = code_units * other_per_code;
    let scoped_frac = (m.scoped_pct_of_weekly / m.weekly_pct).clamp(0.0, 1.0);
    let other_scoped_units =
        (scoped_frac * (code_units + other_units) - k * code_scoped).clamp(0.0, other_units);
    let mut out = Vec::new();
    let mut unplaced = 0.0;
    for (usd, scoped) in [
        (other_scoped_units / k, true),
        (other_units - other_scoped_units, false),
    ] {
        if usd <= 0.0 {
            continue;
        }
        let mix = by_mix(usd, Some(scoped));
        if !mix.is_empty() {
            out.extend(mix);
        } else if let Some(id) = fallback(scoped) {
            out.push((id, usd));
        } else {
            unplaced += usd;
        }
    }
    if unplaced > 0.0 {
        out.extend(by_mix(unplaced, None));
    }
    out
}

/// Claude Code spend per officially read week, gathered while scanning, and
/// the other products' share folded into model rows from it.
struct ProductSpend {
    weeks: Vec<ProductWeek>,
    /// Whole week, every Claude entry: the split depends on the week's totals.
    by_week: Vec<HashMap<String, ModelSpend>>,
    /// Claude Code $ of each week inside the selected range.
    in_range: Vec<f64>,
    /// Every Claude entry, any time: token mix and fallback models.
    overall: HashMap<String, ModelSpend>,
}

impl ProductSpend {
    fn new(weeks: Vec<ProductWeek>) -> Self {
        let n = weeks.len();
        Self {
            weeks,
            by_week: vec![HashMap::new(); n],
            in_range: vec![0.0; n],
            overall: HashMap::new(),
        }
    }

    fn add(&mut self, e: &Entry, cost: f64, in_range: bool) {
        let (Provider::Claude, Some(t), false) = (e.provider, e.ts, self.weeks.is_empty()) else {
            return;
        };
        self.overall
            .entry(e.model.clone())
            .or_default()
            .add_entry(e, cost, t);
        let Some(w) = self
            .weeks
            .iter()
            .position(|w| t >= w.start && t < w.start + Duration::days(7))
        else {
            return;
        };
        self.by_week[w]
            .entry(e.model.clone())
            .or_default()
            .add_entry(e, cost, t);
        if in_range {
            self.in_range[w] += cost;
        }
    }

    /// Model id -> the other products' spend and estimated tokens in range.
    /// A week partly in range (Month starting mid-week) gets its whole-week
    /// split scaled by the in-range part of Claude Code's spend.
    fn fold(&self) -> HashMap<String, ModelSpend> {
        let latest = |scoped: bool| {
            self.overall
                .iter()
                .filter(|(m, s)| is_scoped_model(m) == scoped && s.cost > 0.0)
                .max_by_key(|(_, s)| s.last)
                .map(|(m, _)| m.clone())
        };
        let mut out: HashMap<String, ModelSpend> = HashMap::new();
        for (w, pw) in self.weeks.iter().enumerate() {
            let week = &self.by_week[w];
            let code: f64 = week.values().map(|s| s.cost).sum();
            if code <= 0.0 || self.in_range[w] <= 0.0 {
                continue;
            }
            let frac = (self.in_range[w] / code).min(1.0);
            for (id, usd) in split_week(week, pw.other_per_code, pw.meters, latest) {
                let usd = usd * frac;
                let mix = week
                    .get(&id)
                    .filter(|s| s.cost > 0.0)
                    .or_else(|| self.overall.get(&id).filter(|s| s.cost > 0.0));
                let add = mix.map_or(
                    ModelSpend {
                        cost: usd,
                        ..Default::default()
                    },
                    |m| m.sized_to(usd),
                );
                out.entry(id).or_default().merge(&add);
            }
        }
        out
    }
}

pub enum Range {
    Session,
    Today,
    Week,
    Month,
    All,
}

impl Range {
    fn parse(s: &str) -> Self {
        match s {
            "session" => Range::Session,
            "today" => Range::Today,
            "week" => Range::Week,
            "month" => Range::Month,
            _ => Range::All,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Range::Session => "Current session",
            Range::Today => "Today",
            Range::Week => "This week",
            Range::Month => "This month",
            Range::All => "All-time",
        }
    }

    fn start(&self) -> Option<DateTime<Utc>> {
        let now = Local::now();
        match self {
            // Session is handled via session_id filter, not a time window
            Range::Session => None,
            Range::Today => {
                let d = now.date_naive().and_hms_opt(0, 0, 0).unwrap();
                Local
                    .from_local_datetime(&d)
                    .single()
                    .map(|x| x.with_timezone(&Utc))
            }
            Range::Week => Some(week_window()),
            Range::Month => {
                let d = now
                    .date_naive()
                    .with_day(1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap();
                Local
                    .from_local_datetime(&d)
                    .single()
                    .map(|x| x.with_timezone(&Utc))
            }
            Range::All => None,
        }
    }
}

// "This week" follows the official Claude weekly limit, which resets at a
// fixed weekly instant (Wed 05:00 UTC on this account), not calendar Monday.
// The reset comes from the last good `claude_quota.json` snapshot that
// get_claude_quota persists; a stale one still works because the reset recurs
// every 7 days. Without a snapshot (never signed in), fall back to the user's
// reset as they know it, Wednesday 01:00 local.
fn week_window() -> DateTime<Utc> {
    match official_weekly_reset() {
        Some(reset) => week_start_from_reset(reset, Utc::now()),
        None => fallback_week_start(),
    }
}

fn official_weekly_reset() -> Option<DateTime<Utc>> {
    // Tests stay machine-independent, like the store and the remote price table.
    if cfg!(test) {
        return None;
    }
    let dir = dirs::data_dir()?.join("claude-code-token-counter");
    let parse = |s: &str| {
        DateTime::parse_from_rfc3339(s.trim())
            .ok()
            .map(|t| t.with_timezone(&Utc))
    };
    // Any reset ever seen is a valid anchor (it recurs weekly), so remember the
    // last one: an ok snapshot can come back without a weekly resets_at.
    let anchor = dir.join("week_anchor");
    let fresh = std::fs::read_to_string(dir.join("claude_quota.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<crate::claude_limits::ClaudeQuota>(&t).ok())
        .and_then(|q| q.weekly?.resets_at)
        .and_then(|r| parse(&r));
    match fresh {
        Some(t) => {
            // Minute-snapped, so the per-fetch jitter doesn't rewrite the file.
            let snapped = week_start_from_reset(t, t).to_rfc3339();
            if std::fs::read_to_string(&anchor).ok().as_deref() != Some(snapped.as_str()) {
                let _ = std::fs::write(&anchor, &snapped);
            }
            Some(t)
        }
        None => parse(&std::fs::read_to_string(&anchor).ok()?),
    }
}

// Start of the 7-day quota window containing `now`, given any one reset
// instant. The endpoint jitters resets_at by a fraction of a second
// (05:00:00.767), so snap it to the nearest minute first.
fn week_start_from_reset(reset: DateTime<Utc>, now: DateTime<Utc>) -> DateTime<Utc> {
    const MINUTE_MS: i64 = 60_000;
    const WEEK_MS: i64 = 7 * 86_400_000;
    let anchor = (reset.timestamp_millis() + MINUTE_MS / 2).div_euclid(MINUTE_MS) * MINUTE_MS;
    let weeks = (now.timestamp_millis() - anchor).div_euclid(WEEK_MS);
    DateTime::from_timestamp_millis(anchor + weeks * WEEK_MS).unwrap_or(now - Duration::days(7))
}

fn fallback_week_start() -> DateTime<Utc> {
    Local
        .from_local_datetime(&last_wednesday_1am(Local::now().naive_local()))
        .earliest()
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|| Utc::now() - Duration::days(7))
}

/// The latest Wednesday 01:00 at or before `now` (local wall clock). Date
/// arithmetic, not 24h steps, so a DST change inside the week can't shift it.
fn last_wednesday_1am(now: chrono::NaiveDateTime) -> chrono::NaiveDateTime {
    let since_wed = (now.weekday().num_days_from_monday() + 5) % 7;
    let start = (now.date() - Days::new(since_wed as u64))
        .and_hms_opt(1, 0, 0)
        .unwrap_or(now);
    if start > now {
        start - Days::new(7)
    } else {
        start
    }
}

// Sparkline left label for the week: "Wed 1am" (local) at the quota reset.
fn week_start_label(start: DateTime<Utc>) -> String {
    let l = start.with_timezone(&Local);
    if l.minute() == 0 {
        l.format("%a %-I%P").to_string()
    } else {
        l.format("%a %-I:%M%P").to_string()
    }
}

fn extract_tool_uses(content: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(arr) = content.as_array() {
        for item in arr {
            if item.get("type").and_then(|v| v.as_str()) == Some("tool_use") {
                if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                    out.push(name.to_string());
                }
            }
        }
    }
    out
}

// ---- Claude pass with a per-file parse cache --------------------------------
//
// 2026-11-07: ~2,100 transcripts / 6 GB took ≈5.7 s to parse, and every write
// by a running session triggered another full rescan (old build, 60 s with a
// session writing: 32% of a core on average, 100% during each scan). Parses
// are now cached per file and a scan re-reads only files whose size or mtime
// changed — whole files, not tails: an active transcript is tens of MB at
// most, so re-reading it is tens of ms, and truncation or rewrites need no
// special case.
//
// The merge must reproduce one sequential read of every file exactly:
// rows are concatenated in `list_jsonl_files` order (dedupe_entries keeps the
// first of tied rows, so order is part of the result), request groups merge
// as if their rows had been folded in that order, and session spans keep the
// first-seen latest row.

/// (sessionId, first, last) assistant row time of one session.
type CurrentSession = (String, DateTime<Utc>, DateTime<Utc>);

/// "Current session" inputs: every assistant row with a sessionId and a
/// timestamp, usage or not (find_latest_session's criteria before 2026-11-07,
/// when it was a second full read).
#[derive(Debug, Clone, Default, PartialEq)]
struct SessionSpans {
    // sessionId -> (first, last) assistant row time.
    spans: HashMap<String, (DateTime<Utc>, DateTime<Utc>)>,
    // The latest row; on a tie, the first one in scan order.
    latest: Option<(DateTime<Utc>, String)>,
}

impl SessionSpans {
    fn note(&mut self, sid: &str, ts: DateTime<Utc>) {
        match self.spans.get_mut(sid) {
            Some(span) => {
                span.0 = span.0.min(ts);
                span.1 = span.1.max(ts);
            }
            None => {
                self.spans.insert(sid.to_string(), (ts, ts));
            }
        }
        if self.latest.as_ref().is_none_or(|(t, _)| ts > *t) {
            self.latest = Some((ts, sid.to_string()));
        }
    }

    /// Fold in the spans of a file that comes later in scan order.
    fn merge(&mut self, later: &SessionSpans) {
        for (sid, &(first, last)) in &later.spans {
            match self.spans.get_mut(sid) {
                Some(span) => {
                    span.0 = span.0.min(first);
                    span.1 = span.1.max(last);
                }
                None => {
                    self.spans.insert(sid.clone(), (first, last));
                }
            }
        }
        if let Some((ts, sid)) = &later.latest {
            if self.latest.as_ref().is_none_or(|(t, _)| ts > t) {
                self.latest = Some((*ts, sid.clone()));
            }
        }
    }

    /// (sessionId, first, last) of the most recently active session.
    fn current(&self) -> Option<CurrentSession> {
        let (_, sid) = self.latest.as_ref()?;
        self.spans.get(sid).map(|&(s, e)| (sid.clone(), s, e))
    }
}

/// Fold the groups of a file that comes later in scan order into `into`, the
/// way parse_claude_event folds rows: the first row fixes the family, blocks
/// keep their first-seen copy and order.
fn merge_groups(into: &mut ReqGroups, later: &ReqGroups) {
    for (key, g) in later {
        let Some(m) = into.get_mut(key) else {
            into.insert(key.clone(), g.clone());
            continue;
        };
        m.stopped |= g.stopped;
        m.final_out = m.final_out.max(g.final_out);
        if g.last_ts.is_some() && g.last_ts > m.last_ts {
            m.last_ts = g.last_ts;
        }
        for b in &g.blocks {
            if !m.blocks.iter().any(|x| x.key == b.key) {
                m.blocks.push(*b);
            }
        }
    }
}

/// Everything the Claude pass takes from one transcript file.
#[derive(Debug, Clone, Default, PartialEq)]
struct ClaudeFileParse {
    entries: Vec<Entry>,
    groups: ReqGroups,
    sessions: SessionSpans,
}

impl ClaudeFileParse {
    /// None when the file can't be opened (it then contributes nothing).
    fn read(path: &Path, price_table: Option<&PriceTable>) -> Option<Self> {
        let file = File::open(path).ok()?;
        let mut p = Self::default();
        for line in BufReader::new(file).lines() {
            // A bad (e.g. non-UTF-8) line is skipped, not the rest of the file.
            let Ok(line) = line else {
                continue;
            };
            let Some(ev) = parse_log_line(&line) else {
                continue;
            };
            if ev.ty.as_deref() == Some("assistant") {
                if let (Some(sid), Some(ts)) =
                    (ev.session_id.as_deref(), parse_ts(ev.timestamp.as_deref()))
                {
                    p.sessions.note(sid, ts);
                }
            }
            parse_claude_event(ev, price_table, &mut p.entries, &mut p.groups);
        }
        Some(p)
    }
}

struct CachedClaudeFile {
    len: u64,
    modified: Option<SystemTime>,
    parse: ClaudeFileParse,
}

struct ClaudeCache {
    // The table the cached rows' cost_k was priced on. cost_k is a dedup
    // tie-breaker, so a new table drops the cache instead of repricing rows
    // (a refresh lands about once a day; the cold parse is parallel).
    prices: Option<Arc<PriceTable>>,
    files: BTreeMap<PathBuf, CachedClaudeFile>,
}

impl ClaudeCache {
    const fn new() -> Self {
        Self {
            prices: None,
            files: BTreeMap::new(),
        }
    }
}

static CLAUDE_CACHE: Mutex<ClaudeCache> = Mutex::new(ClaudeCache::new());

/// The Claude pass over `files`, merged in that order.
#[derive(Debug, Default, PartialEq)]
struct ClaudeScan {
    entries: Vec<Entry>,
    groups: ReqGroups,
    sessions: SessionSpans,
}

/// Parse `paths` on up to 4 threads (a cold start reads every file).
fn read_claude_files(
    paths: &[&PathBuf],
    price_table: Option<&PriceTable>,
) -> Vec<Option<ClaudeFileParse>> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(4)
        .min(paths.len());
    if threads <= 1 {
        return paths
            .iter()
            .map(|p| ClaudeFileParse::read(p, price_table))
            .collect();
    }
    let next = AtomicUsize::new(0);
    let mut out: Vec<Option<ClaudeFileParse>> = (0..paths.len()).map(|_| None).collect();
    std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(p) = paths.get(i) else {
                            break;
                        };
                        done.push((i, ClaudeFileParse::read(p, price_table)));
                    }
                    done
                })
            })
            .collect();
        for w in workers {
            let done = w.join().unwrap_or_else(|e| std::panic::resume_unwind(e));
            for (i, p) in done {
                out[i] = p;
            }
        }
    });
    out
}

fn collect_claude(
    files: &[PathBuf],
    prices: Option<&Arc<PriceTable>>,
    cache: &mut ClaudeCache,
) -> ClaudeScan {
    let same_prices = match (cache.prices.as_ref(), prices) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    };
    if !same_prices {
        cache.files.clear();
        cache.prices = prices.cloned();
    }

    // Stat before reading: an append during the read changes (len, mtime), so
    // the next scan re-reads the file instead of keeping a partial parse.
    let mut stale: Vec<(&PathBuf, u64, Option<SystemTime>)> = Vec::new();
    for path in files {
        let Ok(meta) = std::fs::metadata(path) else {
            cache.files.remove(path);
            continue;
        };
        let (len, modified) = (meta.len(), meta.modified().ok());
        let fresh = cache
            .files
            .get(path)
            .is_some_and(|c| c.len == len && c.modified == modified);
        if !fresh {
            stale.push((path, len, modified));
        }
    }
    let paths: Vec<&PathBuf> = stale.iter().map(|(p, _, _)| *p).collect();
    let parsed = read_claude_files(&paths, prices.map(|t| t.as_ref()));
    for ((path, len, modified), parse) in stale.into_iter().zip(parsed) {
        match parse {
            Some(parse) => {
                cache.files.insert(
                    path.clone(),
                    CachedClaudeFile {
                        len,
                        modified,
                        parse,
                    },
                );
            }
            None => {
                cache.files.remove(path);
            }
        }
    }
    let live: std::collections::HashSet<&PathBuf> = files.iter().collect();
    cache.files.retain(|p, _| live.contains(p));

    // Sized up front: growing a 150k-row Vec (and the groups table) by
    // doubling on every scan left macOS malloc holding ~38 MB of freed large
    // blocks per scan (footprint 0.5 → 1 GB within minutes); one exact
    // allocation per scan stays flat.
    let parses: Vec<&ClaudeFileParse> = files
        .iter()
        .filter_map(|p| cache.files.get(p))
        .map(|c| &c.parse)
        .collect();
    let mut scan = ClaudeScan {
        entries: Vec::with_capacity(parses.iter().map(|p| p.entries.len()).sum()),
        groups: HashMap::with_capacity(parses.iter().map(|p| p.groups.len()).sum()),
        sessions: SessionSpans::default(),
    };
    for p in parses {
        scan.entries.extend(p.entries.iter().cloned());
        merge_groups(&mut scan.groups, &p.groups);
        scan.sessions.merge(&p.sessions);
    }
    scan
}

#[cfg(test)]
type UncachedScan = (Vec<Entry>, ReqGroups, Option<CurrentSession>);

/// The Claude pass as it was before the cache (one sequential read, plus
/// find_latest_session's own read): the reference the cache is tested against.
#[cfg(test)]
fn collect_claude_uncached(files: &[PathBuf], price_table: Option<&PriceTable>) -> UncachedScan {
    let mut entries: Vec<Entry> = Vec::new();
    let mut groups: ReqGroups = HashMap::new();
    for path in files {
        let Ok(file) = File::open(path) else {
            continue;
        };
        for line in BufReader::new(file).lines() {
            let Ok(line) = line else {
                continue;
            };
            parse_claude_line(&line, price_table, &mut entries, &mut groups);
        }
    }
    (entries, groups, find_latest_session(files))
}

#[cfg(test)]
fn find_latest_session(files: &[PathBuf]) -> Option<CurrentSession> {
    let mut latest: Option<(DateTime<Utc>, String)> = None;
    let mut spans: HashMap<String, (DateTime<Utc>, DateTime<Utc>)> = HashMap::new();
    for path in files {
        let Ok(file) = File::open(path) else {
            continue;
        };
        let reader = BufReader::new(file);
        for line in reader.lines() {
            let Ok(line) = line else { continue };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(ev) = serde_json::from_str::<LogLine>(&line) else {
                continue;
            };
            if ev.ty.as_deref() != Some("assistant") {
                continue;
            }
            let Some(sid) = ev.session_id.as_deref() else {
                continue;
            };
            let Some(ts) = ev
                .timestamp
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc))
            else {
                continue;
            };
            let entry = spans.entry(sid.to_string()).or_insert((ts, ts));
            if ts < entry.0 {
                entry.0 = ts;
            }
            if ts > entry.1 {
                entry.1 = ts;
            }
            match &latest {
                Some((t, _)) if *t >= ts => {}
                _ => latest = Some((ts, sid.to_string())),
            }
        }
    }
    latest.and_then(|(_, sid)| spans.get(&sid).map(|(s, e)| (sid.clone(), *s, *e)))
}

struct SparkCfg {
    start: DateTime<Utc>,
    bucket_seconds: i64,
    count: usize,
    left: String,
    right: String,
}

fn spark_config(
    range: &Range,
    session_span: Option<(DateTime<Utc>, DateTime<Utc>)>,
    week: Option<DateTime<Utc>>,
) -> SparkCfg {
    let now = Utc::now();
    let local_now = Local::now();
    match range {
        Range::Today => {
            let midnight = local_now
                .date_naive()
                .and_hms_opt(0, 0, 0)
                .and_then(|d| Local.from_local_datetime(&d).single())
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or(now);
            SparkCfg {
                start: midnight,
                bucket_seconds: 3600,
                count: 24,
                left: "12am".into(),
                right: "now".into(),
            }
        }
        Range::Week => {
            // Same window as the headline (passed in, read once per scan); 6h
            // buckets up to now, so no empty future days sit under "now".
            const BUCKET_SECONDS: i64 = 6 * 3600;
            let start = week.unwrap_or_else(week_window);
            let elapsed = (now - start).num_seconds().max(0);
            SparkCfg {
                start,
                bucket_seconds: BUCKET_SECONDS,
                count: (elapsed / BUCKET_SECONDS + 1).clamp(1, 28) as usize,
                left: week_start_label(start),
                right: "now".into(),
            }
        }
        Range::Month => {
            let start = local_now
                .date_naive()
                .with_day(1)
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .and_then(|d| Local.from_local_datetime(&d).single())
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or(now - Duration::days(30));
            let days = local_now.day() as usize;
            SparkCfg {
                start,
                bucket_seconds: 86400,
                count: days.max(1),
                left: "1st".into(),
                right: "Today".into(),
            }
        }
        Range::All => SparkCfg {
            start: (local_now - Duration::days(29))
                .date_naive()
                .and_hms_opt(0, 0, 0)
                .and_then(|d| Local.from_local_datetime(&d).single())
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or(now - Duration::days(30)),
            bucket_seconds: 86400,
            count: 30,
            left: "30d ago".into(),
            right: "Today".into(),
        },
        Range::Session => {
            if let Some((start, end)) = session_span {
                let span = (end - start).num_seconds().max(60);
                let bucket = (span / 20).max(30);
                SparkCfg {
                    start,
                    bucket_seconds: bucket,
                    count: 20,
                    left: "start".into(),
                    right: "now".into(),
                }
            } else {
                SparkCfg {
                    start: now - Duration::hours(1),
                    bucket_seconds: 180,
                    count: 20,
                    left: "start".into(),
                    right: "now".into(),
                }
            }
        }
    }
}

// Which product wrote the transcript an entry came from. Claude entries feed
// the Claude credit/raw-token windows; Codex entries are excluded from those
// (Codex has its own official quota) and drive the blue sparkline instead.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Provider {
    Claude,
    Codex,
}

// One parsed assistant usage event, before deduplication. We materialize the
// whole set and then run ccusage's dedup pass over it, because the correct
// occurrence to keep (the one with the largest token total) can appear *after*
// earlier partial-streaming occurrences of the same (message_id, request_id).
#[derive(Debug, Clone, PartialEq)]
struct Entry {
    provider: Provider,
    ts: Option<DateTime<Utc>>,
    model: String,
    in_k: f64,
    out_k: f64,
    cw_k: f64,
    cw1h_k: f64,
    cr_k: f64,
    out_raw: u64,
    total_tokens: u64,
    credits: f64,
    cost_k: f64,
    is_priority: bool,
    is_sidechain: bool,
    message_id: Option<String>,
    request_id: Option<String>,
    session_id: Option<String>,
    tools: Vec<String>,
    // This row's advisor iterations. Kept off total_tokens/cost_k (dedup
    // tie-breakers) and turned into entries of their own only after dedup, so
    // a request logged on several rows bills its advisor once.
    advisor: Vec<AdvisorCall>,
    // Set after dedup on a kept row whose request never got a final usage line.
    est: Option<EstInputs>,
}

// Should `candidate` replace the already-kept `existing` row for the same
// message? Mirrors ccusage's `should_replace_deduped_entry`: prefer the
// non-sidechain row, then the larger token total (the completed streaming
// line, not a partial chunk), then the larger cost, then the priority row.
fn should_replace_entry(candidate: &Entry, existing: &Entry) -> bool {
    if candidate.is_sidechain != existing.is_sidechain {
        return existing.is_sidechain;
    }
    if candidate.total_tokens != existing.total_tokens {
        return candidate.total_tokens > existing.total_tokens;
    }
    if candidate.cost_k != existing.cost_k {
        return candidate.cost_k > existing.cost_k;
    }
    candidate.is_priority && !existing.is_priority
}

// Deduplicate parsed events the way ccusage (v20) does:
//   * key on (message_id, request_id);
//   * fall back to message_id alone when one side is a /btw sidechain replay
//     (those re-emit the parent message under a fresh request_id);
//   * among colliding rows keep the one `should_replace_entry` selects — the
//     max-token-total row, i.e. the completed line, not a partial streaming
//     chunk. (The old code kept the FIRST occurrence, which captured a partial
//     output_tokens count and under-reported output and cost.)
// Rows without a message_id can't be keyed and are kept as-is.
fn dedupe_entries(entries: Vec<Entry>) -> Vec<Entry> {
    let mut deduped: Vec<Entry> = Vec::with_capacity(entries.len());
    let mut exact: HashMap<(String, Option<String>), usize> = HashMap::new();
    let mut by_message: HashMap<String, Vec<usize>> = HashMap::new();

    for entry in entries {
        let Some(mid) = entry.message_id.clone() else {
            deduped.push(entry);
            continue;
        };
        let req = entry.request_id.clone();

        // Exact (message_id, request_id) hit, re-verified against the slot in
        // case it was overwritten by a sidechain merge to a different req.
        let mut hit = exact
            .get(&(mid.clone(), req.clone()))
            .copied()
            .filter(|&i| {
                deduped[i].message_id.as_deref() == Some(mid.as_str())
                    && deduped[i].request_id == req
            });

        // Sidechain fallback: same message_id, different request_id, where the
        // candidate or the kept row is a sidechain replay.
        if hit.is_none() {
            if let Some(idxs) = by_message.get(&mid) {
                for &i in idxs {
                    if deduped[i].message_id.as_deref() == Some(mid.as_str())
                        && (entry.is_sidechain || deduped[i].is_sidechain)
                    {
                        hit = Some(i);
                        break;
                    }
                }
            }
        }

        if let Some(i) = hit {
            if should_replace_entry(&entry, &deduped[i]) {
                let new_key = (mid.clone(), entry.request_id.clone());
                deduped[i] = entry;
                exact.insert(new_key, i);
                let bucket = by_message.entry(mid).or_default();
                if !bucket.contains(&i) {
                    bucket.push(i);
                }
            }
            continue;
        }

        let i = deduped.len();
        exact.insert((mid.clone(), req), i);
        by_message.entry(mid).or_default().push(i);
        deduped.push(entry);
    }

    deduped
}

/// Pass 1 for one transcript line: push its usage `Entry` (assistant rows with
/// usage and a Claude model only) and fold its content blocks into the
/// request's group.
#[cfg(test)]
fn parse_claude_line(
    line: &str,
    price_table: Option<&PriceTable>,
    entries: &mut Vec<Entry>,
    groups: &mut ReqGroups,
) {
    if let Some(ev) = parse_log_line(line) {
        parse_claude_event(ev, price_table, entries, groups);
    }
}

fn parse_log_line(line: &str) -> Option<LogLine> {
    if line.trim().is_empty() {
        return None;
    }
    serde_json::from_str::<LogLine>(line).ok()
}

fn parse_ts(s: Option<&str>) -> Option<DateTime<Utc>> {
    s.and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc))
}

/// `parse_claude_line` after the JSON parse.
fn parse_claude_event(
    ev: LogLine,
    price_table: Option<&PriceTable>,
    entries: &mut Vec<Entry>,
    groups: &mut ReqGroups,
) {
    if ev.ty.as_deref() != Some("assistant") {
        return;
    }
    let Some(MessageField::Obj(msg)) = ev.message else {
        return;
    };
    let Some(usage) = msg.usage else {
        return;
    };
    let model_raw = msg.model.as_deref().unwrap_or("");
    let Some(mut model) = normalize_model(model_raw) else {
        return;
    };
    // Fast mode is `usage.speed == "fast"` and is priced as "-fast".
    // `service_tier == "priority"` is Priority Tier (committed capacity), not
    // fast mode, so it is only counted (priority_events_5h).
    let is_fast = usage.speed.as_deref() == Some("fast");
    let is_priority = is_fast || usage.service_tier.as_deref() == Some("priority");
    if is_fast && !model.contains("-fast") {
        model.push_str("-fast");
    }

    let ts = parse_ts(ev.timestamp.as_deref());

    let in_k = usage.input_tokens as f64 / 1000.0;
    let out_k = usage.output_tokens as f64 / 1000.0;
    let cw_k = usage.cache_creation_input_tokens as f64 / 1000.0;
    // 1h-TTL portion of cache writes (subset of cw_k), priced at 2×.
    // Absent breakdown ⇒ 0 ⇒ everything stays 5m (historical behaviour).
    let cw1h_k = usage
        .cache_creation
        .as_ref()
        .map(|c| c.ephemeral_1h_input_tokens as f64 / 1000.0)
        .unwrap_or(0.0);
    let cr_k = usage.cache_read_input_tokens as f64 / 1000.0;

    // Total raw tokens — both the dedup tie-breaker (ccusage keeps the
    // largest) and the value summed into the rolling 5h/7d windows.
    let total_tokens = usage.input_tokens
        + usage.output_tokens
        + usage.cache_creation_input_tokens
        + usage.cache_read_input_tokens;

    let tmp = ModelUsage {
        input: in_k,
        out: out_k,
        cache_write: cw_k,
        cache_write_1h: cw1h_k,
        cache_read: cr_k,
        ..Default::default()
    };
    let cost_k = calc_cost_k_with(&tmp, &model, price_table);
    let credits = weighted_credits(&usage);
    let tools = msg
        .content
        .as_ref()
        .map(extract_tool_uses)
        .unwrap_or_default();
    let advisor = advisor_calls(usage.iterations.as_ref(), &model);

    if let Some(mid) = msg.id.as_ref() {
        let g = groups
            .entry((mid.clone(), ev.request_id.clone()))
            .or_insert_with(|| ReqGroup {
                family: family_of(&model),
                stopped: false,
                final_out: 0,
                last_ts: None,
                blocks: Vec::new(),
            });
        if msg.stop_reason.is_some() {
            g.stopped = true;
            g.final_out = g.final_out.max(usage.output_tokens);
        }
        if ts.is_some() && ts > g.last_ts {
            g.last_ts = ts;
        }
        if let Some(c) = msg.content.as_ref() {
            for b in content_blocks(c) {
                if !g.blocks.iter().any(|x| x.key == b.key) {
                    g.blocks.push(b);
                }
            }
        }
    }

    entries.push(Entry {
        provider: Provider::Claude,
        ts,
        model,
        in_k,
        out_k,
        cw_k,
        cw1h_k,
        cr_k,
        out_raw: usage.output_tokens,
        total_tokens,
        credits,
        cost_k,
        is_priority,
        is_sidechain: ev.is_sidechain.unwrap_or(false),
        message_id: msg.id,
        request_id: ev.request_id,
        session_id: ev.session_id,
        tools,
        advisor,
        est: None,
    });
}

/// Dedup the parsed Claude rows, then (1) mark kept rows whose request settled
/// without a final usage line with their estimate inputs and (2) append one
/// entry per advisor call on a kept row. Returns the entries and the output
/// coefficients fitted on this scan's complete requests.
fn finalize_claude(
    entries: Vec<Entry>,
    groups: &ReqGroups,
    now: DateTime<Utc>,
    price_table: Option<&PriceTable>,
) -> (Vec<Entry>, OutCoefs) {
    let mut deduped = dedupe_entries(entries);
    let coefs = OutCoefs::fit(groups);

    let mut advisor_entries = Vec::new();
    for e in deduped.iter_mut() {
        if let Some(mid) = e.message_id.as_ref() {
            if let Some(g) = groups.get(&(mid.clone(), e.request_id.clone())) {
                if g.settled_without_usage(now) {
                    let (v, s) = g.lengths();
                    e.est = Some(EstInputs {
                        visible_k: v as f64 / 1000.0,
                        signature_k: s as f64 / 1000.0,
                        logged_k: e.out_k,
                    });
                }
            }
        }
        for a in &e.advisor {
            let u = ModelUsage {
                input: a.input as f64 / 1000.0,
                out: a.output as f64 / 1000.0,
                cache_write: a.cache_write as f64 / 1000.0,
                cache_write_1h: a.cache_write_1h as f64 / 1000.0,
                cache_read: a.cache_read as f64 / 1000.0,
                ..Default::default()
            };
            advisor_entries.push(Entry {
                provider: Provider::Claude,
                ts: e.ts,
                model: a.model.clone(),
                in_k: u.input,
                out_k: u.out,
                cw_k: u.cache_write,
                cw1h_k: u.cache_write_1h,
                cr_k: u.cache_read,
                out_raw: a.output,
                total_tokens: a.input + a.output + a.cache_write + a.cache_read,
                credits: credits_of(a.input, a.output, a.cache_read, a.cache_write),
                cost_k: calc_cost_k_with(&u, &a.model, price_table),
                is_priority: false,
                is_sidechain: e.is_sidechain,
                // Already deduped via the parent row; never keyed again.
                message_id: None,
                request_id: None,
                session_id: e.session_id.clone(),
                tools: Vec::new(),
                advisor: Vec::new(),
                est: None,
            });
        }
    }
    deduped.extend(advisor_entries);
    (deduped, coefs)
}

#[cfg(test)]
pub fn compute_usage(range_str: &str) -> Usage {
    compute_usage_with_plan(range_str, "max5x")
}

pub fn compute_usage_with_plan(range_str: &str, plan_id: &str) -> Usage {
    let range = Range::parse(range_str);
    // Read the week window once so the headline and the sparkline share it.
    let week = matches!(range, Range::Week).then(week_window);
    let range_start = week.or_else(|| range.start());
    // One price-table snapshot for the whole scan, so a refresh landing
    // mid-scan can't price entries on two different tables. Tests never load
    // the remote table, mirroring the store skip below.
    let price_snapshot = if cfg!(test) && !test_reads_real_inputs() {
        None
    } else {
        crate::prices::current()
    };
    let price_table = price_snapshot.as_deref();
    // Codex transcripts are tiny next to Claude's (~100 small files), so the
    // scan happens unconditionally; its result also feeds Session selection.
    let codex_data = crate::codex::collect();
    // Pass 1 — every usable assistant event as an `Entry`, in file order. No
    // dedup or aggregation yet: we need the whole set first so the dedup can
    // keep the completed (max-token) occurrence of each message rather than
    // the first. Only files changed since the last scan are re-read.
    let claude = {
        let mut cache = CLAUDE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        collect_claude(&list_jsonl_files(), price_snapshot.as_ref(), &mut cache)
    };
    let latest_session = if matches!(range, Range::Session) {
        // "Current session" = the most recently active session across BOTH
        // providers, judged by each candidate's last event timestamp.
        let claude = claude.sessions.current();
        let codex = codex_data.latest_session.clone();
        match (claude, codex) {
            (Some(c), Some(x)) => Some(if c.2 >= x.2 { c } else { x }),
            (c, x) => c.or(x),
        }
    } else {
        None
    };
    let session_filter: Option<String> = latest_session.as_ref().map(|(sid, _, _)| sid.clone());
    let session_span = latest_session.as_ref().map(|(_, s, e)| (*s, *e));

    let plan = plan_from_id(plan_id);

    let mut by_model: HashMap<String, ModelUsage> = HashMap::new();
    let mut tool_counts: HashMap<String, (u64, u64)> = HashMap::new();
    // Per-day, per-model token tallies for the All-time persistence store —
    // accumulated for every event regardless of the selected UI range.
    let mut live_day_model: DailyStore = DailyStore::new();

    let today_local = Local::now().date_naive();
    let mut daily: Vec<f64> = vec![0.0; 30];

    // Rolling-window credit meters — always computed, independent of the
    // selected UI range. 5h window = Claude Code's in-session cap;
    // 7d window = the weekly cap. Both roll continuously; the clock
    // starts on the first billable event that's still inside the window.
    let now = Utc::now();
    let five_h_ago = now - Duration::hours(5);
    let seven_d_ago = now - Duration::days(7);
    let mut credit_5h: f64 = 0.0;
    let mut credit_week: f64 = 0.0;
    let mut tokens_5h: f64 = 0.0;
    let mut tokens_week: f64 = 0.0;
    let mut priority_events_5h: u64 = 0;
    let mut earliest_in_5h: Option<DateTime<Utc>> = None;

    let spark_cfg = spark_config(&range, session_span, week);
    let mut spark: Vec<f64> = vec![0.0; spark_cfg.count];
    let mut spark_codex: Vec<f64> = vec![0.0; spark_cfg.count];
    // Only ranges spanning weeks: a weekly percentage says nothing about a day
    // or a session. Tests stay machine-independent, like the store.
    let mut products = ProductSpend::new(
        if (cfg!(test) && !test_reads_real_inputs())
            || !matches!(range, Range::Week | Range::Month | Range::All)
        {
            Vec::new()
        } else {
            load_product_weeks()
        },
    );

    // Deduplicate exactly like ccusage, then add advisor calls and mark
    // requests whose final usage line never arrived.
    let ClaudeScan {
        entries, groups, ..
    } = claude;
    let (mut deduped, out_coefs) = finalize_claude(entries, &groups, now, price_table);
    drop(groups);

    // Codex events join AFTER the dedup pass — their own dedup (duplicate
    // snapshots, response ids, fork copies) is already applied in codex.rs
    // (rollouts have no message/request ids for ccusage's scheme to key on).
    for ce in &codex_data.entries {
        let tmp = ModelUsage {
            input: ce.in_k,
            out: ce.out_k,
            cache_write: ce.cw_k,
            cache_write_1h: 0.0,
            cache_read: ce.cr_k,
            ..Default::default()
        };
        let cost_k = calc_cost_k_with(&tmp, &ce.model, price_table);
        deduped.push(Entry {
            provider: Provider::Codex,
            ts: ce.ts,
            model: ce.model.clone(),
            in_k: ce.in_k,
            out_k: ce.out_k,
            cw_k: ce.cw_k,
            cw1h_k: 0.0,
            cr_k: ce.cr_k,
            out_raw: (ce.out_k * 1000.0).round() as u64,
            total_tokens: ((ce.in_k + ce.cw_k + ce.cr_k + ce.out_k) * 1000.0).round() as u64,
            // Claude-subscription credits don't apply; official Codex quota
            // arrives separately via codex_data.quota.
            credits: 0.0,
            cost_k,
            is_priority: false,
            is_sidechain: false,
            message_id: None,
            request_id: None,
            session_id: ce.session_id.clone(),
            tools: Vec::new(),
            advisor: Vec::new(),
            est: None,
        });
    }

    // Pass 2 — aggregate the deduplicated set. Every accumulator (by_model,
    // tool calls, the All-time store, the 5h/7d windows, the sparkline and the
    // 30-day daily series) is driven from `deduped` so they all agree.
    // Output rate per model for the unlogged-output estimate in the cost series.
    let mut est_rates: HashMap<String, f64> = HashMap::new();
    for e in &deduped {
        // The sparkline and daily delta bill the estimate per request, like the
        // headline does per model (the two differ ≤0.02%, see EstInputs::out_k).
        let est_cost = e.est.as_ref().map_or(0.0, |est| {
            let rate = *est_rates
                .entry(e.model.clone())
                .or_insert_with(|| pricing_with(&e.model, price_table).0.output);
            est.out_k(out_coefs.for_model(&e.model)) * rate / 1000.0
        });
        let series_cost = e.cost_k + est_cost;
        let in_range = if let Some(ref sid) = session_filter {
            e.session_id.as_deref() == Some(sid.as_str())
        } else {
            match (e.ts, range_start) {
                (_, None) => true,
                (Some(t), Some(s)) => t >= s,
                (None, Some(_)) => false,
            }
        };

        if in_range {
            let entry = by_model.entry(e.model.clone()).or_default();
            entry.input += e.in_k;
            entry.out += e.out_k;
            entry.cache_write += e.cw_k;
            entry.cache_write_1h += e.cw1h_k;
            entry.cache_read += e.cr_k;
            if let Some(est) = &e.est {
                entry.est.add(est);
            }

            for tool_name in &e.tools {
                let c = tool_counts.entry(tool_name.clone()).or_insert((0, 0));
                c.0 += 1;
                c.1 += e.out_raw;
            }
        }
        products.add(e, series_cost, in_range);

        if let Some(t) = e.ts {
            let local_d = t.with_timezone(&Local).date_naive();
            let diff = today_local.signed_duration_since(local_d).num_days();

            // Tally this event into its local calendar day for the All-time
            // store. Independent of `in_range` so it captures every day no
            // matter which range the UI is showing.
            {
                let tally = live_day_model
                    .entry(local_d.to_string())
                    .or_default()
                    .entry(e.model.clone())
                    .or_default();
                tally.input += e.in_k;
                tally.out += e.out_k;
                tally.cache_write += e.cw_k;
                tally.cache_write_1h += e.cw1h_k;
                tally.cache_read += e.cr_k;
                if let Some(est) = &e.est {
                    tally.est_visible += est.visible_k;
                    tally.est_signature += est.signature_k;
                    tally.est_logged += est.logged_k;
                }
            }

            // Rolling windows — aggregated regardless of UI range. Claude
            // entries only: these meters track the Claude subscription;
            // Codex quota comes as official percentages via codex_quota.
            if e.provider == Provider::Claude {
                let raw_tokens = e.total_tokens as f64;
                if t >= five_h_ago {
                    credit_5h += e.credits;
                    tokens_5h += raw_tokens;
                    if e.is_priority {
                        priority_events_5h += 1;
                    }
                    match earliest_in_5h {
                        Some(x) if x <= t => {}
                        _ => earliest_in_5h = Some(t),
                    }
                }
                if t >= seven_d_ago {
                    credit_week += e.credits;
                    tokens_week += raw_tokens;
                }
            }

            if (0..30).contains(&diff) {
                let idx = (29 - diff) as usize;
                daily[idx] += series_cost;
            }
            if in_range {
                let delta_secs = (t - spark_cfg.start).num_seconds();
                if delta_secs >= 0 {
                    let bucket = (delta_secs / spark_cfg.bucket_seconds) as usize;
                    if bucket < spark_cfg.count {
                        match e.provider {
                            Provider::Claude => spark[bucket] += series_cost,
                            Provider::Codex => spark_codex[bucket] += series_cost,
                        }
                    }
                }
            }
        }
    }

    // Codex tool calls live on separate response_item rows (not attached to
    // usage events like Claude's), so they aggregate directly. Token
    // attribution per tool isn't available on this path; only calls count.
    for tev in &codex_data.tools {
        let in_range = if let Some(ref sid) = session_filter {
            tev.session_id.as_deref() == Some(sid.as_str())
        } else {
            match (tev.ts, range_start) {
                (_, None) => true,
                (Some(t), Some(s)) => t >= s,
                (None, Some(_)) => false,
            }
        };
        if in_range {
            tool_counts.entry(tev.name.clone()).or_insert((0, 0)).0 += 1;
        }
    }

    // All-time persistence. Always update the store (so pruned days are
    // captured no matter which range is being viewed); for the All range,
    // rebuild by_model from the full cumulative history. total_cost and
    // total_tokens below then follow automatically and stay mutually
    // consistent. Deliberate inconsistency: the sparkline + tool-calls stay
    // window-only (~30d) in All view — only the headline spend/tokens and the
    // by-model split go cumulative. Month (day-aligned) also reads the store,
    // headline and sparkline, so days whose transcripts are gone (Codex chats
    // deleted in the app, pruned Claude files) still count — 2026-10-21:
    // live-only Month missed $56.71 of deleted 10-08/10-10 Codex chats.
    // Skipped under cfg!(test) so `cargo test` doesn't write to the user's
    // real app-support store. Falls back to the window-only aggregation if
    // the store IO is unavailable.
    if !cfg!(test) {
        if let Some(store) =
            persist_and_cumulative(&live_day_model, codex_data.exec_sources.as_deref())
        {
            let month_start = today_local.with_day(1);
            let since = match range {
                Range::All => Some(None),
                Range::Month => month_start.map(Some),
                _ => None,
            };
            if let Some(since) = since {
                by_model = sum_store_since(&store, since)
                    .iter()
                    .map(|(m, tw)| (m.clone(), usage_from_tally(tw)))
                    .collect();
            }
            if let (Range::Month, Some(first)) = (&range, month_start) {
                spark.iter_mut().for_each(|v| *v = 0.0);
                spark_codex.iter_mut().for_each(|v| *v = 0.0);
                for (date, models) in store.range(first.to_string()..) {
                    let Ok(d) = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d") else {
                        continue;
                    };
                    let idx = d.day0() as usize;
                    if idx >= spark_cfg.count {
                        continue;
                    }
                    for (m, tw) in models {
                        let mut u = usage_from_tally(tw);
                        let (p, _) = pricing_with(m, price_table);
                        fold_output_estimate(&mut u, &p, out_coefs.for_model(m));
                        let series = if is_claude_model(m) {
                            &mut spark
                        } else {
                            &mut spark_codex
                        };
                        series[idx] += cost_k(&u, &p);
                    }
                }
            }
        }
    }

    // Fill per-model cost once here so the frontend doesn't need its own
    // pricing table (was a double-source-of-truth bug in v0.1).
    // The output estimate is filled the same way for every range (All reads
    // the stored features), at the current coefficients and output rate.
    // Since 2026-10-21 the estimate is folded into `out`, `cost` and the
    // totals (the user wants one number, no separate "est." line).
    let mut total_cost_est = 0.0;
    let mut total_cost: f64 = by_model
        .iter_mut()
        .map(|(m, u)| {
            let (p, source) = pricing_with(m, price_table);
            u.price_source = Some(source);
            total_cost_est += fold_output_estimate(u, &p, out_coefs.for_model(m));
            let c = cost_k(u, &p);
            u.cost = Some(c);
            c
        })
        .sum();
    // Chats, Cowork and Duet, folded into the model rows after pricing (their
    // dollars come from the weekly shares, not from these tokens). Kept out of
    // the store, so every read reflects the latest breakdown and meters.
    for (id, add) in products.fold() {
        total_cost += add.cost;
        total_cost_est += add.cost;
        let u = by_model.entry(id).or_default();
        u.input += add.input;
        u.out += add.out;
        u.cache_write += add.cache_write;
        u.cache_write_1h += add.cache_write_1h;
        u.cache_read += add.cache_read;
        u.cost = Some(u.cost.unwrap_or(0.0) + add.cost);
        u.cost_est = Some(u.cost_est.unwrap_or(0.0) + add.cost);
    }
    let total_tokens: f64 = by_model
        .values()
        .map(|u| u.input + u.out + u.cache_write + u.cache_read)
        .sum();

    let mut tools: Vec<ToolUsage> = tool_counts
        .into_iter()
        .map(|(name, (calls, tokens))| ToolUsage {
            name,
            calls,
            tokens,
        })
        .collect();
    // Ties broken by name: `tool_counts` is a HashMap, so equal counts came
    // out in a different order (and the top-6 cut kept different tools) on
    // every scan, which flipped the list and the sync content hash.
    tools.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.name.cmp(&b.name)));
    tools.truncate(6);

    let delta_pct = if daily.len() >= 2 {
        let today_v = *daily.last().unwrap();
        let yest_v = daily[daily.len() - 2];
        if yest_v > 0.0 {
            Some(((today_v - yest_v) / yest_v) * 100.0)
        } else {
            None
        }
    } else {
        None
    };

    Usage {
        by_model,
        by_tool: tools,
        sparkline: spark,
        sparkline_codex: spark_codex,
        codex_quota: codex_data.quota,
        spark_left: spark_cfg.left,
        spark_right: spark_cfg.right,
        range_label: range.label().to_string(),
        total_cost,
        total_cost_est,
        total_tokens,
        delta_pct,
        credit_used_5h: credit_5h,
        credit_used_week: credit_week,
        credit_limit_5h: plan.limit_5h,
        credit_limit_week: plan.limit_week,
        plan_label: plan.label.to_string(),
        plan_id: plan.id.to_string(),
        session_start: earliest_in_5h.map(|t| t.to_rfc3339()),
        tokens_5h,
        tokens_week,
        priority_events_5h,
        // Round the earliest-in-5h timestamp DOWN to the hour to
        // mimic ccusage's block semantics (02:00 / 07:00 / ...).
        // A full session-anchored block detector is still TODO —
        // this approximation agrees with ccusage when the user is
        // continuously active, diverges across multi-hour gaps.
        active_block_start: earliest_in_5h.and_then(|t| {
            t.date_naive()
                .and_hms_opt(t.hour(), 0, 0)
                .and_then(|d| Utc.from_local_datetime(&d).single())
                .map(|d| d.to_rfc3339())
        }),
        token_limit_5h: plan.token_limit_5h,
        price_health: Some(crate::prices::health(price_table)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoke_compute_all() {
        for r in ["session", "today", "week", "month", "all"] {
            let u = compute_usage(r);
            let pct5 = if u.credit_limit_5h > 0.0 {
                u.credit_used_5h / u.credit_limit_5h * 100.0
            } else {
                0.0
            };
            let pctw = if u.credit_limit_week > 0.0 {
                u.credit_used_week / u.credit_limit_week * 100.0
            } else {
                0.0
            };
            let pct_tok = if u.token_limit_5h > 0.0 {
                u.tokens_5h / u.token_limit_5h * 100.0
            } else {
                0.0
            };
            eprintln!(
                "{:10} ${:>6.2} (incl. ${:.2} est.) tok={:>8.1}K | {} credits 5h={:>7.0}/{:<7.0} ({:>5.1}%) wk={:>5.1}% | raw 5h={:>7.0}K ({:>5.1}%) pri={}",
                r,
                u.total_cost,
                u.total_cost_est,
                u.total_tokens,
                u.plan_label,
                u.credit_used_5h,
                u.credit_limit_5h,
                pct5,
                pctw,
                u.tokens_5h / 1000.0,
                pct_tok,
                u.priority_events_5h,
            );
        }
    }

    fn spend(cost: f64) -> ModelSpend {
        ModelSpend {
            cost,
            input: cost * 2.0,
            out: cost,
            cache_write: cost * 3.0,
            cache_write_1h: 0.0,
            cache_read: cost * 100.0,
            last: None,
        }
    }

    fn summed(v: Vec<(String, f64)>) -> HashMap<String, f64> {
        let mut m = HashMap::new();
        for (k, x) in v {
            *m.entry(k).or_default() += x;
        }
        m
    }

    #[test]
    fn other_products_follow_claude_codes_mix_without_meters() {
        let share = |key: &str, percent| ProductShare {
            key: key.into(),
            percent,
        };
        let rows = vec![
            share("claude_code", 80.0),
            share("chat", 2.0),
            share("cowork", 4.0),
            share("claude_duet", 14.0),
            share("other", 0.0),
        ];
        assert_eq!(other_per_code(&rows), 0.25);
        assert_eq!(other_per_code(&[share("chat", 100.0)]), 0.0);
        let week = HashMap::from([
            ("claude-opus-5-5".to_string(), spend(100.0)),
            ("claude-mythos-5-2".to_string(), spend(50.0)),
        ]);
        let got = summed(split_week(&week, 0.5, None, |_| None));
        assert_eq!(got["claude-opus-5-5"], 50.0);
        assert_eq!(got["claude-mythos-5-2"], 25.0);
        // The same total as the old per-product rows: Claude Code $ × other / code.
        assert_eq!(got.values().sum::<f64>(), 75.0);
    }

    #[test]
    fn meters_split_other_products_by_tier() {
        // Week of 2026-11-25: Claude Code 67%, Cowork 33%; weekly 94%, the
        // Fable meter full (50 of the week).
        let week = HashMap::from([
            ("claude-opus-5-5".to_string(), spend(1529.71)),
            ("claude-mythos-5-2".to_string(), spend(366.34)),
        ]);
        let m = WeekMeters {
            weekly_pct: 94.0,
            scoped_pct_of_weekly: 50.0,
        };
        let got = summed(split_week(&week, 33.0 / 67.0, Some(m), |_| None));
        assert!((got["claude-mythos-5-2"] - 410.3).abs() < 0.1, "{got:?}");
        assert!((got["claude-opus-5-5"] - 178.8).abs() < 0.1, "{got:?}");
    }

    #[test]
    fn tier_split_clamps_to_the_other_products_quota() {
        let week = HashMap::from([
            ("claude-opus-5-5".to_string(), spend(1000.0)),
            ("claude-mythos-5-2".to_string(), spend(100.0)),
        ]);
        // Scoped meter under Claude Code's own scoped use: theirs is all unscoped.
        let low = WeekMeters {
            weekly_pct: 90.0,
            scoped_pct_of_weekly: 1.0,
        };
        let got = summed(split_week(&week, 0.5, Some(low), |_| None));
        assert!(!got.contains_key("claude-mythos-5-2"));
        assert!((got["claude-opus-5-5"] - 625.0).abs() < 1e-9); // (1000 + 2.5 × 100) × 0.5
                                                                // The whole week scoped: all of their quota is on the scoped model.
        let high = WeekMeters {
            weekly_pct: 60.0,
            scoped_pct_of_weekly: 60.0,
        };
        let got = summed(split_week(&week, 0.5, Some(high), |_| None));
        assert!(!got.contains_key("claude-opus-5-5"));
        assert!((got["claude-mythos-5-2"] - 250.0).abs() < 1e-9); // 625 / 2.5
    }

    #[test]
    fn tier_split_uses_a_fallback_model_or_the_mix() {
        let week = HashMap::from([("claude-opus-5-5".to_string(), spend(1000.0))]);
        let m = WeekMeters {
            weekly_pct: 80.0,
            scoped_pct_of_weekly: 40.0,
        };
        // 1000 + 500 units; half is scoped = 750, capped at their 500 → $200.
        let named = summed(split_week(&week, 0.5, Some(m), |scoped| {
            scoped.then(|| "claude-mythos-5-2".to_string())
        }));
        assert!((named["claude-mythos-5-2"] - 200.0).abs() < 1e-9);
        assert!(!named.contains_key("claude-opus-5-5"));
        let unnamed = summed(split_week(&week, 0.5, Some(m), |_| None));
        assert!((unnamed["claude-opus-5-5"] - 200.0).abs() < 1e-9);
        // A low weekly reading keeps the mix rule.
        let early = WeekMeters {
            weekly_pct: 2.3,
            scoped_pct_of_weekly: 0.15,
        };
        let got = summed(split_week(&week, 0.5, Some(early), |_| None));
        assert_eq!(got["claude-opus-5-5"], 500.0);
    }

    #[test]
    fn fold_scales_a_partly_covered_week_and_adds_tokens() {
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        let week = ProductWeek {
            start: at("2026-11-25T05:00:00Z"),
            other_per_code: 0.5,
            meters: None,
        };
        let mut p = ProductSpend::new(vec![week]);
        let entry = |ts: &str| Entry {
            ts: Some(at(ts)),
            model: "claude-opus-5-5".into(),
            cr_k: 100.0,
            ..mk_entry("m", "r", 2000, false)
        };
        // $2 before the range, $2 inside it, one entry outside every read week.
        p.add(&entry("2026-11-26T00:00:00Z"), 2.0, false);
        p.add(&entry("2026-12-01T00:00:00Z"), 2.0, true);
        p.add(&entry("2026-12-03T00:00:00Z"), 5.0, true);
        let got = p.fold();
        let opus = got["claude-opus-5-5"];
        // Whole week: $4 × 0.5 = $2 of other products; half of it in range.
        assert!((opus.cost - 1.0).abs() < 1e-9);
        // Tokens follow the week's mix: $1 of $4 → a quarter of 2 × 100k cache read.
        assert!((opus.cache_read - 50.0).abs() < 1e-9);
        assert!((opus.out - 1.0).abs() < 1e-9);
        // Nothing for the unread week, nothing outside the Claude provider.
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn breakdown_is_filed_only_under_the_window_it_was_read_in() {
        let start = "2026-12-02T05:00:00.038817+00:00";
        let key = Some("2026-12-02T05:00:00+00:00".to_string());
        // Inside the window, from its first second to its last.
        assert_eq!(
            breakdown_week_key(start, "2026-12-02T05:00:00.5+00:00"),
            key
        );
        assert_eq!(breakdown_week_key(start, "2026-12-09T04:59:59+00:00"), key);
        // A read cached just before the reset still belongs to its week.
        assert_eq!(
            breakdown_week_key("2026-11-25T05:00:00.03+00:00", "2026-12-02T04:58:00+00:00"),
            Some("2026-11-25T05:00:00+00:00".to_string())
        );
        // The 2026-12-06 read: the week before, fetched days after it ended.
        assert_eq!(
            breakdown_week_key("2026-11-25T05:00:00.03+00:00", "2026-12-06T18:34:00+00:00"),
            None
        );
        // A window that has not begun, and unparseable times.
        assert_eq!(
            breakdown_week_key("2026-12-09T05:00:00+00:00", "2026-12-07T06:10:29+00:00"),
            None
        );
        assert_eq!(breakdown_week_key("", "2026-12-07T06:10:29+00:00"), None);
        assert_eq!(breakdown_week_key(start, "not a time"), None);
    }

    #[test]
    fn product_weeks_join_meters_by_week_start() {
        let share = |key: &str, percent| ProductShare {
            key: key.into(),
            percent,
        };
        let mut shares = WeekShares::new();
        shares.insert(
            "2026-11-25T05:00:00+00:00".into(),
            vec![share("claude_code", 67.0), share("cowork", 33.0)],
        );
        shares.insert(
            "2026-12-02T05:00:00+00:00".into(),
            vec![share("claude_code", 100.0)],
        );
        let m = WeekMeters {
            weekly_pct: 94.0,
            scoped_pct_of_weekly: 50.0,
        };
        let meters = WeekMetersByStart::from([("2026-11-25T05:00:00+00:00".to_string(), m)]);
        let weeks = product_weeks(&shares, &meters);
        // A week with nothing but Claude Code adds nothing, so it isn't kept.
        assert_eq!(weeks.len(), 1);
        assert_eq!(weeks[0].meters, Some(m));
        assert!((weeks[0].other_per_code - 33.0 / 67.0).abs() < 1e-12);
    }

    #[test]
    #[ignore = "reads the real transcripts, price table and week files"]
    fn smoke_ranges_with_products_real() {
        // TC_TEST_REAL_INPUTS=1 cargo test --release smoke_ranges_with_products_real
        //   -- --ignored --nocapture. All is live-only here (the store stays off).
        assert!(test_reads_real_inputs(), "set TC_TEST_REAL_INPUTS=1");
        crate::prices::load_cached();
        for r in ["week", "all"] {
            let u = compute_usage(r);
            let mut rows: Vec<_> = u
                .by_model
                .iter()
                .filter(|(m, _)| is_claude_model(m))
                .map(|(m, x)| (m.clone(), x.cost.unwrap_or(0.0), x.cost_est.unwrap_or(0.0)))
                .collect();
            rows.sort_by(|a, b| b.1.total_cmp(&a.1));
            eprintln!(
                "{r}: total ${:.2} (incl. ${:.2} est.) tokens {:.0}K\n  {rows:.2?}",
                u.total_cost, u.total_cost_est, u.total_tokens
            );
        }
    }

    #[test]
    #[ignore = "reads the real transcripts and week files"]
    fn smoke_product_fold_real() {
        // Per recorded week: Claude Code $ by tier, the old per-product total
        // (Claude Code $ × other / code) and the new fold by model.
        let weeks = load_product_weeks();
        // The app's own price table (remote rates where known), as it runs.
        crate::prices::load_cached();
        let prices = crate::prices::current();
        let scan = {
            let mut cache = CLAUDE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            collect_claude(&list_jsonl_files(), prices.as_ref(), &mut cache)
        };
        let (deduped, _) =
            finalize_claude(scan.entries, &scan.groups, Utc::now(), prices.as_deref());
        for (i, w) in weeks.iter().enumerate() {
            let mut one = ProductSpend::new(vec![w.clone()]);
            for e in &deduped {
                one.add(e, e.cost_k, true);
            }
            let code: f64 = one.by_week[0].values().map(|s| s.cost).sum();
            let scoped: f64 = one.by_week[0]
                .iter()
                .filter(|(m, _)| is_scoped_model(m))
                .map(|(_, s)| s.cost)
                .sum();
            eprintln!("  code scoped=${scoped:.2} unscoped=${:.2}", code - scoped);
            let folded = one.fold();
            let mut rows: Vec<_> = folded.iter().map(|(m, s)| (m.clone(), s.cost)).collect();
            rows.sort_by(|a, b| b.1.total_cmp(&a.1));
            eprintln!(
                "week {i} {} meters={:?} code=${code:.2} old=${:.2} new=${:.2} {rows:.2?}",
                w.start,
                w.meters,
                code * w.other_per_code,
                folded.values().map(|s| s.cost).sum::<f64>(),
            );
        }
    }

    #[test]
    fn codex_store_marker_tracks_exec_sources() {
        // No exec sources keeps the plain version, so existing stores don't re-derive.
        assert_eq!(
            codex_store_marker(Some("")).as_deref(),
            Some(CODEX_STORE_VERSION)
        );
        let with = codex_store_marker(Some("/logs=gpt-6-astra")).unwrap();
        assert_ne!(with, CODEX_STORE_VERSION);
        assert_ne!(
            Some(with),
            codex_store_marker(Some("/logs=gpt-6-astra-fast"))
        );
        assert_eq!(codex_store_marker(None), None);
    }

    #[test]
    fn plan_ids_map_correctly() {
        assert_eq!(plan_from_id("pro").label, "Pro");
        assert_eq!(plan_from_id("max5x").label, "Max 5x");
        assert_eq!(plan_from_id("max20").label, "Max 20x");
        assert_eq!(plan_from_id("unknown").label, "Max 5x");
    }

    #[test]
    fn week_start_follows_official_reset() {
        let t = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        // Live endpoint shape: next reset a week out, sub-second jitter.
        let reset = t("2026-10-28T05:00:00.767714+00:00");
        assert_eq!(
            week_start_from_reset(reset, t("2026-10-21T16:00:00Z")),
            t("2026-10-21T05:00:00Z")
        );
        // Just before / exactly at a reset.
        assert_eq!(
            week_start_from_reset(reset, t("2026-10-21T04:59:59Z")),
            t("2026-10-14T05:00:00Z")
        );
        assert_eq!(
            week_start_from_reset(reset, t("2026-10-21T05:00:00Z")),
            t("2026-10-21T05:00:00Z")
        );
        // A stale snapshot (reset already weeks in the past) still lands on
        // the current window; jitter below the minute rounds down too.
        assert_eq!(
            week_start_from_reset(t("2026-09-30T04:59:59.6Z"), t("2026-10-23T12:00:00Z")),
            t("2026-10-21T05:00:00Z")
        );
    }

    #[test]
    fn fallback_week_starts_wednesday_1am() {
        let n = |s: &str| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap();
        // Wed 2026-10-21: from 01:00 on it is the new week, before that the old.
        assert_eq!(
            last_wednesday_1am(n("2026-10-21 12:00")),
            n("2026-10-21 01:00")
        );
        assert_eq!(
            last_wednesday_1am(n("2026-10-21 01:00")),
            n("2026-10-21 01:00")
        );
        assert_eq!(
            last_wednesday_1am(n("2026-10-21 00:59")),
            n("2026-10-14 01:00")
        );
        // Tue late and across the 11-01 DST change: still the previous Wed.
        assert_eq!(
            last_wednesday_1am(n("2026-10-20 23:30")),
            n("2026-10-14 01:00")
        );
        assert_eq!(
            last_wednesday_1am(n("2026-11-01 23:30")),
            n("2026-10-28 01:00")
        );
    }

    #[test]
    fn fable_model_recognized_and_priced() {
        assert_eq!(
            normalize_model("claude-fable-5").as_deref(),
            Some("claude-fable-5")
        );
        let p = pricing("claude-fable-5");
        assert_eq!(p.input, 10.0);
        assert_eq!(p.output, 50.0);
        assert_eq!(p.cache_write, 12.5);
        assert_eq!(p.cache_read, 1.0);
    }

    #[test]
    fn claude_models_priced_by_version() {
        let rates = |m: &str| {
            let p = pricing(m);
            (
                p.input,
                p.output,
                p.cache_write,
                p.cache_write_1h,
                p.cache_read,
            )
        };
        assert_eq!(rates("claude-opus-5-5"), (4.0, 20.0, 5.0, 8.0, 0.2));
        assert_eq!(rates("claude-opus-5"), (5.0, 25.0, 6.25, 10.0, 0.5));
        assert_eq!(rates("claude-opus-4-8"), (5.0, 25.0, 6.25, 10.0, 0.5));
        assert_eq!(rates("claude-fable-5-1"), (10.0, 50.0, 12.5, 20.0, 0.25));
        assert_eq!(rates("claude-fable-5"), (10.0, 50.0, 12.5, 20.0, 1.0));
        assert_eq!(rates("claude-sonnet-5-5"), (2.0, 10.0, 2.5, 4.0, 0.1));
        assert_eq!(rates("claude-sonnet-5"), (2.0, 10.0, 2.5, 4.0, 0.2));
        assert_eq!(rates("claude-sonnet-4-6"), (3.0, 15.0, 3.75, 6.0, 0.3));
        assert_eq!(rates("claude-haiku-4-5"), (1.0, 5.0, 1.25, 2.0, 0.1));
        let h = rates("claude-haiku-5-5");
        assert!((h.0 - 0.1).abs() < 1e-12 && (h.2 - 0.125).abs() < 1e-12);
        assert!((h.3 - 0.2).abs() < 1e-12 && (h.4 - 0.01).abs() < 1e-12);

        // Fast mode: 2× on Opus 4.8/5/5.5, legacy 6× on Opus 4.6.
        assert_eq!(rates("claude-opus-5-5-fast"), (8.0, 40.0, 10.0, 16.0, 0.4));
        assert_eq!(rates("claude-opus-5-fast").0, 10.0);
        assert_eq!(rates("claude-opus-4-8-fast").1, 50.0);
        assert_eq!(rates("claude-opus-4-6-fast").0, 30.0);

        // Opus 5.5 at the old flat Opus rate overstated cache-heavy sessions:
        // 100k in + 50k out + 1M 5m writes + 2M reads = $6.80 (was $9.00).
        let u = ModelUsage {
            input: 100.0,
            out: 50.0,
            cache_write: 1000.0,
            cache_write_1h: 0.0,
            cache_read: 2000.0,
            ..Default::default()
        };
        let c = calc_cost_k(&u, "claude-opus-5-5");
        assert!((c - 6.8).abs() < 1e-9, "got {c}, expected 6.80");
    }

    // (id, input, output, cache read, 5m write, 1h write)
    type Row<'a> = (&'a str, f64, f64, Option<f64>, Option<f64>, Option<f64>);

    fn table(rows: &[Row]) -> PriceTable {
        PriceTable {
            fetched_at: "2026-10-16T00:00:00Z".into(),
            etag: None,
            models: rows
                .iter()
                .map(
                    |&(id, input, output, cache_read, cache_write, cache_write_1h)| {
                        (
                            id.to_string(),
                            crate::prices::Rates {
                                input,
                                output,
                                cache_read,
                                cache_write,
                                cache_write_1h,
                            },
                        )
                    },
                )
                .collect(),
        }
    }

    #[test]
    fn remote_table_wins_and_sources_are_flagged() {
        let t = table(&[
            // A hypothetical price change the built-in table doesn't know yet.
            (
                "claude-opus-5-5",
                3.0,
                15.0,
                Some(0.15),
                Some(3.75),
                Some(6.0),
            ),
            // Remote row without cache fields (an id with no verified row).
            ("claude-mythos-preview", 10.0, 50.0, None, None, None),
            ("gpt-6-astra", 10.0, 50.0, Some(1.0), Some(12.5), None),
            ("o3", 2.0, 8.0, Some(0.5), None, None),
        ]);
        let t = Some(&t);

        let (p, s) = pricing_with("claude-opus-5-5", t);
        assert_eq!(s, PriceSource::Litellm);
        assert_eq!((p.input, p.output, p.cache_read), (3.0, 15.0, 0.15));
        assert_eq!((p.cache_write, p.cache_write_1h), (3.75, 6.0));

        // Fast multiplies the remote base, not the built-in one.
        let (p, s) = pricing_with("claude-opus-5-5-fast", t);
        assert_eq!(s, PriceSource::Litellm);
        assert_eq!((p.input, p.output), (6.0, 30.0));

        // Missing cache rates: standard multipliers of the remote input.
        let (p, s) = pricing_with("claude-mythos-preview", t);
        assert_eq!(s, PriceSource::Litellm);
        assert_eq!((p.cache_write, p.cache_write_1h), (12.5, 20.0));
        assert!((p.cache_read - 1.0).abs() < 1e-12);

        // Codex rows never pick up Claude's fast multiplier; their single
        // cache-write rate comes from LiteLLM too.
        let (p, _) = pricing_with("gpt-6-astra", t);
        assert_eq!(
            (
                p.input,
                p.cache_read,
                p.output,
                p.cache_write,
                p.cache_write_1h
            ),
            (10.0, 1.0, 50.0, 12.5, 12.5)
        );
        assert_eq!(pricing_with("o3", t).0.input, 2.0);

        // Not in the remote table: verified built-in row vs. family guess.
        assert_eq!(pricing_with("claude-opus-5", t).1, PriceSource::Builtin);
        assert_eq!(pricing_with("claude-opus-5", t).0.input, 5.0);
        assert_eq!(
            pricing_with("codex-auto-review", t).1,
            PriceSource::Estimate
        );
        assert_eq!(pricing_with("claude-opus-6", t).1, PriceSource::Estimate);
        assert_eq!(pricing_with("gpt-7", t).1, PriceSource::Estimate);

        // No remote table at all (offline first run).
        assert_eq!(pricing_with("gpt-6-astra", None).1, PriceSource::Builtin);
        assert_eq!(
            pricing_with("claude-opus-5-5-fast", None).1,
            PriceSource::Builtin
        );
    }

    #[test]
    fn implausible_remote_rows_and_guessed_fast_rates_are_flagged() {
        // A 10× cache-read typo upstream on a verified model: keep the
        // official built-in rate, flag the row.
        let t = table(&[("claude-opus-4-8", 5.0, 25.0, Some(5.0), None, None)]);
        let (p, s) = pricing_with("claude-opus-4-8", Some(&t));
        assert_eq!(s, PriceSource::Estimate);
        assert_eq!(p.cache_read, 0.5);
        // A real cut within 2× (e.g. a promo) is accepted.
        let t = table(&[("gpt-5.6-sol", 5.0, 30.0, Some(0.5), None, None)]);
        assert_eq!(
            pricing_with("gpt-5.6-sol", Some(&t)).1,
            PriceSource::Litellm
        );
        assert_eq!(pricing_with("gpt-5.6-sol", Some(&t)).0.input, 5.0);

        // Fast without a published fast price is a 6× guess → flagged; Opus
        // 4.6's (retired) 6× and Opus 5.5's 2× are published.
        assert_eq!(
            pricing_with("claude-sonnet-5-fast", None).1,
            PriceSource::Estimate
        );
        assert_eq!(
            pricing_with("claude-opus-4-6-fast", None).1,
            PriceSource::Builtin
        );
        assert_eq!(
            pricing_with("claude-opus-5-5-fast", None).1,
            PriceSource::Builtin
        );
    }

    #[test]
    fn price_changes_lists_only_repriced_models() {
        let new = table(&[
            (
                "claude-opus-5-5",
                4.0,
                20.0,
                Some(0.2),
                Some(5.0),
                Some(8.0),
            ),
            ("gpt-5.6-sol", 5.0, 30.0, Some(0.5), None, None),
        ]);
        let ids: Vec<String> = ["claude-opus-5-5", "gpt-5.6-sol", "claude-opus-5"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        // First fetch: Opus 5.5 matches the built-in row (source changes, rates
        // don't); Sol's promo ending moves it; Opus 5 isn't in the table.
        let changes = price_changes(&ids, None, &new);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0]["model"], "gpt-5.6-sol");
        assert_eq!(changes[0]["old"]["rates"]["input"], 4.0);
        assert_eq!(changes[0]["new"]["rates"]["input"], 5.0);
        assert_eq!(changes[0]["new"]["source"], "litellm");
        assert!(price_changes(&ids, Some(&new), &new).is_empty());
    }

    #[test]
    fn unknown_claude_families_are_kept() {
        assert_eq!(
            normalize_model("claude-mythos-5-1-20261001").as_deref(),
            Some("claude-mythos-5-1")
        );
        assert_eq!(normalize_model("<synthetic>"), None);
        assert_eq!(normalize_model("gpt-4o"), None);
    }

    #[test]
    fn codex_models_priced_correctly() {
        let p = pricing("gpt-6-astra");
        assert_eq!((p.input, p.cache_read, p.output), (10.0, 1.0, 50.0));
        let p = pricing("gpt-6.1-sol");
        assert_eq!((p.input, p.cache_read, p.output), (2.0, 0.1, 10.0));
        let p = pricing("gpt-6-sol");
        assert_eq!((p.input, p.cache_read, p.output), (2.0, 0.2, 10.0));
        let p = pricing("gpt-6-luna");
        assert_eq!((p.input, p.cache_read, p.output), (0.1, 0.01, 0.5));
        let p = pricing("gpt-5.6-sol");
        assert_eq!((p.input, p.cache_read, p.output), (4.0, 0.4, 20.0));
        let p = pricing("gpt-5.6");
        assert_eq!((p.input, p.cache_read, p.output), (4.0, 0.4, 20.0));
        let p = pricing("gpt-5.6-terra");
        assert_eq!((p.input, p.cache_read, p.output), (2.0, 0.2, 12.0));
        let p = pricing("gpt-5.6-luna");
        assert_eq!((p.input, p.cache_read, p.output), (0.2, 0.02, 1.2));
        let p = pricing("gpt-5.6-cyber");
        assert_eq!((p.input, p.cache_read, p.output), (12.5, 1.25, 75.0));
        let p = pricing("gpt-5.5");
        assert_eq!((p.input, p.cache_read, p.output), (5.0, 0.5, 30.0));
        let p = pricing("gpt-5.5-pro");
        assert_eq!((p.input, p.cache_read, p.output), (30.0, 0.0, 180.0));
        let p = pricing("gpt-5.2-pro");
        assert_eq!((p.input, p.cache_read, p.output), (21.0, 0.0, 168.0));
        let p = pricing("gpt-5.4-pro");
        assert_eq!((p.input, p.cache_read, p.output), (30.0, 0.0, 180.0));
        let p = pricing("gpt-5.4-mini");
        assert_eq!((p.input, p.cache_read, p.output), (0.75, 0.075, 4.5));
        let p = pricing("gpt-5.4-nano");
        assert_eq!((p.input, p.cache_read, p.output), (0.2, 0.02, 1.25));
        let p = pricing("gpt-5-pro");
        assert_eq!((p.input, p.cache_read, p.output), (15.0, 0.0, 120.0));
        let p = pricing("gpt-5-mini");
        assert_eq!((p.input, p.cache_read, p.output), (0.25, 0.025, 2.0));
        let p = pricing("gpt-5-nano");
        assert_eq!((p.input, p.cache_read, p.output), (0.05, 0.005, 0.4));
        let p = pricing("gpt-5.3-codex");
        assert_eq!((p.input, p.cache_read, p.output), (1.75, 0.175, 14.0));
        // Delisted models keep their last published rates.
        let p = pricing("gpt-5.1-codex-max");
        assert_eq!((p.input, p.cache_read, p.output), (1.25, 0.125, 10.0));
        let p = pricing("gpt-5.1-codex-mini");
        assert_eq!((p.input, p.cache_read, p.output), (0.25, 0.025, 2.0));
        let p = pricing("codex-mini-latest");
        assert_eq!((p.input, p.cache_read, p.output), (1.5, 0.375, 6.0));
        assert_eq!(pricing("codex-auto-review").input, 1.25);
        assert_eq!(pricing("codex").input, 1.25);
        // Unknown future models must not silently inherit a cheaper legacy rate.
        assert_eq!(pricing("gpt-6-codex").input, 10.0);
        // Codex's Fast (priority) tier is OpenAI's 2.5× on GPT-5.5, not the
        // Claude 6× guess.
        assert_eq!(pricing("gpt-5.5-fast").input, 12.5);

        // 1M uncached in + 1M cached in + 100k out on gpt-5.5:
        // $5 + $0.50 + $3 = $8.50.
        let u = ModelUsage {
            input: 1000.0,
            out: 100.0,
            cache_write: 0.0,
            cache_write_1h: 0.0,
            cache_read: 1000.0,
            ..Default::default()
        };
        let c = calc_cost_k(&u, "gpt-5.5");
        assert!((c - 8.5).abs() < 1e-9, "got {c}, expected 8.50");

        // 1.6M uncached input + 31.1M cached input + 169K output on GPT-5.6
        // Sol = $22.22 at the promotional standard rate.
        let sol = ModelUsage {
            input: 1600.0,
            out: 169.0,
            cache_write: 0.0,
            cache_write_1h: 0.0,
            cache_read: 31_100.0,
            ..Default::default()
        };
        let c = calc_cost_k(&sol, "gpt-5.6-sol");
        assert!((c - 22.22).abs() < 1e-9, "got {c}, expected 22.22");

        // Screenshot regression (2026-10-16): 366,488 uncached + 1,660,928
        // cached input + 7,030 output on GPT-6 Astra = $5.68, not the $2.87
        // the unknown-model fallback produced.
        let astra = ModelUsage {
            input: 366.488,
            out: 7.03,
            cache_write: 0.0,
            cache_write_1h: 0.0,
            cache_read: 1660.928,
            ..Default::default()
        };
        let c = calc_cost_k(&astra, "gpt-6-astra");
        assert!((c - 5.677308).abs() < 1e-9, "got {c}, expected 5.677308");
    }

    #[test]
    fn merge_live_uses_elementwise_max() {
        // A day that is partially pruned: the live recompute reports a SMALLER
        // tally than what we already stored (one of the day's session files
        // aged out). Max must keep the stored value, not lower it.
        let mut store: DailyStore = BTreeMap::new();
        let mut day = BTreeMap::new();
        day.insert(
            "claude-opus-4".to_string(),
            TokenTally {
                input: 10.0,
                out: 5.0,
                cache_write: 2.0,
                cache_write_1h: 1.0,
                cache_read: 100.0,
                ..Default::default()
            },
        );
        store.insert("2026-05-20".to_string(), day);

        let mut live: DailyStore = BTreeMap::new();
        // same day, diminished (a session file pruned)
        let mut d_old = BTreeMap::new();
        d_old.insert(
            "claude-opus-4".to_string(),
            TokenTally {
                input: 4.0,
                out: 5.0,
                cache_write: 2.0,
                cache_write_1h: 0.5,
                cache_read: 40.0,
                ..Default::default()
            },
        );
        live.insert("2026-05-20".to_string(), d_old);
        // a fresh new day
        let mut d_new = BTreeMap::new();
        d_new.insert(
            "claude-opus-4".to_string(),
            TokenTally {
                input: 7.0,
                out: 1.0,
                cache_write: 0.0,
                cache_write_1h: 3.0,
                cache_read: 9.0,
                ..Default::default()
            },
        );
        live.insert("2026-06-16".to_string(), d_new);

        merge_live(&mut store, &live);

        let kept = &store["2026-05-20"]["claude-opus-4"];
        assert_eq!(kept.input, 10.0, "diminished live must not lower stored");
        assert_eq!(kept.cache_read, 100.0);
        assert_eq!(
            kept.cache_write_1h, 1.0,
            "1h subset must also max, not lower"
        );
        assert_eq!(
            store["2026-06-16"]["claude-opus-4"].input, 7.0,
            "new day added"
        );

        let total = sum_store(&store);
        let o = &total["claude-opus-4"];
        assert_eq!(o.input, 17.0, "10 kept + 7 new");
        assert_eq!(o.cache_read, 109.0, "100 kept + 9 new");
        assert_eq!(o.cache_write_1h, 4.0, "1.0 kept + 3.0 new");

        // Month reads the store from the 1st on: the stored-only 05-20 day
        // drops out once `since` is past it, the live day stays.
        let june = chrono::NaiveDate::from_ymd_opt(2026, 6, 1);
        assert_eq!(sum_store_since(&store, june)["claude-opus-4"].input, 7.0);
        let may = chrono::NaiveDate::from_ymd_opt(2026, 5, 20);
        assert_eq!(sum_store_since(&store, may)["claude-opus-4"].input, 17.0);
    }

    #[test]
    fn codex_days_on_disk_are_rederived_after_a_parser_change() {
        let tally = |input: f64| TokenTally {
            input,
            ..Default::default()
        };
        let day = |rows: &[(&str, f64)]| -> BTreeMap<String, TokenTally> {
            rows.iter()
                .map(|(m, i)| (m.to_string(), tally(*i)))
                .collect()
        };
        let mut store = DailyStore::new();
        store.insert(
            "2026-10-01".into(),
            day(&[("claude-opus-5-5", 9.0), ("gpt-6-sol", 5.0)]),
        );
        // A day no longer on disk keeps its stored Codex figures.
        store.insert("2026-09-01".into(), day(&[("gpt-6-astra", 3.0)]));
        let mut live = DailyStore::new();
        live.insert(
            "2026-10-01".into(),
            day(&[("claude-opus-5-5", 9.0), ("gpt-6-sol-fast", 7.0)]),
        );

        reset_rederivable_codex_days(&mut store, &live);
        merge_live(&mut store, &live);
        let oct = &store["2026-10-01"];
        assert!(!oct.contains_key("gpt-6-sol"), "old id must not linger");
        assert_eq!(oct["gpt-6-sol-fast"].input, 7.0);
        assert_eq!(oct["claude-opus-5-5"].input, 9.0);
        assert_eq!(store["2026-09-01"]["gpt-6-astra"].input, 3.0);
    }

    #[test]
    fn store_roundtrips_through_disk() {
        // Proves the on-disk serialization survives a save -> load cycle,
        // including the camelCase rename on cache fields and f64 values — the
        // IO path the unit tests above don't exercise.
        let mut store: DailyStore = BTreeMap::new();
        let mut day = BTreeMap::new();
        day.insert(
            "claude-opus-4-fast".to_string(),
            TokenTally {
                input: 1.5,
                out: 2.5,
                cache_write: 3.5,
                cache_write_1h: 1.5,
                cache_read: 4.5,
                ..Default::default()
            },
        );
        store.insert("2026-06-01".to_string(), day);

        let dir = std::env::temp_dir().join("cctc_test_store_roundtrip");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("daily_usage.json");
        save_store_at(&path, &store);

        // Raw JSON uses the camelCase keys.
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains("cacheWrite"),
            "expected camelCase key, got: {raw}"
        );
        assert!(raw.contains("claude-opus-4-fast"));

        let loaded = load_store_at(&path);
        assert_eq!(loaded, store, "store must survive disk roundtrip");

        // Missing file -> empty store, never a panic.
        let _ = std::fs::remove_dir_all(&dir);
        assert!(load_store_at(&path).is_empty());
    }

    #[test]
    fn store_saves_leave_no_temp_files_and_the_file_lock_excludes_other_handles() {
        let dir = std::env::temp_dir().join(format!("cctc_test_store_lock_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("daily_usage.json");
        let mut store: DailyStore = BTreeMap::new();
        store.insert("2026-11-13".into(), BTreeMap::new());
        save_store_at(&path, &store);
        save_store_at(&path, &store);
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["daily_usage.json".to_string()]);

        // flock is per open file, so a second handle stands in for another
        // process: refused while the store lock is held, free after.
        let held = lock_store_file(&path).expect("store lock");
        let other = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join("daily_usage.lock"))
            .unwrap();
        assert!(matches!(
            other.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(held);
        assert!(other.try_lock().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cost_splits_1h_cache_at_2x() {
        // Opus, 1M cache-creation tokens of which 400k are 1h-TTL. Fields are
        // in k-tokens. 5m portion = 600k @ $6.25/M = $3.75; 1h = 400k @ $10/M
        // = $4.00; total $7.75. (Old all-5m behaviour would have been $6.25.)
        let u = ModelUsage {
            input: 0.0,
            out: 0.0,
            cache_write: 1000.0,
            cache_write_1h: 400.0,
            cache_read: 0.0,
            ..Default::default()
        };
        let c = calc_cost_k(&u, "claude-opus-4");
        assert!((c - 7.75).abs() < 1e-9, "got {c}, expected 7.75");

        // Clamp: a stray 1h > total must not produce negative 5m cost.
        let weird = ModelUsage {
            input: 0.0,
            out: 0.0,
            cache_write: 0.0,
            cache_write_1h: 100.0,
            cache_read: 0.0,
            ..Default::default()
        };
        let cw = calc_cost_k(&weird, "claude-opus-4");
        assert!(
            (cw - 1.0).abs() < 1e-9,
            "got {cw}, expected 1.00 (100k @ $10/M)"
        );
    }

    #[test]
    fn credit_math_consistent() {
        // Credit rollups should match cost × 1e5 within rounding.
        let u = compute_usage_with_plan("all", "max5x");
        // credit_week should be >= credit_5h
        assert!(u.credit_used_week >= u.credit_used_5h);
    }

    fn mk_entry(mid: &str, req: &str, out_raw: u64, is_sidechain: bool) -> Entry {
        Entry {
            provider: Provider::Claude,
            ts: None,
            model: "claude-opus-4".to_string(),
            in_k: 1.0,
            out_k: out_raw as f64 / 1000.0,
            cw_k: 0.0,
            cw1h_k: 0.0,
            cr_k: 0.0,
            out_raw,
            // input (1000) + output — grows with output, like a streaming line.
            total_tokens: 1000 + out_raw,
            credits: 0.0,
            cost_k: out_raw as f64 / 1000.0,
            is_priority: false,
            is_sidechain,
            message_id: Some(mid.to_string()),
            request_id: Some(req.to_string()),
            session_id: None,
            tools: Vec::new(),
            advisor: Vec::new(),
            est: None,
        }
    }

    #[test]
    fn dedupe_keeps_completed_streaming_line_not_partial() {
        // The same (message_id, request_id) is logged several times as the
        // assistant message streams; output_tokens (and the total) grow until
        // the completed line. ccusage keeps the max-total row — the old
        // keep-first logic kept the tiny partial and under-reported output.
        let entries = vec![
            mk_entry("msg-a", "req-a", 2, false),
            mk_entry("msg-a", "req-a", 2, false),
            mk_entry("msg-a", "req-a", 226, false),
        ];
        let deduped = dedupe_entries(entries);
        assert_eq!(deduped.len(), 1);
        assert_eq!(
            deduped[0].out_raw, 226,
            "must keep the completed line, not a partial"
        );
    }

    #[test]
    fn dedupe_merges_sidechain_replay_preferring_parent() {
        // /btw replays the parent message under a fresh request_id on a
        // sidechain. ccusage collapses these to one row and keeps the
        // non-sidechain parent even though the replay has more tokens.
        let entries = vec![
            mk_entry("msg-p", "req-parent", 10, false),
            mk_entry("msg-p", "req-replay", 50_000, true),
            mk_entry("msg-s", "req-s", 30, true), // distinct message, kept
        ];
        let deduped = dedupe_entries(entries);
        assert_eq!(deduped.len(), 2);
        let parent = deduped
            .iter()
            .find(|e| e.message_id.as_deref() == Some("msg-p"))
            .unwrap();
        assert_eq!(parent.request_id.as_deref(), Some("req-parent"));
        assert!(
            !parent.is_sidechain,
            "non-sidechain parent must win over a sidechain replay"
        );
        assert_eq!(parent.out_raw, 10);
    }

    // One assistant transcript row, shaped like Claude Code's JSONL.
    fn row(
        mid: &str,
        req: &str,
        model: &str,
        ts: DateTime<Utc>,
        stop: Option<&str>,
        usage: serde_json::Value,
        content: serde_json::Value,
    ) -> String {
        serde_json::json!({
            "type": "assistant",
            "timestamp": ts.to_rfc3339(),
            "requestId": req,
            "sessionId": "s1",
            "isSidechain": true,
            "message": {
                "id": mid,
                "model": model,
                "stop_reason": stop,
                "usage": usage,
                "content": content,
            },
        })
        .to_string()
    }

    #[test]
    fn codex_tiers_and_long_context_multiply_rates() {
        let rates = |id: &str| {
            let p = pricing(id);
            (p.input, p.cache_read, p.output, p.cache_write)
        };
        // GPT-6 Sol: $2 / $0.20 / $10, cache writes 1.25× input.
        assert_eq!(rates("gpt-6-sol"), (2.0, 0.2, 10.0, 2.5));
        // Priority ("Fast") is 2×, GPT-5.5's 2.5×; flex halves.
        assert_eq!(rates("gpt-6-sol-fast"), (4.0, 0.4, 20.0, 5.0));
        assert_eq!(pricing("gpt-5.5-fast").output, 75.0);
        assert_eq!(rates("gpt-6-luna-flex"), (0.05, 0.005, 0.25, 0.0625));
        // >272K prompt: 2× input kinds, 1.5× output, stacking with the tier.
        assert_eq!(rates("gpt-6-astra-long"), (20.0, 2.0, 75.0, 25.0));
        assert_eq!(rates("gpt-6-astra-long-fast"), (40.0, 4.0, 150.0, 50.0));
        // Ultrafast 6× is published for Astra / 6.1 Sol only.
        let (i, c, o, w) = rates("gpt-6.1-sol-ultrafast");
        assert!((i, o, w) == (12.0, 60.0, 15.0) && (c - 0.6).abs() < 1e-12);
        assert_eq!(
            pricing_with("gpt-6.1-sol-ultrafast", None).1,
            PriceSource::Builtin
        );
        assert_eq!(
            pricing_with("gpt-6-sol-ultrafast", None).1,
            PriceSource::Estimate
        );
        assert_eq!(
            pricing_with("codex-auto-review-fast", None).1,
            PriceSource::Estimate
        );
        // Older models publish no cache-write rate: writes bill as input.
        assert_eq!(pricing("gpt-5.5").cache_write, 5.0);
        // "-long" is never stripped from a Claude id.
        assert_eq!(
            split_billing_id("claude-opus-5-5-fast"),
            ("claude-opus-5-5", Some("-fast"), false)
        );
        assert_eq!(
            split_billing_id("gpt-6-sol-long-fast"),
            ("gpt-6-sol", Some("-fast"), true)
        );

        // A LiteLLM row's cache-write rate is used for Codex too.
        let t = table(&[("gpt-6-sol", 2.0, 10.0, Some(0.2), Some(2.5), None)]);
        let (p, s) = pricing_with("gpt-6-sol-fast", Some(&t));
        assert_eq!(
            (p.input, p.cache_write, s),
            (4.0, 5.0, PriceSource::Litellm)
        );

        // 1M uncached + 0.5M cache writes + 2M cached + 100K out on Fast Sol:
        // $4 + $2.50 + $0.80 + $2 = $9.30.
        let u = ModelUsage {
            input: 1000.0,
            out: 100.0,
            cache_write: 500.0,
            cache_write_1h: 0.0,
            cache_read: 2000.0,
            ..Default::default()
        };
        assert!((calc_cost_k(&u, "gpt-6-sol-fast") - 9.3).abs() < 1e-9);
    }

    #[test]
    fn mythos_has_official_builtin_rates() {
        let p = pricing("claude-mythos-5-1");
        assert_eq!((p.input, p.cache_read, p.output), (10.0, 0.25, 50.0));
        assert_eq!(pricing("claude-mythos-5").cache_read, 1.0);
        assert_eq!(
            pricing_with("claude-mythos-5-1", None).1,
            PriceSource::Builtin
        );
    }

    #[test]
    fn claude_fast_is_speed_not_priority_tier() {
        let now = Utc::now();
        let usage = |speed: &str, tier: &str| {
            serde_json::json!({
                "input_tokens": 10, "output_tokens": 20,
                "cache_creation_input_tokens": null, "cache_read_input_tokens": 30,
                "speed": speed, "service_tier": tier,
            })
        };
        let lines = vec![
            row(
                "m1",
                "r1",
                "claude-opus-5-5",
                now,
                Some("end_turn"),
                usage("standard", "priority"),
                serde_json::json!([]),
            ),
            row(
                "m2",
                "r2",
                "claude-opus-5-5",
                now,
                Some("end_turn"),
                usage("fast", "standard"),
                serde_json::json!([]),
            ),
        ];
        let (entries, _) = scan(&lines, now);
        let models: Vec<&str> = entries.iter().map(|e| e.model.as_str()).collect();
        assert_eq!(models, vec!["claude-opus-5-5", "claude-opus-5-5-fast"]);
        assert!(entries.iter().all(|e| e.is_priority));
        // A null counter reads as 0 instead of dropping the row.
        assert_eq!(entries[0].cw_k, 0.0);
        assert_eq!(entries[0].cr_k, 0.03);
    }

    fn scan(lines: &[String], now: DateTime<Utc>) -> (Vec<Entry>, OutCoefs) {
        let mut entries = Vec::new();
        let mut groups = HashMap::new();
        for l in lines {
            parse_claude_line(l, None, &mut entries, &mut groups);
        }
        finalize_claude(entries, &groups, now, None)
    }

    #[test]
    fn advisor_calls_billed_once_at_their_own_model() {
        let now = Utc::now();
        let t = now - Duration::hours(1);
        let final_usage = serde_json::json!({
            "input_tokens": 4, "output_tokens": 300, "cache_read_input_tokens": 1000,
            "iterations": [
                {"type": "message", "input_tokens": 2, "output_tokens": 100,
                 "cache_read_input_tokens": 500},
                {"type": "advisor_message", "model": "claude-opus-5-5",
                 "input_tokens": 240000, "output_tokens": 17000,
                 "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0},
                // Not billed on top: it IS the top-level usage when present.
                {"type": "fallback_message", "model": "claude-opus-4-8",
                 "input_tokens": 999999, "output_tokens": 99999},
                {"type": "message", "input_tokens": 2, "output_tokens": 200,
                 "cache_read_input_tokens": 500},
            ],
        });
        // A partial row, then the final usage repeated on three block rows.
        let mut lines = vec![row(
            "msg-1",
            "req-1",
            "claude-fable-5-1",
            t,
            None,
            serde_json::json!({"input_tokens": 2, "output_tokens": 5}),
            serde_json::json!([{"type": "thinking", "thinking": "", "signature": "abc"}]),
        )];
        for id in ["t1", "t2", "t3"] {
            lines.push(row(
                "msg-1",
                "req-1",
                "claude-fable-5-1",
                t,
                Some("tool_use"),
                final_usage.clone(),
                serde_json::json!([{"type": "tool_use", "id": id, "input": {}}]),
            ));
        }
        let (entries, _) = scan(&lines, now);
        assert_eq!(entries.len(), 2, "kept parent row + one advisor entry");
        let parent = &entries[0];
        assert_eq!(parent.model, "claude-fable-5-1");
        assert_eq!(parent.out_raw, 300);
        assert!(
            parent.est.is_none(),
            "a complete request is never estimated"
        );
        let adv = &entries[1];
        assert_eq!(adv.model, "claude-opus-5-5");
        assert_eq!((adv.in_k, adv.out_k), (240.0, 17.0));
        assert_eq!(adv.total_tokens, 257_000);
        assert_eq!(adv.ts, parent.ts);
        // 240k × $4 + 17k × $20 per MTok = $0.96 + $0.34.
        assert!((adv.cost_k - 1.30).abs() < 1e-9, "got {}", adv.cost_k);

        // Billed at standard speed even under a fast parent; an advisor with no
        // model id falls back to the parent's.
        let its = serde_json::json!([{"type": "advisor_message", "output_tokens": 7}]);
        let calls = advisor_calls(Some(&its), "claude-opus-5-5-fast");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].model, "claude-opus-5-5");
        assert_eq!(calls[0].output, 7);
        assert!(advisor_calls(Some(&serde_json::json!("junk")), "x").is_empty());
    }

    #[test]
    fn requests_without_final_usage_are_estimated_once_settled() {
        let now = Utc::now();
        let old = now - Duration::minutes(30);
        let young = now - Duration::minutes(2);
        let partial = serde_json::json!({"input_tokens": 2, "output_tokens": 8});
        let sig = "s".repeat(1000);
        let tool = serde_json::json!([{"type": "tool_use", "id": "toolu_a",
                                       "input": {"cmd": "echo hi"}}]);
        let lines = vec![
            // Abandoned: two partial rows, the tool_use row logged twice.
            row(
                "a",
                "ra",
                "claude-opus-5-5",
                old,
                None,
                partial.clone(),
                serde_json::json!([{"type": "thinking", "thinking": "", "signature": sig}]),
            ),
            row(
                "a",
                "ra",
                "claude-opus-5-5",
                old,
                None,
                partial.clone(),
                tool.clone(),
            ),
            row(
                "a",
                "ra",
                "claude-opus-5-5",
                old,
                None,
                partial.clone(),
                tool,
            ),
            // Complete: has a stop_reason row.
            row(
                "b",
                "rb",
                "claude-opus-5-5",
                old,
                None,
                partial.clone(),
                serde_json::json!([{"type": "text", "text": "hello"}]),
            ),
            row(
                "b",
                "rb",
                "claude-opus-5-5",
                old,
                Some("end_turn"),
                serde_json::json!({"input_tokens": 2, "output_tokens": 40}),
                serde_json::json!([{"type": "text", "text": "hello"}]),
            ),
            // Possibly still streaming: too recent to call abandoned.
            row(
                "c",
                "rc",
                "claude-opus-5-5",
                young,
                None,
                partial,
                serde_json::json!([{"type": "text", "text": "hi"}]),
            ),
        ];
        let (entries, coefs) = scan(&lines, now);
        let get = |mid: &str| {
            entries
                .iter()
                .find(|e| e.message_id.as_deref() == Some(mid))
                .unwrap()
        };
        // {"cmd":"echo hi"} is 17 bytes, counted once; 1000 signature bytes.
        let est = get("a").est.expect("settled request is estimated");
        assert_eq!(
            est,
            EstInputs {
                visible_k: 0.017,
                signature_k: 1.0,
                logged_k: 0.008,
            }
        );
        assert!(get("b").est.is_none());
        assert!(get("c").est.is_none());
        // Too few complete requests to fit → the fallback coefficients.
        assert_eq!(coefs.for_model("claude-opus-5-5"), OUT_COEF_OPUS);
        let out = est.out_k(coefs.for_model("claude-opus-5-5"));
        assert!((out - (0.44 * 0.017 + 0.27 - 0.008)).abs() < 1e-12);

        // The estimate is folded into output (and so into cost); outEst
        // reports the folded-in part.
        let mut u = ModelUsage {
            out: get("a").out_k,
            est,
            ..Default::default()
        };
        let p = pricing("claude-opus-5-5");
        let ce = fold_output_estimate(&mut u, &p, OUT_COEF_OPUS);
        assert!((u.out_est - out).abs() < 1e-12);
        assert!((u.out - (0.008 + out)).abs() < 1e-12);
        assert!((ce - out * p.output / 1000.0).abs() < 1e-12);
        assert!((cost_k(&u, &p) - u.out * p.output / 1000.0).abs() < 1e-12);
        let js = serde_json::to_value(&u).unwrap();
        assert!(js.get("outEst").is_some() && js.get("est").is_none());
    }

    #[test]
    fn output_coefficients_fit_per_family() {
        let samples: Vec<(f64, f64, f64)> = (0..300)
            .map(|i| {
                let (v, s) = ((i * 37 % 1000) as f64, (i * 91 % 700) as f64);
                (v, s, 0.5 * v + 0.3 * s)
            })
            .collect();
        let c = fit_out_coef(&samples).unwrap();
        assert!((c.visible - 0.5).abs() < 1e-9 && (c.signature - 0.3).abs() < 1e-9);
        assert!(fit_out_coef(&samples[..MIN_FIT_SAMPLES - 1]).is_none());
        let negative: Vec<_> = samples.iter().map(|&(v, s, _)| (v, s, s - v)).collect();
        assert!(fit_out_coef(&negative).is_none());

        // OutCoefs::fit learns only from complete requests, per family.
        let mut groups: ReqGroups = HashMap::new();
        for (i, &(v, s, y)) in samples.iter().enumerate() {
            groups.insert(
                (format!("m{i}"), None),
                ReqGroup {
                    family: Family::Opus,
                    stopped: true,
                    final_out: y.round() as u64,
                    last_ts: None,
                    blocks: vec![BlockLen {
                        key: i as u64,
                        visible: v as u64,
                        signature: s as u64,
                    }],
                },
            );
        }
        let coefs = OutCoefs::fit(&groups);
        let opus = coefs.for_model("claude-opus-5-5");
        assert!((opus.visible - 0.5).abs() < 1e-3 && (opus.signature - 0.3).abs() < 1e-3);
        // Unfitted families: Sonnet borrows the fitted Opus row, Fable keeps
        // its own fallback.
        assert_eq!(coefs.for_model("claude-sonnet-5-5"), opus);
        assert_eq!(coefs.for_model("claude-fable-5-1"), OUT_COEF_FABLE);
    }

    #[test]
    fn stored_estimate_inputs_reprice_without_ratchet() {
        let tally = |v: f64, s: f64, l: f64| TokenTally {
            out: 1.0,
            est_visible: v,
            est_signature: s,
            est_logged: l,
            ..Default::default()
        };
        let one_day = |t: TokenTally| -> DailyStore {
            BTreeMap::from([(
                "2026-10-18".to_string(),
                BTreeMap::from([("claude-opus-5-5".to_string(), t)]),
            )])
        };
        let mut store = one_day(tally(100.0, 50.0, 2.0));
        // A partially pruned recompute can't lower the stored features.
        merge_live(&mut store, &one_day(tally(60.0, 50.0, 1.0)));
        let e = sum_store(&store)["claude-opus-5-5"].est_inputs();
        assert_eq!((e.visible_k, e.signature_k, e.logged_k), (100.0, 50.0, 2.0));

        // A refit changes the estimate for stored days without touching the
        // store, so it can move either way (no max-merge ratchet).
        let before = serde_json::to_string(&store).unwrap();
        let lo = e.out_k(OutCoef {
            visible: 0.4,
            signature: 0.2,
        });
        let hi = e.out_k(OutCoef {
            visible: 0.5,
            signature: 0.3,
        });
        assert!((lo - 48.0).abs() < 1e-9 && (hi - 63.0).abs() < 1e-9);
        assert_eq!(serde_json::to_string(&store).unwrap(), before);

        // camelCase on disk; zero features are omitted (older files load as 0).
        assert!(before.contains("\"estVisible\":100"));
        let plain = serde_json::to_string(&TokenTally::default()).unwrap();
        assert!(!plain.contains("est"), "got {plain}");
        let old: TokenTally = serde_json::from_str(r#"{"input":1,"out":2}"#).unwrap();
        assert_eq!(old.est_inputs(), EstInputs::default());
    }

    // Real-data check against the independent Python oracle (2026-10-19):
    // cargo test --release real_data_daily_corrections -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_data_daily_corrections() {
        let started = std::time::Instant::now();
        let now = Utc::now();
        let mut entries = Vec::new();
        let mut groups: ReqGroups = HashMap::new();
        for path in list_jsonl_files() {
            let Ok(file) = File::open(&path) else {
                continue;
            };
            for line in BufReader::new(file).lines() {
                let Ok(line) = line else { continue };
                parse_claude_line(&line, None, &mut entries, &mut groups);
            }
        }
        let n_groups = groups.len();
        let (deduped, coefs) = finalize_claude(entries, &groups, now, None);
        let elapsed = started.elapsed();

        // day -> (exact base, advisor, estimate $, estimated requests)
        let mut days: BTreeMap<String, (f64, f64, f64, u64)> = BTreeMap::new();
        for e in &deduped {
            let Some(t) = e.ts else { continue };
            let d = days
                .entry(t.with_timezone(&Local).date_naive().to_string())
                .or_default();
            if e.message_id.is_none() {
                d.1 += e.cost_k;
            } else {
                d.0 += e.cost_k;
            }
            if let Some(est) = &e.est {
                let out = est.out_k(coefs.for_model(&e.model));
                d.2 += out * pricing_with(&e.model, None).0.output / 1000.0;
                d.3 += 1;
            }
        }
        for fam in [Family::Opus, Family::Fable] {
            eprintln!("{fam:?}: fitted {:?}", coefs.fitted.get(&fam));
        }
        eprintln!(
            "scan {elapsed:?}, {} rows kept, {n_groups} groups",
            deduped.len()
        );
        for (d, (base, adv, est, n)) in days.range("2026-10-10".to_string()..) {
            eprintln!("{d} base ${base:8.2} advisor ${adv:7.2} est ${est:7.2} ({n} req)");
        }
    }

    type Reference = UncachedScan;

    fn assert_matches_reference(scan: &ClaudeScan, reference: &Reference, step: &str) {
        assert_eq!(scan.entries.len(), reference.0.len(), "{step}: row count");
        for (i, (a, b)) in scan.entries.iter().zip(&reference.0).enumerate() {
            assert_eq!(a, b, "{step}: row {i}");
        }
        assert_eq!(scan.groups, reference.1, "{step}: request groups");
        assert_eq!(
            scan.sessions.current(),
            reference.2,
            "{step}: current session"
        );
    }

    #[test]
    fn claude_cache_matches_uncached_scan() {
        let dir = std::env::temp_dir().join(format!("cctc_claude_cache_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let t = |m: i64| {
            DateTime::parse_from_rfc3339("2026-11-07T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
                + Duration::minutes(m)
        };
        let line = |sid: &str,
                    side: bool,
                    ty: &str,
                    mid: &str,
                    req: &str,
                    model: &str,
                    ts: DateTime<Utc>,
                    stop: Option<&str>,
                    out: u64,
                    content: serde_json::Value| {
            serde_json::json!({
                "type": ty,
                "timestamp": ts.to_rfc3339(),
                "requestId": req,
                "sessionId": sid,
                "isSidechain": side,
                "message": {
                    "id": mid, "model": model, "stop_reason": stop,
                    "usage": {"input_tokens": 10, "output_tokens": out,
                              "cache_creation_input_tokens": 100, "cache_read_input_tokens": 1000,
                              "cache_creation": {"ephemeral_1h_input_tokens": 40}},
                    "content": content,
                },
            })
            .to_string()
        };
        let text = |s: &str| serde_json::json!([{"type": "text", "text": s}]);
        let opus = "claude-opus-5-5";
        let (a, b, c) = (
            dir.join("a.jsonl"),
            dir.join("b.jsonl"),
            dir.join("c.jsonl"),
        );
        let write = |p: &Path, lines: &[String]| {
            std::fs::write(
                p,
                lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
            )
            .unwrap()
        };
        // a: a user row, a partial streaming row, junk, a usage-less
        // (synthetic) assistant row that is the latest, and a /btw replay.
        write(
            &a,
            &[
                line(
                    "s1",
                    false,
                    "user",
                    "u0",
                    "",
                    opus,
                    t(0),
                    None,
                    0,
                    text("q"),
                ),
                line(
                    "s1",
                    false,
                    "assistant",
                    "m1",
                    "r1",
                    opus,
                    t(1),
                    None,
                    2,
                    text("hello"),
                ),
                "{not json".to_string(),
                String::new(),
                line(
                    "s3",
                    false,
                    "assistant",
                    "m9",
                    "r9",
                    "<synthetic>",
                    t(9),
                    None,
                    0,
                    text("x"),
                ),
                line(
                    "s1",
                    true,
                    "assistant",
                    "m1",
                    "r1b",
                    opus,
                    t(2),
                    Some("end_turn"),
                    5000,
                    text("hello"),
                ),
            ],
        );
        // b: the final row of a's request (one request across two files) and
        // a row tied with a's latest timestamp (a's comes first and wins).
        let thinking = serde_json::json!([
            {"type": "text", "text": "hello"},
            {"type": "thinking", "thinking": "hmm", "signature": "c2lnbmF0dXJl"},
        ]);
        write(
            &b,
            &[
                line(
                    "s1",
                    false,
                    "assistant",
                    "m1",
                    "r1",
                    opus,
                    t(3),
                    Some("end_turn"),
                    226,
                    thinking,
                ),
                line(
                    "s2",
                    false,
                    "assistant",
                    "m2",
                    "r2",
                    opus,
                    t(9),
                    Some("end_turn"),
                    7,
                    text("b"),
                ),
            ],
        );
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&b).unwrap();
            f.write_all(b"\xff\xfe not utf-8\n").unwrap();
        }
        write(
            &c,
            &[line(
                "s9",
                false,
                "assistant",
                "m5",
                "r5",
                "claude-fable-5-1",
                t(4),
                Some("end_turn"),
                50,
                text("c"),
            )],
        );
        let mut files = vec![a.clone(), b.clone(), c.clone()];
        let mut cache = ClaudeCache::new();
        let check = |cache: &mut ClaudeCache,
                     files: &[PathBuf],
                     prices: Option<&Arc<PriceTable>>,
                     step: &str| {
            let scan = collect_claude(files, prices, cache);
            let reference = collect_claude_uncached(files, prices.map(|p| p.as_ref()));
            assert_matches_reference(&scan, &reference, step);
            scan
        };

        let cold = check(&mut cache, &files, None, "cold");
        assert_eq!(cold.sessions.current().map(|s| s.0), Some("s3".to_string()));
        let g = &cold.groups[&("m1".to_string(), Some("r1".to_string()))];
        assert!(g.stopped && g.final_out == 226 && g.blocks.len() == 2);
        check(&mut cache, &files, None, "warm");

        // A live append: one more row, then a complete row with no newline yet.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&a).unwrap();
            writeln!(
                f,
                "{}",
                line(
                    "s1",
                    false,
                    "assistant",
                    "m3",
                    "r3",
                    opus,
                    t(10),
                    Some("end_turn"),
                    9,
                    text("more")
                )
            )
            .unwrap();
            write!(
                f,
                "{}",
                line(
                    "s1",
                    false,
                    "assistant",
                    "m4",
                    "r4",
                    opus,
                    t(11),
                    None,
                    1,
                    text("tail")
                )
            )
            .unwrap();
        }
        let s = check(&mut cache, &files, None, "append");
        assert_eq!(s.sessions.current().map(|s| s.0), Some("s1".to_string()));
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&a).unwrap();
            writeln!(f).unwrap();
            writeln!(
                f,
                "{}",
                line(
                    "s1",
                    false,
                    "assistant",
                    "m4",
                    "r4",
                    opus,
                    t(12),
                    Some("end_turn"),
                    40,
                    text("tail")
                )
            )
            .unwrap();
        }
        check(&mut cache, &files, None, "append completes the tail");

        // Truncated, and rewritten at the same length with only a new mtime.
        let bytes = std::fs::read(&b).unwrap();
        let first_line = bytes.iter().position(|&x| x == b'\n').unwrap() + 1;
        std::fs::write(&b, &bytes[..first_line]).unwrap();
        check(&mut cache, &files, None, "truncate");
        let before = std::fs::read_to_string(&c).unwrap();
        std::fs::write(&c, before.replace("\"s9\"", "\"s8\"")).unwrap();
        let mtime =
            std::fs::metadata(&c).unwrap().modified().unwrap() + std::time::Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(&c)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let s = check(&mut cache, &files, None, "same-length rewrite");
        assert!(s.sessions.spans.contains_key("s8") && !s.sessions.spans.contains_key("s9"));

        // A new price table reprices cached rows; an equal table in a new Arc
        // (a refresh) still drops the cache.
        let table = |opus_in: f64| {
            let mut models = BTreeMap::new();
            models.insert(
                opus.to_string(),
                crate::prices::Rates {
                    input: opus_in,
                    output: 30.0,
                    cache_read: None,
                    cache_write: None,
                    cache_write_1h: None,
                },
            );
            Arc::new(PriceTable {
                fetched_at: String::new(),
                etag: None,
                models,
            })
        };
        let t1 = table(6.0);
        let priced = check(&mut cache, &files, Some(&t1), "new price table");
        assert_ne!(priced.entries[0].cost_k, cold.entries[0].cost_k);
        check(
            &mut cache,
            &files,
            Some(&table(6.0)),
            "refreshed price table",
        );
        check(&mut cache, &files, None, "back to built-in prices");

        // A deleted file drops out; a new file joins at its place in the order.
        std::fs::remove_file(&a).unwrap();
        check(&mut cache, &files, None, "deleted file");
        assert!(!cache.files.contains_key(&a));
        let a2 = dir.join("a2.jsonl");
        write(
            &a2,
            &[line(
                "s1",
                false,
                "assistant",
                "m1",
                "r1",
                opus,
                t(13),
                Some("end_turn"),
                226,
                text("hello"),
            )],
        );
        files = vec![a2, b, c];
        check(&mut cache, &files, None, "new file");
        assert_eq!(cache.files.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Cache vs the uncached reference on a snapshot of the real transcripts
    // (APFS clone, so a session writing meanwhile can't skew the comparison):
    //   cp -cR ~/.claude/projects <snap>/projects
    //   CLAUDE_CONFIG_DIR=<snap> cargo test --release claude_cache_real_data -- --ignored --nocapture --test-threads=1
    // Cuts the largest files mid-line and restores them to stand in for live
    // appends, so it modifies the snapshot.
    #[test]
    #[ignore]
    fn claude_cache_real_data() {
        use std::time::Instant;
        assert!(
            std::env::var_os("CLAUDE_CONFIG_DIR").is_some(),
            "point CLAUDE_CONFIG_DIR at a snapshot; this test rewrites files"
        );
        let t = Instant::now();
        let files = list_jsonl_files();
        let t_list = t.elapsed();
        let t = Instant::now();
        let reference = collect_claude_uncached(&files, None);
        let t_ref = t.elapsed();
        let mut cache = ClaudeCache::new();
        let t = Instant::now();
        let cold = collect_claude(&files, None, &mut cache);
        let t_cold = t.elapsed();
        assert_matches_reference(&cold, &reference, "cold");
        drop(cold);
        let t = Instant::now();
        let warm = collect_claude(&files, None, &mut cache);
        let t_warm = t.elapsed();
        assert_matches_reference(&warm, &reference, "warm");

        let mut big: Vec<(u64, PathBuf)> = files
            .iter()
            .filter_map(|p| std::fs::metadata(p).ok().map(|m| (m.len(), p.clone())))
            .collect();
        big.sort_by_key(|x| std::cmp::Reverse(x.0));
        let originals: Vec<(PathBuf, Vec<u8>)> = big
            .iter()
            .take(5)
            .map(|(_, p)| (p.clone(), std::fs::read(p).unwrap()))
            .collect();
        for (p, bytes) in &originals {
            std::fs::write(p, &bytes[..bytes.len() * 3 / 5]).unwrap();
        }
        let cut = collect_claude(&files, None, &mut cache);
        assert_matches_reference(&cut, &collect_claude_uncached(&files, None), "cut mid-line");
        drop(cut);
        for (p, bytes) in &originals {
            std::fs::write(p, bytes).unwrap();
        }
        let t = Instant::now();
        let regrown = collect_claude(&files, None, &mut cache);
        let t_regrow = t.elapsed();
        assert_matches_reference(&regrown, &reference, "regrown");

        let t = Instant::now();
        let (kept, _) = finalize_claude(warm.entries.clone(), &warm.groups, Utc::now(), None);
        let t_final = t.elapsed();
        let t = Instant::now();
        let _ = compute_usage("week");
        let t_compute_cold = t.elapsed();
        let t = Instant::now();
        let _ = compute_usage("week");
        let t_compute_warm = t.elapsed();
        eprintln!(
            "{} files, {} rows ({} kept), {} groups, {} sessions\n\
             list {t_list:?} | uncached {t_ref:?} | cache cold {t_cold:?} warm {t_warm:?} \
             (5 largest regrown {t_regrow:?}) | finalize {t_final:?}\n\
             compute_usage(week) cold {t_compute_cold:?} warm {t_compute_warm:?}",
            files.len(),
            warm.entries.len(),
            kept.len(),
            warm.groups.len(),
            warm.sessions.spans.len(),
        );
    }
}
