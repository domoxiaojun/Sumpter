//! Runtime query analytics domain.

use super::facets_queries::analytics_facets_for_filter;

use crate::database::params_from_iter;

use super::csv_values;

use super::{
    API_VERSION, AnalyticsAppliedFilters, AnalyticsDimensionRow, AnalyticsSummary, BTreeMap,
    Connection, HashMap, Path, QueryResult, RuntimeFilter, RuntimeQueryError, SqlFilter,
    TokenAccumulator, TokenMetrics, ToolCallRow, Transaction, TransactionBehavior, TrendRow,
    analytics_client_builder, analytics_upstream_builder, history_snapshot,
    merge_range_lower_bound, ratio, read_connection, require_projection,
};

pub fn analytics(
    path: &Path,
    range: &str,
    filter: &RuntimeFilter,
) -> QueryResult<AnalyticsSummary> {
    let mut connection = read_connection(path)?;
    analytics_on(&mut connection, range, filter)
}

pub fn analytics_on(
    connection: &mut Connection,
    range: &str,
    filter: &RuntimeFilter,
) -> QueryResult<AnalyticsSummary> {
    analytics_view_on(connection, range, filter, false)
}

/// Diagnostic boards do not need project/session pickers or identity tables.
/// The default analytics endpoint retains its complete compatibility shape.
pub fn analytics_view(
    path: &Path,
    range: &str,
    filter: &RuntimeFilter,
    diagnostics_only: bool,
) -> QueryResult<AnalyticsSummary> {
    let mut connection = read_connection(path)?;
    analytics_view_on(&mut connection, range, filter, diagnostics_only)
}

