//! Multi-currency flat and tiered per-turn LLM billing engine.
//!
//! Zero external dependencies, strictly pure and side-effect-free.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use anix_proto::provider::TokenUsage;
use serde::{Deserialize, Serialize};

/// Display currency setting indicating "render in each model/provider's native currency".
pub const DISPLAY_CURRENCY_NATIVE: &str = "native";

/// Built-in fallback exchange rates expressed as units of currency per `1.0 USD`.
///
/// Whenever a conversion relies on a fallback rate rather than user-configured `[fx_rates]` in
/// `models.toml` or `/config fx`, the resulting cost is marked `estimated = true` (`~`).
const FALLBACK_PER_USD: &[(&str, f64)] = &[
    ("USD", 1.0),
    ("CNY", 7.25),
    ("EUR", 0.92),
    ("GBP", 0.79),
    ("JPY", 150.0),
    ("HKD", 7.80),
    ("SGD", 1.34),
    ("TWD", 32.5),
    ("KRW", 1380.0),
];

/// Normalize a currency code or symbol (`"rmb"` / `"¥"` -> `"CNY"`, `"$"` -> `"USD"`).
pub fn normalize_currency(raw: &str) -> String {
    let t = raw.trim();
    match t.to_ascii_lowercase().as_str() {
        "" | "usd" | "$" => "USD".to_owned(),
        "cny" | "rmb" | "¥" | "￥" | "元" => "CNY".to_owned(),
        "eur" | "€" => "EUR".to_owned(),
        "gbp" | "£" => "GBP".to_owned(),
        "jpy" => "JPY".to_owned(),
        "hkd" | "hk$" => "HKD".to_owned(),
        "sgd" => "SGD".to_owned(),
        "twd" => "TWD".to_owned(),
        "krw" => "KRW".to_owned(),
        _ => t.to_ascii_uppercase(),
    }
}

/// Normalize the Layer 3 display-currency preference (`"native"` | `"USD"` | `"CNY"` | ...).
pub fn normalize_display_currency(raw: &str) -> Result<String, String> {
    let t = raw.trim();
    if t.is_empty()
        || t.eq_ignore_ascii_case("native")
        || t.eq_ignore_ascii_case("auto")
        || t.eq_ignore_ascii_case("default")
    {
        return Ok(DISPLAY_CURRENCY_NATIVE.to_owned());
    }
    let norm = normalize_currency(t);
    if norm.len() < 2 || norm.len() > 6 || !norm.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(format!(
            "invalid currency `{raw}` (expected `native`, `USD`, `CNY`, `EUR`, `GBP`, `JPY`, `HKD`, ...)"
        ));
    }
    Ok(norm)
}

/// Human-friendly symbol prefix for a normalized currency code (`"CNY"` -> `"¥"`, `"USD"` -> `"$"`).
pub fn currency_symbol(code: &str) -> String {
    match normalize_currency(code).as_str() {
        "USD" => "$".to_owned(),
        "CNY" | "JPY" => "¥".to_owned(),
        "EUR" => "€".to_owned(),
        "GBP" => "£".to_owned(),
        "HKD" => "HK$".to_owned(),
        "SGD" => "S$".to_owned(),
        "TWD" => "NT$".to_owned(),
        "KRW" => "₩".to_owned(),
        other => format!("{other} "),
    }
}

/// Format a monetary amount compactly with the currency's symbol (`$0.0012` / `¥0.042` / `¥12.50`).
pub fn format_money(amount: f64, currency: &str) -> String {
    let sym = currency_symbol(currency);
    let abs = amount.abs();
    let sign = if amount < 0.0 { "-" } else { "" };
    if abs < 0.01 {
        format!("{sign}{sym}{abs:.4}")
    } else if abs < 1.0 {
        format!("{sign}{sym}{abs:.3}")
    } else {
        format!("{sign}{sym}{abs:.2}")
    }
}

