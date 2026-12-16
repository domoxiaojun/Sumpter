//! Runtime query trends domain.
//!
//! Uses a hybrid clean-hour rollup + bounded raw-range stitching planner:
//! - Clean complete hours with matching `cost_price_revision` read directly
//!   from `runtime_hourly_rollups` (including `CacheReadStatistics` and
//!   `Day` / `MultiDay` secondary rollups), avoiding full-table detail scans.
//! - Partial leading/trailing hours and hours currently listed in
//!   `runtime_hourly_rollup_dirty` fall back to bounded index scans on
//!   `runtime_events`, preserving exact real-time results under continuous
//!   20+ req/s writes without write amplification.

use std::collections::{HashMap, HashSet};

use sumpter_core::cache_read::{CacheReadReason, CacheReadState, CacheReadStatistics};

use crate::database::params_from_iter;

use super::{
    API_VERSION, BTreeMap, Connection, CostAccumulator, HistorySnapshot, LatencyAccumulator,
    LatencyThresholds, MAX_TREND_POINTS, OutputSpeedTotals, PROJECTION_VERSION, Path, PriceCatalog,
    QueryResult, RuntimeFilter, RuntimeQueryError, SqlFilter, TokenAccumulator, TokenMetrics,
    Transaction, TransactionBehavior, TrendAccumulator, TrendGranularity, TrendPoint, TrendQuery,
    TrendRequest, TrendRow, TrendSeries, UsageFieldPresence, append_runtime_filter,
    history_snapshot, load_price_catalog, meta_i64, read_connection, require_projection,
};

pub fn trends(path: &Path, request: &TrendQuery) -> QueryResult<TrendSeries> {
    let mut connection = read_connection(path)?;
    trends_on(&mut connection, request)
}

pub fn trends_on(connection: &mut Connection, request: &TrendRequest) -> QueryResult<TrendSeries> {
    if !request.from.is_finite() || !request.to.is_finite() || request.from >= request.to {
        return Err(RuntimeQueryError::InvalidInput(
            "trend range must contain finite from < to timestamps".into(),
        ));
    }
    let requested_seconds = match request.granularity {
        TrendGranularity::Hour => 3_600_i64,
        TrendGranularity::Day => 86_400_i64,
        TrendGranularity::Auto | TrendGranularity::MultiDay => 3_600_i64,
    };
    let (seconds, granularity) = choose_trend_bucket(request.from, request.to, requested_seconds)?;
    let point_count = trend_bucket_count(request.from, request.to, seconds)?;
    let mut filters = request.filter.normalized()?;
    filters.from = Some(
        filters
            .from
            .map_or(request.from, |value| value.max(request.from)),
    );
    filters.to = Some(filters.to.map_or(request.to, |value| value.min(request.to)));
    if filters
        .from
        .zip(filters.to)
        .is_some_and(|(from, to)| from > to)
    {
        return Err(RuntimeQueryError::InvalidInput(
            "trend range does not overlap filter range".into(),
        ));
    }

    let explicit_snapshot = request.snapshot_seq.is_some()
        || request.snapshot_change_seq.is_some()
        || request.history_generation.is_some();

    let transaction = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
    require_projection(&transaction)?;
    let snapshot = history_snapshot(
        &transaction,
        request.snapshot_seq,
        request.snapshot_change_seq,
        request.history_generation,
    )?;
    let prices = load_price_catalog(&transaction)?;
    if let Some(stitched) = try_stitched_hourly_rollup(
        &transaction,
        &filters,
        seconds,
        point_count,
        request.from,
        request.to,
        explicit_snapshot,
        &snapshot,
        &prices,
    )? {
        transaction.commit()?;
        return Ok(TrendSeries {
            cache_read: stitched.cache_read,
            api_version: API_VERSION,
            rollup_used: stitched.rollup_used,
            granularity,
            bucket_seconds: seconds,
            from: request.from,
            to: request.to,
            snapshot_seq: snapshot.snapshot_seq,
            snapshot_change_seq: snapshot.snapshot_change_seq,
            history_generation: snapshot.history_generation,
            retained_from_seq: snapshot.retained_from_seq,
            thresholds: LatencyThresholds::default(),
            points: stitched.points,
            totals: stitched.totals,
            filters,
        });
    }

    let mut buckets = BTreeMap::<i64, TrendAccumulator>::new();
    let first_bucket = bucket_start(request.from, seconds);
    for index in 0..point_count {
        buckets.insert(
            first_bucket.saturating_add((index as i64).saturating_mul(seconds)),
            TrendAccumulator::default(),
        );
    }
    let mut totals = TrendAccumulator::default();
    let mut cache_read = CacheReadStatistics::default();
    scan_detail_range(
        &transaction,
        &filters,
        &snapshot,
        filters.from,
        true,
        filters.to,
        true,
        seconds,
        &prices,
        &mut buckets,
        &mut totals,
        &mut cache_read,
    )?;
    let points = buckets
        .into_iter()
        .map(|(start, accumulator)| {
            accumulator.finish(start as f64, start.saturating_add(seconds) as f64, &prices)
        })
        .collect();
    let totals = totals.finish(request.from, request.to, &prices);
    transaction.commit()?;
    Ok(TrendSeries {
        cache_read,
        api_version: API_VERSION,
        rollup_used: false,
        granularity,
        bucket_seconds: seconds,
        from: request.from,
        to: request.to,
        snapshot_seq: snapshot.snapshot_seq,
        snapshot_change_seq: snapshot.snapshot_change_seq,
        history_generation: snapshot.history_generation,
        retained_from_seq: snapshot.retained_from_seq,
        thresholds: LatencyThresholds::default(),
        points,
        totals,
        filters,
    })
}

