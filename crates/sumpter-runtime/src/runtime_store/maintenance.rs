use super::{
    Arc, Connection, Duration, HashSet, Inner, KIND_CLIENT, Ordering, PendingBatch,
    RuntimeCleanupMutation, RuntimeCleanupPreview, RuntimePricingMutation, RuntimePricingUpdate,
    RuntimeRetentionMutation, RuntimeRetentionUpdate, StorageRotation, counters_from_connection,
    hourly_bucket_start, load_cached_storage, load_state, mark_hourly_rollup_bucket,
    mark_request_hourly_rollups_dirty, meta_i64, now, params, rotate_retention_now, set_meta,
    set_retention_max_age_meta, set_storage_limit_meta, setup_connection, write_batch,
};

pub(super) fn refresh_cached_storage(
    inner: &Arc<Inner>,
    connection: &Connection,
    force: bool,
) -> crate::database::Result<()> {
    let should_refresh = force
        || inner.state.lock().unwrap().storage_refreshed_at.elapsed() >= Duration::from_secs(1);
    if !should_refresh {
        return Ok(());
    }
    let storage = load_cached_storage(connection)?;
    let mut state = inner.state.lock().unwrap();
    state.storage = storage;
    state.history_generation = meta_i64(connection, "history_generation")?.unwrap_or(0);
    state.storage_refreshed_at = std::time::Instant::now();
    Ok(())
}

pub(super) fn reconcile_rotation_state(
    inner: &Arc<Inner>,
    connection: &Connection,
    rotation: &StorageRotation,
) -> crate::database::Result<()> {
    if rotation.deleted_event_ids.is_empty() {
        return Ok(());
    }
    crate::analytics_cache::invalidate_all();
    let refreshed = load_state(connection)?;
    let rotated = rotation.deleted_event_ids.iter().collect::<HashSet<_>>();
    let mut state = inner.state.lock().unwrap();
    state
        .recent_changes
        .retain(|change| !rotated.contains(&change.event.id));
    state.counters = refreshed.counters;
    let deltas = state
        .pending_counter_deltas
        .values()
        .copied()
        .collect::<Vec<_>>();
    for delta in deltas {
        state
            .counters
            .adjust(super::RuntimeCounters::default(), delta);
    }
    if state.pending_counter_deltas.is_empty() {
        state.latest_event = refreshed.latest_event;
    }
    state.history_generation = refreshed.history_generation;
    Ok(())
}

pub(super) fn run_retention_maintenance(
    inner: &Arc<Inner>,
    connection: &mut Connection,
) -> crate::database::Result<bool> {
    let rotation = rotate_retention_now(connection)?;
    if rotation.deleted_event_ids.is_empty() {
        return Ok(false);
    }
    refresh_cached_storage(inner, connection, true)?;
    reconcile_rotation_state(inner, connection, &rotation)?;
    Ok(true)
}

pub(super) fn commit_pending(
    inner: &Arc<Inner>,
    connection: &mut Connection,
    pending: &mut PendingBatch,
) -> crate::database::Result<()> {
    {
        let mut overflow = inner.overflow_completions.lock().unwrap();
        while let Some(msg) = overflow.pop_front() {
            pending.upsert(msg, inner);
        }
    }
    if pending.is_empty() {
        return Ok(());
    }
    #[cfg(test)]
    if inner.fail_writes.load(Ordering::Acquire) {
        return Err(crate::database::Error::InvalidQuery);
    }
    let mut batch = pending.take();
    batch.sort_by_key(|message| message.change_seq);
    let bytes: usize = batch.iter().map(|item| item.bytes).sum();
    let rotation = match write_batch(connection, &batch) {
        Ok(rotation) => rotation,
        Err(error) => {
            for message in batch {
                pending.messages.insert(message.event.id.clone(), message);
            }
            pending.bytes = bytes;
            pending.first_at.get_or_insert_with(std::time::Instant::now);
            return Err(error);
        }
    };
    let committed_change = batch
        .iter()
        .map(|message| message.change_seq)
        .max()
        .unwrap_or(0);
    let durable_counters = super::models::load_counters(connection)?;
    {
        let mut state = inner.state.lock().unwrap();
        state
            .pending_counter_deltas
            .retain(|change, _| *change > committed_change);
        state.counters = durable_counters;
        let deltas = state
            .pending_counter_deltas
            .values()
            .copied()
            .collect::<Vec<_>>();
        for delta in deltas {
            state
                .counters
                .adjust(super::RuntimeCounters::default(), delta);
        }
    }
    refresh_cached_storage(inner, connection, !rotation.deleted_event_ids.is_empty())?;
    inner
        .pending_events
        .fetch_sub(batch.len(), Ordering::AcqRel);
    inner.pending_bytes.fetch_sub(bytes, Ordering::AcqRel);
    reconcile_rotation_state(inner, connection, &rotation)?;
    let mut state = inner.state.lock().unwrap();
    state.last_commit_at = Some(now());
    state.last_error = None;
    state.last_write_error = None;
    inner.backpressure.store(false, Ordering::Release);
    inner.hard_backpressure.store(false, Ordering::Release);
    Ok(())
}

