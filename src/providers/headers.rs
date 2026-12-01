use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use reqwest::header::{HeaderMap, RETRY_AFTER};
use serde_json::Value;

use crate::core::RateLimitInfo;

pub(super) fn rate_limits(headers: &HeaderMap, now: DateTime<Utc>) -> Vec<RateLimitInfo> {
    let mut limits = BTreeMap::new();
    for (name, value) in headers {
        let Some((bucket, field)) = limit_field(name.as_str()) else {
            continue;
        };
        let Ok(value) = value.to_str() else { continue };
        let limit = limits.entry(bucket).or_insert_with(|| {
            let unit = if bucket.ends_with("tokens") {
                "tokens"
            } else if bucket.ends_with("requests") {
                "requests"
            } else {
                "count"
            };
            RateLimitInfo::new(bucket, unit)
        });
        match field {
            "limit" => limit.limit = count(value),
            "remaining" => limit.remaining = count(value),
            "reset" => limit.reset_at = reset_at(value, now),
            _ => {}
        }
    }
    limits
        .into_values()
        .filter(|limit| {
            limit.limit.is_some() || limit.remaining.is_some() || limit.reset_at.is_some()
        })
        .collect()
}

fn limit_field(name: &str) -> Option<(&str, &str)> {
    if let Some(name) = name.strip_prefix("anthropic-ratelimit-") {
        return name.rsplit_once('-').filter(|(_, field)| is_limit_field(field));
    }
    let name = name.strip_prefix("x-ratelimit-")?;
    let (field, bucket) = name.split_once('-').unwrap_or((name, "requests"));
    if is_limit_field(field) {
        return Some((bucket, field));
    }
    name.rsplit_once('-').filter(|(_, field)| is_limit_field(field))
}

fn is_limit_field(field: &str) -> bool {
    matches!(field, "limit" | "remaining" | "reset")
}

fn count(value: &str) -> Option<f64> {
    value.trim().parse::<u64>().ok().map(|count| count as f64)
}

pub(super) fn retry_after(headers: &HeaderMap, now: DateTime<Utc>) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let date = DateTime::parse_from_rfc2822(value).ok()?.with_timezone(&Utc);
    Some((date - now).to_std().unwrap_or_default())
}

fn reset_at(value: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let value = value.trim();
    if let Ok(date) = DateTime::parse_from_rfc3339(value) {
        return Some(date.with_timezone(&Utc));
    }
    if let Ok(date) = DateTime::parse_from_rfc2822(value) {
        return Some(date.with_timezone(&Utc));
    }
    if let Ok(number) = value.parse::<i64>()
        && number >= 1_000_000_000
    {
        return epoch_timestamp(number);
    }
    let delay = TimeDelta::from_std(parse_duration(value)?).ok()?;
    now.checked_add_signed(delay)
}

pub(super) fn epoch_timestamp(epoch: i64) -> Option<DateTime<Utc>> {
    if epoch >= 1_000_000_000_000 {
        DateTime::from_timestamp_millis(epoch)
    } else {
        DateTime::from_timestamp(epoch, 0)
    }
}

pub(super) fn json_timestamp(value: &Value) -> Option<DateTime<Utc>> {
    if let Some(epoch) = value.as_i64() {
        return epoch_timestamp(epoch);
    }
    let date = value.as_str()?;
    DateTime::parse_from_rfc3339(date)
        .ok()
        .map(|date| date.with_timezone(&Utc))
        .or_else(|| epoch_timestamp(date.parse().ok()?))
}

/// Accept seconds and compact reset durations such as 1m30.25s or 250ms.
pub(super) fn parse_duration(mut input: &str) -> Option<Duration> {
    input = input.trim();
    if input.is_empty() {
        return None;
    }
    if let Ok(seconds) = input.parse::<f64>() {
        return Duration::try_from_secs_f64(seconds).ok();
    }
    let mut duration = Duration::ZERO;
    while !input.is_empty() {
        let unit_start = input.find(|ch: char| !ch.is_ascii_digit() && ch != '.')?;
        let value: f64 = input[..unit_start].parse().ok()?;
        let units = &input[unit_start..];
        let unit_end = units.find(|ch: char| !ch.is_ascii_alphabetic()).unwrap_or(units.len());
        let factor = match &units[..unit_end] {
            "ns" => 1e-9,
            "us" => 1e-6,
            "ms" => 1e-3,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3_600.0,
            "d" => 86_400.0,
            _ => return None,
        };
        let component = Duration::try_from_secs_f64(value * factor).ok()?;
        duration = duration.checked_add(component)?;
        input = &units[unit_end..];
    }
    Some(duration)
}
