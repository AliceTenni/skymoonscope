//! Cooperative throttling driven by rate-limit response headers.

use reqwest::header::HeaderMap;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Clone)]
pub struct RpcThrottle {
    methods: Arc<Mutex<HashMap<String, Arc<MethodThrottle>>>>,
}

impl Default for RpcThrottle {
    fn default() -> Self {
        Self {
            methods: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

struct MethodThrottle {
    interval: Duration,
    state: Mutex<ThrottleState>,
}

struct ThrottleState {
    next_permit: tokio::time::Instant,
    blocked_until: tokio::time::Instant,
}

impl MethodThrottle {
    fn new(method: &str) -> Self {
        let default_rate = if method.eq_ignore_ascii_case("simulateTransaction") {
            1
        } else {
            10
        };
        let env_name = format!(
            "RPC_RATE_{}_PER_SEC",
            method
                .chars()
                .filter(|character| character.is_ascii_alphanumeric())
                .map(|character| character.to_ascii_uppercase())
                .collect::<String>()
        );
        let rate = match std::env::var(&env_name) {
            Ok(value) => match value.parse::<u64>() {
                Ok(rate) if rate > 0 => rate,
                _ => {
                    tracing::warn!(
                        variable = %env_name,
                        value = %value,
                        "Invalid RPC per-method rate; using the default"
                    );
                    default_rate
                }
            },
            Err(_) => default_rate,
        };
        let interval = Duration::from_nanos((1_000_000_000 / rate).max(1));
        let now = tokio::time::Instant::now();
        Self {
            interval,
            state: Mutex::new(ThrottleState {
                next_permit: now,
                blocked_until: now,
            }),
        }
    }
}

impl RpcThrottle {
    fn method(&self, method: &str) -> Arc<MethodThrottle> {
        let mut methods = self
            .methods
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            methods
                .entry(method.to_string())
                .or_insert_with(|| Arc::new(MethodThrottle::new(method))),
        )
    }

    /// Wait for this RPC method's independent rate-limit bucket.
    pub async fn wait(&self, method: &str) {
        let throttle = self.method(method);
        let permit_at = {
            let now = tokio::time::Instant::now();
            let mut state = throttle
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let permit_at = state.next_permit.max(state.blocked_until).max(now);
            state.next_permit = permit_at + throttle.interval;
            permit_at
        };
        tokio::time::sleep_until(permit_at).await;
    }

    /// Update this method's blocked window from standard RPC response headers.
    pub async fn observe(&self, method: &str, headers: &HeaderMap) -> Option<Duration> {
        let delay = retry_delay(headers, SystemTime::now())?;
        let throttle = self.method(method);
        let new_deadline = tokio::time::Instant::now() + delay;
        let mut state = throttle
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.blocked_until = state.blocked_until.max(new_deadline);
        Some(delay)
    }
}

pub fn retry_delay(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    if let Some(seconds) = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
    {
        return Some(Duration::from_secs(seconds));
    }

    let reset = headers
        .get("x-ratelimit-reset")?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    let now = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(Duration::from_secs(reset.saturating_sub(now)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderValue, RETRY_AFTER};

    #[test]
    fn retry_after_takes_precedence() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("7"));
        headers.insert("x-ratelimit-reset", HeaderValue::from_static("999999"));
        assert_eq!(
            retry_delay(&headers, UNIX_EPOCH),
            Some(Duration::from_secs(7))
        );
    }

    #[test]
    fn parses_unix_reset_and_clamps_past_deadlines() {
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-reset", HeaderValue::from_static("110"));
        assert_eq!(
            retry_delay(&headers, UNIX_EPOCH + Duration::from_secs(100)),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            retry_delay(&headers, UNIX_EPOCH + Duration::from_secs(120)),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn ignores_invalid_or_missing_headers() {
        assert_eq!(retry_delay(&HeaderMap::new(), UNIX_EPOCH), None);
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("tomorrow"));
        assert_eq!(retry_delay(&headers, UNIX_EPOCH), None);
    }

    #[tokio::test]
    async fn observe_updates_only_the_matching_method_deadline() {
        let throttle = RpcThrottle::default();
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("2"));

        let delay = throttle.observe("simulateTransaction", &headers).await;
        assert_eq!(delay, Some(Duration::from_secs(2)));
        assert!(tokio::time::timeout(
            Duration::from_millis(100),
            throttle.wait("getLedgerEntries")
        )
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn observe_keeps_later_deadline() {
        let throttle = RpcThrottle::default();
        let mut headers_long = HeaderMap::new();
        headers_long.insert(RETRY_AFTER, HeaderValue::from_static("10"));
        throttle.observe("simulateTransaction", &headers_long).await;

        let mut headers_short = HeaderMap::new();
        headers_short.insert(RETRY_AFTER, HeaderValue::from_static("2"));
        throttle
            .observe("simulateTransaction", &headers_short)
            .await;

        assert!(tokio::time::timeout(
            Duration::from_millis(100),
            throttle.wait("simulateTransaction")
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn wait_returns_immediately_when_no_deadline() {
        let throttle = RpcThrottle::default();
        assert!(tokio::time::timeout(
            Duration::from_millis(100),
            throttle.wait("getLedgerEntries")
        )
        .await
        .is_ok());
    }
}

pub struct TokenBucket {
    tokens: AtomicU64,
}

impl TokenBucket {
    pub fn new(initial: u64) -> Self {
        Self {
            tokens: AtomicU64::new(initial),
        }
    }

    pub fn acquire(&self) -> bool {
        let mut current = self.tokens.load(Ordering::Acquire);
        while current > 0 {
            match self.tokens.compare_exchange_weak(
                current,
                current - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(v) => current = v,
            }
        }
        false
    }
}