pub(super) fn validate_retention_update(update: &RuntimeRetentionUpdate) -> Result<(), String> {
    if update.expected_revision < 1 {
        return Err("expectedRevision 必须大于 0".into());
    }
    if update.max_age_days.is_some_and(|value| value < 1) {
        return Err("maxAgeDays 必须为空或至少为 1 天".into());
    }
    if update
        .storage_limit_bytes
        .is_some_and(|value| !(1_048_576..=i64::MAX).contains(&value))
    {
        return Err("storageLimitBytes 必须为空或至少为 1 MiB".into());
    }
    Ok(())
}

pub(super) fn load_retention_mutation(
    connection: &Connection,
) -> Result<RuntimeRetentionMutation, String> {
    Ok(RuntimeRetentionMutation {
        revision: super::models::retention(connection)
            .map_err(|error| error.to_string())?
            .revision,
        max_age_days: meta_i64(connection, "retention_max_age_days")
            .map_err(|error| error.to_string())?,
        storage_limit_bytes: meta_i64(connection, "storage_limit_bytes")
            .map_err(|error| error.to_string())?,
    })
}

pub(super) fn set_retention_database(
    inner: &Arc<Inner>,
    connection: &mut Connection,
    update: RuntimeRetentionUpdate,
) -> Result<RuntimeRetentionMutation, String> {
    validate_retention_update(&update)?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    let revision = super::models::retention(&transaction)
        .map_err(|error| error.to_string())?
        .revision;
    if revision != update.expected_revision {
        return Err(format!(
            "retention_revision_conflict: expected {}, current {revision}",
            update.expected_revision
        ));
    }
    let next_revision = revision.saturating_add(1);
    super::models::save_retention_revision(&transaction, next_revision)
        .map_err(|error| error.to_string())?;
    set_retention_max_age_meta(&transaction, update.max_age_days)
        .map_err(|error| error.to_string())?;
    set_storage_limit_meta(&transaction, update.storage_limit_bytes)
        .map_err(|error| error.to_string())?;
    transaction.commit().map_err(|error| error.to_string())?;
    let rotation = rotate_retention_now(connection).map_err(|error| error.to_string())?;
    refresh_cached_storage(inner, connection, true).map_err(|error| error.to_string())?;
    reconcile_rotation_state(inner, connection, &rotation).map_err(|error| error.to_string())?;
    load_retention_mutation(connection)
}

