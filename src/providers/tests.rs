use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::json;

use crate::core::{ProviderOrigin, UsageStatus};

use super::headers::{parse_duration, rate_limits, retry_after};
use super::*;

#[test]
fn extracts_multiple_header_buckets_and_reset_formats() {
    let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let mut headers = HeaderMap::new();
    for (name, value) in [
        ("x-ratelimit-limit-requests", "100"),
        ("x-ratelimit-remaining-requests", "10"),
        ("x-ratelimit-reset-requests", "1m30.5s"),
        ("x-ratelimit-limit-project-tokens", "20000"),
        ("x-ratelimit-reset-project-tokens", "1800000060"),
        ("anthropic-ratelimit-input-tokens-limit", "30000"),
        ("anthropic-ratelimit-input-tokens-remaining", "bad"),
        ("anthropic-ratelimit-input-tokens-reset", "2027-01-15T08:01:00Z"),
        ("x-ratelimit-used", "90"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    let limits = rate_limits(&headers, now);
    assert_eq!(limits.len(), 3);
    assert_eq!(limits[0].name, "input-tokens");
    assert_eq!(limits[0].limit, Some(30_000.0));
    assert_eq!(limits[0].remaining, None);
    assert_eq!(limits[0].reset_at, Some(now + TimeDelta::minutes(1)));
    assert_eq!(limits[1].name, "project-tokens");
    assert_eq!(limits[1].reset_at, Some(now + TimeDelta::minutes(1)));
    assert_eq!(limits[2].remaining, Some(10.0));
    assert_eq!(limits[2].reset_at, Some(now + TimeDelta::milliseconds(90_500)));
}

#[test]
fn handles_retry_after_dates_and_durations() {
    let now = DateTime::parse_from_rfc3339("2015-10-21T07:27:30Z")
        .unwrap()
        .with_timezone(&Utc);
    let mut headers = HeaderMap::new();
    headers.insert("retry-after", HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"));
    assert_eq!(retry_after(&headers, now), Some(Duration::from_secs(30)));
    headers.insert("retry-after", HeaderValue::from_static("12"));
    assert_eq!(retry_after(&headers, now), Some(Duration::from_secs(12)));
    assert_eq!(parse_duration("250ms"), Some(Duration::from_millis(250)));
    for value in ["", "-5", "1mxyz", "Inf", "1m30", "1..2s"] {
        assert_eq!(parse_duration(value), None);
    }
}

struct TestHome(PathBuf);

impl TestHome {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "llm-usage-board-test-{}-{id}-{}", std::process::id(), Utc::now().timestamp_micros()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn local_adapters_detect_their_directories() {
    let home = TestHome::new();
    let codex = LocalCodexProvider::from_home(&home.0);
    let antigravity = LocalAntigravityProvider::from_home(&home.0);
    assert_eq!(codex.fetch_usage().await.status, UsageStatus::Unconfigured);
    assert_eq!(antigravity.fetch_usage().await.status, UsageStatus::Unconfigured);

    std::fs::write(home.0.join(".codex"), "a file is not an installation").unwrap();
    assert_eq!(codex.fetch_usage().await.status, UsageStatus::Unconfigured);
    std::fs::create_dir_all(home.0.join(".cache").join("codex-runtimes")).unwrap();
    std::fs::create_dir_all(home.0.join(".gemini").join("antigravity")).unwrap();
    assert_eq!(codex.fetch_usage().await.status, UsageStatus::Online);
    assert_eq!(antigravity.fetch_usage().await.status, UsageStatus::Online);
    assert_eq!(antigravity.origin(), ProviderOrigin::LocalCli);
}

#[tokio::test]
async fn codex_uses_latest_token_count_and_excludes_expired_windows() {
    let home = TestHome::new();
    let provider = LocalCodexProvider::from_home(&home.0);
    let day = home.0.join(".codex").join("sessions").join("2025").join("01").join("02");
    std::fs::create_dir_all(&day).unwrap();
    let now = Utc::now();
    let before = now - TimeDelta::minutes(1);
    let after = now + TimeDelta::minutes(10);
    let event = |time: DateTime<Utc>, used| json!({
        "timestamp": time.to_rfc3339(),
        "type": "event_msg",
        "payload": {
            "type": "token_count",
            "rate_limits": {
                "primary": {"used_percent": used, "window_minutes": 300, "resets_at": after.timestamp()},
                "secondary": {"used_percent": 100.0, "resets_at": before.to_rfc3339()}
            }
        }
    });
    std::fs::write(
        day.join("rollout-2025-01-02T00-00-00.jsonl"),
        format!("{}\n{}\n{{partial", event(before, 100.0), event(now, 92.5)),
    ).unwrap();

    let snapshot = provider.fetch_usage().await;
    assert_eq!(snapshot.status, UsageStatus::NearLimit);
    assert_eq!(snapshot.observed_at, now);
    assert_eq!(snapshot.limits.len(), 2);
    assert_eq!(snapshot.limits[0].name, "5h Limit");
    assert_eq!(snapshot.limits[0].limit, Some(100.0));
    assert_eq!(snapshot.limits[0].remaining, Some(7.5));
    assert_eq!(snapshot.limits[0].window, Some(Duration::from_secs(18_000)));
    assert_eq!(snapshot.limits[1].name, "Weekly Limit");
    assert_eq!(snapshot.limits[1].remaining, Some(100.0));
    assert!(snapshot.limits[1].reset_at.is_none());
}
