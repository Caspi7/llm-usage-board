use std::cmp::Ordering;
use std::fs;
use std::future::{Future, pending, ready};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use llm_usage_board::alerts::{
    AlertLevel, ThresholdEvaluator, burn_rate_per_hour, format_reset_countdown,
};
use llm_usage_board::core::{
    self, AsyncPoller, BackoffPolicy, ProviderId, RequestGuard, UsageSnapshot, UsageStatus,
};
use llm_usage_board::providers::{UsageFuture, UsageProvider};
use llm_usage_board::storage::{
    AppSettings, SparklinePoint, Storage, UsageSnapshot as StoredSnapshot, WindowPosition,
};
use llm_usage_board::updater::{GitHubUpdater, Release, UpdateError, compare_versions};
use rusqlite::Connection;
use serde_json::json;
use tokio::sync::{Notify, mpsc};
use tokio::time::timeout;

// These modules have fixed production HTTPS endpoints. Reuse the production
// implementations and their module-local fixtures so tests can run on loopback.
#[path = "../src/providers/headers.rs"]
mod headers;

mod cloud_fixtures {
    include!("../src/providers/cloud.rs");

    #[tokio::test]
    async fn unauthorized_response_is_reported_without_echoing_credentials() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer fixture-key"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_raw("Rejected fixture-key", "text/plain"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let mut provider =
            CloudProvider::new(ProviderId::OpenAI, Some("fixture-key".into())).unwrap();
        provider.endpoint = format!("{}/v1/models", server.uri());
        let snapshot = provider.fetch_usage().await;
        assert_eq!(snapshot.status, UsageStatus::Error);
        assert_eq!(
            snapshot.message.as_deref(),
            Some("Usage endpoint returned HTTP 401")
        );
        assert_eq!(snapshot.retry_after, None);
        assert_eq!(snapshot.models_returned, None);
        server.verify().await;
    }

    #[tokio::test]
    async fn throttling_preserves_retry_after_and_both_rate_limit_buckets() {
        use chrono::TimeDelta;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/openai/v1/models"))
            .and(header("authorization", "Bearer fixture-key"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("retry-after", "45")
                    .insert_header("x-ratelimit-limit-requests", "100")
                    .insert_header("x-ratelimit-remaining-requests", "0")
                    .insert_header("x-ratelimit-reset-requests", "1m30s")
                    .insert_header("x-ratelimit-limit-tokens", "20000")
                    .insert_header("x-ratelimit-remaining-tokens", "15000")
                    .insert_header("x-ratelimit-reset-tokens", "250ms"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let mut provider =
            CloudProvider::new(ProviderId::Groq, Some("fixture-key".into())).unwrap();
        provider.endpoint = format!("{}/openai/v1/models", server.uri());
        let snapshot = provider.fetch_usage().await;
        assert_eq!(snapshot.status, UsageStatus::RateLimited);
        assert_eq!(snapshot.retry_after, Some(Duration::from_secs(45)));
        assert_eq!(snapshot.models_returned, None);
        assert_eq!(snapshot.limits.len(), 2);

        for (bucket, limit, remaining, reset_delay) in [
            ("requests", 100.0, 0.0, TimeDelta::seconds(90)),
            ("tokens", 20_000.0, 15_000.0, TimeDelta::milliseconds(250)),
        ] {
            let metric = snapshot.limits.iter().find(|limit| limit.name == bucket).unwrap();
            assert_eq!(metric.unit, bucket);
            assert_eq!(metric.limit, Some(limit));
            assert_eq!(metric.remaining, Some(remaining));
            assert_eq!(metric.reset_at, Some(snapshot.observed_at + reset_delay));
        }
        server.verify().await;
    }
}

// Registers the existing release, streaming download, and checksum fixtures
// with this test target. They configure the updater's private HTTPS origin.
#[allow(dead_code)]
#[path = "../src/updater/mod.rs"]
mod updater_fixtures;

async fn completes<F: Future>(future: F) -> F::Output {
    timeout(Duration::from_secs(5), future)
        .await
        .expect("async operation did not complete")
}

#[tokio::test]
async fn request_guard_invalidates_pending_tickets_and_wakes_on_drop() {
    let guard = RequestGuard::new();
    let mut stale = guard.begin();
    let stale_id = stale.request_id();
    assert!(guard.is_current(stale_id));
    let ((), mut current) = completes(async {
        tokio::join!(stale.cancelled(), async { guard.begin() })
    })
    .await;

    let current_id = current.request_id();
    assert_ne!(stale_id, current_id);
    assert!(!guard.is_current(stale_id));
    assert!(guard.is_current(current_id));
    completes(async { tokio::join!(current.cancelled(), async { guard.cancel() }) }).await;
    assert!(!guard.is_current(current_id));

    let mut last = guard.begin();
    assert!(guard.is_current(last.request_id()));
    drop(guard);
    completes(last.cancelled()).await;
}

#[derive(Default)]
struct BlockingProvider {
    calls: AtomicU64,
    started: Notify,
    dropped: Notify,
}

impl UsageProvider for BlockingProvider {
    fn id(&self) -> ProviderId {
        ProviderId::OpenAI
    }

    fn fetch_usage(&self) -> UsageFuture<'_> {
        struct NotifyOnDrop<'a>(&'a Notify);

        impl Drop for NotifyOnDrop<'_> {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }

        Box::pin(async {
            if self.calls.fetch_add(1, AtomicOrdering::Relaxed) == 0 {
                let _notify_on_drop = NotifyOnDrop(&self.dropped);
                self.started.notify_one();
                pending::<()>().await;
            }
            UsageSnapshot::new(self.id(), UsageStatus::Online)
        })
    }
}

