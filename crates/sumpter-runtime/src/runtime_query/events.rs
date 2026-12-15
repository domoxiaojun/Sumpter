//! Runtime query events domain.

use crate::database::params_from_iter;

use super::{
    API_VERSION, Connection, EventListProjection, EventPage, EventPageQuery, EventPageRequest,
    HashMap, Path, QueryResult, REQUEST_CHAIN_LIMIT, RequestChain, RuntimeChange,
    RuntimeEventListItem, RuntimeQueryError, SqlFilter, SqlValue, TransactionBehavior,
    append_runtime_filter, event_list_item_from_projection, history_snapshot, read_connection,
    require_projection, validate_page,
};

pub fn events_page(path: &Path, request: &EventPageQuery) -> QueryResult<EventPage> {
    let mut connection = read_connection(path)?;
    events_page_on(&mut connection, request)
}

pub fn events_page_on(
    connection: &mut Connection,
    request: &EventPageRequest,
) -> QueryResult<EventPage> {
    validate_page(request.page, request.page_size)?;
    let filters = request.filter.normalized()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
    // Event pages always select normalized projection columns.  Requiring the
    // projection even for an unfiltered page prevents partially backfilled
    // rows from surfacing as empty values and keeps pagination/filter totals
    // consistent while the background backfill is running.
    require_projection(&transaction)?;
    let snapshot = history_snapshot(
        &transaction,
        request.snapshot_seq,
        request.snapshot_change_seq,
        request.history_generation,
    )?;
    let mut builder = SqlFilter::default();
    builder.raw("is_in_flight = 0");
    builder.completed_snapshot(&snapshot);
    append_runtime_filter(&mut builder, &filters);
    let where_sql = builder.where_sql();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        - 978_307_200.0;
    let count_table = super::access_path::event_query_table(&filters, false, now);
    let page_table = super::access_path::event_query_table(&filters, true, now);
    let total_count = transaction.query_row(
        &format!("SELECT COUNT(*) FROM {count_table}{where_sql}"),
        params_from_iter(builder.values.iter()),
        |row| row.get::<_, i64>(0),
    )?;
    let total_pages = if total_count == 0 {
        0
    } else {
        ((total_count as usize).saturating_add(request.page_size - 1)) / request.page_size
    };
    let offset = request
        .page
        .saturating_sub(1)
        .checked_mul(request.page_size)
        .ok_or_else(|| RuntimeQueryError::InvalidInput("page offset is too large".into()))?;
    if request.snapshot_seq.is_some()
        && request.page > 1
        && total_count > 0
        && offset >= total_count as usize
        && snapshot.retained_from_seq > 1
    {
        return Err(RuntimeQueryError::SnapshotTrimmed {
            snapshot_seq: snapshot.snapshot_seq,
            retained_from_seq: snapshot.retained_from_seq,
        });
    }

    let mut values = builder.values;
    values.push(SqlValue::Integer(request.page_size as i64));
    values.push(SqlValue::Integer(offset.min(i64::MAX as usize) as i64));
    let sql = format!(
        "SELECT CASE WHEN json_valid(e.payload_json) THEN json_extract(e.payload_json,'$.inboundToken') END AS inbound_token_json,\
                e.request_kind,e.client_attribution_json,e.seq,e.change_seq,e.event_id AS id,e.timestamp,e.kind,\
                e.client_variant,e.agent_role,e.agent_name,e.parent_thread_id,e.parent_turn_id,e.root_turn_id,\
                e.phase,e.outcome,e.status_code,e.request_id,e.session_key,e.session_source,e.client_kind,e.request_purpose,\
                e.endpoint_id,e.endpoint_name,e.feature_rule_id,e.client_model,\
                e.effective_model,e.upstream_model,e.failure_kind,e.failure_phase,\
                e.source_format,e.target_format,e.route_mode,\
                CASE WHEN json_valid(e.payload_json) THEN json_extract(e.payload_json,'$.transport') END AS transport,\
                e.upstream_status_code,\
                COALESCE(e.duration_ms,0) AS duration_ms,e.ttfb_ms,e.upstream_duration_ms,e.upstream_ttfb_ms,\
                COALESCE(e.failover,0) AS failover,e.project_name,e.project_source,e.local_user,\
                e.codex_thread_class,e.attribution_scope,\
                e.request_method,e.request_path,e.route_intent,e.model_group_id,e.model_group_name,\
                e.cache_read_state,e.cache_read_finality,e.cache_read_reason,e.hook_event,e.input_tokens,e.output_tokens,\
                e.cache_read_input_tokens,e.cache_creation_input_tokens,e.reasoning_tokens,e.tool_calls_json,\
                CASE WHEN json_valid(e.payload_json) THEN json_extract(e.payload_json,'$.sourceIP') END AS source_ip,\
                CASE WHEN json_valid(e.payload_json) THEN json_extract(e.payload_json,'$.streamTrace') END AS stream_trace_json,\
                CASE WHEN json_valid(e.payload_json) THEN json_extract(e.payload_json,'$.failureDetail') END AS failure_detail,\
                CASE WHEN json_valid(e.payload_json) THEN json_extract(e.payload_json,'$.message') END AS message,\
                e.output_span_ms,e.output_speed_tokens \
         FROM (SELECT seq FROM {page_table}{where_sql} ORDER BY timestamp DESC, seq DESC LIMIT ? OFFSET ?) AS page \
         JOIN runtime_events AS e ON e.seq = page.seq \
         ORDER BY e.timestamp DESC, e.seq DESC"
    );
    let events = {
        let mut statement = transaction.prepare(&sql)?;
        let rows = statement.query_map(params_from_iter(values.iter()), |row| {
            row.model::<EventListProjection>()
        })?;
        rows.map(|row| row.map(event_list_item_from_projection))
            .collect::<Result<Vec<_>, _>>()?
    };
    transaction.commit()?;
    Ok(EventPage {
        api_version: API_VERSION,
        next_cursor: events.last().map(|event| event.seq),
        previous_cursor: events.first().map(|event| event.seq),
        has_next: request.page < total_pages,
        has_previous: request.page > 1 && total_pages > 0,
        events,
        page: request.page,
        page_size: request.page_size,
        total_count,
        total_pages,
        snapshot_seq: snapshot.snapshot_seq,
        snapshot_change_seq: snapshot.snapshot_change_seq,
        history_generation: snapshot.history_generation,
        reset_generation: snapshot.reset_generation,
        retained_from_seq: snapshot.retained_from_seq,
        filters,
    })
}