pub fn analytics_view_on(
    connection: &mut Connection,
    range: &str,
    filter: &RuntimeFilter,
    diagnostics_only: bool,
) -> QueryResult<AnalyticsSummary> {
    let now = current_apple_timestamp();
    let from = match range {
        "1h" => Some(now - 3_600.0),
        "24h" => Some(now - 86_400.0),
        // HTTP callers may provide a local-midnight `from`; when they do not,
        // use a deterministic UTC calendar-day boundary rather than querying
        // the entire database.
        "today" => Some(utc_today_start(now)),
        "7d" => Some(now - 7.0 * 86_400.0),
        "30d" => Some(now - 30.0 * 86_400.0),
        "all" => None,
        _ => {
            return Err(RuntimeQueryError::InvalidInput(
                "range must be today, 1h, 24h, 7d, 30d, or all".into(),
            ));
        }
    };
    let mut filters = filter.normalized()?;
    filters.from = merge_range_lower_bound(range, filters.from, from);
    filters.to = Some(filters.to.map_or(now, |value| value.min(now)));
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
    require_projection(&transaction)?;
    let snapshot = history_snapshot(&transaction, None, None, None)?;
    let client_builder = analytics_client_builder(&filters, &snapshot);
    let client_where_sql = client_builder.where_sql();
    let aggregate_sql = format!(
        "SELECT COUNT(*),\
           SUM(CASE WHEN outcome='succeeded' THEN 1 ELSE 0 END),\
           SUM(CASE WHEN outcome='failed' THEN 1 ELSE 0 END),\
           SUM(CASE WHEN outcome='cancelled' THEN 1 ELSE 0 END),\
           SUM(CASE WHEN failover=1 THEN 1 ELSE 0 END),\
           AVG(CASE WHEN duration_ms>=0 THEN duration_ms END),\
           AVG(CASE WHEN ttfb_ms>=0 THEN ttfb_ms END),\
           SUM(CASE WHEN duration_ms<1000 THEN 1 ELSE 0 END),\
           SUM(CASE WHEN duration_ms>=1000 AND duration_ms<3000 THEN 1 ELSE 0 END),\
           SUM(CASE WHEN duration_ms>=3000 AND duration_ms<6000 THEN 1 ELSE 0 END),\
           SUM(CASE WHEN duration_ms>=6000 THEN 1 ELSE 0 END),\
           SUM(CASE WHEN codex_metadata_present=1 THEN 1 ELSE 0 END),\
           SUM(CASE WHEN attribution_scope='internal_feature' THEN 1 ELSE 0 END)\
         FROM runtime_events{client_where_sql}"
    );
    let (
        client_requests,
        client_successes,
        client_failures,
        client_cancelled,
        failovers,
        average_duration_ms,
        average_ttfb_ms,
        latency_under_1s,
        latency_1s_to_3s,
        latency_3s_to_6s,
        latency_over_6s,
        codex_metadata_present,
        internal_feature_requests,
    ) = transaction.query_row(
        &aggregate_sql,
        params_from_iter(client_builder.values.iter()),
        |row| {
            Ok((
                row.get::<_, Option<i64>>(0)?.unwrap_or(0),
                row.get::<_, Option<i64>>(1)?.unwrap_or(0),
                row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                row.get::<_, Option<i64>>(4)?.unwrap_or(0),
                row.get::<_, Option<f64>>(5)?,
                row.get::<_, Option<f64>>(6)?,
                row.get::<_, Option<i64>>(7)?.unwrap_or(0),
                row.get::<_, Option<i64>>(8)?.unwrap_or(0),
                row.get::<_, Option<i64>>(9)?.unwrap_or(0),
                row.get::<_, Option<i64>>(10)?.unwrap_or(0),
                row.get::<_, Option<i64>>(11)?.unwrap_or(0),
                row.get::<_, Option<i64>>(12)?.unwrap_or(0),
            ))
        },
    )?;
    let upstream_builder = analytics_upstream_builder(&filters, &snapshot);
    let upstream_sql = format!(
        "SELECT COUNT(*),SUM(CASE WHEN outcome='succeeded' THEN 1 ELSE 0 END),\
                SUM(CASE WHEN outcome='failed' THEN 1 ELSE 0 END)\
         FROM runtime_events{}",
        upstream_builder.where_sql()
    );
    let (upstream_attempts, upstream_successes, upstream_failures) = transaction.query_row(
        &upstream_sql,
        params_from_iter(upstream_builder.values.iter()),
        |row| {
            Ok((
                row.get::<_, Option<i64>>(0)?.unwrap_or(0),
                row.get::<_, Option<i64>>(1)?.unwrap_or(0),
                row.get::<_, Option<i64>>(2)?.unwrap_or(0),
            ))
        },
    )?;
    let codex_requests = codex_request_statistics(&transaction, &client_builder)?;
    let output_speed = output_speed_totals(&transaction, &client_builder)?;
    let token_usage = analytics_token_metrics(&transaction, &client_builder)?;
    let cache_read = cache_read_statistics(&transaction, &client_builder)?;
    let upstream_cache_read = cache_read_statistics(&transaction, &upstream_builder)?;
    let dimensions = AnalyticsDimensions {
        endpoints: if diagnostics_only {
            Vec::new()
        } else {
            endpoint_dimensions(&transaction, &client_builder, &upstream_builder)?
        },
        models: analytics_dimension(
            &transaction,
            &client_builder,
            "COALESCE(effective_model,client_model,upstream_model,'unrecorded')",
            Some("kind='client'"),
        )?,
        request_kinds: analytics_dimension(
            &transaction,
            &client_builder,
            "COALESCE(request_kind,'unrecorded')",
            None,
        )?,
        client_variants: if diagnostics_only {
            Vec::new()
        } else {
            analytics_dimension(
                &transaction,
                &client_builder,
                "COALESCE(client_variant,'unknown')",
                None,
            )?
        },
        agent_roles: if diagnostics_only {
            Vec::new()
        } else {
            analytics_dimension(
                &transaction,
                &client_builder,
                "COALESCE(agent_role,'unknown')",
                None,
            )?
        },
        agent_names: if diagnostics_only {
            Vec::new()
        } else {
            analytics_dimension(
                &transaction,
                &client_builder,
                "COALESCE(agent_name,'unknown')",
                None,
            )?
        },
        parent_threads: if diagnostics_only {
            Vec::new()
        } else {
            analytics_dimension(
                &transaction,
                &client_builder,
                "COALESCE(parent_thread_id,'unknown')",
                None,
            )?
        },
        parent_turns: if diagnostics_only {
            Vec::new()
        } else {
            analytics_dimension(
                &transaction,
                &client_builder,
                "COALESCE(parent_turn_id,'unknown')",
                None,
            )?
        },
        root_turns: if diagnostics_only {
            Vec::new()
        } else {
            analytics_dimension(
                &transaction,
                &client_builder,
                "COALESCE(root_turn_id,'unknown')",
                None,
            )?
        },
        client_kinds: if diagnostics_only {
            Vec::new()
        } else {
            analytics_dimension(
                &transaction,
                &client_builder,
                &format!(
                    "COALESCE({},'unrecorded_client')",
                    filters.reported_client_expression()
                ),
                Some("kind='client'"),
            )?
        },
        request_purposes: analytics_dimension(
            &transaction,
            &client_builder,
            "COALESCE(request_purpose,'unrecorded')",
            Some("kind='client'"),
        )?,
        feature_rules: analytics_dimension(
            &transaction,
            &client_builder,
            "COALESCE(feature_rule_id,'none')",
            Some("kind='client'"),
        )?,
        protocol_routes: analytics_dimension(
            &transaction,
            &client_builder,
            "COALESCE(source_format,'unrecorded') || '->' || \
             COALESCE(target_format,'unrecorded') || ':' || COALESCE(route_mode,'unrecorded')",
            Some("kind='client'"),
        )?,
        failure_kinds: analytics_dimension(
            &transaction,
            &client_builder,
            "COALESCE(failure_kind,'unclassified')",
            Some("outcome='failed'"),
        )?,
        failure_phases: analytics_dimension(
            &transaction,
            &client_builder,
            "COALESCE(failure_phase,'unclassified')",
            Some("outcome='failed'"),
        )?,
        upstream_statuses: analytics_dimension(
            &transaction,
            &upstream_builder,
            "COALESCE(CAST(upstream_status_code AS TEXT),'none')",
            Some("kind='upstream'"),
        )?,
        stream_terminals: analytics_dimension(
            &transaction,
            &client_builder,
            "COALESCE(stream_terminal,'unobserved')",
            Some("kind='client'"),
        )?,
        projects: if diagnostics_only {
            Vec::new()
        } else {
            analytics_dimension(
                &transaction,
                &client_builder,
                "COALESCE(project_name,project_id,'unidentified_project')",
                Some(
                    "kind='client' AND COALESCE(attribution_scope,'unknown') != 'internal_feature'",
                ),
            )?
        },
        internal_features: analytics_dimension(
            &transaction,
            &client_builder,
            "COALESCE(codex_thread_class,'unknown')",
            Some("kind='client' AND attribution_scope='internal_feature'"),
        )?,
        sessions: if diagnostics_only {
            Vec::new()
        } else {
            analytics_dimension(
                &transaction,
                &client_builder,
                "COALESCE(session_key,'unidentified_session')",
                Some("kind='client'"),
            )?
        },
    };
    let facets = if diagnostics_only {
        super::AnalyticsFacets::default()
    } else {
        analytics_facets_for_filter(&transaction, &filters, &snapshot)?
    };
    let tool_calls = analytics_tool_calls(&transaction, &client_builder)?;
    transaction.commit()?;
    let completed = client_successes
        .saturating_add(client_failures)
        .saturating_add(client_cancelled);
    Ok(AnalyticsSummary {
        codex_requests,
        cache_read,
        upstream_cache_read,
        api_version: API_VERSION,
        range: range.to_owned(),
        // Report the effective lower bound after applying the caller's
        // explicit local-midnight filter and the range guard.
        from: filters.from,
        to: Some(now),
        client_requests,
        client_successes,
        client_failures,
        client_cancelled,
        client_pending: client_requests.saturating_sub(completed),
        client_success_rate: ratio(client_successes as i128, completed as i128)
            .map(|value| value * 100.0),
        upstream_attempts,
        upstream_successes,
        upstream_failures,
        failovers,
        average_duration_ms,
        average_ttfb_ms,
        output_tokens_per_second: output_speed.rate(),
        output_speed_requests: output_speed.requests,
        latency_buckets: BTreeMap::from([
            ("under1s".into(), latency_under_1s),
            ("from1sTo3s".into(), latency_1s_to_3s),
            ("from3sTo6s".into(), latency_3s_to_6s),
            ("over6s".into(), latency_over_6s),
        ]),
        token_usage,
        endpoints: dimensions.endpoints,
        models: dimensions.models,
        client_kinds: dimensions.client_kinds,
        request_kinds: dimensions.request_kinds,
        client_variants: dimensions.client_variants,
        agent_roles: dimensions.agent_roles,
        agent_names: dimensions.agent_names,
        parent_threads: dimensions.parent_threads,
        parent_turns: dimensions.parent_turns,
        root_turns: dimensions.root_turns,

        request_purposes: dimensions.request_purposes,
        feature_rules: dimensions.feature_rules,
        protocol_routes: dimensions.protocol_routes,
        failure_kinds: dimensions.failure_kinds,
        failure_phases: dimensions.failure_phases,
        upstream_statuses: dimensions.upstream_statuses,
        stream_terminals: dimensions.stream_terminals,
        projects: dimensions.projects,
        sessions: dimensions.sessions,
        tool_calls,
        codex_metadata_present,
        internal_feature_requests,
        internal_features: dimensions.internal_features,
        facets,
        skipped_events: 0,
        truncated: false,
        filters_applied: true,
        filter_warning: None,
        applied_filters: AnalyticsAppliedFilters {
            inbound_token_id: filters.inbound_token_id.clone(),
            request_kind: filters.request_kind.clone(),
            client_kind: filters.client_kind.clone(),
            client_variant: filters.client_variant.clone(),
            agent_role: filters.agent_role.clone(),
            agent_name: filters.agent_name.clone(),
            parent_thread_id: filters.parent_thread_id.clone(),
            parent_turn_id: filters.parent_turn_id.clone(),
            root_turn_id: filters.root_turn_id.clone(),
            endpoint_id: filters.endpoint_id.clone(),
            project_id: filters.project_id.clone(),
            project: filters.project_name.clone(),
            session_id: filters.session_id.clone(),
        },
    })
}

