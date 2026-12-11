//! Bounded O(1)-memory rate-limit, daily request/token quota, and model-allowlist tracking.

use std::collections::HashMap;
use std::sync::Mutex;

use axum::http::StatusCode;
use sumpter_core::request_policy::QuotaLimits;
use tokio::time::Instant;

const MAX_QUOTA_BUCKETS: usize = 4096;
const MINUTE_SLOTS: usize = 60;
const DAY_MINUTE_SLOTS: usize = 1440;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QuotaRejection {
    ModelNotAllowed,
    RpmExceeded { retry_after_secs: u64 },
    DailyRequestsExceeded { retry_after_secs: u64 },
    DailyTokensExceeded { retry_after_secs: u64 },
}

impl QuotaRejection {
    pub(super) fn error_code(self) -> &'static str {
        match self {
            Self::ModelNotAllowed => "model_not_allowed",
            Self::RpmExceeded { .. } => "rate_limit_exceeded",
            Self::DailyRequestsExceeded { .. } => "daily_request_quota_exceeded",
            Self::DailyTokensExceeded { .. } => "daily_token_quota_exceeded",
        }
    }

    pub(super) fn status_code(self) -> StatusCode {
        match self {
            Self::ModelNotAllowed => StatusCode::FORBIDDEN,
            Self::RpmExceeded { .. }
            | Self::DailyRequestsExceeded { .. }
            | Self::DailyTokensExceeded { .. } => StatusCode::TOO_MANY_REQUESTS,
        }
    }

    pub(super) fn retry_after_secs(self) -> Option<u64> {
        match self {
            Self::RpmExceeded { retry_after_secs }
            | Self::DailyRequestsExceeded { retry_after_secs }
            | Self::DailyTokensExceeded { retry_after_secs } => Some(retry_after_secs),
            Self::ModelNotAllowed => None,
        }
    }

    pub(super) fn message(self) -> &'static str {
        match self {
            Self::ModelNotAllowed => "requested model is not permitted by policy allowlist",
            Self::RpmExceeded { .. } => "requests per minute limit exceeded",
            Self::DailyRequestsExceeded { .. } => "daily request quota exceeded",
            Self::DailyTokensExceeded { .. } => "daily token quota exceeded",
        }
    }
}

#[derive(Debug)]
struct RingWindow<const N: usize> {
    slots: Box<[u64; N]>,
    sum: u64,
    last_tick: u64,
}

impl<const N: usize> RingWindow<N> {
    fn new(tick: u64) -> Self {
        Self {
            slots: Box::new([0_u64; N]),
            sum: 0,
            last_tick: tick,
        }
    }

    fn advance(&mut self, tick: u64) {
        if tick <= self.last_tick {
            return;
        }
        let delta = tick - self.last_tick;
        if delta >= N as u64 {
            self.slots.fill(0);
            self.sum = 0;
        } else {
            for step in 1..=delta {
                let idx = ((self.last_tick + step) % N as u64) as usize;
                let evicted = self.slots[idx];
                self.slots[idx] = 0;
                self.sum = self.sum.saturating_sub(evicted);
            }
        }
        self.last_tick = tick;
    }

    fn add(&mut self, tick: u64, amount: u64) {
        self.advance(tick);
        let idx = (tick % N as u64) as usize;
        self.slots[idx] = self.slots[idx].saturating_add(amount);
        self.sum = self.sum.saturating_add(amount);
    }

    /// Distance in ticks until the oldest non-empty slot expires (1..=N).
    fn ticks_until_oldest_expires(&self) -> u64 {
        if self.sum == 0 {
            return 1;
        }
        // Scan from oldest possible slot (`last_tick + 1 - N`) forward to `last_tick`.
        let n = N as u64;
        for offset in 0..n {
            // `offset == 0` is the oldest slot (expires in 1 tick);
            // `offset == n - 1` is `last_tick` itself (expires in `n` ticks).
            let slot_idx = ((self.last_tick + 1 + offset) % n) as usize;
            if self.slots[slot_idx] > 0 {
                return offset + 1;
            }
        }
        1
    }
}