/// Format a per-1M-token rate cleanly without trailing zeros (`¥2`, `¥0.27`, `$1.1`).
pub fn format_rate(rate: f64, currency: &str) -> String {
    let sym = currency_symbol(currency);
    let s = format!("{rate:.4}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    format!("{sym}{trimmed}")
}

/// Look up units of `code` per `1.0 USD`, returning `(per_usd, used_fallback)`.
fn lookup_per_usd(
    code: &str,
    models_fx: &BTreeMap<String, f64>,
    config_fx: &BTreeMap<String, f64>,
) -> Option<(f64, bool)> {
    let norm = normalize_currency(code);
    if norm == "USD" {
        return Some((1.0, false));
    }
    for (k, &v) in config_fx {
        if normalize_currency(k) == norm && v.is_finite() && v > 0.0 {
            return Some((v, false));
        }
    }
    for (k, &v) in models_fx {
        if normalize_currency(k) == norm && v.is_finite() && v > 0.0 {
            return Some((v, false));
        }
    }
    FALLBACK_PER_USD
        .iter()
        .find(|(c, _)| *c == norm)
        .map(|(_, r)| (*r, true))
}

/// Convert `amount` from `from_currency` to `to_currency`, returning `(converted, used_fallback_fx)`.
pub fn convert_currency(
    amount: f64,
    from_currency: &str,
    to_currency: &str,
    models_fx: &BTreeMap<String, f64>,
    config_fx: &BTreeMap<String, f64>,
) -> Option<(f64, bool)> {
    let from = normalize_currency(from_currency);
    let to = normalize_currency(to_currency);
    if from == to {
        return Some((amount, false));
    }
    let (from_per_usd, fb1) = lookup_per_usd(&from, models_fx, config_fx)?;
    let (to_per_usd, fb2) = lookup_per_usd(&to, models_fx, config_fx)?;
    let converted = amount * (to_per_usd / from_per_usd);
    Some((converted, fb1 || fb2))
}

/// Single LLM turn usage observation with timestamp and model identity for per-turn pricing.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnUsageRecord {
    pub ts_unix: i64,
    pub provider: Option<String>,
    pub model: String,
    pub usage: TokenUsage,
    /// True when synthesized from a compaction `checkpoint.cumulative_usage` baseline rather than
    /// a single LLM turn (never incurs `per_call` fee and marks non-linear tiers as estimated).
    pub is_aggregate_baseline: bool,
}

/// Per-input-token tier entry (`[[models.<provider>."<model>".price.tiers]]`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceTier {
    /// Inclusive upper bound on a single turn's `input_tokens` (`None` = catch-all top tier).
    #[serde(default)]
    pub max_input: Option<u64>,
    #[serde(default)]
    pub input: Option<f64>,
    #[serde(default)]
    pub output: Option<f64>,
    #[serde(default)]
    pub cache_read: Option<f64>,
    #[serde(default)]
    pub cache_write: Option<f64>,
    #[serde(default)]
    pub reasoning: Option<f64>,
    #[serde(default)]
    pub per_call: Option<f64>,
}

/// Per-model pricing declaration in `~/.config/anix-agent/models.toml`.
///
/// Supports flat rates per 1M tokens (`input`, `output`, `cache_read`, `cache_write`, `reasoning`),
/// optional `per_call` fee, and context-length `tiers`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPrice {
    /// Pricing currency code (`"USD"`, `"CNY"`, `"EUR"`, ...). Defaults to provider currency or `"USD"`.
    #[serde(default)]
    pub currency: Option<String>,
    #[serde(default)]
    pub input: Option<f64>,
    #[serde(default)]
    pub output: Option<f64>,
    #[serde(default)]
    pub cache_read: Option<f64>,
    #[serde(default)]
    pub cache_write: Option<f64>,
    /// Optional rate per 1M reasoning tokens (when billed separately from regular output tokens).
    #[serde(default)]
    pub reasoning: Option<f64>,
    /// Optional flat fee charged once per LLM request (in `currency`).
    #[serde(default)]
    pub per_call: Option<f64>,
    /// Context-length tiered rates evaluated per turn.
    #[serde(default)]
    pub tiers: Vec<PriceTier>,
}

