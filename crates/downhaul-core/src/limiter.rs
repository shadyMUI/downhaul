//! Global bandwidth limit with a token bucket.
//!
//! Every byte range asks for tokens before it writes. A request takes its
//! tokens straight away and may push the bucket below zero: the negative
//! balance is the time it must wait. This keeps the total rate equal to the
//! limit even when several ranges write at the same time.
//!
//! A sleeping range does not hold the lock, so other ranges keep working.

use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Largest wait for one request. A caller that waits less comes back for the
/// rest of its reservation.
const MAX_WAIT: Duration = Duration::from_secs(5);

struct LimiterState {
    limit: Option<u64>,
    tokens: f64,
    last: Instant,
}

/// Shared by every running download, so the limit is global.
pub struct BandwidthLimiter {
    state: Mutex<LimiterState>,
}

impl BandwidthLimiter {
    /// `limit` is bytes per second, or `None` for no limit.
    pub fn new(limit: Option<u64>) -> Self {
        let tokens = limit.unwrap_or(0) as f64;
        Self {
            state: Mutex::new(LimiterState {
                limit,
                tokens,
                last: Instant::now(),
            }),
        }
    }

    /// Change the limit while downloads run.
    pub fn set_limit(&self, limit: Option<u64>) {
        if let Ok(mut state) = self.state.try_lock() {
            state.limit = limit;
            state.tokens = limit.unwrap_or(0) as f64;
            state.last = Instant::now();
        }
    }

    /// Current limit in bytes per second.
    pub fn limit(&self) -> Option<u64> {
        self.state.try_lock().ok().and_then(|s| s.limit)
    }

    /// Wait until `bytes` may be written. No-op without a limit.
    pub async fn acquire(&self, bytes: usize) {
        let wait = {
            let mut state = self.state.lock().await;
            let Some(limit) = state.limit else {
                return;
            };
            if limit == 0 {
                return;
            }
            let now = Instant::now();
            let elapsed = now.duration_since(state.last).as_secs_f64();
            state.last = now;
            // One second of tokens is the burst allowance.
            state.tokens = (state.tokens + elapsed * limit as f64).min(limit as f64);
            state.tokens -= bytes as f64;
            if state.tokens < 0.0 {
                -state.tokens / limit as f64
            } else {
                0.0
            }
        };
        if wait > 0.0 {
            let capped = Duration::from_secs_f64(wait).min(MAX_WAIT);
            tokio::time::sleep(capped).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn no_limit_does_not_wait() {
        let limiter = BandwidthLimiter::new(None);
        let start = Instant::now();
        limiter.acquire(10 * 1024 * 1024).await;
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn limit_slows_large_writes() {
        let limiter = BandwidthLimiter::new(Some(100_000));
        // Use the one second burst.
        limiter.acquire(100_000).await;
        let start = Instant::now();
        limiter.acquire(50_000).await;
        assert!(start.elapsed() >= Duration::from_millis(400));
    }

    #[tokio::test]
    async fn parallel_writers_share_one_limit() {
        // Four writers of 50 KB each at 100 KB/s: 200 KB needs about one second
        // after the burst.
        let limiter = Arc::new(BandwidthLimiter::new(Some(100_000)));
        let start = Instant::now();
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let limiter = limiter.clone();
            tasks.push(tokio::spawn(async move {
                limiter.acquire(50_000).await;
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(800),
            "four parallel writers took only {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn limit_can_change() {
        let limiter = BandwidthLimiter::new(Some(1000));
        assert_eq!(limiter.limit(), Some(1000));
        limiter.set_limit(None);
        assert_eq!(limiter.limit(), None);
    }
}