pub(super) fn validate_pricing_update(update: &RuntimePricingUpdate) -> Result<(), String> {
    if update.expected_revision < 1 {
        return Err("expectedRevision 必须大于 0".into());
    }
    let currency = update.currency.trim();
    if currency.len() != 3 || !currency.bytes().all(|byte| byte.is_ascii_uppercase()) {
        return Err("currency 必须是三个大写 ASCII 字母".into());
    }
    if update.prices.len() > 2_000 {
        return Err("价格规则不能超过 2000 条".into());
    }
    let mut unique = HashSet::new();
    let mut intervals = std::collections::HashMap::<String, Vec<(f64, Option<f64>)>>::new();
    for price in &update.prices {
        if price
            .endpoint_id
            .as_deref()
            .is_some_and(|value| value.contains('\u{1f}'))
        {
            return Err("endpointID 不能包含保留分隔符".into());
        }
        let model = price.model_key.trim();
        if model.is_empty() || model.len() > 512 {
            return Err("modelKey 不能为空且不能超过 512 字节".into());
        }
        if model.contains('\u{1f}') {
            return Err("modelKey 不能包含保留分隔符".into());
        }
        if !price.effective_from.is_finite()
            || price.effective_to.is_some_and(|value| !value.is_finite())
            || price
                .effective_to
                .is_some_and(|value| value <= price.effective_from)
        {
            return Err("价格生效时间无效".into());
        }
        for rate in [
            price.input_per_million_micros,
            price.output_per_million_micros,
            price.cache_read_per_million_micros,
            price.cache_creation_per_million_micros,
        ] {
            if rate.is_some_and(|value| value < 0) {
                return Err("价格不能为负数".into());
            }
        }
        crate::pricing_matcher::validate_price_tiers(&price.tiers)?;
        let storage_key = price
            .endpoint_id
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .map(|endpoint| format!("{endpoint}\u{1f}{model}"))
            .unwrap_or_else(|| model.to_owned());
        if !unique.insert((storage_key.clone(), price.effective_from.to_bits())) {
            return Err("同一 modelKey 与 effectiveFrom 不能重复".into());
        }
        intervals
            .entry(storage_key)
            .or_default()
            .push((price.effective_from, price.effective_to));
    }
    for ranges in intervals.values_mut() {
        ranges.sort_by(|left, right| left.0.total_cmp(&right.0));
        for pair in ranges.windows(2) {
            let previous_end = pair[0].1.unwrap_or(f64::INFINITY);
            if pair[1].0 < previous_end {
                return Err("同一入口与模型的价格生效时间区间不能重叠".into());
            }
        }
    }
    Ok(())
}