pub(super) fn cache_read_statistics(
    connection: &Connection,
    builder: &SqlFilter,
) -> QueryResult<sumpter_core::cache_read::CacheReadStatistics> {
    use sumpter_core::cache_read::{CacheReadState, CacheReadStatistics};
    let sql = format!(
        "SELECT cache_read_state,cache_read_reason,COUNT(*) FROM runtime_events{} AND phase='completed' GROUP BY cache_read_state,cache_read_reason",
        builder.where_sql()
    );
    let mut statement = connection.prepare(&sql)?;
    let mut rows = statement.query(params_from_iter(builder.values.iter()))?;
    let mut stats = CacheReadStatistics::default();
    while let Some(row) = rows.next()? {
        stats.add(
            super::decode_projection_enum(row.get(0)?).unwrap_or(CacheReadState::Unknown),
            super::decode_projection_enum(row.get(1)?),
            row.get(2)?,
        );
    }
    Ok(stats)
}

struct AnalyticsDimensions {
    request_kinds: Vec<AnalyticsDimensionRow>,
    endpoints: Vec<AnalyticsDimensionRow>,
    models: Vec<AnalyticsDimensionRow>,
    client_kinds: Vec<AnalyticsDimensionRow>,
    client_variants: Vec<AnalyticsDimensionRow>,
    agent_roles: Vec<AnalyticsDimensionRow>,
    agent_names: Vec<AnalyticsDimensionRow>,
    parent_threads: Vec<AnalyticsDimensionRow>,
    parent_turns: Vec<AnalyticsDimensionRow>,
    root_turns: Vec<AnalyticsDimensionRow>,