/// Resolved single-turn cost breakdown in the model's native currency.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnCost {
    pub total: f64,
    pub currency: String,
    pub uncached: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
    pub output: Option<f64>,
    pub per_call: Option<f64>,
    pub active_rule: Option<String>,
}

/// Resolved display hint for `/model` picker (`$3/$15`, `¥2/¥8`, `¥2.4+/¥9.6+`, `¥0.01/call`).
#[derive(Debug, Clone, PartialEq)]
pub struct ModelPriceHint {
    pub display: String,
    pub currency: String,
    pub estimated: bool,
}

impl ModelPrice {
    /// Validate numeric sanity at `models.toml` load time.
    pub fn validate(&self) -> Result<(), String> {
        let has_rates = self.input.is_some()
            || self.output.is_some()
            || self.per_call.is_some()
            || !self.tiers.is_empty();
        if !has_rates {
            return Err(
                "price entry must specify at least one of `input`/`output`, `tiers`, or `per_call`"
                    .into(),
            );
        }
        for (name, val) in [
            ("input", self.input),
            ("output", self.output),
            ("cache_read", self.cache_read),
            ("cache_write", self.cache_write),
            ("reasoning", self.reasoning),
            ("per_call", self.per_call),
        ] {
            if let Some(v) = val
                && (!v.is_finite() || v < 0.0)
            {
                return Err(format!(
                    "`price.{name}` must be a finite non-negative number"
                ));
            }
        }
        for (idx, t) in self.tiers.iter().enumerate() {
            for (name, val) in [
                ("input", t.input),
                ("output", t.output),
                ("cache_read", t.cache_read),
                ("cache_write", t.cache_write),
                ("reasoning", t.reasoning),
                ("per_call", t.per_call),
            ] {
                if let Some(v) = val
                    && (!v.is_finite() || v < 0.0)
                {
                    return Err(format!(
                        "`price.tiers[{idx}].{name}` must be a finite non-negative number"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Resolve effective currency (`price.currency` > `provider_default` > `"USD"`).
    pub fn effective_currency(&self, provider_default: Option<&str>) -> String {
        self.currency
            .as_deref()
            .or(provider_default)
            .map(normalize_currency)
            .unwrap_or_else(|| "USD".to_owned())
    }

    /// Whether pricing depends on per-turn context length or per-call fees.
    pub fn is_non_linear(&self) -> bool {
        !self.tiers.is_empty() || self.per_call.is_some()
    }

    /// Evaluate a single LLM turn's cost in this model's native currency.
    pub fn evaluate_turn(
        &self,
        usage: &TokenUsage,
        _ts_unix: i64,
        provider_currency: Option<&str>,
        is_aggregate_baseline: bool,
    ) -> Option<TurnCost> {
        let currency = self.effective_currency(provider_currency);

        let mut in_rate = self.input.unwrap_or(0.0);
        let mut out_rate = self.output.unwrap_or(0.0);
        let mut cr_rate = self.cache_read;
        let mut cw_rate = self.cache_write;
        let mut reason_rate = self.reasoning;
        let mut per_call = self.per_call.unwrap_or(0.0);
        let mut rule_tags: Vec<String> = Vec::new();

        if !self.tiers.is_empty() {
            let mut sorted: Vec<&PriceTier> = self.tiers.iter().collect();
            sorted.sort_by_key(|t| t.max_input.unwrap_or(u64::MAX));
            if let Some(tier) = sorted
                .into_iter()
                .find(|t| t.max_input.is_none_or(|cap| usage.input_tokens <= cap))
            {
                if let Some(v) = tier.input {
                    in_rate = v;
                }
                if let Some(v) = tier.output {
                    out_rate = v;
                }
                if tier.cache_read.is_some() {
                    cr_rate = tier.cache_read;
                }
                if tier.cache_write.is_some() {
                    cw_rate = tier.cache_write;
                }
                if tier.reasoning.is_some() {
                    reason_rate = tier.reasoning;
                }
                if let Some(v) = tier.per_call {
                    per_call = v;
                }
                if let Some(cap) = tier.max_input {
                    rule_tags.push(format!("≤{}k", cap / 1000));
                } else if self.tiers.len() > 1 {
                    rule_tags.push("top-tier".to_owned());
                }
            }
        }

        let eff_cr = cr_rate.unwrap_or(in_rate);
        let eff_cw = cw_rate.unwrap_or(in_rate);
        let eff_call = if is_aggregate_baseline { 0.0 } else { per_call };

        let cr = usage.cached();
        let cw = usage.cache_write();
        let cache_r = cr as f64;
        let cache_w = cw as f64;
        let uncached = usage.input_tokens.saturating_sub(cr).saturating_sub(cw) as f64;
        let out = usage.output_tokens as f64;
        let reasoning = usage.reasoning() as f64;

        let uncached_cost = (uncached * in_rate) / 1_000_000.0;
        let cache_read_cost = (cache_r * eff_cr) / 1_000_000.0;
        let cache_write_cost = (cache_w * eff_cw) / 1_000_000.0;
        let output_cost = if let Some(rr) = reason_rate {
            let non_reason_out = (out - reasoning).max(0.0);
            (non_reason_out * out_rate + reasoning * rr) / 1_000_000.0
        } else {
            (out * out_rate) / 1_000_000.0
        };
        let total = uncached_cost + cache_read_cost + cache_write_cost + output_cost + eff_call;
        if !total.is_finite() {
            return None;
        }

        Some(TurnCost {
            total,
            currency,
            uncached: (usage.input_tokens > 0 || in_rate > 0.0).then_some(uncached_cost),
            cache_read: (usage.cached() > 0).then_some(cache_read_cost),
            cache_write: (usage.cache_write() > 0).then_some(cache_write_cost),
            output: (usage.output_tokens > 0 || out_rate > 0.0).then_some(output_cost),
            per_call: (eff_call > 0.0).then_some(eff_call),
            active_rule: (!rule_tags.is_empty()).then(|| rule_tags.join(" · ")),
        })
    }

    /// Build a compact `/model` picker price badge.
    pub fn display_hint(&self, _now_unix: i64, provider_currency: Option<&str>) -> ModelPriceHint {
        let currency = self.effective_currency(provider_currency);
        let mut in_rate = self.input;
        let mut out_rate = self.output;
        let mut per_call = self.per_call;
        let has_tiers = !self.tiers.is_empty();
        if has_tiers {
            let mut sorted: Vec<&PriceTier> = self.tiers.iter().collect();
            sorted.sort_by_key(|t| t.max_input.unwrap_or(u64::MAX));
            if let Some(first) = sorted.first() {
                if first.input.is_some() {
                    in_rate = first.input;
                }
                if first.output.is_some() {
                    out_rate = first.output;
                }
                if first.per_call.is_some() {
                    per_call = first.per_call;
                }
            }
        }

        let display = match (in_rate, out_rate) {
            (Some(ir), Some(or)) => {
                let plus = if has_tiers && self.tiers.len() > 1 {
                    "+"
                } else {
                    ""
                };
                format!(
                    "{}{plus}/{}{plus}",
                    format_rate(ir, &currency),
                    format_rate(or, &currency)
                )
            }
            _ if per_call.is_some() => {
                format!("{}/call", format_rate(per_call.unwrap_or(0.0), &currency))
            }
            _ => format!("{}custom", currency_symbol(&currency)),
        };

        ModelPriceHint {
            display,
            currency,
            estimated: false,
        }
    }
}

/// Current Unix timestamp in seconds.
pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Parse an RFC-3339 timestamp (`"2026-11-30T04:40:46.123Z"` or `"+08:00"`) into Unix seconds.
pub fn parse_rfc3339_unix(ts: &str) -> Option<i64> {
    let s = ts.trim();
    if s.len() < 19 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || !matches!(bytes[10], b'T' | b't' | b' ') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let minute: i64 = s[14..16].parse().ok()?;
    let second: i64 = s[17..19].parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    let mut rest = &s[19..];
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        rest = &after_dot[digits..];
    }
    let tz_offset = if rest.is_empty() || rest.eq_ignore_ascii_case("Z") {
        0i64
    } else {
        i64::from(parse_offset_str(rest)?)
    };
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + minute * 60 + second.min(59) - tz_offset)
}

fn parse_offset_str(raw: &str) -> Option<i32> {
    let s = raw.trim();
    let (sign, rest) = if let Some(r) = s.strip_prefix('+') {
        (1, r)
    } else {
        let r = s.strip_prefix('-')?;
        (-1, r)
    };
    let (hh, mm): (i32, i32) = if let Some((h, m)) = rest.split_once(':') {
        (h.parse().ok()?, m.parse().ok()?)
    } else if rest.len() == 4 && rest.bytes().all(|b| b.is_ascii_digit()) {
        (rest[..2].parse().ok()?, rest[2..].parse().ok()?)
    } else {
        (rest.parse().ok()?, 0)
    };
    if !(0..=14).contains(&hh) || !(0..=59).contains(&mm) {
        return None;
    }
    Some(sign * (hh * 3600 + mm * 60))
}

/// Howard Hinnant's exact civil-date -> days-since-1970-01-01 conversion.
pub(crate) fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m_adj = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * m_adj + 2) / 5 + u64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Howard Hinnant's exact days-since-1970-01-01 -> `(year, month, day)` conversion.
pub(crate) fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: u64, output: u64, cached: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: input,
            output_tokens: output,
            cached_tokens: (cached > 0).then_some(cached),
            cache_write_tokens: None,
            reasoning_tokens: None,
            cost: None,
        }
    }