pub(super) fn replace_pricing_database(
    connection: &mut Connection,
    update: RuntimePricingUpdate,
) -> Result<RuntimePricingMutation, String> {
    validate_pricing_update(&update)?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    let revision =
        super::models::pricing_revision(&transaction).map_err(|error| error.to_string())?;
    if revision != update.expected_revision {
        return Err(format!(
            "pricing_revision_conflict: expected {}, current {revision}",
            update.expected_revision
        ));
    }
    if pricing_update_matches_database(&transaction, &update)? {
        transaction.commit().map_err(|error| error.to_string())?;
        return Ok(RuntimePricingMutation {
            revision,
            currency: update.currency.trim().to_owned(),
            price_count: update.prices.len(),
        });
    }
    let next_revision = revision.saturating_add(1);
    super::models::save_pricing(&transaction, &update, next_revision)
        .map_err(|error| error.to_string())?;
    let currency = update.currency.trim().to_owned();
    // Pricing is part of the rollup contract.  Never serve a bucket whose
    // cost was computed with the previous revision: clear the materialized
    // rows, mark every retained terminal-event bucket dirty, and let the
    // normal worker rebuild it before a rollup-backed trend is considered
    // complete.  The original event projections remain untouched.
    invalidate_hourly_rollups_for_pricing_change(&transaction)?;
    transaction.commit().map_err(|error| error.to_string())?;
    crate::analytics_cache::invalidate_all();
    Ok(RuntimePricingMutation {
        revision: next_revision,
        currency,
        price_count: update.prices.len(),
    })
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct PricingRowSnapshot {
    model_key: String,
    effective_from: u64,
    effective_to: Option<u64>,
    input_per_million_micros: Option<i64>,
    output_per_million_micros: Option<i64>,
    cache_read_per_million_micros: Option<i64>,
    cache_creation_per_million_micros: Option<i64>,
    tiers_json: String,
}

fn pricing_update_matches_database(
    connection: &Connection,
    update: &RuntimePricingUpdate,
) -> Result<bool, String> {
    let currency: String = connection
        .query_row(
            "SELECT currency FROM runtime_pricing_meta WHERE id=1",
            crate::database::params![],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if currency != update.currency.trim() {
        return Ok(false);
    }
    let mut expected = update
        .prices
        .iter()
        .map(|price| {
            let model_key = price
                .endpoint_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|endpoint| format!("{endpoint}\u{1f}{}", price.model_key.trim()))
                .unwrap_or_else(|| price.model_key.trim().to_owned());
            Ok(PricingRowSnapshot {
                model_key,
                effective_from: price.effective_from.to_bits(),
                effective_to: price.effective_to.map(f64::to_bits),
                input_per_million_micros: price.input_per_million_micros,
                output_per_million_micros: price.output_per_million_micros,
                cache_read_per_million_micros: price.cache_read_per_million_micros,
                cache_creation_per_million_micros: price.cache_creation_per_million_micros,
                tiers_json: crate::pricing_matcher::serialize_tiers_json(&price.tiers)?
                    .unwrap_or_default(),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    expected.sort();

    let mut actual = connection
        .prepare(
            "SELECT model_key,effective_from,effective_to,input_per_million_micros,
                    output_per_million_micros,cache_read_per_million_micros,
                    cache_creation_per_million_micros,tiers_json
             FROM runtime_model_prices ORDER BY model_key,effective_from",
        )
        .map_err(|error| error.to_string())?
        .query_map(crate::database::params![], |row| {
            Ok(PricingRowSnapshot {
                model_key: row.get(0)?,
                effective_from: row.get::<_, f64>(1)?.to_bits(),
                effective_to: row.get::<_, Option<f64>>(2)?.map(f64::to_bits),
                input_per_million_micros: row.get(3)?,
                output_per_million_micros: row.get(4)?,
                cache_read_per_million_micros: row.get(5)?,
                cache_creation_per_million_micros: row.get(6)?,
                tiers_json: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
            })
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    actual.sort();
    Ok(expected == actual)
}

pub(super) fn invalidate_hourly_rollups_for_pricing_change(
    transaction: &Connection,
) -> Result<(), String> {
    transaction
        .execute(
            "DELETE FROM runtime_hourly_rollups",
            crate::database::params![],
        )
        .map_err(|error| error.to_string())?;
    transaction
        .execute(
            "DELETE FROM runtime_hourly_rollup_dirty",
            crate::database::params![],
        )
        .map_err(|error| error.to_string())?;
    // Discover historical buckets incrementally in the worker.  A single
    // SELECT DISTINCT over the full event table here would hold the pricing
    // mutation transaction for the entire history and create the CPU spike
    // that this path is intended to avoid.
    set_meta(transaction, "hourly_rollup_rebuild_requested", 1)
        .map_err(|error| error.to_string())?;
    set_meta(transaction, "hourly_rollup_rebuild_cursor", i64::MIN)
        .map_err(|error| error.to_string())?;
    set_meta(transaction, "hourly_rollup_complete", 0).map_err(|error| error.to_string())?;
    set_meta(transaction, "hourly_rollup_max_seq", 0).map_err(|error| error.to_string())?;
    set_meta(transaction, "hourly_rollup_failed", 0).map_err(|error| error.to_string())?;
    Ok(())
}

pub(super) fn sync_official_pricing_database(
    connection: &mut Connection,
    update: crate::pricing_matcher::OfficialPricingSyncUpdate,
) -> Result<crate::pricing_matcher::OfficialPricingSyncMutation, String> {
    let apple_now = now() - sumpter_core::events::APPLE_EPOCH_OFFSET_SECS;
    if update.prices.is_empty() {
        let Some(sync_error) = update
            .sync_error
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Err("官方模型价格列表不能为空".into());
        };
        connection
            .execute(
                "UPDATE runtime_pricing_meta SET official_sync_error=?1 WHERE id=1",
                params![sync_error],
            )
            .map_err(|error| error.to_string())?;
        let (revision, source, model_count, tiered_count, updated_at) = connection
            .query_row(
                "SELECT revision,COALESCE(official_source,'builtin'),COALESCE(official_model_count,0),
                        COALESCE(official_tiered_model_count,0),COALESCE(official_updated_at,?1)
                 FROM runtime_pricing_meta WHERE id=1",
                params![apple_now],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, f64>(4)?,
                    ))
                },
            )
            .map_err(|error| error.to_string())?;
        return Ok(crate::pricing_matcher::OfficialPricingSyncMutation {
            revision,
            changed: false,
            source,
            model_count: model_count.max(0) as usize,
            tiered_model_count: tiered_count.max(0) as usize,
            updated_at,
        });
    }

    let source = update.source.trim();
    if source.is_empty() {
        return Err("官方价格来源 source 不能为空".into());
    }
    let normalized = crate::pricing_matcher::normalize_official_prices(&update.prices)?;
    if normalized.is_empty() {
        return Err("未解析到有效的官方模型价格".into());
    }
    let digest = crate::pricing_matcher::official_prices_digest(&normalized);
    let tiered_model_count = normalized
        .iter()
        .filter(|item| !item.tiers.is_empty())
        .count();

    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    let (revision, current_digest): (i64, Option<String>) = transaction
        .query_row(
            "SELECT revision,official_digest FROM runtime_pricing_meta WHERE id=1",
            crate::database::params![],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|error| error.to_string())?;
    if current_digest.as_deref() == Some(digest.as_str()) {
        transaction
            .execute(
                "UPDATE runtime_pricing_meta
                 SET official_source=?1,official_updated_at=?2,official_sync_error=NULL
                 WHERE id=1",
                params![source, apple_now],
            )
            .map_err(|error| error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())?;
        return Ok(crate::pricing_matcher::OfficialPricingSyncMutation {
            revision,
            changed: false,
            source: source.to_owned(),
            model_count: normalized.len(),
            tiered_model_count,
            updated_at: apple_now,
        });
    }

    let next_revision = revision.saturating_add(1);
    super::models::save_official_pricing(
        &transaction,
        source,
        &normalized,
        &digest,
        next_revision,
        apple_now,
        None,
    )
    .map_err(|error| error.to_string())?;
    invalidate_hourly_rollups_for_pricing_change(&transaction)?;
    transaction.commit().map_err(|error| error.to_string())?;
    crate::analytics_cache::invalidate_all();
    Ok(crate::pricing_matcher::OfficialPricingSyncMutation {
        revision: next_revision,
        changed: true,
        source: source.to_owned(),
        model_count: normalized.len(),
        tiered_model_count,
        updated_at: apple_now,
    })
}

pub(super) fn reset_database(
    inner: &Arc<Inner>,
    connection: &mut Connection,
) -> Result<i64, crate::database::Error> {
    let transaction = connection.transaction()?;
    transaction.execute("DELETE FROM runtime_events", crate::database::params![])?;
    transaction.execute(
        "DELETE FROM runtime_hourly_rollups",
        crate::database::params![],
    )?;
    transaction.execute(
        "DELETE FROM runtime_hourly_rollup_dirty",
        crate::database::params![],
    )?;
    transaction.execute("UPDATE runtime_counters SET client_requests=0,client_successes=0,client_failures=0,upstream_attempts=0,upstream_successes=0,upstream_failures=0,failovers=0 WHERE id=1", crate::database::params![])?;
    let generation = meta_i64(&transaction, "reset_generation")?.unwrap_or(0) + 1;
    set_meta(&transaction, "reset_generation", generation)?;
    let history_generation = meta_i64(&transaction, "history_generation")?.unwrap_or(0) + 1;
    set_meta(&transaction, "history_generation", history_generation)?;
    let next_seq = meta_i64(&transaction, "next_seq")?.unwrap_or(1);
    set_meta(&transaction, "retained_from_seq", next_seq)?;
    set_meta(&transaction, "retained_event_count", 0)?;
    set_meta(&transaction, "projection_backfill_cursor", 0)?;
    set_meta(&transaction, "projection_backfill_complete", 1)?;
    set_meta(&transaction, "projection_backfill_failed", 0)?;
    set_meta(&transaction, "hourly_rollup_complete", 1)?;
    set_meta(&transaction, "hourly_rollup_max_seq", 0)?;
    set_meta(
        &transaction,
        "hourly_rollup_history_generation",
        history_generation,
    )?;
    set_meta(&transaction, "hourly_rollup_failed", 0)?;
    for key in ["user_deleted_events", "user_deleted_requests"] {
        set_meta(&transaction, key, 0)?;
    }
    transaction.commit()?;
    crate::database::invalidate_read_pool(&inner.path);
    crate::analytics_cache::invalidate_all();
    refresh_cached_storage(inner, connection, true)?;
    inner.state.lock().unwrap().last_commit_at = Some(now());
    Ok(generation)
}

pub(super) fn validate_cleanup_cutoff(older_than: f64) -> Result<(), String> {
    if !older_than.is_finite() || older_than <= 0.0 {
        return Err("olderThan 必须是大于 0 的有限时间戳".into());
    }
    Ok(())
}

/// Select only complete request groups whose newest event is older than the
/// cutoff. Requests with any in-flight row remain wholly intact; rows without
/// a request ID are treated as independent events.
///
/// 一行是 `(event_id, request_id, kind, timestamp)`。
type ExpiredEventRow = (String, Option<String>, String, f64);

pub(super) fn cleanup_before_ids(
    connection: &Connection,
    older_than: f64,
) -> crate::database::Result<Vec<ExpiredEventRow>> {
    let mut statement = connection.prepare(
        "SELECT event_id,request_id,kind,timestamp
         FROM runtime_events AS candidate
         WHERE candidate.is_in_flight=0
           AND (
               candidate.request_id IS NULL
               OR trim(candidate.request_id)=''
               OR (
                   NOT EXISTS(
                       SELECT 1 FROM runtime_events AS newer
                       WHERE newer.request_id=candidate.request_id
                         AND newer.timestamp >= ?1
                   )
                   AND NOT EXISTS(
                       SELECT 1 FROM runtime_events AS active
                       WHERE active.request_id=candidate.request_id
                         AND active.is_in_flight=1
                   )
               )
           )
           AND candidate.timestamp < ?1
         ORDER BY candidate.timestamp ASC,candidate.seq ASC",
    )?;
    statement
        .query_map(params![older_than], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, f64>(3)?,
            ))
        })?
        .collect()
}

