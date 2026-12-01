mod cloud;
mod headers;
mod local;
#[cfg(test)]
mod tests;

pub use cloud::CloudProvider;
pub use local::{LocalAntigravityProvider, LocalCodexProvider};

use std::future::Future;
use std::pin::Pin;

use crate::core::{ProviderId, ProviderOrigin, UsageSnapshot};

pub type UsageFuture<'a> = Pin<Box<dyn Future<Output = UsageSnapshot> + Send + 'a>>;

/// A read-only usage probe. Dropping the future cancels an outstanding probe.
pub trait UsageProvider: Send + Sync {
    fn id(&self) -> ProviderId;

    fn origin(&self) -> ProviderOrigin {
        self.id().origin()
    }

    fn fetch_usage(&self) -> UsageFuture<'_>;
}