    #[test]
    fn evaluates_flat_tiered_and_currency_conversion() {
        let price = ModelPrice {
            currency: Some("CNY".into()),
            tiers: vec![
                PriceTier {
                    max_input: Some(32_000),
                    input: Some(2.4),
                    output: Some(9.6),
                    ..Default::default()
                },
                PriceTier {
                    max_input: None,
                    input: Some(8.0),
                    output: Some(32.0),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        price.validate().expect("valid tiered price");
        let small = price
            .evaluate_turn(&usage(30_000, 1_000, 0), 0, None, false)
            .unwrap();
        assert_eq!(small.currency, "CNY");
        assert!((small.total - 0.0816).abs() < 1e-6);

        let big = price
            .evaluate_turn(&usage(100_000, 1_000, 0), 0, None, false)
            .unwrap();
        assert!((big.total - 0.832).abs() < 1e-6);

        let fx = BTreeMap::from([("CNY".to_owned(), 7.2)]);
        let (usd, est) = convert_currency(7.2, "CNY", "USD", &fx, &BTreeMap::new()).unwrap();
        assert!(!est);
        assert!((usd - 1.0).abs() < 1e-9);
    }

    #[test]
    fn parses_rfc3339_and_civil_dates() {
        let utc = parse_rfc3339_unix("2026-11-30T08:00:00Z").unwrap();
        let cst = parse_rfc3339_unix("2026-11-30T16:00:00+08:00").unwrap();
        assert_eq!(utc, cst);
        assert_eq!(
            civil_from_days(days_from_civil(2026, 12, 15)),
            (2026, 12, 15)
        );
    }
}
