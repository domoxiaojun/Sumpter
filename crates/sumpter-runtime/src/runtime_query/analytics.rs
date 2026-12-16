//! Runtime query analytics domain.
//!
//! Computes the complete `/runtime/analytics` summary and all 20 dimension
//! leaderboards using one single-pass upstream projection scan and one
//! single-pass client projection scan (plus `facets` when `!diagnostics_only`
//! and the optional `runtime_codex_requests` join), replacing the previous
//! ~28 independent SQL full-range scans.

use std::collections::BTreeSet;

use sumpter_core::cache_read::{CacheReadState, CacheReadStatistics};

use super::facets_queries::analytics_facets_for_filter;
use crate::database::params_from_iter;

use super::{
    API_VERSION, AnalyticsAppliedFilters, AnalyticsDimensionRow, AnalyticsSummary, BTreeMap,
    Connection, HashMap, OutputSpeedTotals, Path, QueryResult, RuntimeFilter, RuntimeQueryError,
    SqlFilter, TokenAccumulator, ToolCallRow, TransactionBehavior, TrendRow,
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
    let upstream_builder = analytics_upstream_builder(&filters, &snapshot);

    // -----------------------------------------------------------------------
    // Pass 1: Single scan over filtered upstream rows
    //   - upstream_attempts / successes / failures
    //   - upstream_cache_read
    //   - upstream_statuses dimension
    //   - endpoint_dimensions attempt counters & winning upstream per request_id
    // -----------------------------------------------------------------------
    let mut upstream_attempts = 0_i64;
    let mut upstream_successes = 0_i64;
    let mut upstream_failures = 0_i64;
    let mut upstream_cache_read = CacheReadStatistics::default();
    let mut upstream_statuses_acc = BTreeMap::<String, DimensionAccumulator>::new();

    let mut endpoint_accumulators = BTreeMap::<String, EndpointAccumulator>::new();
    let mut endpoint_labels = Vec::<String>::new();
    let mut endpoint_label_ids = HashMap::<String, usize>::new();
    let mut winning_by_request = HashMap::<String, (bool, i64, Option<usize>)>::new();

    let reported_client_expr = filters.reported_client_expression();
    {
        let upstream_sql = format!(
            "SELECT seq,request_id,outcome,endpoint_id,endpoint_name,COALESCE(failover,0),\
                    phase,cache_read_state,cache_read_reason,\
                    COALESCE(CAST(upstream_status_code AS TEXT),'none'),\
                    COALESCE(project_name,project_id,'unidentified_project'),\
                    COALESCE({reported_client_expr},'unrecorded_client'),\
                    project_source,workspace_paths_json,\
                    request_purpose,COALESCE(usage_present,0),\
                    input_tokens,output_tokens,cache_read_input_tokens,\
                    cache_creation_input_tokens,reasoning_tokens,uncached_input_tokens,\
                    processed_input_tokens,processed_total_tokens,token_accounting_semantics \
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
            let phase: Option<String> = row.get(6)?;
            let cache_state_raw: Option<String> = row.get(7)?;
            let cache_reason_raw: Option<String> = row.get(8)?;
            let status_key: String = row.get(9)?;
            let project_label: String = row.get(10)?;
            let client_label: String = row.get(11)?;
            let project_source: Option<String> = row.get(12)?;
            let workspace_paths_json: Option<String> = row.get(13)?;

            upstream_attempts = upstream_attempts.saturating_add(1);
            match outcome.as_deref() {
                Some("succeeded") => upstream_successes = upstream_successes.saturating_add(1),
                Some("failed") => upstream_failures = upstream_failures.saturating_add(1),
                _ => {}
            }
            if phase.as_deref() == Some("completed") {
                upstream_cache_read.add(
                    super::decode_projection_enum(cache_state_raw)
                        .unwrap_or(CacheReadState::Unknown),
                    super::decode_projection_enum(cache_reason_raw),
                    1,
                );
            }

            let u_sample = DimensionRowSample {
                is_client: false,
                outcome: outcome.as_deref(),
                failover: failover != 0,
                request_purpose: row
                    .get::<_, Option<String>>(14)?
                    .as_deref()
                    .map(str::to_owned),
                usage_present: row.get::<_, i64>(15)? != 0,
                input_tokens: row.get(16)?,
                output_tokens: row.get(17)?,
                cache_read_input_tokens: row.get(18)?,
                cache_creation_input_tokens: row.get(19)?,
                reasoning_tokens: row.get(20)?,
                uncached_input_tokens: row.get(21)?,
                processed_input_tokens: row.get(22)?,
                processed_total_tokens: row.get(23)?,
                token_accounting_semantics: row.get(24)?,
                output_span_ms: None,
                output_speed_tokens: None,
                project_source: project_source.as_deref(),
                workspace_paths_json: workspace_paths_json.as_deref(),
                project_label: &project_label,
                client_label: &client_label,
            };
            upstream_statuses_acc
                .entry(status_key)
                .or_default()
                .observe(&u_sample);

            if !diagnostics_only {
                let label = endpoint_id
                    .as_ref()
                    .map(|id| endpoint_name.unwrap_or_else(|| id.clone()));
                let label_idx = if let Some(ref lbl) = label {
                    let acc = endpoint_accumulators.entry(lbl.clone()).or_default();
                    acc.attempts = acc.attempts.saturating_add(1);
                    match outcome.as_deref() {
                        Some("succeeded") => acc.successes = acc.successes.saturating_add(1),
                        Some("failed") => acc.failures = acc.failures.saturating_add(1),
                        Some("cancelled") => acc.cancelled = acc.cancelled.saturating_add(1),
                        _ => {}
                    }
                    acc.failovers = acc.failovers.saturating_add(i64::from(failover != 0));
                    if let Some(&idx) = endpoint_label_ids.get(lbl) {
                        Some(idx)
                    } else {
                        let idx = endpoint_labels.len();
                        endpoint_labels.push(lbl.clone());
                        endpoint_label_ids.insert(lbl.clone(), idx);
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
    }

    // -----------------------------------------------------------------------
    // Pass 2: Single scan over filtered client rows
    //   - top-level counts, averages, latency buckets, codex/internal flags
    //   - output_speed, token_usage, cache_read, tool_calls
    //   - endpoint_dimensions client token attribution
    //   - all 18 client-side dimension leaderboards in one loop
    // -----------------------------------------------------------------------
    let mut client_requests = 0_i64;
    let mut client_successes = 0_i64;
    let mut client_failures = 0_i64;
    let mut client_cancelled = 0_i64;
    let mut failovers = 0_i64;
    let mut duration_sum = 0_i128;
    let mut duration_count = 0_i64;
    let mut ttfb_sum = 0_i128;
    let mut ttfb_count = 0_i64;
    let mut latency_under_1s = 0_i64;
    let mut latency_1s_to_3s = 0_i64;
    let mut latency_3s_to_6s = 0_i64;
    let mut latency_over_6s = 0_i64;
    let mut codex_metadata_present = 0_i64;
    let mut internal_feature_requests = 0_i64;

    let mut output_speed = OutputSpeedTotals::default();
    let mut token_acc = TokenAccumulator::default();
    let mut cache_read = CacheReadStatistics::default();
    let mut tool_call_counts = BTreeMap::<String, i64>::new();

    let mut models_acc = BTreeMap::<String, DimensionAccumulator>::new();
    let mut request_kinds_acc = BTreeMap::<String, DimensionAccumulator>::new();
    let mut client_variants_acc = BTreeMap::<String, DimensionAccumulator>::new();
    let mut agent_roles_acc = BTreeMap::<String, DimensionAccumulator>::new();
    let mut agent_names_acc = BTreeMap::<String, DimensionAccumulator>::new();
    let mut parent_threads_acc = BTreeMap::<String, DimensionAccumulator>::new();
    let mut parent_turns_acc = BTreeMap::<String, DimensionAccumulator>::new();
    let mut root_turns_acc = BTreeMap::<String, DimensionAccumulator>::new();
    let mut client_kinds_acc = BTreeMap::<String, DimensionAccumulator>::new();
    let mut request_purposes_acc = BTreeMap::<String, DimensionAccumulator>::new();
    let mut feature_rules_acc = BTreeMap::<String, DimensionAccumulator>::new();
    let mut protocol_routes_acc = BTreeMap::<String, DimensionAccumulator>::new();
    let mut failure_kinds_acc = BTreeMap::<String, DimensionAccumulator>::new();
    let mut failure_phases_acc = BTreeMap::<String, DimensionAccumulator>::new();
    let mut stream_terminals_acc = BTreeMap::<String, DimensionAccumulator>::new();
    let mut projects_acc = BTreeMap::<String, DimensionAccumulator>::new();
    let mut internal_features_acc = BTreeMap::<String, DimensionAccumulator>::new();
    let mut sessions_acc = BTreeMap::<String, DimensionAccumulator>::new();

    {
        let client_sql = format!(
            "SELECT request_id,outcome,endpoint_id,endpoint_name,COALESCE(failover,0),\
                    duration_ms,ttfb_ms,request_purpose,COALESCE(usage_present,0),\
                    input_tokens,output_tokens,cache_read_input_tokens,\
                    cache_creation_input_tokens,reasoning_tokens,uncached_input_tokens,\
                    processed_input_tokens,processed_total_tokens,token_accounting_semantics,\
                    token_accounting_quality,output_span_ms,output_speed_tokens,\
                    COALESCE(codex_metadata_present,0),attribution_scope,phase,\
                    cache_read_state,cache_read_reason,tool_calls_json,\
                    COALESCE(effective_model,client_model,upstream_model,'unrecorded'),\
                    COALESCE(request_kind,'unrecorded'),\
                    COALESCE(client_variant,'unknown'),\
                    COALESCE(agent_role,'unknown'),\
                    COALESCE(agent_name,'unknown'),\
                    COALESCE(parent_thread_id,'unknown'),\
                    COALESCE(parent_turn_id,'unknown'),\
                    COALESCE(root_turn_id,'unknown'),\
                    COALESCE({reported_client_expr},'unrecorded_client'),\
                    COALESCE(feature_rule_id,'none'),\
                    COALESCE(source_format,'unrecorded') || '->' || COALESCE(target_format,'unrecorded') || ':' || COALESCE(route_mode,'unrecorded'),\
                    COALESCE(failure_kind,'unclassified'),\
                    COALESCE(failure_phase,'unclassified'),\
                    COALESCE(stream_terminal,'unobserved'),\
                    COALESCE(project_name,project_id,'unidentified_project'),\
                    COALESCE(codex_thread_class,'unknown'),\
                    COALESCE(session_key,'unidentified_session'),\
                    project_source,workspace_paths_json,timestamp,effective_model \
             FROM runtime_events{} ORDER BY seq ASC",
            client_builder.where_sql()
        );
        let mut statement = transaction.prepare(&client_sql)?;
        let mut rows = statement.query(params_from_iter(client_builder.values.iter()))?;
        while let Some(row) = rows.next()? {
            let request_id: Option<String> = row.get(0)?;
            let outcome: Option<String> = row.get(1)?;
            let endpoint_id: Option<String> = row.get(2)?;
            let endpoint_name: Option<String> = row.get(3)?;
            let failover_i64: i64 = row.get(4)?;
            let duration_ms: Option<i64> = row.get(5)?;
            let ttfb_ms: Option<i64> = row.get(6)?;
            let request_purpose: Option<String> = row.get(7)?;
            let usage_present: i64 = row.get(8)?;
            let input_tokens: Option<i64> = row.get(9)?;
            let output_tokens: Option<i64> = row.get(10)?;
            let cache_read_input_tokens: Option<i64> = row.get(11)?;
            let cache_creation_input_tokens: Option<i64> = row.get(12)?;
            let reasoning_tokens: Option<i64> = row.get(13)?;
            let uncached_input_tokens: Option<i64> = row.get(14)?;
            let processed_input_tokens: Option<i64> = row.get(15)?;
            let processed_total_tokens: Option<i64> = row.get(16)?;
            let token_accounting_semantics: Option<String> = row.get(17)?;
            let token_accounting_quality: Option<String> = row.get(18)?;
            let output_span_ms: Option<i64> = row.get(19)?;
            let output_speed_tokens: Option<i64> = row.get(20)?;
            let codex_present: i64 = row.get(21)?;
            let attribution_scope: Option<String> = row.get(22)?;
            let phase: Option<String> = row.get(23)?;
            let cache_state_raw: Option<String> = row.get(24)?;
            let cache_reason_raw: Option<String> = row.get(25)?;
            let tool_calls_raw: Option<String> = row.get(26)?;

            let model_key: String = row.get(27)?;
            let request_kind_key: String = row.get(28)?;
            let client_variant_key: String = row.get(29)?;
            let agent_role_key: String = row.get(30)?;
            let agent_name_key: String = row.get(31)?;
            let parent_thread_key: String = row.get(32)?;
            let parent_turn_key: String = row.get(33)?;
            let root_turn_key: String = row.get(34)?;
            let client_kind_key: String = row.get(35)?;
            let feature_rule_key: String = row.get(36)?;
            let protocol_route_key: String = row.get(37)?;
            let failure_kind_key: String = row.get(38)?;
            let failure_phase_key: String = row.get(39)?;
            let stream_terminal_key: String = row.get(40)?;
            let project_key: String = row.get(41)?;
            let internal_feature_key: String = row.get(42)?;
            let session_key: String = row.get(43)?;
            let project_source: Option<String> = row.get(44)?;
            let workspace_paths_json: Option<String> = row.get(45)?;
            let timestamp: f64 = row.get(46)?;
            let effective_model: Option<String> = row.get(47)?;

            client_requests = client_requests.saturating_add(1);
            match outcome.as_deref() {
                Some("succeeded") => client_successes = client_successes.saturating_add(1),
                Some("failed") => client_failures = client_failures.saturating_add(1),
                Some("cancelled") => client_cancelled = client_cancelled.saturating_add(1),
                _ => {}
            }
            if failover_i64 == 1 {
                failovers = failovers.saturating_add(1);
            }
            if let Some(d) = duration_ms {
                if d >= 0 {
                    duration_sum += d as i128;
                    duration_count += 1;
                }
                if d < 1000 {
                    latency_under_1s += 1;
                } else if d < 3000 {
                    latency_1s_to_3s += 1;
                } else if d < 6000 {
                    latency_3s_to_6s += 1;
                } else {
                    latency_over_6s += 1;
                }
            }
            if let Some(t) = ttfb_ms
                && t >= 0
            {
                ttfb_sum += t as i128;
                ttfb_count += 1;
            }
            if codex_present == 1 {
                codex_metadata_present += 1;
            }
            let is_internal_feature = attribution_scope.as_deref() == Some("internal_feature");
            if is_internal_feature {
                internal_feature_requests += 1;
            }

            if phase.as_deref() == Some("completed") {
                cache_read.add(
                    super::decode_projection_enum(cache_state_raw)
                        .unwrap_or(CacheReadState::Unknown),
                    super::decode_projection_enum(cache_reason_raw),
                    1,
                );
            }
            if let Some(raw) = tool_calls_raw
                && let Ok(names) = serde_json::from_str::<Vec<String>>(&raw)
            {
                for name in names {
                    *tool_call_counts.entry(name).or_default() += 1;
                }
            }

            if outcome.as_deref() == Some("succeeded") {
                output_speed.observe(super::output_generation_sample(
                    "client",
                    outcome.as_deref(),
                    false,
                    request_purpose.as_deref(),
                    output_speed_tokens.or(output_tokens),
                    output_span_ms,
                ));
            }

            token_acc.add(&TrendRow {
                kind: "client".into(),
                timestamp,
                outcome: outcome.clone(),
                failover: failover_i64,
                duration_ms,
                ttfb_ms,
                output_span_ms,
                output_speed_tokens,
                request_purpose: request_purpose.clone(),
                endpoint_id: None,
                effective_model,
                upstream_model: None,
                usage_present,
                input_tokens,
                output_tokens,
                cache_read_input_tokens,
                cache_creation_input_tokens,
                reasoning_tokens,
                uncached_input_tokens,
                processed_input_tokens,
                processed_total_tokens,
                token_accounting_semantics: token_accounting_semantics.clone(),
                token_accounting_quality: token_accounting_quality.clone(),
            });

            if !diagnostics_only {
                let crow = EndpointProjectionRow {
                    request_id,
                    outcome: outcome.clone(),
                    endpoint_id,
                    endpoint_name,
                    failover: failover_i64,
                    duration_ms,
                    ttfb_ms,
                    output_span_ms,
                    output_speed_tokens,
                    request_purpose: request_purpose.clone(),
                    usage_present,
                    input_tokens,
                    output_tokens,
                    cache_read_input_tokens,
                    cache_creation_input_tokens,
                    reasoning_tokens,
                    uncached_input_tokens,
                    processed_input_tokens,
                    processed_total_tokens,
                    token_accounting_semantics: token_accounting_semantics.clone(),
                    token_accounting_quality,
                };
                match crow.request_id.as_ref() {
                    None => {
                        if let Some(label) = endpoint_label(&crow) {
                            let acc = endpoint_accumulators.entry(label).or_default();
                            acc.add_attempt(&crow);
                            acc.add_tokens(&crow);
                        }
                    }
                    Some(req_id) => match winning_by_request.get(req_id) {
                        None => {
                            if let Some(label) = endpoint_label(&crow) {
                                let acc = endpoint_accumulators.entry(label).or_default();
                                acc.add_attempt(&crow);
                                acc.add_tokens(&crow);
                            }
                        }
                        Some(&(_, _, winning_idx)) => {
                            if let Some(label) = winning_idx
                                .map(|idx| endpoint_labels[idx].clone())
                                .or_else(|| endpoint_label(&crow))
                            {
                                endpoint_accumulators
                                    .entry(label)
                                    .or_default()
                                    .add_tokens(&crow);
                            }
                        }
                    },
                }
            }

            let c_sample = DimensionRowSample {
                is_client: true,
                outcome: outcome.as_deref(),
                failover: failover_i64 == 1,
                request_purpose,
                usage_present: usage_present == 1,
                input_tokens,
                output_tokens,
                cache_read_input_tokens,
                cache_creation_input_tokens,
                reasoning_tokens,
                uncached_input_tokens,
                processed_input_tokens,
                processed_total_tokens,
                token_accounting_semantics,
                output_span_ms,
                output_speed_tokens,
                project_source: project_source.as_deref(),
                workspace_paths_json: workspace_paths_json.as_deref(),
                project_label: &project_key,
                client_label: &client_kind_key,
            };

            models_acc.entry(model_key).or_default().observe(&c_sample);
            request_kinds_acc
                .entry(request_kind_key)
                .or_default()
                .observe(&c_sample);
            let purpose_key = c_sample
                .request_purpose
                .clone()
                .unwrap_or_else(|| "unrecorded".into());
            request_purposes_acc
                .entry(purpose_key)
                .or_default()
                .observe(&c_sample);
            feature_rules_acc
                .entry(feature_rule_key)
                .or_default()
                .observe(&c_sample);
            protocol_routes_acc
                .entry(protocol_route_key)
                .or_default()
                .observe(&c_sample);
            if c_sample.outcome == Some("failed") {
                failure_kinds_acc
                    .entry(failure_kind_key)
                    .or_default()
                    .observe(&c_sample);
                failure_phases_acc
                    .entry(failure_phase_key)
                    .or_default()
                    .observe(&c_sample);
            }
            stream_terminals_acc
                .entry(stream_terminal_key)
                .or_default()
                .observe(&c_sample);
            if is_internal_feature {
                internal_features_acc
                    .entry(internal_feature_key)
                    .or_default()
                    .observe(&c_sample);
            }

            if !diagnostics_only {
                client_variants_acc
                    .entry(client_variant_key)
                    .or_default()
                    .observe(&c_sample);
                agent_roles_acc
                    .entry(agent_role_key)
                    .or_default()
                    .observe(&c_sample);
                agent_names_acc
                    .entry(agent_name_key)
                    .or_default()
                    .observe(&c_sample);
                parent_threads_acc
                    .entry(parent_thread_key)
                    .or_default()
                    .observe(&c_sample);
                parent_turns_acc
                    .entry(parent_turn_key)
                    .or_default()
                    .observe(&c_sample);
                root_turns_acc
                    .entry(root_turn_key)
                    .or_default()
                    .observe(&c_sample);
                client_kinds_acc
                    .entry(client_kind_key.clone())
                    .or_default()
                    .observe(&c_sample);
                if !is_internal_feature {
                    projects_acc
                        .entry(project_key.clone())
                        .or_default()
                        .observe(&c_sample);
                }
                sessions_acc
                    .entry(session_key)
                    .or_default()
                    .observe(&c_sample);
            }
        }
    }

    let codex_requests = codex_request_statistics(&transaction, &client_builder)?;
    let facets = if diagnostics_only {
        super::AnalyticsFacets::default()
    } else {
        analytics_facets_for_filter(&transaction, &filters, &snapshot)?
    };
    transaction.commit()?;

    let average_duration_ms =
        (duration_count > 0).then(|| duration_sum as f64 / duration_count as f64);
    let average_ttfb_ms = (ttfb_count > 0).then(|| ttfb_sum as f64 / ttfb_count as f64);
    let token_usage = token_acc.finish();
    let endpoints = if diagnostics_only {
        Vec::new()
    } else {
        finish_endpoint_dimensions(endpoint_accumulators)
    };
    let tool_calls = tool_call_counts
        .into_iter()
        .map(|(name, count)| ToolCallRow { name, count })
        .collect();
    let completed = client_successes
        .saturating_add(client_failures)
        .saturating_add(client_cancelled);

    Ok(AnalyticsSummary {
        codex_requests,
        cache_read,
        upstream_cache_read,
        api_version: API_VERSION,
        range: range.to_owned(),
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
        endpoints,
        models: finish_dimension_map(models_acc),
        client_kinds: if diagnostics_only {
            Vec::new()
        } else {
            finish_dimension_map(client_kinds_acc)
        },
        request_kinds: finish_dimension_map(request_kinds_acc),
        client_variants: if diagnostics_only {
            Vec::new()
        } else {
            finish_dimension_map(client_variants_acc)
        },
        agent_roles: if diagnostics_only {
            Vec::new()
        } else {
            finish_dimension_map(agent_roles_acc)
        },
        agent_names: if diagnostics_only {
            Vec::new()
        } else {
            finish_dimension_map(agent_names_acc)
        },
        parent_threads: if diagnostics_only {
            Vec::new()
        } else {
            finish_dimension_map(parent_threads_acc)
        },
        parent_turns: if diagnostics_only {
            Vec::new()
        } else {
            finish_dimension_map(parent_turns_acc)
        },
        root_turns: if diagnostics_only {
            Vec::new()
        } else {
            finish_dimension_map(root_turns_acc)
        },
        request_purposes: finish_dimension_map(request_purposes_acc),
        feature_rules: finish_dimension_map(feature_rules_acc),
        protocol_routes: finish_dimension_map(protocol_routes_acc),
        failure_kinds: finish_dimension_map(failure_kinds_acc),
        failure_phases: finish_dimension_map(failure_phases_acc),
        upstream_statuses: finish_dimension_map(upstream_statuses_acc),
        stream_terminals: finish_dimension_map(stream_terminals_acc),
        projects: if diagnostics_only {
            Vec::new()
        } else {
            finish_dimension_map(projects_acc)
        },
        sessions: if diagnostics_only {
            Vec::new()
        } else {
            finish_dimension_map(sessions_acc)
        },
        tool_calls,
        codex_metadata_present,
        internal_feature_requests,
        internal_features: finish_dimension_map(internal_features_acc),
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

struct DimensionRowSample<'a> {
    is_client: bool,
    outcome: Option<&'a str>,
    failover: bool,
    request_purpose: Option<String>,
    usage_present: bool,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_input_tokens: Option<i64>,
    cache_creation_input_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
    uncached_input_tokens: Option<i64>,
    processed_input_tokens: Option<i64>,
    processed_total_tokens: Option<i64>,
    token_accounting_semantics: Option<String>,
    output_span_ms: Option<i64>,
    output_speed_tokens: Option<i64>,
    project_source: Option<&'a str>,
    workspace_paths_json: Option<&'a str>,
    project_label: &'a str,
    client_label: &'a str,
}

#[derive(Default)]
struct DimensionAccumulator {
    attempts: i64,
    successes: i64,
    failures: i64,
    cancelled: i64,
    pending: i64,
    failovers: i64,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_input_tokens: i64,
    cache_creation_input_tokens: i64,
    reasoning_tokens: i64,
    uncached_input_tokens: i64,
    processed_input_tokens: i64,
    processed_total_tokens: i64,
    cache_read_reported_requests: i64,
    cache_read_hit_requests: i64,
    cache_read_token_eligible_requests: i64,
    cache_read_token_unknown_requests: i64,
    cache_read_token_numerator: i128,
    cache_read_token_denominator: i128,
    max_project_source: Option<String>,
    max_workspace_paths_json: Option<String>,
    projects: BTreeSet<String>,
    client_kinds: BTreeSet<String>,
    output_speed: OutputSpeedTotals,
}

impl DimensionAccumulator {
    fn observe(&mut self, s: &DimensionRowSample<'_>) {
        self.attempts = self.attempts.saturating_add(1);
        match s.outcome {
            Some("succeeded") => self.successes = self.successes.saturating_add(1),
            Some("failed") => self.failures = self.failures.saturating_add(1),
            Some("cancelled") => self.cancelled = self.cancelled.saturating_add(1),
            None => self.pending = self.pending.saturating_add(1),
            Some(_) => {}
        }
        if s.failover {
            self.failovers = self.failovers.saturating_add(1);
        }
        let non_token_count = s.request_purpose.as_deref() != Some("token_count");
        if non_token_count {
            self.input_tokens = self
                .input_tokens
                .saturating_add(s.input_tokens.unwrap_or(0));
            self.output_tokens = self
                .output_tokens
                .saturating_add(s.output_tokens.unwrap_or(0));
            self.cache_read_input_tokens = self
                .cache_read_input_tokens
                .saturating_add(s.cache_read_input_tokens.unwrap_or(0));
            self.cache_creation_input_tokens = self
                .cache_creation_input_tokens
                .saturating_add(s.cache_creation_input_tokens.unwrap_or(0));
            self.reasoning_tokens = self
                .reasoning_tokens
                .saturating_add(s.reasoning_tokens.unwrap_or(0));
            self.uncached_input_tokens = self
                .uncached_input_tokens
                .saturating_add(s.uncached_input_tokens.unwrap_or(0));
            self.processed_input_tokens = self
                .processed_input_tokens
                .saturating_add(s.processed_input_tokens.unwrap_or(0));
            self.processed_total_tokens = self
                .processed_total_tokens
                .saturating_add(s.processed_total_tokens.unwrap_or(0));

            if s.usage_present {
                if let Some(cr) = s.cache_read_input_tokens {
                    self.cache_read_reported_requests =
                        self.cache_read_reported_requests.saturating_add(1);
                    if cr > 0 {
                        self.cache_read_hit_requests =
                            self.cache_read_hit_requests.saturating_add(1);
                    }
                }
                let known_sem = matches!(
                    s.token_accounting_semantics.as_deref(),
                    Some("subset" | "independent")
                );
                if known_sem
                    && let (Some(cr), Some(pi)) =
                        (s.cache_read_input_tokens, s.processed_input_tokens)
                {
                    self.cache_read_token_eligible_requests =
                        self.cache_read_token_eligible_requests.saturating_add(1);
                    self.cache_read_token_numerator = self
                        .cache_read_token_numerator
                        .saturating_add(cr.max(0) as i128);
                    self.cache_read_token_denominator = self
                        .cache_read_token_denominator
                        .saturating_add(pi.max(0) as i128);
                } else {
                    self.cache_read_token_unknown_requests =
                        self.cache_read_token_unknown_requests.saturating_add(1);
                }
            }
        }
        if let Some(src) = s.project_source
            && self
                .max_project_source
                .as_deref()
                .is_none_or(|cur| src > cur)
        {
            self.max_project_source = Some(src.to_owned());
        }
        if let Some(wp) = s.workspace_paths_json
            && self
                .max_workspace_paths_json
                .as_deref()
                .is_none_or(|cur| wp > cur)
        {
            self.max_workspace_paths_json = Some(wp.to_owned());
        }
        if !s.project_label.is_empty() {
            self.projects.insert(s.project_label.to_owned());
        }
        if !s.client_label.is_empty() {
            self.client_kinds.insert(s.client_label.to_owned());
        }
        if s.is_client && s.outcome == Some("succeeded") {
            self.output_speed.observe(super::output_generation_sample(
                "client",
                s.outcome,
                false,
                s.request_purpose.as_deref(),
                s.output_speed_tokens.or(s.output_tokens),
                s.output_span_ms,
            ));
        }
    }

    fn into_row(self, name: String) -> AnalyticsDimensionRow {
        let workspace_paths = self
            .max_workspace_paths_json
            .and_then(|value| serde_json::from_str(&value).ok())
            .unwrap_or_default();
        AnalyticsDimensionRow {
            name,
            attempts: self.attempts,
            successes: self.successes,
            failures: self.failures,
            cancelled: self.cancelled,
            pending: self.pending,
            failovers: self.failovers,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_input_tokens: self.cache_read_input_tokens,
            cache_creation_input_tokens: self.cache_creation_input_tokens,
            reasoning_tokens: self.reasoning_tokens,
            uncached_input_tokens: self.uncached_input_tokens,
            processed_input_tokens: self.processed_input_tokens,
            processed_total_tokens: self.processed_total_tokens,
            total_tokens: self.input_tokens.saturating_add(self.output_tokens),
            cache_read_reported_requests: self.cache_read_reported_requests,
            cache_read_hit_requests: self.cache_read_hit_requests,
            cache_read_token_eligible_requests: self.cache_read_token_eligible_requests,
            cache_read_token_unknown_requests: self.cache_read_token_unknown_requests,
            cache_read_token_rate: ratio(
                self.cache_read_token_numerator.max(0),
                self.cache_read_token_denominator.max(0),
            ),
            cache_read_request_rate: ratio(
                self.cache_read_hit_requests.max(0) as i128,
                self.cache_read_reported_requests.max(0) as i128,
            ),
            output_tokens_per_second: self.output_speed.rate(),
            output_speed_requests: self.output_speed.requests,
            project_source: self.max_project_source,
            workspace_paths,
            projects: self.projects.into_iter().collect(),
            client_kinds: self.client_kinds.into_iter().collect(),
        }
    }
}

fn finish_dimension_map(map: BTreeMap<String, DimensionAccumulator>) -> Vec<AnalyticsDimensionRow> {
    let mut rows = map
        .into_iter()
        .map(|(name, acc)| acc.into_row(name))
        .collect::<Vec<_>>();
    rows.sort_by(|left, right| {
        right
            .attempts
            .cmp(&left.attempts)
            .then_with(|| left.name.cmp(&right.name))
    });
    rows.truncate(50);
    rows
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
    output_speed: OutputSpeedTotals,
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

fn finish_endpoint_dimensions(
    accumulators: BTreeMap<String, EndpointAccumulator>,
) -> Vec<AnalyticsDimensionRow> {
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
    rows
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

fn codex_request_statistics(
    connection: &Connection,
    builder: &SqlFilter,
) -> QueryResult<super::CodexRequestStatistics> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='runtime_codex_requests' AND type='table')",
        crate::database::params![],
        |row| row.get(0),
    )?;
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
