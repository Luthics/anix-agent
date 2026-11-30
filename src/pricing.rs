//! Multi-currency, tiered, time-scheduled, and expression-based per-turn LLM billing engine.
//!
//! Inspired by `new-api`'s `pkg/billingexpr` while preserving structured `in / cache_r / cache_w / out`
//! breakdowns whenever possible. Zero external dependencies, strictly pure and side-effect-free.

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

/// Time-window schedule rule (`[[models.<provider>."<model>".price.schedules]]`), e.g. DeepSeek
/// peak / off-peak pricing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceSchedule {
    /// Optional human label shown in `/context` (e.g., `"off-peak"`, `"peak"`).
    #[serde(default)]
    pub label: Option<String>,
    /// Timezone name or offset (`"UTC"`, `"Asia/Shanghai"`, `"local"`, `"+08:00"`, `"UTC+8"`).
    #[serde(default = "default_utc_tz")]
    pub tz: String,
    /// Time range `"HH:MM-HH:MM"` or `"HH-HH"` (start inclusive, end exclusive; supports overnight
    /// wrap such as `"16:30-00:30"`).
    #[serde(default)]
    pub hours: Option<String>,
    /// Optional ISO weekdays (`1` = Monday .. `7` = Sunday).
    #[serde(default)]
    pub weekdays: Option<Vec<u8>>,
    /// Multiplier applied to resolved token & per-call rates (e.g. `0.5` for 50% off-peak).
    #[serde(default)]
    pub multiplier: Option<f64>,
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

fn default_utc_tz() -> String {
    "UTC".to_owned()
}

/// Flexible per-model pricing declaration in `~/.config/anix-agent/models.toml`.
///
/// Supports four composable mechanisms (100% backwards-compatible with flat `input`/`output`):
/// 1. Flat rates per 1M tokens (`input`, `output`, `cache_read`, `cache_write`, `reasoning`) & `per_call`
/// 2. Context-length tiers (`tiers`) matched against each turn's `input_tokens`
/// 3. Time-window schedules (`schedules`) for peak / off-peak discounts or rate overrides
/// 4. Safe `new-api`-style expressions (`multiplier_expr` preserving component breakdown, or full `expr`)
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
    /// Time-window schedule rules evaluated against each turn's timestamp.
    #[serde(default)]
    pub schedules: Vec<PriceSchedule>,
    /// Optional billing expression returning a multiplier applied to the resolved rate card
    /// (preserves `in / cache_r / cache_w / out` breakdown!).
    #[serde(default)]
    pub multiplier_expr: Option<String>,
    /// Optional full `new-api`-style billing expression returning the turn's total cost in `currency`.
    #[serde(default)]
    pub expr: Option<String>,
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

/// Resolved display hint for `/model` picker (`$3/$15`, `¥2/¥8`, `¥2.4+/¥9.6+`, `¥0.01/call`, `¥expr`).
#[derive(Debug, Clone, PartialEq)]
pub struct ModelPriceHint {
    pub display: String,
    pub currency: String,
    pub estimated: bool,
}