#[allow(clippy::too_many_arguments)]
fn scan_detail_range(
    transaction: &Transaction<'_>,
    filters: &RuntimeFilter,
    snapshot: &HistorySnapshot,
    lower: Option<f64>,
    lower_inclusive: bool,
    upper: Option<f64>,
    upper_inclusive: bool,
    bucket_seconds: i64,
    prices: &PriceCatalog,
    buckets: &mut BTreeMap<i64, TrendAccumulator>,
    totals: &mut TrendAccumulator,
    cache_read: &mut CacheReadStatistics,
) -> QueryResult<()> {
    let mut builder = SqlFilter::default();
    builder.raw("is_in_flight = 0");
    builder.raw(format!("projection_version = {PROJECTION_VERSION}"));
    builder.raw("kind IN ('client','upstream')");
    builder.completed_snapshot(snapshot);
    let mut dimension_filters = filters.clone();
    dimension_filters.from = None;
    dimension_filters.to = None;
    append_runtime_filter(&mut builder, &dimension_filters);
    if let Some(low) = lower {
        let op = if lower_inclusive { ">=" } else { ">" };
        builder.clauses.push(format!("timestamp {op} ?"));
        builder
            .values
            .push(crate::database::types::Value::Real(low));
    }
    if let Some(high) = upper {
        let op = if upper_inclusive { "<=" } else { "<" };
        builder.clauses.push(format!("timestamp {op} ?"));
        builder
            .values
            .push(crate::database::types::Value::Real(high));
    }
    let sql = format!(
        "SELECT kind,timestamp,outcome,failover,duration_ms,ttfb_ms,upstream_duration_ms,upstream_ttfb_ms,request_purpose,endpoint_id,\
                effective_model,usage_present,input_tokens,output_tokens,\
                cache_read_input_tokens,cache_creation_input_tokens,reasoning_tokens,\
                uncached_input_tokens,processed_input_tokens,processed_total_tokens,\
                token_accounting_semantics,token_accounting_quality,output_span_ms,upstream_model,output_speed_tokens,\
                phase,cache_read_state,cache_read_reason \
         FROM runtime_events{} ORDER BY timestamp ASC,seq ASC",
        builder.where_sql()
    );
    let mut statement = transaction.prepare(&sql)?;
    let mut rows = statement.query(params_from_iter(builder.values.iter()))?;
    while let Some(row) = rows.next()? {
        let kind: String = row.get(0)?;
        if kind == "client" && row.get::<_, Option<String>>(25)?.as_deref() == Some("completed") {
            let state = super::decode_projection_enum::<CacheReadState>(row.get(26)?)
                .unwrap_or(CacheReadState::Unknown);
            let reason = super::decode_projection_enum::<CacheReadReason>(row.get(27)?);
            cache_read.add(state, reason, 1);
        }
        let trend_row = TrendRow {
            kind,
            timestamp: row.get(1)?,
            outcome: row.get(2)?,
            failover: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
            duration_ms: row.get(4)?,
            ttfb_ms: row.get(5)?,
            output_span_ms: row.get(22)?,
            output_speed_tokens: row.get(24)?,
            request_purpose: row.get(8)?,
            endpoint_id: row.get(9)?,
            effective_model: row.get(10)?,
            upstream_model: row.get(23)?,
            usage_present: row.get::<_, Option<i64>>(11)?.unwrap_or(0),
            input_tokens: row.get(12)?,
            output_tokens: row.get(13)?,
            cache_read_input_tokens: row.get(14)?,
            cache_creation_input_tokens: row.get(15)?,
            reasoning_tokens: row.get(16)?,
            uncached_input_tokens: row.get(17)?,
            processed_input_tokens: row.get(18)?,
            processed_total_tokens: row.get(19)?,
            token_accounting_semantics: row.get(20)?,
            token_accounting_quality: row.get(21)?,
        };
        let bucket = bucket_start(trend_row.timestamp, bucket_seconds);
        if let Some(accumulator) = buckets.get_mut(&bucket) {
            accumulator.add(&trend_row, prices);
        }
        totals.add(&trend_row, prices);
    }
    Ok(())
}

