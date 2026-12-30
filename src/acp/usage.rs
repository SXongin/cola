//! ACP `usage_update` mapping onto the neutral [`TokenUsage`] snapshot
//! (ADR-0147 decision 6): `used` is the context tokens consumed, `size` is the
//! context window the agent reported, and `cost` is optional. A malformed
//! payload is ignored; a malformed or missing cost never discards valid usage.

use serde_json::Value;

use crate::backend::{TokenCost, TokenUsage};

/// Decode one ACP `usage_update` into a neutral usage snapshot. `used` and
/// `size` are required non-negative integers; a missing/null or malformed
/// `cost` is omitted rather than failing the update.
pub(crate) fn decode_usage_update(update: &Value) -> Option<TokenUsage> {
    let used = non_negative_tokens(update.get("used")?)?;
    let size = non_negative_tokens(update.get("size")?)?;
    let cost = decode_cost(update.get("cost"));
    Some(TokenUsage {
        input: 0,
        output: 0,
        total: used,
        cache_read: 0,
        cache_write: 0,
        context_window: (size > 0).then_some(size),
        cost,
        reported: true,
    })
}

fn non_negative_tokens(value: &Value) -> Option<i64> {
    if let Some(count) = value.as_i64() {
        return (count >= 0).then_some(count);
    }
    if let Some(count) = value.as_u64() {
        return i64::try_from(count).ok();
    }
    let number = value.as_f64()?;
    // `i64::MAX as f64` rounds up to 2^63, so any rounded f64 at or above it
    // would saturate on cast; reject it rather than fabricating i64::MAX.
    if !number.is_finite() || number < 0.0 || number.fract() != 0.0 || number >= i64::MAX as f64 {
        return None;
    }
    Some(number as i64)
}

fn decode_cost(value: Option<&Value>) -> Option<TokenCost> {
    let value = value?;
    if value.is_null() {
        return None;
    }
    let object = value.as_object()?;
    let amount = object.get("amount").and_then(Value::as_f64)?;
    if !amount.is_finite() || amount < 0.0 {
        return None;
    }
    let currency = object.get("currency")?.as_str()?;
    let currency = currency.trim();
    if currency.is_empty() || currency.chars().any(char::is_control) {
        return None;
    }
    Some(TokenCost {
        amount,
        currency: currency.to_string(),
    })
}
