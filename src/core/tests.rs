use std::future;

use tokio::sync::Notify;

use crate::providers::UsageFuture;

use super::*;

#[test]
fn limits_classify_only_current_measurements() {
    let mut snapshot = UsageSnapshot::new(ProviderId::OpenAI, UsageStatus::Online);
    let mut expired = RateLimitInfo::new("requests", "requests");
    expired.limit = Some(100.0);
    expired.remaining = Some(0.0);
    expired.reset_at = Some(snapshot.observed_at);
    snapshot.limits.push(expired);
    snapshot.apply_limits();
    assert_eq!(snapshot.status, UsageStatus::Online);

    let mut current = RateLimitInfo::new("tokens", "tokens");
    current.limit = Some(100.0);
    current.remaining = Some(10.0);
    snapshot.limits.push(current);
    snapshot.apply_limits();
    assert_eq!(snapshot.status, UsageStatus::NearLimit);

    snapshot.status = UsageStatus::Online;
    snapshot.limits[1].remaining = Some(0.0);
    snapshot.apply_limits();
    assert_eq!(snapshot.status, UsageStatus::RateLimited);
}

#[test]
fn backoff_doubles_and_caps() {
    let policy = BackoffPolicy::new(Duration::from_secs(2), Duration::from_secs(10), Duration::ZERO);
    let delays = [0, 1, 2, 3, u32::MAX].map(|attempt| policy.delay(attempt, 17).as_secs());
    assert_eq!(delays, [2, 4, 8, 10, 10]);
    let wide = BackoffPolicy::new(Duration::from_nanos(1), Duration::MAX, Duration::ZERO);
    assert_eq!(wide.delay(32, 0), Duration::from_nanos(1 << 32));
    assert_eq!(wide.delay(u32::MAX, 0), Duration::MAX);
}

#[test]
fn jitter_is_repeatable_and_bounded() {
    let base = Duration::from_secs(2);
    let jitter = Duration::from_millis(250);
    let policy = BackoffPolicy::new(base, Duration::from_secs(8), jitter);
    let first = policy.delay(0, 7);
    assert_eq!(first, policy.delay(0, 7));
    assert_ne!(first, policy.delay(0, 8));
    assert!((base..=base + jitter).contains(&first));
    assert_eq!(policy.delay(2, 7), Duration::from_secs(8));
}

#[tokio::test]
async fn request_guard_cancels_stale_and_dropped_requests() {
    let guard = RequestGuard::new();
    let mut old = guard.begin();
    let mut current = guard.begin();
    assert!(guard.is_current(current.request_id()));
    assert!(!guard.is_current(old.request_id()));
    old.cancelled().await;
    assert!(guard.advance(Some(old.request_id())).is_none());
    guard.cancel();
    current.cancelled().await;
    let mut last = guard.begin();
    drop(guard);
    last.cancelled().await;
}

struct TestProvider {
    calls: AtomicU64,
    started: Notify,
    block_first: bool,
}

impl UsageProvider for TestProvider {
    fn id(&self) -> ProviderId {
        ProviderId::OpenAI
    }

    fn fetch_usage(&self) -> UsageFuture<'_> {
        Box::pin(async {
            let call = self.calls.fetch_add(1, Ordering::Relaxed);
            self.started.notify_one();
            if self.block_first && call == 0 {
                future::pending::<()>().await;
            }
            UsageSnapshot::new(self.id(), UsageStatus::Online)
        })
    }
}

#[tokio::test]
async fn a_new_poll_supersedes_an_in_flight_poll() {
    let provider = Arc::new(TestProvider {
        calls: AtomicU64::new(0),
        started: Notify::new(),
        block_first: true,
    });
    let poller = AsyncPoller::new(provider.clone(), Duration::from_secs(1), BackoffPolicy::default());
    let (old, new) = tokio::join!(poller.poll_once(), async {
        provider.started.notified().await;
        poller.poll_once().await
    });
    assert!(old.is_none());
    assert!(poller.is_current(new.unwrap().request_id.unwrap()));
}

#[tokio::test]
async fn polling_loop_publishes_and_stops_on_cancel() {
    let provider = Arc::new(TestProvider {
        calls: AtomicU64::new(0),
        started: Notify::new(),
        block_first: false,
    });
    let poller = AsyncPoller::new(provider.clone(), Duration::from_secs(60), BackoffPolicy::default());
    let (send, mut receive) = mpsc::channel(1);
    tokio::join!(poller.run(send), async {
        let update = receive.recv().await.unwrap();
        assert_eq!(update.provider_id, ProviderId::OpenAI);
        assert!(poller.is_current(update.request_id.unwrap()));
        poller.cancel();
        assert!(receive.recv().await.is_none());
    });
    assert_eq!(provider.calls.load(Ordering::Relaxed), 1);
}

#[test]
fn retry_delay_honors_server_and_resets_after_success() {
    let provider = Arc::new(TestProvider {
        calls: AtomicU64::new(0),
        started: Notify::new(),
        block_first: false,
    });
    let interval = Duration::from_secs(30);
    let backoff = BackoffPolicy::new(Duration::from_secs(2), Duration::from_secs(10), Duration::ZERO);
    let poller = AsyncPoller::new(provider, interval, backoff);
    let mut attempt = 0;
    let mut snapshot = UsageSnapshot::new(ProviderId::Gemini, UsageStatus::RateLimited);
    snapshot.retry_after = Some(Duration::from_secs(60));
    assert_eq!(poller.next_delay(&snapshot, &mut attempt, 1), Duration::from_secs(60));
    snapshot.retry_after = None;
    assert_eq!(poller.next_delay(&snapshot, &mut attempt, 2), Duration::from_secs(4));
    snapshot.status = UsageStatus::Online;
    assert_eq!(poller.next_delay(&snapshot, &mut attempt, 3), interval);
    assert_eq!(attempt, 0);
}