struct StitchedTrendResult {
    points: Vec<TrendPoint>,
    totals: TrendPoint,
    cache_read: CacheReadStatistics,
    rollup_used: bool,
}

#[allow(clippy::too_many_arguments)]
fn try_stitched_hourly_rollup(
    transaction: &Transaction<'_>,
    filters: &RuntimeFilter,
    bucket_seconds: i64,
    point_count: usize,
    from: f64,
    to: f64,
    explicit_snapshot: bool,
    snapshot: &HistorySnapshot,
    prices: &PriceCatalog,
) -> QueryResult<Option<StitchedTrendResult>> {
    let only_time_filters = filters.reporting_aliases.is_empty()
        && filters.inbound_token_id.is_none()
        && !filters.has_agent_filter()
        && filters.kind.is_none()
        && filters.outcome.is_none()
        && filters.client_kind.is_none()
        && filters.client_variant.is_none()
        && filters.agent_role.is_none()
        && filters.agent_name.is_none()
        && filters.parent_thread_id.is_none()
        && filters.parent_turn_id.is_none()
        && filters.root_turn_id.is_none()
        && filters.request_purpose.is_none()
        && filters.request_id.is_none()
        && filters.endpoint_id.is_none()
        && filters.model.is_none()
        && filters.project_id.is_none()
        && filters.project_name.is_none()
        && filters.session_id.is_none()
        && filters.failure_kind.is_none()
        && filters.failure_phase.is_none();
    if !only_time_filters || explicit_snapshot || bucket_seconds % 3_600 != 0 {
        return Ok(None);
    }
    let eff_from = filters.from.unwrap_or(from);
    let eff_to = filters.to.unwrap_or(to);
    if eff_to <= eff_from {
        return Ok(None);
    }
    if meta_i64(transaction, "hourly_rollup_rebuild_requested")?.unwrap_or(0) != 0
        || meta_i64(transaction, "projection_backfill_complete")?.unwrap_or(0) == 0
        || meta_i64(transaction, "rollup_cache_stats")?.unwrap_or(0) != 1
    {
        return Ok(None);
    }
    let generation = meta_i64(transaction, "hourly_rollup_history_generation")?.unwrap_or(-1);
    if generation != snapshot.history_generation {
        return Ok(None);
    }

    // Complete interior hours strictly inside [eff_from, eff_to).
    // Note: detail queries use `timestamp >= eff_from AND timestamp <= eff_to`.
    // When `eff_to` lands exactly on an hour boundary `H`, any event with
    // exact `timestamp == H` is included by `<= eff_to`, so `H` is scanned as
    // a point tail `[H, H]` when `eff_to == H as f64`.
    let first_full_hour = ((eff_from / 3_600.0).ceil() as i64).saturating_mul(3_600);
    let last_full_hour_end = ((eff_to / 3_600.0).floor() as i64).saturating_mul(3_600);
    if last_full_hour_end <= first_full_hour {
        return Ok(None);
    }

    let dirty_hours = load_dirty_hours(transaction, first_full_hour, last_full_hour_end)?;
    let rollups = load_hourly_rollups(transaction, first_full_hour, last_full_hour_end, snapshot)?;

    let mut buckets = BTreeMap::<i64, TrendAccumulator>::new();
    let first_bucket = bucket_start(from, bucket_seconds);
    for index in 0..point_count {
        buckets.insert(
            first_bucket.saturating_add((index as i64).saturating_mul(bucket_seconds)),
            TrendAccumulator::default(),
        );
    }
    let mut totals = TrendAccumulator::default();
    let mut cache_read = CacheReadStatistics::default();

    let by_hour = rollups
        .into_iter()
        .map(|r| (r.bucket_start, r))
        .collect::<HashMap<_, _>>();

    // Partition [first_full_hour, last_full_hour_end) into clean hours vs fallback raw hours.
    let mut raw_hour_ranges: Vec<(i64, i64)> = Vec::new();
    let mut clean_hours_used = 0usize;
    let mut total_full_hours = 0usize;
    let mut hour = first_full_hour;
    while hour < last_full_hour_end {
        total_full_hours += 1;
        let next_hour = hour.saturating_add(3_600);
        if dirty_hours.contains(&hour) {
            push_coalesced_range(&mut raw_hour_ranges, hour, next_hour);
        } else if let Some(rollup) = by_hour.get(&hour) {
            if rollup.cost_price_revision != prices.revision {
                push_coalesced_range(&mut raw_hour_ranges, hour, next_hour);
            } else {
                let acc = rollup.to_accumulator();
                let target_bucket = bucket_start(hour as f64, bucket_seconds);
                if let Some(dest) = buckets.get_mut(&target_bucket) {
                    dest.merge_from(&acc);
                }
                totals.merge_from(&acc);
                rollup.add_cache_stats(&mut cache_read);
                clean_hours_used += 1;
            }
        } else {
            // Empty clean hour (deleted when 0 events): contributes 0 to accumulators.
            clean_hours_used += 1;
        }
        hour = next_hour;
    }

    if clean_hours_used == 0 {
        return Ok(None);
    }

    // 1. Leading partial hour: [eff_from, first_full_hour)
    if eff_from < first_full_hour as f64 {
        scan_detail_range(
            transaction,
            filters,
            snapshot,
            Some(eff_from),
            true,
            Some(first_full_hour as f64),
            false,
            bucket_seconds,
            prices,
            &mut buckets,
            &mut totals,
            &mut cache_read,
        )?;
    }

    // 2. Any dirty or price-mismatched interior hour ranges: [h_start, h_end)
    for (h_start, h_end) in &raw_hour_ranges {
        scan_detail_range(
            transaction,
            filters,
            snapshot,
            Some(*h_start as f64),
            true,
            Some(*h_end as f64),
            false,
            bucket_seconds,
            prices,
            &mut buckets,
            &mut totals,
            &mut cache_read,
        )?;
    }

    // 3. Trailing partial hour (or exact boundary `timestamp == last_full_hour_end` because detail SQL uses `<= eff_to`):
    // [last_full_hour_end, eff_to]
    scan_detail_range(
        transaction,
        filters,
        snapshot,
        Some(last_full_hour_end as f64),
        true,
        Some(eff_to),
        true,
        bucket_seconds,
        prices,
        &mut buckets,
        &mut totals,
        &mut cache_read,
    )?;

    let points = buckets
        .into_iter()
        .map(|(start, accumulator)| {
            accumulator.finish(
                start as f64,
                start.saturating_add(bucket_seconds) as f64,
                prices,
            )
        })
        .collect();
    let totals = totals.finish(from, to, prices);
    let pure_aligned_clean = eff_from == first_full_hour as f64
        && eff_to == last_full_hour_end as f64
        && raw_hour_ranges.is_empty()
        && clean_hours_used == total_full_hours;
    // Mark `rollup_used = true` whenever clean hourly rollups accelerated the query.
    let _ = pure_aligned_clean;
    Ok(Some(StitchedTrendResult {
        points,
        totals,
        cache_read,
        rollup_used: true,
    }))
}