pub(super) fn cleanup_before_preview_database(
    connection: &Connection,
    older_than: f64,
) -> crate::database::Result<RuntimeCleanupPreview> {
    let deletable = cleanup_before_ids(connection, older_than)?;
    let deletable_events = deletable.len() as i64;
    let deletable_requests = deletable
        .iter()
        .filter(|(_, _, kind, _)| kind == KIND_CLIENT)
        .map(|(event_id, request_id, _, _)| {
            request_id
                .as_deref()
                .filter(|id| !id.trim().is_empty())
                .unwrap_or(event_id)
                .to_owned()
        })
        .collect::<HashSet<_>>()
        .len() as i64;
    let retained = connection.query_row(
        "SELECT COUNT(*) FROM runtime_events",
        crate::database::params![],
        |row| row.get::<_, i64>(0),
    )?;
    Ok(RuntimeCleanupPreview {
        older_than,
        deletable_events,
        deletable_requests,
        remaining_events: retained.saturating_sub(deletable_events),
    })
}

pub(super) fn cleanup_before_database(
    inner: &Arc<Inner>,
    connection: &mut Connection,
    older_than: f64,
) -> crate::database::Result<RuntimeCleanupMutation> {
    let transaction = connection.transaction()?;
    let deletable = cleanup_before_ids(&transaction, older_than)?;
    if deletable.is_empty() {
        let remaining_events = transaction.query_row(
            "SELECT COUNT(*) FROM runtime_events",
            crate::database::params![],
            |row| row.get::<_, i64>(0),
        )?;
        let history_generation = meta_i64(&transaction, "history_generation")?.unwrap_or(0);
        transaction.commit()?;
        return Ok(RuntimeCleanupMutation {
            older_than,
            deleted_events: 0,
            deleted_requests: 0,
            remaining_events,
            history_generation,
        });
    }
    let mut deleted_ids = Vec::with_capacity(deletable.len());
    for (event_id, request_id, kind, timestamp) in &deletable {
        if let Some(request_id) = request_id.as_deref().filter(|id| !id.trim().is_empty()) {
            mark_request_hourly_rollups_dirty(&transaction, request_id)?;
        } else if kind == KIND_CLIENT {
            mark_hourly_rollup_bucket(&transaction, hourly_bucket_start(*timestamp))?;
        }
        transaction.execute(
            "DELETE FROM runtime_events WHERE event_id=?1 AND is_in_flight=0",
            params![event_id],
        )?;
        deleted_ids.push(event_id.clone());
    }
    let counters = counters_from_connection(&transaction)?;
    transaction.execute(
        "UPDATE runtime_counters SET client_requests=?1,client_successes=?2,client_failures=?3,
         upstream_attempts=?4,upstream_successes=?5,upstream_failures=?6,failovers=?7 WHERE id=1",
        params![
            counters.client_requests,
            counters.client_successes,
            counters.client_failures,
            counters.upstream_attempts,
            counters.upstream_successes,
            counters.upstream_failures,
            counters.failovers,
        ],
    )?;
    let deleted_events = deleted_ids.len() as i64;
    let deleted_requests = deletable
        .iter()
        .filter(|(_, _, kind, _)| kind == KIND_CLIENT)
        .map(|(event_id, request_id, _, _)| {
            request_id
                .as_deref()
                .filter(|id| !id.trim().is_empty())
                .unwrap_or(event_id)
                .to_owned()
        })
        .collect::<HashSet<_>>()
        .len() as i64;
    let history_generation = meta_i64(&transaction, "history_generation")?.unwrap_or(0) + 1;
    set_meta(&transaction, "history_generation", history_generation)?;
    let retained_events = transaction.query_row(
        "SELECT COUNT(*) FROM runtime_events",
        crate::database::params![],
        |row| row.get::<_, i64>(0),
    )?;
    set_meta(&transaction, "retained_event_count", retained_events)?;
    let retained_from_seq = transaction.query_row(
        "SELECT COALESCE(MIN(seq), COALESCE((SELECT CAST(value AS INTEGER) FROM runtime_meta WHERE key='next_seq'),1)) FROM runtime_events", crate::database::params![],
        |row| row.get::<_, i64>(0),
    )?;
    set_meta(&transaction, "retained_from_seq", retained_from_seq)?;
    let user_deleted_events = meta_i64(&transaction, "user_deleted_events")?
        .unwrap_or(0)
        .saturating_add(deleted_events);
    let user_deleted_requests = meta_i64(&transaction, "user_deleted_requests")?
        .unwrap_or(0)
        .saturating_add(deleted_requests);
    set_meta(&transaction, "user_deleted_events", user_deleted_events)?;
    set_meta(&transaction, "user_deleted_requests", user_deleted_requests)?;
    set_meta(
        &transaction,
        "hourly_rollup_history_generation",
        history_generation,
    )?;
    transaction.commit()?;
    crate::database::invalidate_read_pool(&inner.path);
    crate::analytics_cache::invalidate_all();
    refresh_cached_storage(inner, connection, true)?;
    Ok(RuntimeCleanupMutation {
        older_than,
        deleted_events,
        deleted_requests,
        remaining_events: retained_events,
        history_generation,
    })
}