    request_purposes: Vec<AnalyticsDimensionRow>,
    feature_rules: Vec<AnalyticsDimensionRow>,
    protocol_routes: Vec<AnalyticsDimensionRow>,
    failure_kinds: Vec<AnalyticsDimensionRow>,
    failure_phases: Vec<AnalyticsDimensionRow>,
    upstream_statuses: Vec<AnalyticsDimensionRow>,
    stream_terminals: Vec<AnalyticsDimensionRow>,
    projects: Vec<AnalyticsDimensionRow>,
    internal_features: Vec<AnalyticsDimensionRow>,
    sessions: Vec<AnalyticsDimensionRow>,
}

#[derive(Debug, Clone)]
struct EndpointProjectionRow {
    request_id: Option<String>,
    outcome: Option<String>,
    endpoint_id: Option<String>,
    endpoint_name: Option<String>,
    failover: i64,
    duration_ms: Option<i64>,
    ttfb_ms: Option<i64>,
    output_span_ms: Option<i64>,
    output_speed_tokens: Option<i64>,
    request_purpose: Option<String>,
    usage_present: i64,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_input_tokens: Option<i64>,
    cache_creation_input_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
    uncached_input_tokens: Option<i64>,
    processed_input_tokens: Option<i64>,
    processed_total_tokens: Option<i64>,
    token_accounting_semantics: Option<String>,
    token_accounting_quality: Option<String>,
}

#[derive(Default)]
struct EndpointAccumulator {
    attempts: i64,
    successes: i64,
    failures: i64,
    cancelled: i64,
    failovers: i64,
    tokens: TokenAccumulator,
    output_speed: super::OutputSpeedTotals,
}

impl EndpointAccumulator {
    fn add_attempt(&mut self, row: &EndpointProjectionRow) {
        self.attempts = self.attempts.saturating_add(1);
        match row.outcome.as_deref() {
            Some("succeeded") => self.successes = self.successes.saturating_add(1),
            Some("failed") => self.failures = self.failures.saturating_add(1),
            Some("cancelled") => self.cancelled = self.cancelled.saturating_add(1),
            _ => {}
        }
        self.failovers = self.failovers.saturating_add(i64::from(row.failover != 0));
    }

    fn add_tokens(&mut self, row: &EndpointProjectionRow) {
        self.tokens.add(&TrendRow {
            kind: "client".into(),
            timestamp: 0.0,
            outcome: row.outcome.clone(),
            failover: row.failover,
            duration_ms: row.duration_ms,
            ttfb_ms: row.ttfb_ms,
            output_span_ms: row.output_span_ms,
            output_speed_tokens: row.output_speed_tokens,
            request_purpose: row.request_purpose.clone(),
            endpoint_id: None,
            effective_model: None,
            upstream_model: None,
            usage_present: row.usage_present,
            input_tokens: row.input_tokens,
            output_tokens: row.output_tokens,
            cache_read_input_tokens: row.cache_read_input_tokens,
            cache_creation_input_tokens: row.cache_creation_input_tokens,
            reasoning_tokens: row.reasoning_tokens,
            uncached_input_tokens: row.uncached_input_tokens,
            processed_input_tokens: row.processed_input_tokens,
            processed_total_tokens: row.processed_total_tokens,
            token_accounting_semantics: row.token_accounting_semantics.clone(),
            token_accounting_quality: row.token_accounting_quality.clone(),
        });
        if row.outcome.as_deref() == Some("succeeded") {
            self.output_speed.observe(super::output_generation_sample(
                "client",
                row.outcome.as_deref(),
                false,
                row.request_purpose.as_deref(),
                row.output_speed_tokens.or(row.output_tokens),
                row.output_span_ms,
            ));
        }
    }