#[tokio::test]
async fn manual_poll_supersedes_a_running_poll_without_publishing_a_stale_update() {
    let provider = Arc::new(BlockingProvider::default());
    let poller = AsyncPoller::new(
        provider.clone(),
        Duration::from_secs(60),
        BackoffPolicy::default(),
    );
    let (updates, mut receiver) = mpsc::channel(1);
    completes(async {
        tokio::join!(poller.run(updates), async {
            provider.started.notified().await;
            let newest = poller.poll_once().await.expect("manual poll was superseded");
            assert_eq!(newest.status, UsageStatus::Online);
            assert!(poller.is_current(newest.request_id.unwrap()));
            provider.dropped.notified().await;
            assert!(receiver.recv().await.is_none());
        });
    })
    .await;
    assert_eq!(provider.calls.load(AtomicOrdering::Relaxed), 2);
}

#[tokio::test]
async fn cancelling_an_in_flight_poll_drops_it_and_allows_a_fresh_poll() {
    let provider = Arc::new(BlockingProvider::default());
    let poller = AsyncPoller::new(
        provider.clone(),
        Duration::from_secs(60),
        BackoffPolicy::default(),
    );
    let (cancelled, ()) = completes(async {
        tokio::join!(poller.poll_once(), async {
            provider.started.notified().await;
            poller.cancel();
            provider.dropped.notified().await;
        })
    })
    .await;
    assert!(cancelled.is_none());
    let newest = completes(poller.poll_once()).await.unwrap();
    assert!(poller.is_current(newest.request_id.unwrap()));
    assert_eq!(provider.calls.load(AtomicOrdering::Relaxed), 2);
}