fn push_coalesced_range(ranges: &mut Vec<(i64, i64)>, start: i64, end: i64) {
    if let Some(last) = ranges.last_mut()
        && last.1 == start
    {
        last.1 = end;
        return;
    }
    ranges.push((start, end));
}

fn load_dirty_hours(
    transaction: &Transaction<'_>,
    from_hour: i64,
    to_hour: i64,
) -> QueryResult<HashSet<i64>> {
    let mut stmt = transaction.prepare(
        "SELECT bucket_start FROM runtime_hourly_rollup_dirty \
         WHERE bucket_start >= ?1 AND bucket_start < ?2",
    )?;
    let rows = stmt.query_map((from_hour, to_hour), |row| row.get::<_, i64>(0))?;
    Ok(rows.collect::<Result<HashSet<_>, _>>()?)
}

#[derive(Clone)]
struct HourlyRollup {
    bucket_start: i64,
    max_seq: i64,
    client_requests: i64,
    client_successes: i64,
    client_failures: i64,
    client_cancelled: i64,
    client_unknown_results: i64,
    failovers: i64,
    failover_terminal_requests: i64,
    failover_recovered_requests: i64,
    upstream_attempts: i64,
    upstream_successes: i64,
    upstream_failures: i64,
    duration_ms_sum: i64,
    duration_count: i64,
    duration_slow_count: i64,
    duration_critical_count: i64,
    ttfb_ms_sum: i64,
    ttfb_count: i64,
    ttfb_slow_count: i64,
    ttfb_critical_count: i64,
    tokens: TokenMetrics,
    cache_read_token_numerator: i64,
    cache_read_token_denominator: i64,
    cost_unknown_accounting_requests: i64,
    cost_numerator: i64,
    cost_priced_requests: i64,
    cost_unpriced_requests: i64,
    cost_unknown_requests: i64,
    cost_price_revision: Option<i64>,
    output_generation_tokens: i64,
    output_generation_ms: i64,
    output_generation_requests: i64,
    cache_stat_hit_requests: i64,
    cache_stat_miss_requests: i64,
    cache_stat_unknown_requests: i64,
    cache_stat_pending_requests: i64,
    cache_stat_not_applicable_requests: i64,
    cache_stat_applicability_unknown_requests: i64,
}

