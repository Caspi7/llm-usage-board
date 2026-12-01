mod secrets;
#[cfg(test)]
mod tests;

pub use secrets::{decrypt_secret, encrypt_secret};

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};

use crate::providers::UsageProvider;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProviderId {
    CodexLocal,
    AntigravityLocal,
    OpenAI,
    Anthropic,
    Gemini,
    OpenRouter,
    XAI,
    DeepSeek,
    Mistral,
    Groq,
    GitHubModels,
}

impl ProviderId {
    pub const fn origin(self) -> ProviderOrigin {
        match self {
            Self::CodexLocal | Self::AntigravityLocal => ProviderOrigin::LocalCli,
            _ => ProviderOrigin::CloudApi,
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::CodexLocal => "Codex",
            Self::AntigravityLocal => "Antigravity",
            Self::OpenAI => "OpenAI",
            Self::Anthropic => "Anthropic",
            Self::Gemini => "Gemini",
            Self::OpenRouter => "OpenRouter",
            Self::XAI => "xAI",
            Self::DeepSeek => "DeepSeek",
            Self::Mistral => "Mistral",
            Self::Groq => "Groq",
            Self::GitHubModels => "GitHub Models",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderOrigin {
    LocalCli,
    CloudApi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UsageStatus {
    Online,
    NearLimit,
    RateLimited,
    Error,
    Unconfigured,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RateLimitInfo {
    pub name: String,
    pub unit: String,
    pub limit: Option<f64>,
    pub remaining: Option<f64>,
    pub reset_at: Option<DateTime<Utc>>,
    pub window: Option<Duration>,
}

impl RateLimitInfo {
    pub fn new(name: impl Into<String>, unit: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            unit: unit.into(),
            limit: None,
            remaining: None,
            reset_at: None,
            window: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageSnapshot {
    pub provider_id: ProviderId,
    pub origin: ProviderOrigin,
    pub status: UsageStatus,
    pub observed_at: DateTime<Utc>,
    pub limits: Vec<RateLimitInfo>,
    pub retry_after: Option<Duration>,
    pub models_returned: Option<usize>,
    pub message: Option<String>,
    pub request_id: Option<u64>,
}

impl UsageSnapshot {
    pub fn new(provider_id: ProviderId, status: UsageStatus) -> Self {
        Self {
            provider_id,
            origin: provider_id.origin(),
            status,
            observed_at: Utc::now(),
            limits: Vec::new(),
            retry_after: None,
            models_returned: None,
            message: None,
            request_id: None,
        }
    }

    /// Derive the status of an otherwise healthy response from measured limits.
    pub fn apply_limits(&mut self) {
        if self.status != UsageStatus::Online {
            return;
        }
        let mut near_limit = false;
        for limit in &self.limits {
            if limit.reset_at.is_some_and(|reset| reset <= self.observed_at) {
                continue;
            }
            let Some(remaining) = limit.remaining else { continue };
            let is_counter = matches!(limit.unit.as_str(), "requests" | "tokens" | "count");
            if remaining <= 0.0 && (limit.limit.is_some() || is_counter) {
                self.status = UsageStatus::RateLimited;
                return;
            }
            near_limit |= limit
                .limit
                .is_some_and(|capacity| capacity > 0.0 && remaining / capacity <= 0.1);
        }
        if near_limit {
            self.status = UsageStatus::NearLimit;
        }
    }
}

/// Starting or cancelling a request invalidates all previous tickets.
pub struct RequestGuard {
    request_id: AtomicU64,
    generation: watch::Sender<u64>,
}

impl Default for RequestGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl RequestGuard {
    pub fn new() -> Self {
        Self {
            request_id: AtomicU64::new(0),
            generation: watch::channel(0).0,
        }
    }

    pub fn begin(&self) -> RequestTicket {
        let request_id = self.advance(None).expect("an unconditional request starts");
        self.ticket(request_id)
    }

    pub fn cancel(&self) {
        self.advance(None);
    }

    pub fn is_current(&self, request_id: u64) -> bool {
        self.request_id.load(Ordering::Acquire) == request_id
    }

    fn ticket(&self, request_id: u64) -> RequestTicket {
        RequestTicket {
            request_id,
            generation: self.generation.subscribe(),
        }
    }

    fn advance(&self, previous: Option<u64>) -> Option<u64> {
        let mut next = None;
        self.generation.send_if_modified(|current| {
            if previous.is_some_and(|previous| previous != *current) {
                return false;
            }
            // The watch write lock serializes generation changes and publication.
            *current = self.request_id.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
            next = Some(*current);
            true
        });
        next
    }
}

pub struct RequestTicket {
    request_id: u64,
    generation: watch::Receiver<u64>,
}

impl RequestTicket {
    pub fn request_id(&self) -> u64 {
        self.request_id
    }

    pub async fn cancelled(&mut self) {
        // A dropped guard also ends pending work.
        let _ = self.generation.wait_for(|id| *id != self.request_id).await;
    }

    fn publish(&self, permit: mpsc::Permit<'_, UsageSnapshot>, snapshot: UsageSnapshot) -> bool {
        let current = self.generation.borrow();
        if *current == self.request_id {
            permit.send(snapshot);
            return true;
        }
        false
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BackoffPolicy {
    initial: Duration,
    maximum: Duration,
    max_jitter: Duration,
}

impl BackoffPolicy {
    pub fn new(initial: Duration, maximum: Duration, max_jitter: Duration) -> Self {
        let initial = initial.max(Duration::from_nanos(1));
        Self {
            initial,
            maximum: maximum.max(initial),
            max_jitter,
        }
    }

    /// Attempt zero starts the retry sequence. The seed can distinguish request IDs.
    pub fn delay(&self, attempt: u32, seed: u64) -> Duration {
        let cap = self.maximum.as_nanos();
        let multiplier = 1u128.checked_shl(attempt).unwrap_or(u128::MAX);
        let base = self.initial.as_nanos().saturating_mul(multiplier).min(cap);
        let jitter_cap = self.max_jitter.as_nanos().min(cap - base);

        // SplitMix64 produces a stable spread for sequential request IDs.
        let salt = u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut hash = (seed ^ salt).wrapping_add(0x9E37_79B9_7F4A_7C15);
        hash = (hash ^ (hash >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        hash = (hash ^ (hash >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let fraction = u128::from((hash ^ (hash >> 31)) as u32);
        let nanos = base + jitter_cap * fraction / u128::from(u32::MAX);
        Duration::new((nanos / 1_000_000_000) as u64, (nanos % 1_000_000_000) as u32)
    }
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        Self::new(
            Duration::from_secs(5),
            Duration::from_secs(300),
            Duration::from_secs(1),
        )
    }
}

/// Polls one provider. A manual poll or a new run supersedes an active run.
pub struct AsyncPoller {
    provider: Arc<dyn UsageProvider>,
    interval: Duration,
    backoff: BackoffPolicy,
    requests: RequestGuard,
}

impl AsyncPoller {
    pub fn new(
        provider: Arc<dyn UsageProvider>,
        interval: Duration,
        backoff: BackoffPolicy,
    ) -> Self {
        Self {
            provider,
            interval: interval.max(Duration::from_millis(1)),
            backoff,
            requests: RequestGuard::new(),
        }
    }

    pub fn cancel(&self) {
        self.requests.cancel();
    }

    pub fn is_current(&self, request_id: u64) -> bool {
        self.requests.is_current(request_id)
    }

    pub async fn poll_once(&self) -> Option<UsageSnapshot> {
        self.fetch(&mut self.requests.begin()).await
    }

    /// Poll immediately, then wait between updates until cancelled or the receiver closes.
    pub async fn run(&self, updates: mpsc::Sender<UsageSnapshot>) {
        let mut ticket = self.requests.begin();
        let mut attempt = 0u32;
        loop {
            let snapshot = tokio::select! {
                biased;
                _ = updates.closed() => return,
                snapshot = self.fetch(&mut ticket) => snapshot,
            };
            let Some(snapshot) = snapshot else { return };
            let seed = ticket.request_id ^ (self.provider.id() as u64).rotate_left(32);
            let delay = self.next_delay(&snapshot, &mut attempt, seed);
            let permit = tokio::select! {
                biased;
                _ = ticket.cancelled() => return,
                result = updates.reserve() => match result {
                    Ok(permit) => permit,
                    Err(_) => return,
                },
            };
            if !ticket.publish(permit, snapshot) {
                return;
            }
            tokio::select! {
                biased;
                _ = ticket.cancelled() => return,
                _ = updates.closed() => return,
                _ = tokio::time::sleep(delay) => {}
            }
            let Some(next) = self.requests.advance(Some(ticket.request_id)) else { return };
            ticket = self.requests.ticket(next);
        }
    }

    async fn fetch(&self, ticket: &mut RequestTicket) -> Option<UsageSnapshot> {
        let mut snapshot = tokio::select! {
            biased;
            _ = ticket.cancelled() => return None,
            snapshot = self.provider.fetch_usage() => snapshot,
        };
        snapshot.request_id = Some(ticket.request_id);
        self.requests.is_current(ticket.request_id).then_some(snapshot)
    }

    fn next_delay(&self, snapshot: &UsageSnapshot, attempt: &mut u32, seed: u64) -> Duration {
        if !matches!(snapshot.status, UsageStatus::Error | UsageStatus::RateLimited) {
            *attempt = 0;
            return self.interval;
        }

        let delay = self.backoff.delay(*attempt, seed);
        *attempt = attempt.saturating_add(1);
        if let Some(retry_after) = snapshot.retry_after {
            return delay.max(retry_after);
        }
        if snapshot.status == UsageStatus::RateLimited {
            let now = Utc::now();
            return snapshot
                .limits
                .iter()
                .filter(|limit| limit.remaining.is_some_and(|remaining| remaining <= 0.0))
                .filter_map(|limit| (limit.reset_at? - now).to_std().ok())
                .fold(delay, Duration::max);
        }
        delay
    }
}
