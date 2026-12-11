//! Bounded in-memory rate-limit, daily request/token quota, and model-allowlist tracking.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use axum::http::StatusCode;
use sumpter_core::request_policy::QuotaLimits;
use tokio::time::Instant;

const MAX_QUOTA_BUCKETS: usize = 4096;
const MINUTE_WINDOW: Duration = Duration::from_secs(60);
const DAY_WINDOW: Duration = Duration::from_secs(86_400);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QuotaRejection {
    ModelNotAllowed,
    RpmExceeded { retry_after_secs: u64 },
    DailyRequestsExceeded,
    DailyTokensExceeded,
}

impl QuotaRejection {
    pub(super) fn error_code(self) -> &'static str {
        match self {
            Self::ModelNotAllowed => "model_not_allowed",
            Self::RpmExceeded { .. } => "rate_limit_exceeded",
            Self::DailyRequestsExceeded => "daily_request_quota_exceeded",
            Self::DailyTokensExceeded => "daily_token_quota_exceeded",
        }
    }

    pub(super) fn status_code(self) -> StatusCode {
        match self {
            Self::ModelNotAllowed => StatusCode::FORBIDDEN,
            Self::RpmExceeded { .. } | Self::DailyRequestsExceeded | Self::DailyTokensExceeded => {
                StatusCode::TOO_MANY_REQUESTS
            }
        }
    }

    pub(super) fn retry_after_secs(self) -> Option<u64> {
        match self {
            Self::RpmExceeded { retry_after_secs } => Some(retry_after_secs),
            Self::DailyRequestsExceeded | Self::DailyTokensExceeded => Some(60),
            Self::ModelNotAllowed => None,
        }
    }

    pub(super) fn message(self) -> &'static str {
        match self {
            Self::ModelNotAllowed => "requested model is not permitted by policy allowlist",
            Self::RpmExceeded { .. } => "requests per minute limit exceeded",
            Self::DailyRequestsExceeded => "daily request quota exceeded",
            Self::DailyTokensExceeded => "daily token quota exceeded",
        }
    }
}

#[derive(Debug)]
struct UsageWindow {
    minute_requests: VecDeque<Instant>,
    day_requests: VecDeque<Instant>,
    day_tokens: VecDeque<(Instant, u64)>,
    day_tokens_sum: u64,
    last_seen: Instant,
}

impl UsageWindow {
    fn new(now: Instant) -> Self {
        Self {
            minute_requests: VecDeque::new(),
            day_requests: VecDeque::new(),
            day_tokens: VecDeque::new(),
            day_tokens_sum: 0,
            last_seen: now,
        }
    }
}

fn prune_window(window: &mut UsageWindow, now: Instant) {
    while window
        .minute_requests
        .front()
        .is_some_and(|at| now.saturating_duration_since(*at) >= MINUTE_WINDOW)
    {
        window.minute_requests.pop_front();
    }
    while window
        .day_requests
        .front()
        .is_some_and(|at| now.saturating_duration_since(*at) >= DAY_WINDOW)
    {
        window.day_requests.pop_front();
    }
    while window
        .day_tokens
        .front()
        .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= DAY_WINDOW)
    {
        if let Some((_, amount)) = window.day_tokens.pop_front() {
            window.day_tokens_sum = window.day_tokens_sum.saturating_sub(amount);
        }
    }
}

fn evict_if_full(buckets: &mut HashMap<String, UsageWindow>, scope_key: &str, now: Instant) {
    if buckets.len() < MAX_QUOTA_BUCKETS || buckets.contains_key(scope_key) {
        return;
    }
    buckets.retain(|_, window| {
        prune_window(window, now);
        !window.minute_requests.is_empty()
            || !window.day_requests.is_empty()
            || window.day_tokens_sum > 0
    });
    if buckets.len() >= MAX_QUOTA_BUCKETS
        && let Some(oldest) = buckets
            .iter()
            .min_by_key(|(_, window)| window.last_seen)
            .map(|(key, _)| key.clone())
    {
        buckets.remove(&oldest);
    }
}

#[derive(Default)]
pub(super) struct QuotaLedger {
    buckets: Mutex<HashMap<String, UsageWindow>>,
}

impl QuotaLedger {
    pub(super) fn check_and_record_request(
        &self,
        scope_key: &str,
        model: &str,
        limits: &QuotaLimits,
    ) -> Result<(), QuotaRejection> {
        self.check_and_record_request_at(scope_key, model, limits, Instant::now())
    }