impl HourlyRollup {
    fn to_accumulator(&self) -> TrendAccumulator {
        let semantics = (!self.tokens.token_accounting_semantics.is_empty())
            .then(|| self.tokens.token_accounting_semantics.clone());
        let quality = (!self.tokens.token_accounting_quality.is_empty())
            .then(|| self.tokens.token_accounting_quality.clone());
        TrendAccumulator {
            client_requests: self.client_requests,
            client_successes: self.client_successes,
            client_failures: self.client_failures,
            client_cancelled: self.client_cancelled,
            client_unknown_results: self.client_unknown_results,
            failovers: self.failovers,
            failover_terminal_requests: self.failover_terminal_requests,
            failover_recovered_requests: self.failover_recovered_requests,
            upstream_attempts: self.upstream_attempts,
            upstream_successes: self.upstream_successes,
            upstream_failures: self.upstream_failures,
            tokens: TokenAccumulator {
                metrics: self.tokens.clone(),
                cache_read_token_numerator: self.cache_read_token_numerator as i128,
                cache_read_token_denominator: self.cache_read_token_denominator as i128,
                semantics,
                quality,
            },
            output_speed: OutputSpeedTotals {
                tokens: self.output_generation_tokens,
                generation_ms: self.output_generation_ms,
                requests: self.output_generation_requests,
            },
            ttfb: LatencyAccumulator {
                sum_ms: self.ttfb_ms_sum,
                observed_requests: self.ttfb_count,
                slow_requests: self.ttfb_slow_count,
                critical_requests: self.ttfb_critical_count,
            },
            duration: LatencyAccumulator {
                sum_ms: self.duration_ms_sum,
                observed_requests: self.duration_count,
                slow_requests: self.duration_slow_count,
                critical_requests: self.duration_critical_count,
            },
            cost: CostAccumulator {
                cost_numerator: self.cost_numerator as i128,
                priced_requests: self.cost_priced_requests,
                unpriced_requests: self.cost_unpriced_requests,
                unknown_accounting_requests: self
                    .cost_unknown_requests
                    .max(self.cost_unknown_accounting_requests),
            },
        }
    }