pub fn request_chain(path: &Path, request_id: &str) -> QueryResult<RequestChain> {
    let connection = read_connection(path)?;
    request_chain_on(&connection, request_id)
}

pub fn request_chain_with_recent(
    path: &Path,
    request_id: &str,
    recent_changes: &[RuntimeChange],
) -> QueryResult<RequestChain> {
    let connection = read_connection(path)?;
    request_chain_with_recent_on(&connection, request_id, recent_changes)
}

pub fn request_chain_on(connection: &Connection, request_id: &str) -> QueryResult<RequestChain> {
    request_chain_with_recent_on(connection, request_id, &[])
}

pub fn request_chain_with_recent_on(
    connection: &Connection,
    request_id: &str,
    recent_changes: &[RuntimeChange],
) -> QueryResult<RequestChain> {
    let request_id = request_id.trim();
    if request_id.is_empty() || request_id.len() > 512 {
        return Err(RuntimeQueryError::InvalidInput(
            "requestID must contain 1 to 512 bytes".into(),
        ));
    }
    let mut statement = connection.prepare(
        "SELECT seq,change_seq,event_id,payload_json FROM runtime_events \
         WHERE request_id=?1 ORDER BY seq ASC,change_seq ASC LIMIT ?2",
    )?;
    let mut rows = statement.query((request_id, (REQUEST_CHAIN_LIMIT + 1) as i64))?;
    let mut persisted = Vec::new();
    while let Some(row) = rows.next()? {
        let seq = row.get::<_, i64>(0)?;
        let change_seq = row.get::<_, i64>(1)?;
        let event_id = row.get::<_, String>(2)?;
        let payload = row.get::<_, String>(3)?;
        let event =
            serde_json::from_str(&payload).map_err(|error| RuntimeQueryError::CorruptPayload {
                event_id,
                detail: error.to_string(),
            })?;
        persisted.push(RuntimeEventListItem::from_change(seq, change_seq, event));
    }
    let mut truncated = persisted.len() > REQUEST_CHAIN_LIMIT;
    persisted.truncate(REQUEST_CHAIN_LIMIT);
    let mut merged = persisted
        .into_iter()
        .map(|event| (event.id.clone(), event))
        .collect::<HashMap<_, _>>();
    for change in recent_changes
        .iter()
        .filter(|change| change.event.request_id.as_deref() == Some(request_id))
    {
        let item =
            RuntimeEventListItem::from_change(change.seq, change.change_seq, change.event.clone());
        if merged
            .get(&item.id)
            .is_none_or(|current| item.change_seq > current.change_seq)
        {
            merged.insert(item.id.clone(), item);
        }
    }
    let mut events = merged.into_values().collect::<Vec<_>>();
    events.sort_by_key(|event| (event.seq, event.change_seq));
    if events.len() > REQUEST_CHAIN_LIMIT {
        events.truncate(REQUEST_CHAIN_LIMIT);
        truncated = true;
    }
    if events.is_empty() {
        return Err(RuntimeQueryError::NotFound(format!(
            "runtime request {request_id} was not found"
        )));
    }
    Ok(RequestChain {
        api_version: API_VERSION,
        request_id: request_id.to_owned(),
        events,
        truncated,
    })
}