    fn check_and_record_request_at(
        &self,
        scope_key: &str,
        model: &str,
        limits: &QuotaLimits,
        now: Instant,
    ) -> Result<(), QuotaRejection> {
        if limits.is_default() {
            return Ok(());
        }
        if !limits.allows_model(model) {
            return Err(QuotaRejection::ModelNotAllowed);
        }
        if limits.requests_per_minute == 0
            && limits.requests_per_day == 0
            && limits.tokens_per_day == 0
        {
            return Ok(());
        }
        let mut buckets = self.buckets.lock().unwrap();
        evict_if_full(&mut buckets, scope_key, now);
        let window = buckets
            .entry(scope_key.to_string())
            .or_insert_with(|| UsageWindow::new(now));
        prune_window(window, now);

        if limits.requests_per_minute > 0
            && window.minute_requests.len() >= limits.requests_per_minute as usize
        {
            let oldest = window.minute_requests.front().copied().unwrap_or(now);
            let remaining = MINUTE_WINDOW
                .saturating_sub(now.saturating_duration_since(oldest))
                .as_secs()
                .max(1);
            return Err(QuotaRejection::RpmExceeded {
                retry_after_secs: remaining,
            });
        }
        if limits.requests_per_day > 0
            && window.day_requests.len() >= limits.requests_per_day as usize
        {
            return Err(QuotaRejection::DailyRequestsExceeded);
        }
        if limits.tokens_per_day > 0 && window.day_tokens_sum >= limits.tokens_per_day {
            return Err(QuotaRejection::DailyTokensExceeded);
        }

        if limits.requests_per_minute > 0 {
            window.minute_requests.push_back(now);
        }
        if limits.requests_per_day > 0 {
            window.day_requests.push_back(now);
        }
        window.last_seen = now;
        Ok(())
    }

    pub(super) fn record_tokens(&self, scope_key: &str, tokens: u64) {
        self.record_tokens_at(scope_key, tokens, Instant::now());
    }

    fn record_tokens_at(&self, scope_key: &str, tokens: u64, now: Instant) {
        if tokens == 0 {
            return;
        }
        let mut buckets = self.buckets.lock().unwrap();
        evict_if_full(&mut buckets, scope_key, now);
        let window = buckets
            .entry(scope_key.to_string())
            .or_insert_with(|| UsageWindow::new(now));
        prune_window(window, now);
        window.day_tokens.push_back((now, tokens));
        window.day_tokens_sum = window.day_tokens_sum.saturating_add(tokens);
        window.last_seen = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_enforces_allowlist_rpm_daily_requests_and_tokens() {
        let ledger = QuotaLedger::default();
        let now = Instant::now();
        let limits = QuotaLimits {
            allowed_models: vec!["claude-*".into()],
            requests_per_minute: 2,
            requests_per_day: 3,
            tokens_per_day: 500,
        };

        assert_eq!(
            ledger.check_and_record_request_at("token:t1", "gpt-5", &limits, now),
            Err(QuotaRejection::ModelNotAllowed)
        );
        assert!(
            ledger
                .check_and_record_request_at("token:t1", "claude-sonnet-4-6", &limits, now)
                .is_ok()
        );
        assert!(
            ledger
                .check_and_record_request_at("token:t1", "claude-sonnet-4-6", &limits, now)
                .is_ok()
        );
        assert!(matches!(
            ledger.check_and_record_request_at("token:t1", "claude-sonnet-4-6", &limits, now),
            Err(QuotaRejection::RpmExceeded {
                retry_after_secs: 60
            })
        ));
        // 其它 scope 独立隔离不受影响。
        assert!(
            ledger
                .check_and_record_request_at("endpoint:ep1", "claude-sonnet-4-6", &limits, now)
                .is_ok()
        );

        // 超过 1 分钟窗口后第 3 次通过，达到 requests_per_day=3 上限后再被日请求拦截。
        let minute_later = now + Duration::from_secs(61);
        assert!(
            ledger
                .check_and_record_request_at("token:t1", "claude-sonnet-4-6", &limits, minute_later)
                .is_ok()
        );
        assert_eq!(
            ledger.check_and_record_request_at(
                "token:t1",
                "claude-sonnet-4-6",
                &limits,
                minute_later
            ),
            Err(QuotaRejection::DailyRequestsExceeded)
        );

        // 日 Token 配额截断验证。
        let token_limits = QuotaLimits {
            tokens_per_day: 100,
            ..Default::default()
        };
        ledger.record_tokens_at("token:t2", 100, now);
        assert_eq!(
            ledger.check_and_record_request_at("token:t2", "gpt-5", &token_limits, now),
            Err(QuotaRejection::DailyTokensExceeded)
        );
        let next_day = now + DAY_WINDOW + Duration::from_secs(1);
        assert!(
            ledger
                .check_and_record_request_at("token:t2", "gpt-5", &token_limits, next_day)
                .is_ok()
        );
    }
}