    fn add_cache_stats(&self, dest: &mut CacheReadStatistics) {
        if self.cache_stat_hit_requests > 0 {
            dest.add(CacheReadState::Hit, None, self.cache_stat_hit_requests);
        }
        if self.cache_stat_miss_requests > 0 {
            dest.add(CacheReadState::Miss, None, self.cache_stat_miss_requests);
        }
        if self.cache_stat_pending_requests > 0 {
            dest.add(
                CacheReadState::Pending,
                None,
                self.cache_stat_pending_requests,
            );
        }
        if self.cache_stat_not_applicable_requests > 0 {
            dest.add(
                CacheReadState::NotApplicable,
                None,
                self.cache_stat_not_applicable_requests,
            );
        }
        if self.cache_stat_applicability_unknown_requests > 0 {
            dest.add(
                CacheReadState::Unknown,
                Some(CacheReadReason::UnknownApplicability),
                self.cache_stat_applicability_unknown_requests,
            );
        }
        if self.cache_stat_unknown_requests > 0 {
            dest.add(
                CacheReadState::Unknown,
                Some(CacheReadReason::Unreported),
                self.cache_stat_unknown_requests,
            );
        }
    }
}

fn load_hourly_rollups(
    transaction: &Transaction<'_>,
    from_hour: i64,
    to_hour: i64,
    snapshot: &HistorySnapshot,
) -> QueryResult<Vec<HourlyRollup>> {
    let mut statement = transaction.prepare(
        "SELECT bucket_start,max_seq,client_requests,client_successes,\
                client_failures,client_cancelled,client_unknown_results,failovers,\
                failover_terminal_requests,failover_recovered_requests,upstream_attempts,\
                upstream_successes,upstream_failures,duration_ms_sum,duration_count,\
                duration_slow_count,duration_critical_count,ttfb_ms_sum,ttfb_count,\
                ttfb_slow_count,ttfb_critical_count,input_tokens,output_tokens,cache_read_input_tokens,\
                cache_creation_input_tokens,reasoning_tokens,uncached_input_tokens,\
                processed_input_tokens,processed_total_tokens,usage_present_requests,\
                accounting_known_requests,accounting_unknown_requests,\
                cache_read_reported_requests,cache_read_hit_requests,cache_eligible_requests,\
                cache_unknown_requests,cache_read_token_numerator,cache_read_token_denominator,\
                input_tokens_present,output_tokens_present,cache_read_input_tokens_present,\
                cache_creation_input_tokens_present,reasoning_tokens_present,\
                cost_unknown_accounting_requests,\
                cost_numerator,cost_priced_requests,cost_unpriced_requests,cost_unknown_requests,\
                cost_price_revision,output_generation_tokens,output_generation_ms,\
                output_generation_requests,token_accounting_semantics,token_accounting_quality,\
                cache_stat_hit_requests,cache_stat_miss_requests,cache_stat_unknown_requests,\
                cache_stat_pending_requests,cache_stat_not_applicable_requests,\
                cache_stat_applicability_unknown_requests \
         FROM runtime_hourly_rollups WHERE bucket_start>=?1 AND bucket_end<=?2 \
         ORDER BY bucket_start ASC",
    )?;
    let rows = statement.query_map((from_hour, to_hour), |row| {
        Ok(HourlyRollup {
            bucket_start: row.get(0)?,
            max_seq: row.get(1)?,
            client_requests: row.get(2)?,
            client_successes: row.get(3)?,
            client_failures: row.get(4)?,
            client_cancelled: row.get(5)?,
            client_unknown_results: row.get(6)?,
            failovers: row.get(7)?,
            failover_terminal_requests: row.get(8)?,
            failover_recovered_requests: row.get(9)?,
            upstream_attempts: row.get(10)?,
            upstream_successes: row.get(11)?,
            upstream_failures: row.get(12)?,
            duration_ms_sum: row.get(13)?,
            duration_count: row.get(14)?,
            duration_slow_count: row.get(15)?,
            duration_critical_count: row.get(16)?,
            ttfb_ms_sum: row.get(17)?,
            ttfb_count: row.get(18)?,
            ttfb_slow_count: row.get(19)?,
            ttfb_critical_count: row.get(20)?,
            tokens: TokenMetrics {
                input_tokens: row.get(21)?,
                output_tokens: row.get(22)?,
                cache_read_input_tokens: row.get(23)?,
                cache_creation_input_tokens: row.get(24)?,
                reasoning_tokens: row.get(25)?,
                uncached_input_tokens: row.get(26)?,
                processed_input_tokens: row.get(27)?,
                processed_total_tokens: row.get(28)?,
                total_tokens: 0,
                observed_requests: row.get(29)?,
                accounting_known_requests: row.get(30)?,
                accounting_unknown_requests: row.get(31)?,
                cache_read_reported_requests: row.get(32)?,
                cache_read_hit_requests: row.get(33)?,
                cache_read_token_eligible_requests: row.get(34)?,
                cache_read_token_unknown_requests: row.get(35)?,
                cache_read_token_rate: None,
                cache_read_request_rate: None,
                token_accounting_semantics: row.get(52)?,
                token_accounting_quality: row.get(53)?,
                usage_field_presence: UsageFieldPresence {
                    input_tokens: row.get(38)?,
                    output_tokens: row.get(39)?,
                    cache_read_input_tokens: row.get(40)?,
                    cache_creation_input_tokens: row.get(41)?,
                    reasoning_tokens: row.get(42)?,
                },
            },
            cache_read_token_numerator: row.get(36)?,
            cache_read_token_denominator: row.get(37)?,
            cost_unknown_accounting_requests: row.get(43)?,
            cost_numerator: row.get(44)?,
            cost_priced_requests: row.get(45)?,
            cost_unpriced_requests: row.get(46)?,
            cost_unknown_requests: row.get(47)?,
            cost_price_revision: row.get(48)?,
            output_generation_tokens: row.get(49)?,
            output_generation_ms: row.get(50)?,
            output_generation_requests: row.get(51)?,
            cache_stat_hit_requests: row.get(54)?,
            cache_stat_miss_requests: row.get(55)?,
            cache_stat_unknown_requests: row.get(56)?,
            cache_stat_pending_requests: row.get(57)?,
            cache_stat_not_applicable_requests: row.get(58)?,
            cache_stat_applicability_unknown_requests: row.get(59)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        let row = row?;
        if row.max_seq > 0 && row.max_seq <= snapshot.snapshot_seq {
            out.push(row);
        }
    }
    Ok(out)
}

fn bucket_start(timestamp: f64, seconds: i64) -> i64 {
    (timestamp / seconds as f64).floor() as i64 * seconds
}

fn trend_bucket_count(from: f64, to: f64, seconds: i64) -> QueryResult<usize> {
    let first = bucket_start(from, seconds);
    let end_bucket = ((to / seconds as f64).ceil() as i64).saturating_mul(seconds);
    let count = end_bucket
        .saturating_sub(first)
        .checked_div(seconds)
        .unwrap_or(0)
        .max(1);
    usize::try_from(count)
        .map_err(|_| RuntimeQueryError::InvalidInput("trend range is too large".into()))
}

/// Select a chart bucket that always fits the bounded response contract.
fn choose_trend_bucket(
    from: f64,
    to: f64,
    requested_seconds: i64,
) -> QueryResult<(i64, TrendGranularity)> {
    let requested_seconds = requested_seconds.max(3_600);
    if trend_bucket_count(from, to, requested_seconds)? <= MAX_TREND_POINTS {
        return Ok((
            requested_seconds,
            match requested_seconds {
                3_600 => TrendGranularity::Hour,
                86_400 => TrendGranularity::Day,
                _ => TrendGranularity::MultiDay,
            },
        ));
    }

    let mut days = (requested_seconds / 86_400).max(1);
    loop {
        let seconds = days
            .checked_mul(86_400)
            .ok_or_else(|| RuntimeQueryError::InvalidInput("trend range is too large".into()))?;
        if trend_bucket_count(from, to, seconds)? <= MAX_TREND_POINTS {
            return Ok((
                seconds,
                if days == 1 {
                    TrendGranularity::Day
                } else {
                    TrendGranularity::MultiDay
                },
            ));
        }
        days = days
            .checked_add(1)
            .ok_or_else(|| RuntimeQueryError::InvalidInput("trend range is too large".into()))?;
    }
}