    fn into_row(self, name: String) -> AnalyticsDimensionRow {
        let metrics = self.tokens.finish();
        AnalyticsDimensionRow {
            name,
            attempts: self.attempts,
            successes: self.successes,
            failures: self.failures,
            cancelled: self.cancelled,
            pending: self
                .attempts
                .saturating_sub(self.successes + self.failures + self.cancelled),
            failovers: self.failovers,
            input_tokens: metrics.input_tokens,
            output_tokens: metrics.output_tokens,
            cache_read_input_tokens: metrics.cache_read_input_tokens,
            cache_creation_input_tokens: metrics.cache_creation_input_tokens,
            reasoning_tokens: metrics.reasoning_tokens,
            uncached_input_tokens: metrics.uncached_input_tokens,
            processed_input_tokens: metrics.processed_input_tokens,
            processed_total_tokens: metrics.processed_total_tokens,
            total_tokens: metrics.total_tokens,
            cache_read_reported_requests: metrics.cache_read_reported_requests,
            cache_read_hit_requests: metrics.cache_read_hit_requests,
            cache_read_token_eligible_requests: metrics.cache_read_token_eligible_requests,
            cache_read_token_unknown_requests: metrics.cache_read_token_unknown_requests,
            cache_read_token_rate: metrics.cache_read_token_rate,
            cache_read_request_rate: metrics.cache_read_request_rate,
            output_tokens_per_second: self.output_speed.rate(),
            output_speed_requests: self.output_speed.requests,
            project_source: None,
            workspace_paths: Vec::new(),
            projects: Vec::new(),
            client_kinds: Vec::new(),
        }
    }
}

fn endpoint_label(row: &EndpointProjectionRow) -> Option<String> {
    let endpoint_id = row.endpoint_id.as_ref()?;
    Some(
        row.endpoint_name
            .clone()
            .unwrap_or_else(|| endpoint_id.clone()),
    )
}

fn endpoint_dimensions(
    transaction: &Transaction<'_>,
    client_builder: &SqlFilter,
    upstream_builder: &SqlFilter,
) -> QueryResult<Vec<AnalyticsDimensionRow>> {
    let mut accumulators = BTreeMap::<String, EndpointAccumulator>::new();
    let mut labels = Vec::<String>::new();
    let mut label_ids = HashMap::<String, usize>::new();
    // (succeeded, max_seq, Option<label_idx>) — 流式归约每个 request_id 的胜出上游 attempt，
    // 无需把几十万条 24 列原始行整批驻留内存。
    let mut winning_by_request = HashMap::<String, (bool, i64, Option<usize>)>::new();

    {
        let upstream_sql = format!(
            "SELECT seq,request_id,outcome,endpoint_id,endpoint_name,COALESCE(failover,0) \
             FROM runtime_events{} ORDER BY seq ASC",
            upstream_builder.where_sql()
        );
        let mut statement = transaction.prepare(&upstream_sql)?;
        let mut rows = statement.query(params_from_iter(upstream_builder.values.iter()))?;
        while let Some(row) = rows.next()? {
            let seq: i64 = row.get(0)?;
            let request_id: Option<String> = row.get(1)?;
            let outcome: Option<String> = row.get(2)?;
            let endpoint_id: Option<String> = row.get(3)?;
            let endpoint_name: Option<String> = row.get(4)?;
            let failover: i64 = row.get(5)?;
            let label = endpoint_id
                .as_ref()
                .map(|id| endpoint_name.unwrap_or_else(|| id.clone()));
            let label_idx = if let Some(ref lbl) = label {
                let acc = accumulators.entry(lbl.clone()).or_default();
                acc.attempts = acc.attempts.saturating_add(1);
                match outcome.as_deref() {
                    Some("succeeded") => acc.successes = acc.successes.saturating_add(1),
                    Some("failed") => acc.failures = acc.failures.saturating_add(1),
                    Some("cancelled") => acc.cancelled = acc.cancelled.saturating_add(1),
                    _ => {}
                }
                acc.failovers = acc.failovers.saturating_add(i64::from(failover != 0));
                if let Some(&idx) = label_ids.get(lbl) {
                    Some(idx)
                } else {
                    let idx = labels.len();
                    labels.push(lbl.clone());
                    label_ids.insert(lbl.clone(), idx);
                    Some(idx)
                }
            } else {
                None
            };
            if let Some(req_id) = request_id {
                let succeeded = outcome.as_deref() == Some("succeeded");
                winning_by_request
                    .entry(req_id)
                    .and_modify(|cur| {
                        if (succeeded && !cur.0) || (succeeded == cur.0 && seq >= cur.1) {
                            *cur = (succeeded, seq, label_idx);
                        }
                    })
                    .or_insert((succeeded, seq, label_idx));
            }
        }
    }

    {
        let client_sql = format!(
            "SELECT request_id,outcome,endpoint_id,endpoint_name,COALESCE(failover,0),\
                    duration_ms,ttfb_ms,request_purpose,COALESCE(usage_present,0),\
                    input_tokens,output_tokens,cache_read_input_tokens,\
                    cache_creation_input_tokens,reasoning_tokens,uncached_input_tokens,\
                    processed_input_tokens,processed_total_tokens,token_accounting_semantics,\
                    token_accounting_quality,output_span_ms,output_speed_tokens \
             FROM runtime_events{} ORDER BY seq ASC",
            client_builder.where_sql()
        );
        let mut statement = transaction.prepare(&client_sql)?;
        let mut rows = statement.query(params_from_iter(client_builder.values.iter()))?;
        while let Some(row) = rows.next()? {
            let crow = EndpointProjectionRow {
                request_id: row.get(0)?,
                outcome: row.get(1)?,
                endpoint_id: row.get(2)?,
                endpoint_name: row.get(3)?,
                failover: row.get(4)?,
                duration_ms: row.get(5)?,
                ttfb_ms: row.get(6)?,
                request_purpose: row.get(7)?,
                usage_present: row.get(8)?,
                input_tokens: row.get(9)?,
                output_tokens: row.get(10)?,
                cache_read_input_tokens: row.get(11)?,
                cache_creation_input_tokens: row.get(12)?,
                reasoning_tokens: row.get(13)?,
                uncached_input_tokens: row.get(14)?,
                processed_input_tokens: row.get(15)?,
                processed_total_tokens: row.get(16)?,
                token_accounting_semantics: row.get(17)?,
                token_accounting_quality: row.get(18)?,
                output_span_ms: row.get(19)?,
                output_speed_tokens: row.get(20)?,
            };
            let Some(request_id) = crow.request_id.as_ref() else {
                let Some(label) = endpoint_label(&crow) else {
                    continue;
                };
                let accumulator = accumulators.entry(label).or_default();
                accumulator.add_attempt(&crow);
                accumulator.add_tokens(&crow);
                continue;
            };
            let Some(&(_, _, winning_idx)) = winning_by_request.get(request_id) else {
                let Some(label) = endpoint_label(&crow) else {
                    continue;
                };
                let accumulator = accumulators.entry(label).or_default();
                accumulator.add_attempt(&crow);
                accumulator.add_tokens(&crow);
                continue;
            };
            if let Some(label) = winning_idx
                .map(|idx| labels[idx].clone())
                .or_else(|| endpoint_label(&crow))
            {
                accumulators.entry(label).or_default().add_tokens(&crow);
            }
        }
    }
    let mut rows = accumulators
        .into_iter()
        .map(|(name, accumulator)| accumulator.into_row(name))
        .collect::<Vec<_>>();
    rows.sort_by(|left, right| {
        right
            .attempts
            .cmp(&left.attempts)
            .then_with(|| left.name.cmp(&right.name))
    });
    rows.truncate(50);
    Ok(rows)
}