#[tokio::test]
async fn cancellation_discards_a_completed_poll_waiting_for_channel_capacity() {
    let provider = Arc::new(BlockingProvider {
        calls: AtomicU64::new(1),
        ..BlockingProvider::default()
    });
    let poller = AsyncPoller::new(
        provider.clone(),
        Duration::from_secs(60),
        BackoffPolicy::default(),
    );
    let (updates, mut receiver) = mpsc::channel(1);
    let queued = UsageSnapshot::new(ProviderId::Anthropic, UsageStatus::Online);
    updates.try_send(queued.clone()).unwrap();

    let run = poller.run(updates);
    tokio::pin!(run);
    tokio::select! {
        biased;
        _ = &mut run => panic!("poll loop exited before cancellation"),
        _ = ready(()) => {}
    }
    assert_eq!(provider.calls.load(AtomicOrdering::Relaxed), 2);

    poller.cancel();
    assert_eq!(receiver.try_recv().unwrap(), queued);
    completes(run).await;
    assert!(receiver.try_recv().is_err_and(|error| error == mpsc::error::TryRecvError::Disconnected));
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let id = NEXT.fetch_add(1, AtomicOrdering::Relaxed);
            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests")
                .join(format!(".integration-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create test directory {}: {error}", path.display()),
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn timestamp() -> DateTime<Utc> {
    DateTime::from_timestamp_micros(1_750_000_000_123_456).unwrap()
}

fn point(recorded_at: DateTime<Utc>, used: f64) -> SparklinePoint {
    SparklinePoint {
        recorded_at,
        used,
        limit: 200.0,
        remaining: 200.0 - used,
    }
}

fn record(storage: &Storage, provider: &str, point: SparklinePoint) {
    storage
        .record_snapshot(&StoredSnapshot {
            provider: provider.into(),
            recorded_at: point.recorded_at,
            used: point.used,
            limit: point.limit,
            remaining: point.remaining,
        })
        .unwrap();
}

#[test]
fn sqlite_reopen_preserves_settings_and_sparkline_windows() {
    let scratch = Scratch::new();
    let database = scratch.0.join("usage.sqlite");
    let now = timestamp();
    let day = now - TimeDelta::hours(24);
    let week = now - TimeDelta::days(7);
    let microsecond = TimeDelta::microseconds(1);
    let settings = AppSettings {
        theme: "dark".into(),
        auto_update: false,
        compact_mode: true,
        window_pos: Some(WindowPosition { x: -420, y: 120 }),
    };
    {
        let storage = Storage::open(&database).unwrap();
        assert_eq!(storage.load_settings().unwrap(), AppSettings::default());
        storage.save_settings(&settings).unwrap();
        for (provider, sample) in [
            ("OpenAI", point(now, 190.0)),
            ("OpenAI", point(day, 160.0)),
            ("OpenAI", point(week, 40.0)),
            ("OpenAI", point(day - microsecond, 120.0)),
            ("OpenAI", point(week - microsecond, 20.0)),
            ("OpenAI", point(now + microsecond, 200.0)),
            ("Anthropic", point(now, 50.0)),
            ("OpenAI", point(day, 161.0)),
        ] {
            record(&storage, provider, sample);
        }
    }

    let storage = Storage::open(&database).unwrap();
    assert_eq!(storage.load_settings().unwrap(), settings);
    let daily = [point(day, 160.0), point(day, 161.0), point(now, 190.0)];
    assert_eq!(storage.sparkline_24h("OpenAI", now).unwrap(), daily);
    assert_eq!(
        storage.sparkline_7d("OpenAI", now).unwrap(),
        [point(week, 40.0), point(day - microsecond, 120.0)]
            .into_iter()
            .chain(daily)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        storage.sparkline_7d("Anthropic", now).unwrap(),
        [point(now, 50.0)]
    );
    assert!(storage.sparkline_24h("missing", now).unwrap().is_empty());
}

#[test]
fn sqlite_maintenance_reclaims_only_budgeted_pages_and_preserves_cutoff_row() {
    let scratch = Scratch::new();
    let database = scratch.0.join("maintenance.sqlite");
    {
        let legacy = Connection::open(&database).unwrap();
        legacy
            .execute_batch("CREATE TABLE legacy (value INTEGER); INSERT INTO legacy VALUES (42);")
            .unwrap();
    }
    let storage = Storage::open(&database).unwrap();
    let observer = Connection::open(&database).unwrap();
    let pragma = |name| -> u32 {
        observer.pragma_query_value(None, name, |row| row.get(0)).unwrap()
    };
    assert_eq!(pragma("auto_vacuum"), 2);
    let now = timestamp();
    for id in 0..16 {
        let provider = format!("{id}-{}", "x".repeat(8192));
        record(&storage, &provider, point(now - TimeDelta::days(8), 0.0));
    }
    let retained = point(now, 160.0);
    record(&storage, "OpenAI", retained);
    assert_eq!(storage.prune_before(now).unwrap(), 16);
    assert_eq!(storage.sparkline_7d("OpenAI", now).unwrap(), [retained]);
    storage.optimize().unwrap();
    let analyzed_indexes: u32 = observer
        .query_row(
            "SELECT count(*) FROM sqlite_stat1 WHERE tbl = 'usage_snapshots' AND idx IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(analyzed_indexes > 0);

    // The planner statistics may consume free pages, so measure after optimize.
    let before = pragma("freelist_count");
    let page_count = pragma("page_count");
    assert!(before > 2);
    storage.incremental_vacuum(0).unwrap();
    assert_eq!(pragma("freelist_count"), before);
    storage.maintenance(2).unwrap();
    assert_eq!(pragma("freelist_count"), before - 2);
    assert_eq!(pragma("page_count"), page_count - 2);
    storage.incremental_vacuum(before).unwrap();
    assert_eq!(pragma("freelist_count"), 0);
    assert_eq!(storage.sparkline_7d("OpenAI", now).unwrap(), [retained]);
    let legacy: i64 = observer.query_row("SELECT value FROM legacy", [], |row| row.get(0)).unwrap();
    assert_eq!(legacy, 42);
    let integrity: String = observer
        .pragma_query_value(None, "integrity_check", |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
}

#[test]
fn burn_rate_uses_elapsed_time_and_rejects_unusable_samples() {
    let start = timestamp();
    let later = start + TimeDelta::minutes(15);
    assert_eq!(burn_rate_per_hour(10.0, start, 32.5, later), Some(90.0));
    assert_eq!(burn_rate_per_hour(32.5, start, 32.5, later), Some(0.0));
    for (previous, previous_at, current, current_at) in [
        (32.5, start, 1.0, later),
        (10.0, later, 20.0, start),
        (10.0, start, 20.0, start),
        (-1.0, start, 20.0, later),
        (10.0, start, f64::NAN, later),
        (10.0, start, f64::INFINITY, later),
    ] {
        assert_eq!(burn_rate_per_hour(previous, previous_at, current, current_at), None);
    }
}

#[test]
fn reset_countdown_formats_due_unknown_and_future_windows() {
    let now = timestamp();
    for (reset_at, expected) in [
        (None, "Reset unknown"),
        (Some(now - TimeDelta::seconds(1)), "Reset due"),
        (Some(now), "Reset due"),
        (Some(now + TimeDelta::milliseconds(500)), "1s"),
        (Some(now + TimeDelta::seconds(59)), "59s"),
        (Some(now + TimeDelta::minutes(1)), "1m"),
        (Some(now + TimeDelta::hours(1)), "1h"),
        (Some(now + TimeDelta::minutes(61)), "1h 1m"),
        (Some(now + TimeDelta::days(1)), "1d"),
        (Some(now + TimeDelta::hours(49)), "2d 1h"),
    ] {
        assert_eq!(format_reset_countdown(reset_at, now), expected);
    }
}

#[test]
fn alert_thresholds_dedupe_per_provider_and_rearm_after_quota_reset() {
    use AlertLevel::{Critical, NearLimit};

    let mut evaluator = ThresholdEvaluator::default();
    for (provider, used, limit, expected) in [
        ("OpenAI", 159.99, 200.0, None),
        ("OpenAI", 160.0, 200.0, Some(NearLimit)),
        ("OpenAI", 189.99, 200.0, None),
        ("Anthropic", 190.0, 200.0, Some(Critical)),
        ("OpenAI", 190.0, 200.0, Some(Critical)),
        ("OpenAI", 200.0, 200.0, None),
        ("OpenAI", f64::NAN, 200.0, None),
        ("OpenAI", 0.0, 0.0, None),
        ("OpenAI", 160.0, 200.0, None),
        ("OpenAI", 159.0, 200.0, None),
        ("OpenAI", 160.0, 200.0, Some(NearLimit)),
        ("OpenAI", 190.0, 200.0, Some(Critical)),
        ("Anthropic", 190.0, 200.0, None),
    ] {
        assert_eq!(
            evaluator.evaluate(provider, used, limit),
            expected,
            "{provider}: {used}/{limit}"
        );
    }
    evaluator.reset_provider("Anthropic");
    assert_eq!(evaluator.evaluate("Anthropic", 160.0, 200.0), Some(NearLimit));
    assert_eq!(evaluator.evaluate("OpenAI", 190.0, 200.0), None);
}

#[tokio::test]
async fn updater_validates_current_version_and_asset_origin_before_network_io() {
    let updater = GitHubUpdater::new("test-owner", "test-repo").unwrap();
    assert_eq!(
        updater.fallback_url(),
        "https://github.com/test-owner/test-repo/releases/latest"
    );
    assert!(matches!(
        updater.check_for_update("1.2").await,
        Err(UpdateError::InvalidVersion(tag)) if tag == "1.2"
    ));
    assert_eq!(
        compare_versions("v1.2.3", "1.2.3-rc.1").unwrap(),
        Ordering::Greater
    );
    assert_eq!(
        compare_versions("v1.2.3", "1.2.3+local").unwrap(),
        Ordering::Equal
    );

    let scratch = Scratch::new();
    for url in [
        "https://github.com.example.invalid/setup.exe",
        "http://github.com/setup.exe",
    ] {
        let release: Release = serde_json::from_value(json!({
            "tag_name": "v1.2.3",
            "assets": [{"name": "setup.exe", "browser_download_url": url}],
        }))
        .unwrap();
        assert!(matches!(
            updater
                .download_installer(&release, None, &scratch.0, |_| panic!("unexpected progress"))
                .await,
            Err(UpdateError::InvalidAssetUrl(rejected)) if rejected == url
        ));
    }
    assert!(scratch.0.read_dir().unwrap().next().is_none());
}