impl ModelPrice {
    /// Validate syntax of expressions, schedules, and numeric sanity at `models.toml` load time.
    pub fn validate(&self) -> Result<(), String> {
        let has_rates = self.input.is_some()
            || self.output.is_some()
            || self.per_call.is_some()
            || !self.tiers.is_empty()
            || self.expr.is_some();
        if !has_rates {
            return Err("price entry must specify at least one of `input`/`output`, `tiers`, `per_call`, or `expr`".into());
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
        for (idx, s) in self.schedules.iter().enumerate() {
            resolve_tz_offset_secs(&s.tz, 0)
                .map_err(|e| format!("`price.schedules[{idx}].tz`: {e}"))?;
            if let Some(ref h) = s.hours {
                parse_hour_range(h).map_err(|e| format!("`price.schedules[{idx}].hours`: {e}"))?;
            }
            if let Some(ref wds) = s.weekdays {
                for &d in wds {
                    if !(1..=7).contains(&d) {
                        return Err(format!(
                            "`price.schedules[{idx}].weekdays` contains `{d}` (expected 1=Mon..=7=Sun)"
                        ));
                    }
                }
            }
            if let Some(m) = s.multiplier
                && (!m.is_finite() || m < 0.0)
            {
                return Err(format!(
                    "`price.schedules[{idx}].multiplier` must be a finite non-negative number"
                ));
            }
        }
        if let Some(ref expr) = self.multiplier_expr {
            parse_billing_expr(expr).map_err(|e| format!("`price.multiplier_expr`: {e}"))?;
        }
        if let Some(ref expr) = self.expr {
            parse_billing_expr(expr).map_err(|e| format!("`price.expr`: {e}"))?;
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

    /// Whether pricing depends on per-turn context length or time (meaning aggregated checkpoints
    /// are only an estimate).
    pub fn is_non_linear(&self) -> bool {
        !self.tiers.is_empty()
            || !self.schedules.is_empty()
            || self.multiplier_expr.is_some()
            || self.expr.is_some()
            || self.per_call.is_some()
    }

    /// Evaluate a single LLM turn's cost in this model's native currency.
    pub fn evaluate_turn(
        &self,
        usage: &TokenUsage,
        ts_unix: i64,
        provider_currency: Option<&str>,
        is_aggregate_baseline: bool,
    ) -> Option<TurnCost> {
        let currency = self.effective_currency(provider_currency);
        let ctx = EvalContext::from_usage(usage, ts_unix);

        // Full expression mode (`expr`) takes precedence when declared.
        if let Some(ref raw_expr) = self.expr {
            let ast = parse_billing_expr(raw_expr).ok()?;
            let total = ast.eval(&ctx).ok()?.max(0.0);
            if !total.is_finite() {
                return None;
            }
            return Some(TurnCost {
                total,
                currency,
                uncached: None,
                cache_read: None,
                cache_write: None,
                output: None,
                per_call: None,
                active_rule: Some("expr".to_owned()),
            });
        }

        // 1. Start from flat base rates.
        let mut in_rate = self.input.unwrap_or(0.0);
        let mut out_rate = self.output.unwrap_or(0.0);
        let mut cr_rate = self.cache_read;
        let mut cw_rate = self.cache_write;
        let mut reason_rate = self.reasoning;
        let mut per_call = self.per_call.unwrap_or(0.0);
        let mut rule_tags: Vec<String> = Vec::new();

        // 2. Apply matching context-length tier (sorted ascending by `max_input`, `None` last).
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

        // 3. Apply first matching schedule window (e.g., DeepSeek peak / off-peak).
        let mut mult = 1.0_f64;
        for sched in &self.schedules {
            if schedule_matches(sched, ts_unix) {
                if let Some(v) = sched.input {
                    in_rate = v;
                }
                if let Some(v) = sched.output {
                    out_rate = v;
                }
                if sched.cache_read.is_some() {
                    cr_rate = sched.cache_read;
                }
                if sched.cache_write.is_some() {
                    cw_rate = sched.cache_write;
                }
                if sched.reasoning.is_some() {
                    reason_rate = sched.reasoning;
                }
                if let Some(v) = sched.per_call {
                    per_call = v;
                }
                if let Some(m) = sched.multiplier {
                    mult *= m;
                }
                if let Some(ref lbl) = sched.label {
                    rule_tags.push(lbl.clone());
                } else if let Some(m) = sched.multiplier
                    && (m - 1.0).abs() > 1e-9
                {
                    rule_tags.push(format!("×{m}"));
                }
                break;
            }
        }

        // 4. Apply optional `multiplier_expr`.
        if let Some(ref raw_mult) = self.multiplier_expr
            && let Ok(ast) = parse_billing_expr(raw_mult)
            && let Ok(m) = ast.eval(&ctx)
            && m.is_finite()
            && m >= 0.0
        {
            mult *= m;
            if (m - 1.0).abs() > 1e-9 {
                rule_tags.push(format!("×{m}"));
            }
        }

        let eff_in = in_rate * mult;
        let eff_out = out_rate * mult;
        let eff_cr = cr_rate.unwrap_or(in_rate) * mult;
        let eff_cw = cw_rate.unwrap_or(in_rate) * mult;
        let eff_call = if is_aggregate_baseline {
            0.0
        } else {
            per_call * mult
        };

        let uncached_cost = (ctx.uncached * eff_in) / 1_000_000.0;
        let cache_read_cost = (ctx.cache_r * eff_cr) / 1_000_000.0;
        let cache_write_cost = (ctx.cache_w * eff_cw) / 1_000_000.0;
        let output_cost = if let Some(rr) = reason_rate {
            let eff_rr = rr * mult;
            let non_reason_out = (ctx.out - ctx.reasoning).max(0.0);
            (non_reason_out * eff_out + ctx.reasoning * eff_rr) / 1_000_000.0
        } else {
            (ctx.out * eff_out) / 1_000_000.0
        };
        let total = uncached_cost + cache_read_cost + cache_write_cost + output_cost + eff_call;
        if !total.is_finite() {
            return None;
        }

        Some(TurnCost {
            total,
            currency,
            uncached: (usage.input_tokens > 0 || eff_in > 0.0).then_some(uncached_cost),
            cache_read: (usage.cached() > 0).then_some(cache_read_cost),
            cache_write: (usage.cache_write() > 0).then_some(cache_write_cost),
            output: (usage.output_tokens > 0 || eff_out > 0.0).then_some(output_cost),
            per_call: (eff_call > 0.0).then_some(eff_call),
            active_rule: (!rule_tags.is_empty()).then(|| rule_tags.join(" · ")),
        })
    }

    /// Build a compact `/model` picker price badge evaluated at `now_unix` (reflecting active
    /// schedules / base tier / currency cleanly).
    pub fn display_hint(&self, now_unix: i64, provider_currency: Option<&str>) -> ModelPriceHint {
        let currency = self.effective_currency(provider_currency);
        if self.expr.is_some() {
            return ModelPriceHint {
                display: format!("{}expr", currency_symbol(&currency)),
                currency,
                estimated: false,
            };
        }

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

        let mut mult = 1.0_f64;
        for sched in &self.schedules {
            if schedule_matches(sched, now_unix) {
                if sched.input.is_some() {
                    in_rate = sched.input;
                }
                if sched.output.is_some() {
                    out_rate = sched.output;
                }
                if sched.per_call.is_some() {
                    per_call = sched.per_call;
                }
                if let Some(m) = sched.multiplier {
                    mult *= m;
                }
                break;
            }
        }
        if let Some(ref raw_mult) = self.multiplier_expr
            && let Ok(ast) = parse_billing_expr(raw_mult)
        {
            let probe = EvalContext::probe(now_unix);
            if let Ok(m) = ast.eval(&probe)
                && m.is_finite()
                && m >= 0.0
            {
                mult *= m;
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
                    format_rate(ir * mult, &currency),
                    format_rate(or * mult, &currency)
                )
            }
            _ if per_call.is_some() => {
                format!(
                    "{}/call",
                    format_rate(per_call.unwrap_or(0.0) * mult, &currency)
                )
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

/// Howard Hinnant's exact civil-date -> days-since-1970-01-01 conversion.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m_adj = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * m_adj + 2) / 5 + u64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Howard Hinnant's exact days-since-1970-01-01 -> `(year, month, day)` conversion.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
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

#[derive(Debug, Clone, Copy)]
struct LocalDateTime {
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    iso_weekday: u8,
}

fn datetime_in_tz(unix_secs: i64, tz: &str) -> Result<LocalDateTime, String> {
    let offset = resolve_tz_offset_secs(tz, unix_secs)?;
    let local_secs = unix_secs.saturating_add(i64::from(offset));
    let days = local_secs.div_euclid(86_400);
    let secs_of_day = local_secs.rem_euclid(86_400) as u32;
    let (_year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    // 1970-01-01 (day 0) was Thursday (ISO weekday 4).
    let iso_weekday = ((days + 3).rem_euclid(7) + 1) as u8;
    Ok(LocalDateTime {
        month,
        day,
        hour,
        minute,
        iso_weekday,
    })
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

fn local_tz_offset_secs(unix_secs: i64) -> i32 {
    #[cfg(unix)]
    {
        #[allow(deprecated)]
        let t = unix_secs as libc::time_t;
        // SAFETY: `tm` is zero-initialized and passed exclusively to POSIX `localtime_r`.
        unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            if !libc::localtime_r(&t, &mut tm).is_null() {
                return tm.tm_gmtoff as i32;
            }
        }
    }
    0
}

/// Resolve a timezone specifier into seconds east of UTC.
pub fn resolve_tz_offset_secs(tz: &str, unix_secs: i64) -> Result<i32, String> {
    let t = tz.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("UTC") || t.eq_ignore_ascii_case("GMT") || t == "Z" {
        return Ok(0);
    }
    if t.eq_ignore_ascii_case("local") {
        return Ok(local_tz_offset_secs(unix_secs));
    }
    if let Some(off) = parse_offset_str(t) {
        return Ok(off);
    }
    for prefix in ["UTC", "utc", "GMT", "gmt"] {
        if let Some(rest) = t.strip_prefix(prefix)
            && let Some(off) = parse_offset_str(rest)
        {
            return Ok(off);
        }
    }
    match t.to_ascii_lowercase().as_str() {
        "asia/shanghai" | "asia/chongqing" | "asia/beijing" | "asia/hong_kong" | "asia/taipei"
        | "asia/singapore" | "asia/macau" | "prc" | "cst" => Ok(8 * 3600),
        "asia/tokyo" | "asia/seoul" | "jst" | "kst" => Ok(9 * 3600),
        "asia/bangkok" | "asia/ho_chi_minh" | "asia/jakarta" => Ok(7 * 3600),
        "asia/kolkata" | "asia/calcutta" | "ist" => Ok(5 * 3600 + 1800),
        "asia/dubai" => Ok(4 * 3600),
        "europe/london" => Ok(0),
        "europe/berlin" | "europe/paris" | "europe/amsterdam" | "cet" => Ok(3600),
        "europe/moscow" => Ok(3 * 3600),
        "america/new_york" | "us/eastern" | "est" => Ok(-5 * 3600),
        "america/chicago" | "us/central" => Ok(-6 * 3600),
        "america/denver" | "us/mountain" => Ok(-7 * 3600),
        "america/los_angeles" | "us/pacific" | "pst" => Ok(-8 * 3600),
        "australia/sydney" => Ok(10 * 3600),
        _ => Err(format!(
            "unsupported timezone `{tz}` (use `UTC`, `local`, `+08:00`, `UTC+8`, `Asia/Shanghai`, ...)"
        )),
    }
}

fn parse_hhmm(raw: &str) -> Result<u32, String> {
    let t = raw.trim();
    let (hh, mm): (u32, u32) = if let Some((h, m)) = t.split_once(':') {
        (
            h.parse().map_err(|_| format!("invalid hour in `{raw}`"))?,
            m.parse()
                .map_err(|_| format!("invalid minute in `{raw}`"))?,
        )
    } else {
        (t.parse().map_err(|_| format!("invalid hour `{raw}`"))?, 0)
    };
    if hh == 24 && mm == 0 {
        return Ok(24 * 60);
    }
    if hh > 23 || mm > 59 {
        return Err(format!("time `{raw}` out of range (expected 00:00..24:00)"));
    }
    Ok(hh * 60 + mm)
}

fn parse_hour_range(raw: &str) -> Result<(u32, u32), String> {
    let (a, b) = raw
        .split_once('-')
        .ok_or_else(|| format!("expected `HH:MM-HH:MM` range, got `{raw}`"))?;
    Ok((parse_hhmm(a)?, parse_hhmm(b)?))
}

fn schedule_matches(sched: &PriceSchedule, ts_unix: i64) -> bool {
    let Ok(dt) = datetime_in_tz(ts_unix, &sched.tz) else {
        return false;
    };
    if let Some(ref wds) = sched.weekdays
        && !wds.is_empty()
        && !wds.contains(&dt.iso_weekday)
    {
        return false;
    }
    if let Some(ref hours) = sched.hours {
        let Ok((start_m, end_m)) = parse_hour_range(hours) else {
            return false;
        };
        let cur_m = dt.hour * 60 + dt.minute;
        if start_m < end_m {
            if !(start_m <= cur_m && cur_m < end_m) {
                return false;
            }
        } else if start_m > end_m {
            // Overnight wrap-around (e.g. "16:30-00:30")
            if !(cur_m >= start_m || cur_m < end_m) {
                return false;
            }
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Safe pure billing expression parser & evaluator (new-api `billingexpr` style)
// ---------------------------------------------------------------------------

const MAX_EXPR_DEPTH: usize = 64;

#[derive(Debug, Clone)]
struct EvalContext {
    input: f64,
    uncached: f64,
    out: f64,
    cache_r: f64,
    cache_w: f64,
    reasoning: f64,
    total: f64,
    ts_unix: i64,
}

impl EvalContext {
    fn from_usage(u: &TokenUsage, ts_unix: i64) -> Self {
        let cr = u.cached();
        let cw = u.cache_write();
        let uncached = u.input_tokens.saturating_sub(cr).saturating_sub(cw);
        Self {
            input: u.input_tokens as f64,
            uncached: uncached as f64,
            out: u.output_tokens as f64,
            cache_r: cr as f64,
            cache_w: cw as f64,
            reasoning: u.reasoning() as f64,
            total: u.input_tokens.saturating_add(u.output_tokens) as f64,
            ts_unix,
        }
    }

    fn probe(ts_unix: i64) -> Self {
        Self {
            input: 1000.0,
            uncached: 1000.0,
            out: 1000.0,
            cache_r: 0.0,
            cache_w: 0.0,
            reasoning: 0.0,
            total: 2000.0,
            ts_unix,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Num(f64),
    Bool(bool),
    Str(String),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Question,
    Colon,
    Comma,
    LParen,
    RParen,
    AndAnd,
    OrOr,
    Bang,
    EqEq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
}

fn tokenize(src: &str) -> Result<Vec<Token>, String> {
    let mut out = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            let quote = b;
            i += 1;
            let mut s = String::new();
            while i < bytes.len() && bytes[i] != quote {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 1;
                }
                s.push(bytes[i] as char);
                i += 1;
            }
            if i >= bytes.len() {
                return Err("unterminated string literal".into());
            }
            i += 1;
            out.push(Token::Str(s));
            continue;
        }
        if b.is_ascii_digit() || (b == b'.' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit())
        {
            let start = i;
            let mut num = String::new();
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                if bytes[i] != b'_' {
                    num.push(bytes[i] as char);
                }
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'.' {
                num.push('.');
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                    if bytes[i] != b'_' {
                        num.push(bytes[i] as char);
                    }
                    i += 1;
                }
            }
            if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
                num.push('e');
                i += 1;
                if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                    num.push(bytes[i] as char);
                    i += 1;
                }
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    num.push(bytes[i] as char);
                    i += 1;
                }
            }
            let val: f64 = num
                .parse()
                .map_err(|_| format!("invalid number literal `{}`", &src[start..i]))?;
            out.push(Token::Num(val));
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &src[start..i];
            match ident {
                "true" => out.push(Token::Bool(true)),
                "false" => out.push(Token::Bool(false)),
                _ => out.push(Token::Ident(ident.to_owned())),
            }
            continue;
        }
        let next = bytes.get(i + 1).copied();
        match (b, next) {
            (b'&', Some(b'&')) => {
                out.push(Token::AndAnd);
                i += 2;
            }
            (b'|', Some(b'|')) => {
                out.push(Token::OrOr);
                i += 2;
            }
            (b'=', Some(b'=')) => {
                out.push(Token::EqEq);
                i += 2;
            }
            (b'!', Some(b'=')) => {
                out.push(Token::NotEq);
                i += 2;
            }
            (b'<', Some(b'=')) => {
                out.push(Token::LtEq);
                i += 2;
            }
            (b'>', Some(b'=')) => {
                out.push(Token::GtEq);
                i += 2;
            }
            (b'+', _) => {
                out.push(Token::Plus);
                i += 1;
            }
            (b'-', _) => {
                out.push(Token::Minus);
                i += 1;
            }
            (b'*', _) => {
                out.push(Token::Star);
                i += 1;
            }
            (b'/', _) => {
                out.push(Token::Slash);
                i += 1;
            }
            (b'%', _) => {
                out.push(Token::Percent);
                i += 1;
            }
            (b'?', _) => {
                out.push(Token::Question);
                i += 1;
            }
            (b':', _) => {
                out.push(Token::Colon);
                i += 1;
            }
            (b',', _) => {
                out.push(Token::Comma);
                i += 1;
            }
            (b'(', _) => {
                out.push(Token::LParen);
                i += 1;
            }
            (b')', _) => {
                out.push(Token::RParen);
                i += 1;
            }
            (b'!', _) => {
                out.push(Token::Bang);
                i += 1;
            }
            (b'<', _) => {
                out.push(Token::Lt);
                i += 1;
            }
            (b'>', _) => {
                out.push(Token::Gt);
                i += 1;
            }
            _ => return Err(format!("unexpected character `{}`", b as char)),
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
enum ExprArg {
    Expr(BillingExpr),
    Str(String),
}

#[derive(Debug, Clone, Copy)]
enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}

#[derive(Debug, Clone, Copy)]
enum UnOp {
    Neg,
    Not,
}

#[derive(Debug, Clone)]
enum BillingExpr {
    Num(f64),
    Var(String),
    Unary(UnOp, Box<BillingExpr>),
    Binary(BinOp, Box<BillingExpr>, Box<BillingExpr>),
    Ternary(Box<BillingExpr>, Box<BillingExpr>, Box<BillingExpr>),
    Call(String, Vec<ExprArg>),
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Token> {
        let tok = self.tokens.get(self.pos).cloned();
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    fn parse_ternary(&mut self) -> Result<BillingExpr, String> {
        self.depth += 1;
        if self.depth > MAX_EXPR_DEPTH {
            return Err("expression nesting limit exceeded".into());
        }
        let cond = self.parse_or()?;
        let res = if matches!(self.peek(), Some(Token::Question)) {
            self.next();
            let then_e = self.parse_ternary()?;
            if !matches!(self.next(), Some(Token::Colon)) {
                return Err("expected `:` in ternary expression".into());
            }
            let else_e = self.parse_ternary()?;
            BillingExpr::Ternary(Box::new(cond), Box::new(then_e), Box::new(else_e))
        } else {
            cond
        };
        self.depth -= 1;
        Ok(res)
    }

    fn parse_or(&mut self) -> Result<BillingExpr, String> {
        let mut lhs = self.parse_and()?;
        while matches!(self.peek(), Some(Token::OrOr)) {
            self.next();
            let rhs = self.parse_and()?;
            lhs = BillingExpr::Binary(BinOp::Or, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<BillingExpr, String> {
        let mut lhs = self.parse_eq()?;
        while matches!(self.peek(), Some(Token::AndAnd)) {
            self.next();
            let rhs = self.parse_eq()?;
            lhs = BillingExpr::Binary(BinOp::And, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_eq(&mut self) -> Result<BillingExpr, String> {
        let mut lhs = self.parse_cmp()?;
        while let Some(op) = match self.peek() {
            Some(Token::EqEq) => Some(BinOp::Eq),
            Some(Token::NotEq) => Some(BinOp::Ne),
            _ => None,
        } {
            self.next();
            let rhs = self.parse_cmp()?;
            lhs = BillingExpr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_cmp(&mut self) -> Result<BillingExpr, String> {
        let mut lhs = self.parse_add()?;
        while let Some(op) = match self.peek() {
            Some(Token::Lt) => Some(BinOp::Lt),
            Some(Token::LtEq) => Some(BinOp::Le),
            Some(Token::Gt) => Some(BinOp::Gt),
            Some(Token::GtEq) => Some(BinOp::Ge),
            _ => None,
        } {
            self.next();
            let rhs = self.parse_add()?;
            lhs = BillingExpr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_add(&mut self) -> Result<BillingExpr, String> {
        let mut lhs = self.parse_mul()?;
        while let Some(op) = match self.peek() {
            Some(Token::Plus) => Some(BinOp::Add),
            Some(Token::Minus) => Some(BinOp::Sub),
            _ => None,
        } {
            self.next();
            let rhs = self.parse_mul()?;
            lhs = BillingExpr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_mul(&mut self) -> Result<BillingExpr, String> {
        let mut lhs = self.parse_unary()?;
        while let Some(op) = match self.peek() {
            Some(Token::Star) => Some(BinOp::Mul),
            Some(Token::Slash) => Some(BinOp::Div),
            Some(Token::Percent) => Some(BinOp::Rem),
            _ => None,
        } {
            self.next();
            let rhs = self.parse_unary()?;
            lhs = BillingExpr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<BillingExpr, String> {
        match self.peek() {
            Some(Token::Minus) => {
                self.next();
                Ok(BillingExpr::Unary(UnOp::Neg, Box::new(self.parse_unary()?)))
            }
            Some(Token::Plus) => {
                self.next();
                self.parse_unary()
            }
            Some(Token::Bang) => {
                self.next();
                Ok(BillingExpr::Unary(UnOp::Not, Box::new(self.parse_unary()?)))
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Result<BillingExpr, String> {
        match self.next() {
            Some(Token::Num(n)) => Ok(BillingExpr::Num(n)),
            Some(Token::Bool(b)) => Ok(BillingExpr::Num(if b { 1.0 } else { 0.0 })),
            Some(Token::LParen) => {
                let inner = self.parse_ternary()?;
                if !matches!(self.next(), Some(Token::RParen)) {
                    return Err("expected closing `)`".into());
                }
                Ok(inner)
            }
            Some(Token::Ident(name)) => {
                if matches!(self.peek(), Some(Token::LParen)) {
                    self.next();
                    let mut args = Vec::new();
                    if !matches!(self.peek(), Some(Token::RParen)) {
                        loop {
                            if let Some(Token::Str(s)) = self.peek().cloned() {
                                self.next();
                                args.push(ExprArg::Str(s));
                            } else {
                                args.push(ExprArg::Expr(self.parse_ternary()?));
                            }
                            if matches!(self.peek(), Some(Token::Comma)) {
                                self.next();
                                continue;
                            }
                            break;
                        }
                    }
                    if !matches!(self.next(), Some(Token::RParen)) {
                        return Err(format!("expected `)` closing call `{name}(...)`"));
                    }
                    validate_call(&name, &args)?;
                    Ok(BillingExpr::Call(name, args))
                } else {
                    validate_var(&name)?;
                    Ok(BillingExpr::Var(name))
                }
            }
            Some(tok) => Err(format!("unexpected token `{tok:?}`")),
            None => Err("unexpected end of expression".into()),
        }
    }
}

fn validate_var(name: &str) -> Result<(), String> {
    match name {
        "in" | "input" | "prompt" | "p" | "uncached" | "u" | "miss" | "out" | "output"
        | "completion" | "c" | "cache_r" | "cache_read" | "cr" | "cached" | "cache_w"
        | "cache_write" | "cw" | "reasoning" | "reason" | "r" | "total" | "tokens" => Ok(()),
        other => Err(format!(
            "unknown variable `{other}` (supported: in/p, uncached/u, out/c, cache_r/cr, cache_w/cw, reasoning/r, total)"
        )),
    }
}

fn validate_call(name: &str, args: &[ExprArg]) -> Result<(), String> {
    match name {
        "hour" | "minute" | "time_min" | "weekday" | "month" | "day" => {
            if args.len() > 1 {
                return Err(format!("`{name}` accepts 0 or 1 timezone argument"));
            }
            if let Some(arg) = args.first() {
                match arg {
                    ExprArg::Str(tz) => {
                        resolve_tz_offset_secs(tz, 0)?;
                    }
                    ExprArg::Expr(_) => {
                        return Err(format!(
                            "`{name}` timezone argument must be a quoted string (e.g. \"UTC\", \"Asia/Shanghai\")"
                        ));
                    }
                }
            }
            Ok(())
        }
        "min" | "max" => {
            if args.len() < 2 || args.iter().any(|a| matches!(a, ExprArg::Str(_))) {
                return Err(format!("`{name}` requires >= 2 numeric arguments"));
            }
            Ok(())
        }
        "abs" | "floor" | "ceil" => {
            if args.len() != 1 || matches!(args[0], ExprArg::Str(_)) {
                return Err(format!("`{name}` requires exactly 1 numeric argument"));
            }
            Ok(())
        }
        "clamp" | "if" => {
            if args.len() != 3 || args.iter().any(|a| matches!(a, ExprArg::Str(_))) {
                return Err(format!("`{name}` requires exactly 3 numeric arguments"));
            }
            Ok(())
        }
        "tier" => {
            // `tier(x, th1, v1, [th2, v2, ...], default_v)` -> even arg count >= 4
            if args.len() < 4
                || args.len() % 2 != 0
                || args.iter().any(|a| matches!(a, ExprArg::Str(_)))
            {
                return Err(
                    "`tier(x, th1, v1, ..., default)` requires an even count of >= 4 numeric args"
                        .into(),
                );
            }
            Ok(())
        }
        other => Err(format!("unknown function `{other}`")),
    }
}

fn parse_billing_expr(src: &str) -> Result<BillingExpr, String> {
    let tokens = tokenize(src)?;
    if tokens.is_empty() {
        return Err("empty billing expression".into());
    }
    let mut parser = Parser {
        tokens,
        pos: 0,
        depth: 0,
    };
    let expr = parser.parse_ternary()?;
    if parser.pos < parser.tokens.len() {
        return Err(format!(
            "unexpected trailing token `{:?}`",
            parser.tokens[parser.pos]
        ));
    }
    Ok(expr)
}

impl BillingExpr {
    fn eval(&self, ctx: &EvalContext) -> Result<f64, String> {
        match self {
            Self::Num(n) => Ok(*n),
            Self::Var(name) => match name.as_str() {
                "in" | "input" | "prompt" | "p" => Ok(ctx.input),
                "uncached" | "u" | "miss" => Ok(ctx.uncached),
                "out" | "output" | "completion" | "c" => Ok(ctx.out),
                "cache_r" | "cache_read" | "cr" | "cached" => Ok(ctx.cache_r),
                "cache_w" | "cache_write" | "cw" => Ok(ctx.cache_w),
                "reasoning" | "reason" | "r" => Ok(ctx.reasoning),
                "total" | "tokens" => Ok(ctx.total),
                other => Err(format!("unknown variable `{other}`")),
            },
            Self::Unary(op, inner) => {
                let v = inner.eval(ctx)?;
                Ok(match op {
                    UnOp::Neg => -v,
                    UnOp::Not => {
                        if v == 0.0 {
                            1.0
                        } else {
                            0.0
                        }
                    }
                })
            }
            Self::Binary(BinOp::And, lhs, rhs) => {
                if lhs.eval(ctx)? == 0.0 {
                    Ok(0.0)
                } else {
                    Ok(if rhs.eval(ctx)? != 0.0 { 1.0 } else { 0.0 })
                }
            }
            Self::Binary(BinOp::Or, lhs, rhs) => {
                if lhs.eval(ctx)? != 0.0 {
                    Ok(1.0)
                } else {
                    Ok(if rhs.eval(ctx)? != 0.0 { 1.0 } else { 0.0 })
                }
            }
            Self::Binary(op, lhs, rhs) => {
                let a = lhs.eval(ctx)?;
                let b = rhs.eval(ctx)?;
                Ok(match op {
                    BinOp::Add => a + b,
                    BinOp::Sub => a - b,
                    BinOp::Mul => a * b,
                    BinOp::Div => {
                        if b == 0.0 {
                            0.0
                        } else {
                            a / b
                        }
                    }
                    BinOp::Rem => {
                        if b == 0.0 {
                            0.0
                        } else {
                            a % b
                        }
                    }
                    BinOp::Eq => f64::from(u8::from((a - b).abs() < 1e-12)),
                    BinOp::Ne => f64::from(u8::from((a - b).abs() >= 1e-12)),
                    BinOp::Lt => f64::from(u8::from(a < b)),
                    BinOp::Le => f64::from(u8::from(a <= b)),
                    BinOp::Gt => f64::from(u8::from(a > b)),
                    BinOp::Ge => f64::from(u8::from(a >= b)),
                    BinOp::And | BinOp::Or => unreachable!(),
                })
            }
            Self::Ternary(cond, then_e, else_e) => {
                if cond.eval(ctx)? != 0.0 {
                    then_e.eval(ctx)
                } else {
                    else_e.eval(ctx)
                }
            }
            Self::Call(name, args) => eval_call(name, args, ctx),
        }
    }
}

fn eval_num_arg(arg: &ExprArg, ctx: &EvalContext) -> Result<f64, String> {
    match arg {
        ExprArg::Expr(e) => e.eval(ctx),
        ExprArg::Str(s) => Err(format!("expected numeric argument, got string `{s}`")),
    }
}

fn eval_call(name: &str, args: &[ExprArg], ctx: &EvalContext) -> Result<f64, String> {
    match name {
        "hour" | "minute" | "time_min" | "weekday" | "month" | "day" => {
            let tz = match args.first() {
                Some(ExprArg::Str(s)) => s.as_str(),
                _ => "UTC",
            };
            let dt = datetime_in_tz(ctx.ts_unix, tz)?;
            Ok(match name {
                "hour" => f64::from(dt.hour),
                "minute" => f64::from(dt.minute),
                "time_min" => f64::from(dt.hour * 60 + dt.minute),
                "weekday" => f64::from(dt.iso_weekday),
                "month" => f64::from(dt.month),
                "day" => f64::from(dt.day),
                _ => unreachable!(),
            })
        }
        "min" => {
            let mut acc = eval_num_arg(&args[0], ctx)?;
            for a in &args[1..] {
                acc = acc.min(eval_num_arg(a, ctx)?);
            }
            Ok(acc)
        }
        "max" => {
            let mut acc = eval_num_arg(&args[0], ctx)?;
            for a in &args[1..] {
                acc = acc.max(eval_num_arg(a, ctx)?);
            }
            Ok(acc)
        }
        "abs" => Ok(eval_num_arg(&args[0], ctx)?.abs()),
        "floor" => Ok(eval_num_arg(&args[0], ctx)?.floor()),
        "ceil" => Ok(eval_num_arg(&args[0], ctx)?.ceil()),
        "clamp" => {
            let x = eval_num_arg(&args[0], ctx)?;
            let lo = eval_num_arg(&args[1], ctx)?;
            let hi = eval_num_arg(&args[2], ctx)?;
            Ok(x.clamp(lo, hi))
        }
        "if" => {
            if eval_num_arg(&args[0], ctx)? != 0.0 {
                eval_num_arg(&args[1], ctx)
            } else {
                eval_num_arg(&args[2], ctx)
            }
        }
        "tier" => {
            let x = eval_num_arg(&args[0], ctx)?;
            let mut idx = 1usize;
            while idx + 2 < args.len() {
                let threshold = eval_num_arg(&args[idx], ctx)?;
                if x <= threshold {
                    return eval_num_arg(&args[idx + 1], ctx);
                }
                idx += 2;
            }
            eval_num_arg(&args[args.len() - 1], ctx)
        }
        other => Err(format!("unknown function `{other}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_usage(input: u64, cache_r: u64, cache_w: u64, out: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: input,
            output_tokens: out,
            cached_tokens: (cache_r > 0).then_some(cache_r),
            cache_write_tokens: (cache_w > 0).then_some(cache_w),
            reasoning_tokens: None,
            cost: None,
        }
    }

    #[test]
    fn parses_rfc3339_and_timezones_accurately() {
        // 2026-11-30 is Monday (ISO weekday 1). 02:30 UTC == 10:30 Asia/Shanghai.
        let ts = parse_rfc3339_unix("2026-11-30T02:30:00.123456Z").unwrap();
        let utc = datetime_in_tz(ts, "UTC").unwrap();
        assert_eq!(
            (utc.month, utc.day, utc.hour, utc.minute, utc.iso_weekday),
            (11, 30, 2, 30, 1)
        );
        let bj = datetime_in_tz(ts, "Asia/Shanghai").unwrap();
        assert_eq!(
            (bj.month, bj.day, bj.hour, bj.minute, bj.iso_weekday),
            (11, 30, 10, 30, 1)
        );

        // Offset-encoded RFC-3339 matches the exact same instant.
        let ts_off = parse_rfc3339_unix("2026-11-30T10:30:00+08:00").unwrap();
        assert_eq!(ts_off, ts);
    }

    #[test]
    fn evaluates_deepseek_peak_offpeak_schedules_and_expressions() {
        // 1. Declarative overnight schedule: off-peak 16:30-00:30 UTC at 0.5x in CNY
        let price = ModelPrice {
            currency: Some("CNY".into()),
            input: Some(2.0),
            output: Some(8.0),
            cache_read: Some(0.2),
            schedules: vec![PriceSchedule {
                label: Some("off-peak".into()),
                tz: "UTC".into(),
                hours: Some("16:30-00:30".into()),
                multiplier: Some(0.5),
                ..Default::default()
            }],
            ..Default::default()
        };
        price.validate().unwrap();

        let u = mk_usage(1_000_000, 500_000, 0, 500_000);
        // Peak (12:00 UTC): 0.5M * 2.0 + 0.5M * 0.2 + 0.5M * 8.0 = 1.0 + 0.1 + 4.0 = 5.1 CNY
        let peak_ts = parse_rfc3339_unix("2026-11-30T12:00:00Z").unwrap();
        let peak = price.evaluate_turn(&u, peak_ts, None, false).unwrap();
        assert_eq!(peak.currency, "CNY");
        assert!((peak.total - 5.1).abs() < 1e-9);
        assert_eq!(peak.active_rule, None);

        // Off-peak after midnight (00:15 UTC): 50% discount = 2.55 CNY
        let off_ts = parse_rfc3339_unix("2026-11-30T00:15:00Z").unwrap();
        let off = price.evaluate_turn(&u, off_ts, None, false).unwrap();
        assert!((off.total - 2.55).abs() < 1e-9);
        assert_eq!(off.active_rule.as_deref(), Some("off-peak"));

        // 2. Full new-api-style billing expression with weekday + hour + tier
        let expr_price = ModelPrice {
            currency: Some("USD".into()),
            expr: Some(
                r#"(weekday("UTC") <= 5 && ((hour("UTC") >= 1 && hour("UTC") < 4) || (hour("UTC") >= 6 && hour("UTC") < 10)) ? 1.0 : 0.5) * (uncached * 1.32 + cache_r * 0.044 + out * 3.96) / 1e6"#.into(),
            ),
            ..Default::default()
        };
        expr_price.validate().unwrap();
        // Mon 02:30 UTC (peak): 0.5*1.32 + 0.5*0.044 + 0.5*3.96 = 0.66 + 0.022 + 1.98 = 2.662
        let mon_peak = parse_rfc3339_unix("2026-11-30T02:30:00Z").unwrap();
        let ep = expr_price.evaluate_turn(&u, mon_peak, None, false).unwrap();
        assert!((ep.total - 2.662).abs() < 1e-9);

        // Sun 02:30 UTC (weekend => off-peak 0.5x): 1.331
        let sun_off = parse_rfc3339_unix("2026-11-29T02:30:00Z").unwrap();
        let eo = expr_price.evaluate_turn(&u, sun_off, None, false).unwrap();
        assert!((eo.total - 1.331).abs() < 1e-9);
    }

    #[test]
    fn evaluates_tiered_context_pricing_and_tier_function() {
        // Declarative tiers (e.g. Qwen <=32k vs <=128k vs >128k)
        let tiered = ModelPrice {
            currency: Some("CNY".into()),
            tiers: vec![
                PriceTier {
                    max_input: Some(32_000),
                    input: Some(2.4),
                    output: Some(9.6),
                    ..Default::default()
                },
                PriceTier {
                    max_input: Some(128_000),
                    input: Some(4.0),
                    output: Some(16.0),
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
        tiered.validate().unwrap();
        let ts = parse_rfc3339_unix("2026-11-30T02:00:00Z").unwrap();

        let small = tiered
            .evaluate_turn(&mk_usage(30_000, 0, 0, 10_000), ts, None, false)
            .unwrap();
        // 0.03 * 2.4 + 0.01 * 9.6 = 0.072 + 0.096 = 0.168 CNY
        assert!((small.total - 0.168).abs() < 1e-9);

        let large = tiered
            .evaluate_turn(&mk_usage(200_000, 0, 0, 10_000), ts, None, false)
            .unwrap();
        // 0.2 * 8.0 + 0.01 * 32.0 = 1.6 + 0.32 = 1.92 CNY
        assert!((large.total - 1.92).abs() < 1e-9);

        // Functional `tier(p, 32000, 2.4, 128000, 4.0, 8.0)`
        let fn_expr = ModelPrice {
            currency: Some("CNY".into()),
            expr: Some("(p * tier(p, 32000, 2.4, 128000, 4.0, 8.0) + c * tier(p, 32000, 9.6, 128000, 16.0, 32.0)) / 1e6".into()),
            ..Default::default()
        };
        fn_expr.validate().unwrap();
        let fn_small = fn_expr
            .evaluate_turn(&mk_usage(30_000, 0, 0, 10_000), ts, None, false)
            .unwrap();
        assert!((fn_small.total - 0.168).abs() < 1e-9);
        let fn_large = fn_expr
            .evaluate_turn(&mk_usage(200_000, 0, 0, 10_000), ts, None, false)
            .unwrap();
        assert!((fn_large.total - 1.92).abs() < 1e-9);
    }

    #[test]
    fn converts_and_formats_currencies_cleanly() {
        let mut models_fx = BTreeMap::new();
        models_fx.insert("CNY".into(), 7.20);
        let config_fx = BTreeMap::new();

        let (cny, fb) = convert_currency(1.0, "USD", "CNY", &models_fx, &config_fx).unwrap();
        assert!(!fb);
        assert!((cny - 7.20).abs() < 1e-9);
        assert_eq!(format_money(cny, "CNY"), "¥7.20");
        assert_eq!(format_money(0.042, "CNY"), "¥0.042");
        assert_eq!(format_money(0.0012, "USD"), "$0.0012");
        assert_eq!(format_rate(2.0, "CNY"), "¥2");
        assert_eq!(format_rate(0.27, "USD"), "$0.27");

        // Fallback FX marks `used_fallback = true`.
        let (eur, fb_eur) = convert_currency(1.0, "USD", "EUR", &models_fx, &config_fx).unwrap();
        assert!(fb_eur);
        assert!((eur - 0.92).abs() < 1e-9);
    }

    #[test]
    fn rejects_invalid_expressions_and_timezones() {
        assert!(parse_billing_expr("unknown_var * 2").is_err());
        assert!(parse_billing_expr("hour(\"Mars/Olympus\")").is_err());
        assert!(parse_billing_expr("1 + * 2").is_err());
        assert!(parse_billing_expr("tier(p, 1000, 2.0)").is_err());
    }
}