/// Drop and recreate every runtime-owned table in place. Keeping the same
/// path avoids invalidating readers while still guaranteeing that removed
/// legacy columns cannot survive the explicit user cutover.
pub(super) fn recreate_database(
    inner: &Arc<Inner>,
    connection: &mut Connection,
) -> Result<i64, crate::database::Error> {
    crate::database::invalidate_read_pool(&inner.path);
    let generation = rebuild_schema(connection)?;
    crate::database::invalidate_read_pool(&inner.path);
    crate::analytics_cache::invalidate_all();
    refresh_cached_storage(inner, connection, true)?;
    inner.state.lock().unwrap().last_commit_at = Some(now());
    Ok(generation)
}

pub(super) fn rebuild_schema(connection: &mut Connection) -> crate::database::Result<i64> {
    let previous_generation = meta_i64(connection, "reset_generation")
        .ok()
        .flatten()
        .unwrap_or(0);
    let previous_history_generation = meta_i64(connection, "history_generation")
        .ok()
        .flatten()
        .unwrap_or(0);
    connection.execute_batch(
        "DROP TABLE IF EXISTS runtime_codex_requests;
         DROP TABLE IF EXISTS runtime_events;
         DROP TABLE IF EXISTS runtime_storage_metrics;
         DROP TABLE IF EXISTS runtime_hourly_rollup_dirty;
         DROP TABLE IF EXISTS runtime_hourly_rollups;
         DROP TABLE IF EXISTS runtime_official_model_prices;
         DROP TABLE IF EXISTS runtime_model_prices;
         DROP TABLE IF EXISTS runtime_pricing_meta;
         DROP TABLE IF EXISTS runtime_retention;
         DROP TABLE IF EXISTS runtime_counters;
         DROP TABLE IF EXISTS runtime_meta;",
    )?;
    setup_connection(connection)?;
    let generation = previous_generation.saturating_add(1);
    let history_generation = previous_history_generation.saturating_add(1);
    set_meta(connection, "reset_generation", generation)?;
    set_meta(connection, "history_generation", history_generation)?;
    set_meta(
        connection,
        "hourly_rollup_history_generation",
        history_generation,
    )?;
    // Reclaim pages from the removed tables so this is a real fresh database,
    // not merely a schema reset with old payload pages left on the freelist.
    connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")?;
    Ok(generation)
}
