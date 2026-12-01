//! Stopping a run.

use std::sync::{Arc, OnceLock};
use tokio_util::sync::CancellationToken;

/// Tells a run to stop, and why.
#[derive(Clone, Debug, Default)]
pub struct Cancel {
    token: CancellationToken,
    reason: Arc<OnceLock<&'static str>>,
}

impl Cancel {
    /// Stop the run. The first reason is kept.
    pub fn cancel(&self, reason: &'static str) {
        let _ = self.reason.set(reason);
        self.token.cancel();
    }

    pub async fn cancelled(&self) {
        self.token.cancelled().await;
    }

    pub fn reason(&self) -> &'static str {
        self.reason.get().copied().unwrap_or("context canceled")
    }
}