fn output_speed_totals(
    transaction: &Transaction<'_>,
    base: &SqlFilter,
) -> QueryResult<super::OutputSpeedTotals> {
    let sql = format!(
        "SELECT COALESCE(SUM(CASE WHEN {pred} THEN COALESCE(output_speed_tokens, output_tokens) ELSE 0 END),0),\
                COALESCE(SUM(CASE WHEN {pred} THEN output_span_ms ELSE 0 END),0),\
                COALESCE(SUM(CASE WHEN {pred} THEN 1 ELSE 0 END),0)\
         FROM runtime_events{}",
        base.where_sql(),
        pred = super::OUTPUT_SPEED_PREDICATE,
    );
    let (tokens, generation_ms, requests) =
        transaction.query_row(&sql, params_from_iter(base.values.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
    Ok(super::OutputSpeedTotals {
        tokens,
        generation_ms,
        requests,
    })
}

fn analytics_dimension(
    transaction: &Transaction<'_>,
    base: &SqlFilter,
    expression: &str,
    extra: Option<&'static str>,
) -> QueryResult<Vec<AnalyticsDimensionRow>> {
    let mut clauses = base.clauses.clone();
    if let Some(extra) = extra {
        clauses.push(extra.into());
    }
    let where_sql = format!(" WHERE {}", clauses.join(" AND "));
    let output_speed_predicate = super::OUTPUT_SPEED_PREDICATE;
    let reported_client = base.client_expression.as_deref().unwrap_or("client_kind");
    let sql = format!(
        r#"SELECT {expression} AS name,
                      COUNT(*),
                      SUM(CASE WHEN outcome='succeeded' THEN 1 ELSE 0 END),
                      SUM(CASE WHEN outcome='failed' THEN 1 ELSE 0 END),
                      SUM(CASE WHEN outcome='cancelled' THEN 1 ELSE 0 END),
                      SUM(CASE WHEN outcome IS NULL THEN 1 ELSE 0 END),
                      SUM(CASE WHEN failover=1 THEN 1 ELSE 0 END),
                      SUM(CASE WHEN (request_purpose != 'token_count' OR request_purpose IS NULL)
                               THEN COALESCE(input_tokens, 0) ELSE 0 END),
                      SUM(CASE WHEN (request_purpose != 'token_count' OR request_purpose IS NULL)
                               THEN COALESCE(output_tokens, 0) ELSE 0 END),
                      SUM(CASE WHEN (request_purpose != 'token_count' OR request_purpose IS NULL)
                               THEN COALESCE(cache_read_input_tokens, 0) ELSE 0 END),
                      SUM(CASE WHEN (request_purpose != 'token_count' OR request_purpose IS NULL)
                               THEN COALESCE(cache_creation_input_tokens, 0) ELSE 0 END),
                      SUM(CASE WHEN (request_purpose != 'token_count' OR request_purpose IS NULL)
                               THEN COALESCE(reasoning_tokens, 0) ELSE 0 END),
                      SUM(CASE WHEN (request_purpose != 'token_count' OR request_purpose IS NULL)
                               THEN COALESCE(uncached_input_tokens, 0) ELSE 0 END),
                      SUM(CASE WHEN (request_purpose != 'token_count' OR request_purpose IS NULL)
                               THEN COALESCE(processed_input_tokens, 0) ELSE 0 END),
                      SUM(CASE WHEN (request_purpose != 'token_count' OR request_purpose IS NULL)
                               THEN COALESCE(processed_total_tokens, 0) ELSE 0 END),
                      SUM(CASE WHEN (request_purpose != 'token_count' OR request_purpose IS NULL)
                                    AND usage_present=1
                                    AND cache_read_input_tokens IS NOT NULL
                               THEN 1 ELSE 0 END),
                      SUM(CASE WHEN (request_purpose != 'token_count' OR request_purpose IS NULL)
                                    AND usage_present=1
                                    AND cache_read_input_tokens > 0
                               THEN 1 ELSE 0 END),
                      SUM(CASE WHEN (request_purpose != 'token_count' OR request_purpose IS NULL)
                                    AND usage_present=1
                                    AND token_accounting_semantics IN ('subset', 'independent')
                                    AND cache_read_input_tokens IS NOT NULL
                                    AND processed_input_tokens IS NOT NULL
                               THEN 1 ELSE 0 END),
                      SUM(CASE WHEN (request_purpose != 'token_count' OR request_purpose IS NULL)
                                    AND usage_present=1
                                    AND (
                                      token_accounting_semantics IS NULL
                                      OR token_accounting_semantics NOT IN ('subset', 'independent')
                                      OR cache_read_input_tokens IS NULL
                                      OR processed_input_tokens IS NULL
                                    )
                               THEN 1 ELSE 0 END),
                      SUM(CASE WHEN (request_purpose != 'token_count' OR request_purpose IS NULL)
                                    AND usage_present=1
                                    AND token_accounting_semantics IN ('subset', 'independent')
                                    AND cache_read_input_tokens IS NOT NULL
                                    AND processed_input_tokens IS NOT NULL
                               THEN MAX(cache_read_input_tokens, 0) ELSE 0 END),
                      SUM(CASE WHEN (request_purpose != 'token_count' OR request_purpose IS NULL)
                                    AND usage_present=1
                                    AND token_accounting_semantics IN ('subset', 'independent')
                                    AND cache_read_input_tokens IS NOT NULL
                                    AND processed_input_tokens IS NOT NULL
                      THEN MAX(processed_input_tokens, 0) ELSE 0 END),
                      MAX(project_source),
                      MAX(workspace_paths_json),
                      GROUP_CONCAT(DISTINCT COALESCE(project_name,project_id,'unidentified_project')),
                      GROUP_CONCAT(DISTINCT COALESCE({reported_client},'unrecorded_client')),
                      SUM(CASE WHEN {output_speed_predicate} THEN COALESCE(output_speed_tokens, output_tokens) ELSE 0 END),
                      SUM(CASE WHEN {output_speed_predicate} THEN output_span_ms ELSE 0 END),
                      SUM(CASE WHEN {output_speed_predicate} THEN 1 ELSE 0 END)
               FROM runtime_events{where_sql}
              GROUP BY name
              ORDER BY COUNT(*) DESC, name ASC
              LIMIT 50"#
    );
    let mut statement = transaction.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(base.values.iter()), |row| {
        let input_tokens = row.get::<_, i64>(7)?;
        let output_tokens = row.get::<_, i64>(8)?;
        Ok(AnalyticsDimensionRow {
            name: row.get(0)?,
            attempts: row.get(1)?,
            successes: row.get(2)?,
            failures: row.get(3)?,
            cancelled: row.get(4)?,
            pending: row.get(5)?,
            failovers: row.get(6)?,
            input_tokens,
            output_tokens,
            cache_read_input_tokens: row.get(9)?,
            cache_creation_input_tokens: row.get(10)?,
            reasoning_tokens: row.get(11)?,
            uncached_input_tokens: row.get(12)?,
            processed_input_tokens: row.get(13)?,
            processed_total_tokens: row.get(14)?,
            total_tokens: input_tokens.saturating_add(output_tokens),
            cache_read_reported_requests: row.get(15)?,
            cache_read_hit_requests: row.get(16)?,
            cache_read_token_eligible_requests: row.get(17)?,
            cache_read_token_unknown_requests: row.get(18)?,
            cache_read_token_rate: ratio(
                row.get::<_, i64>(19)?.max(0) as i128,
                row.get::<_, i64>(20)?.max(0) as i128,
            ),
            cache_read_request_rate: ratio(
                row.get::<_, i64>(16)?.max(0) as i128,
                row.get::<_, i64>(15)?.max(0) as i128,
            ),
            project_source: row.get(21)?,
            workspace_paths: row
                .get::<_, Option<String>>(22)?
                .and_then(|value| serde_json::from_str(&value).ok())
                .unwrap_or_default(),
            projects: csv_values(row.get(23)?),
            client_kinds: csv_values(row.get(24)?),
            output_tokens_per_second: super::output_speed_rate(row.get(25)?, row.get(26)?),
            output_speed_requests: row.get(27)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn analytics_tool_calls(
    transaction: &Transaction<'_>,
    base: &SqlFilter,
) -> QueryResult<Vec<ToolCallRow>> {
    let mut clauses = base.clauses.clone();
    clauses.push("kind='client'".into());
    let sql = format!(
        "SELECT tool_calls_json FROM runtime_events WHERE {}",
        clauses.join(" AND ")
    );
    let mut counts = BTreeMap::<String, i64>::new();
    let mut statement = transaction.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(base.values.iter()), |row| {
        row.get::<_, Option<String>>(0)
    })?;
    for row in rows {
        let Some(raw) = row? else { continue };
        let Ok(names) = serde_json::from_str::<Vec<String>>(&raw) else {
            continue;
        };
        for name in names {
            *counts.entry(name).or_default() += 1;
        }
    }
    Ok(counts
        .into_iter()
        .map(|(name, count)| ToolCallRow { name, count })
        .collect())
}

fn analytics_token_metrics(
    transaction: &Transaction<'_>,
    base: &SqlFilter,
) -> QueryResult<TokenMetrics> {
    let mut clauses = base.clauses.clone();
    clauses.push("kind='client'".into());
    let sql = format!(
        "SELECT timestamp,outcome,failover,duration_ms,ttfb_ms,upstream_duration_ms,upstream_ttfb_ms,request_purpose,effective_model,\
                usage_present,input_tokens,output_tokens,cache_read_input_tokens,\
                cache_creation_input_tokens,reasoning_tokens,uncached_input_tokens,\
                processed_input_tokens,processed_total_tokens,token_accounting_semantics,\
                token_accounting_quality,output_span_ms FROM runtime_events WHERE {}",
        clauses.join(" AND ")
    );
    let mut accumulator = TokenAccumulator::default();
    let mut statement = transaction.prepare(&sql)?;
    let mut rows = statement.query(params_from_iter(base.values.iter()))?;
    while let Some(row) = rows.next()? {
        accumulator.add(&TrendRow {
            kind: "client".into(),
            timestamp: row.get(0)?,
            outcome: row.get(1)?,
            failover: row.get::<_, Option<i64>>(2)?.unwrap_or(0),
            duration_ms: row.get(3)?,
            ttfb_ms: row.get(4)?,
            output_span_ms: row.get(20)?,
            output_speed_tokens: None,
            request_purpose: row.get(7)?,
            endpoint_id: None,
            effective_model: row.get(8)?,
            upstream_model: None,
            usage_present: row.get::<_, Option<i64>>(9)?.unwrap_or(0),
            input_tokens: row.get(10)?,
            output_tokens: row.get(11)?,
            cache_read_input_tokens: row.get(12)?,
            cache_creation_input_tokens: row.get(13)?,
            reasoning_tokens: row.get(14)?,
            uncached_input_tokens: row.get(15)?,
            processed_input_tokens: row.get(16)?,
            processed_total_tokens: row.get(17)?,
            token_accounting_semantics: row.get(18)?,
            token_accounting_quality: row.get(19)?,
        });
    }
    Ok(accumulator.finish())
}

fn current_apple_timestamp() -> f64 {
    const APPLE_EPOCH_OFFSET_SECS: f64 = 978_307_200.0;
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64() - APPLE_EPOCH_OFFSET_SECS)
        .unwrap_or(0.0)
}

fn utc_today_start(now: f64) -> f64 {
    const APPLE_EPOCH_OFFSET_SECS: f64 = 978_307_200.0;
    const DAY_SECS: f64 = 86_400.0;
    let unix = now + APPLE_EPOCH_OFFSET_SECS;
    unix - unix.rem_euclid(DAY_SECS) - APPLE_EPOCH_OFFSET_SECS
}

// Aggregate the fixed-width projection, not potentially large event JSON.
fn codex_request_statistics(
    connection: &Connection,
    builder: &SqlFilter,
) -> QueryResult<super::CodexRequestStatistics> {
    let exists: bool = connection.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='runtime_codex_requests' AND type='table')", crate::database::params![], |row| row.get(0))?;
    if !exists {
        return Ok(Default::default());
    }
    let fields = [
        "prewarm",
        "turn",
        "compaction",
        "memory",
        "unknown",
        "unobserved_connections",
        "unobserved_frames",
    ]
    .map(|field| format!("COALESCE(SUM(observed.{field}),0)"));
    let sql = format!(
        "SELECT {} FROM runtime_events JOIN runtime_codex_requests AS observed ON observed.event_seq=runtime_events.seq{}",
        fields.join(","),
        builder.where_sql()
    );
    connection
        .query_row(&sql, params_from_iter(builder.values.iter()), |row| {
            let mut counts = BTreeMap::new();
            for (index, kind) in ["prewarm", "turn", "compaction", "memory", "unknown"]
                .iter()
                .enumerate()
            {
                counts.insert((*kind).into(), row.get(index)?);
            }
            Ok(super::CodexRequestStatistics {
                counts,
                unobserved_websocket_connections: row.get(5)?,
                unobserved_frames: row.get(6)?,
            })
        })
        .map_err(Into::into)
}