#[derive(Debug)]
struct UsageWindow {
    origin: Instant,
    minute_requests: RingWindow<MINUTE_SLOTS>,
    day_requests: RingWindow<DAY_MINUTE_SLOTS>,
    day_tokens: RingWindow<DAY_MINUTE_SLOTS>,
    last_seen: Instant,
}

impl UsageWindow {
    fn new(now: Instant) -> Self {
        Self {
            origin: now,
            minute_requests: RingWindow::new(0),
            day_requests: RingWindow::new(0),
            day_tokens: RingWindow::new(0),
            last_seen: now,
        }
    }

    fn advance(&mut self, now: Instant) -> (u64, u64) {
        let elapsed_secs = now.saturating_duration_since(self.origin).as_secs();
        let elapsed_mins = elapsed_secs / 60;
        self.minute_requests.advance(elapsed_secs);
        self.day_requests.advance(elapsed_mins);
        self.day_tokens.advance(elapsed_mins);
        (elapsed_secs, elapsed_mins)
    }

    fn is_empty(&self) -> bool {
        self.minute_requests.sum == 0 && self.day_requests.sum == 0 && self.day_tokens.sum == 0
    }
}

fn evict_if_full(buckets: &mut HashMap<String, UsageWindow>, scope_key: &str, now: Instant) {
    if buckets.len() < MAX_QUOTA_BUCKETS || buckets.contains_key(scope_key) {
        return;
    }
    buckets.retain(|_, window| {
        window.advance(now);
        !window.is_empty()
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
    pub(super) fn check_model_allowed(
        model: &str,
        limits: &QuotaLimits,
    ) -> Result<(), QuotaRejection> {
        if limits.is_default() || limits.allows_model(model) {
            Ok(())
        } else {
            Err(QuotaRejection::ModelNotAllowed)
        }
    }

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
        let (sec_tick, min_tick) = window.advance(now);

        if limits.requests_per_minute > 0
            && window.minute_requests.sum >= u64::from(limits.requests_per_minute)
        {
            let retry_after_secs = window.minute_requests.ticks_until_oldest_expires().max(1);
            return Err(QuotaRejection::RpmExceeded { retry_after_secs });
        }
        if limits.requests_per_day > 0
            && window.day_requests.sum >= u64::from(limits.requests_per_day)
        {
            let retry_after_secs = window
                .day_requests
                .ticks_until_oldest_expires()
                .saturating_mul(60)
                .max(60);
            return Err(QuotaRejection::DailyRequestsExceeded { retry_after_secs });
        }
        if limits.tokens_per_day > 0 && window.day_tokens.sum >= limits.tokens_per_day {
            let retry_after_secs = window
                .day_tokens
                .ticks_until_oldest_expires()
                .saturating_mul(60)
                .max(60);
            return Err(QuotaRejection::DailyTokensExceeded { retry_after_secs });
        }

        if limits.requests_per_minute > 0 {
            window.minute_requests.add(sec_tick, 1);
        }
        if limits.requests_per_day > 0 {
            window.day_requests.add(min_tick, 1);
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
        let (_, min_tick) = window.advance(now);
        window.day_tokens.add(min_tick, tokens);
        window.last_seen = now;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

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
        assert!(matches!(
            ledger.check_and_record_request_at(
                "token:t1",
                "claude-sonnet-4-6",
                &limits,
                minute_later
            ),
            Err(QuotaRejection::DailyRequestsExceeded { retry_after_secs }) if retry_after_secs >= 60
        ));

        // 日 Token 配额截断验证与大跨度跳跃 O(1) 清零。
        let token_limits = QuotaLimits {
            tokens_per_day: 100,
            ..Default::default()
        };
        ledger.record_tokens_at("token:t2", 100, now);
        assert!(matches!(
            ledger.check_and_record_request_at("token:t2", "gpt-5", &token_limits, now),
            Err(QuotaRejection::DailyTokensExceeded { retry_after_secs }) if retry_after_secs >= 60
        ));
        let next_day = now + Duration::from_secs(86_400 + 60);
        assert!(
            ledger
                .check_and_record_request_at("token:t2", "gpt-5", &token_limits, next_day)
                .is_ok()
        );
    }
}
