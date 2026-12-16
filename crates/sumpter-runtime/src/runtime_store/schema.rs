use super::{
    Connection, DURATION_CRITICAL_MS, DURATION_SLOW_MS, HashSet, KIND_CLIENT, KIND_UPSTREAM,
    OptionalExtension, PROJECTION_BACKFILL_BATCH, PROJECTION_VERSION, RuntimeEvent, SCHEMA_VERSION,
    TTFB_CRITICAL_MS, TTFB_SLOW_MS, meta_i64, now, params, set_meta, update_event_projection,
};

/// Projection 11 only adds attribution values that can be recomputed from
/// retained event payloads.  Keep projection 10 as an online-upgrade source;
/// older projections may have incompatible columns/semantics and retain the
/// explicit recreate boundary.
const COMPATIBLE_PREVIOUS_PROJECTION_VERSION: i64 = 10;

pub(super) fn setup_connection(connection: &mut Connection) -> crate::database::Result<()> {
    setup_connection_with_preflight(connection, false)
}

pub(super) fn setup_connection_with_preflight(
    connection: &mut Connection,
    skip_issue_check: bool,
) -> crate::database::Result<()> {
    if !skip_issue_check
        && let Some(issue) =
            database_issue_on(connection).map_err(crate::database::Error::InvalidParameterName)?
    {
        return Err(crate::database::Error::InvalidParameterName(issue.message));
    }
    connection.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;
         PRAGMA wal_autocheckpoint = 1000;
         PRAGMA cache_size = -16384;
         PRAGMA temp_store = MEMORY;",
    )?;
    crate::entities::create_schema(connection)?;
    ensure_output_generation_columns(connection)?;
    ensure_upstream_timing_columns(connection)?;
    ensure_pricing_columns(connection)?;
    // Additive nullable observations: no historical classification/backfill.
    let attribution_columns = connection
        .prepare("PRAGMA table_info(runtime_events)")?
        .query_map(crate::database::params![], |row| row.get::<_, String>(1))?
        .collect::<Result<HashSet<_>, _>>()?;
    for column in [
        "request_kind",
        "client_attribution_json",
        "inbound_token_id",
        "inbound_token_name",
    ] {
        if !attribution_columns.contains(column) {
            connection.execute_batch(&format!(
                "ALTER TABLE runtime_events ADD COLUMN {column} TEXT"
            ))?;
        }
    }
    connection.execute_batch(
        "CREATE INDEX IF NOT EXISTS runtime_events_request_kind ON runtime_events(request_kind,seq) WHERE request_kind IS NOT NULL;
         CREATE INDEX IF NOT EXISTS runtime_events_inbound_token_id ON runtime_events(inbound_token_id,seq) WHERE inbound_token_id IS NOT NULL;",
    )?;
    ensure_inbound_token_backfill(connection)?;
    let upstream_timing_backfilled = backfill_upstream_timing(connection)?;
    let previous_version = meta_i64(connection, "schema_version")?.unwrap_or(0);
    if previous_version > SCHEMA_VERSION && !runtime_schema_supported(previous_version) {
        return Err(crate::database::Error::InvalidParameterName(format!(
            "runtime schema {previous_version} is newer than supported {SCHEMA_VERSION}"
        )));
    }
    ensure_completion_watermark(connection)?;
    crate::storage_metrics::ensure(connection)?;
    crate::codex_observation::ensure(connection)?;
    refresh_codex_roles(connection)?;
    let (
        hourly_rollup_meta_exists,
        output_generation_ready,
        pricing_matcher_ready,
        unprojected_exists,
        retained_event_count,
    ) = {
        let tx = connection.transaction()?;
        let hourly_rollup_meta_exists = meta_i64(&tx, "hourly_rollup_complete")?.is_some();
        let output_generation_ready = meta_i64(&tx, "output_generation_rollup")? == Some(3);
        let rollup_labels_ready = meta_i64(&tx, "rollup_accounting_labels")? == Some(1)
            && meta_i64(&tx, "rollup_cache_stats")? == Some(1);
        let pricing_matcher_ready = meta_i64(&tx, "pricing_matcher_rollup")?
            == Some(crate::pricing_matcher::PRICING_MATCHER_VERSION);
        let unprojected_exists = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events
                           WHERE projection_version>=0 AND projection_version<>?1 LIMIT 1)",
            params![PROJECTION_VERSION],
            |row| row.get::<_, bool>(0),
        )?;
        let retained_event_count = crate::storage_metrics::read(&tx)?.event_count;
        let retained_from_seq = tx.query_row(
            "SELECT COALESCE(MIN(seq), COALESCE((SELECT CAST(value AS INTEGER) FROM runtime_meta WHERE key='next_seq'), 1)) FROM runtime_events", crate::database::params![],
            |row| row.get::<_, i64>(0),
        )?;
        let defaults = [
            ("reset_generation", "0".to_string()),
            ("next_seq", "1".to_string()),
            ("next_change_seq", "1".to_string()),
            ("history_generation", "0".to_string()),
            ("retained_from_seq", retained_from_seq.to_string()),
            ("projection_backfill_cursor", "0".to_string()),
            (
                "projection_backfill_complete",
                i64::from(!unprojected_exists).to_string(),
            ),
            ("projection_indexes_ready", "0".to_string()),
            ("projection_backfill_failed", "0".to_string()),
            ("hourly_rollup_complete", "0".to_string()),
            ("hourly_rollup_max_seq", "0".to_string()),
            (
                "hourly_rollup_history_generation",
                meta_i64(&tx, "history_generation")?
                    .unwrap_or(0)
                    .to_string(),
            ),
            ("hourly_rollup_failed", "0".to_string()),
            ("user_deleted_events", "0".to_string()),
            ("user_deleted_requests", "0".to_string()),
            ("retained_event_count", retained_event_count.to_string()),
        ];
        for (key, value) in defaults {
            tx.execute(
                "INSERT INTO runtime_meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO NOTHING",
                params![key, value],
            )?;
        }
        if unprojected_exists {
            set_meta(&tx, "projection_backfill_complete", 0)?;
        }
        tx.execute(
            "INSERT INTO runtime_counters VALUES(1,0,0,0,0,0,0,0) ON CONFLICT(id) DO NOTHING",
            crate::database::params![],
        )?;
        tx.execute(
            "INSERT INTO runtime_retention(
                id,revision,updated_at
             ) VALUES(1,1,?1)
             ON CONFLICT(id) DO NOTHING",
            params![now()],
        )?;
        tx.execute(
            "INSERT INTO runtime_pricing_meta(id,revision,currency,updated_at)
             VALUES(1,1,'USD',?1) ON CONFLICT(id) DO NOTHING",
            params![now()],
        )?;
        tx.commit()?;
        (
            hourly_rollup_meta_exists,
            output_generation_ready && rollup_labels_ready,
            pricing_matcher_ready,
            unprojected_exists,
            retained_event_count,
        )
    };
    let official_pricing_seeded =
        ensure_builtin_official_pricing(connection, retained_event_count > 0)?;
    {
        let tx = connection.transaction()?;
        if previous_version < SCHEMA_VERSION
            || !hourly_rollup_meta_exists
            || !output_generation_ready
            || !pricing_matcher_ready
            || upstream_timing_backfilled
            || official_pricing_seeded
        {
            // Rollup columns and threshold semantics changed in v3. Rebuild all
            // retained buckets from projection columns; never read payload_json
            // for analytics.
            tx.execute(
                "DELETE FROM runtime_hourly_rollups",
                crate::database::params![],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO runtime_hourly_rollup_dirty(bucket_start)
                 SELECT DISTINCT (CAST(timestamp AS INTEGER) / 3600) * 3600
                 FROM runtime_events
                 WHERE is_in_flight=0 AND kind IN (?1,?2)",
                params![KIND_CLIENT, KIND_UPSTREAM],
            )?;
            let dirty_exists = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_hourly_rollup_dirty LIMIT 1)",
                crate::database::params![],
                |row| row.get::<_, bool>(0),
            )?;
            set_meta(
                &tx,
                "hourly_rollup_complete",
                i64::from(!unprojected_exists && !dirty_exists),
            )?;
        }
        set_meta(&tx, "schema_version", SCHEMA_VERSION)?;
        set_meta(&tx, "output_generation_rollup", 3)?;
        set_meta(&tx, "rollup_accounting_labels", 1)?;
        set_meta(&tx, "rollup_cache_stats", 1)?;
        set_meta(
            &tx,
            "pricing_matcher_rollup",
            crate::pricing_matcher::PRICING_MATCHER_VERSION,
        )?;
        set_meta(&tx, "projection_version", PROJECTION_VERSION)?;
        if !unprojected_exists {
            set_meta(&tx, "projection_backfill_complete", 1)?;
            if retained_event_count == 0 {
                create_projection_indexes(&tx)?;
            }
        }
        // Index-only upgrades must also reach databases whose projection was
        // already marked ready. This only schedules the missing DDL; it never
        // resets projection data or replays historical payloads.
        ensure_sticky_index_maintenance(&tx)?;
        tx.commit()?;
    }
    Ok(())
}

/// Schema 5 is current. Schema 6 was the temporary output-speed bump and uses
/// the same tables; it is normalized back to 5 instead of blocking startup.
fn runtime_schema_supported(version: i64) -> bool {
    version == SCHEMA_VERSION || version == 6
}

fn runtime_projection_supported(version: i64) -> bool {
    version == PROJECTION_VERSION || version == COMPATIBLE_PREVIOUS_PROJECTION_VERSION
}

fn ensure_output_generation_columns(connection: &Connection) -> crate::database::Result<()> {
    let columns = connection
        .prepare("PRAGMA table_info(runtime_hourly_rollups)")?
        .query_map(crate::database::params![], |row| row.get::<_, String>(1))?
        .collect::<Result<HashSet<_>, _>>()?;
    for (name, ddl) in [
        (
            "output_generation_tokens",
            "ALTER TABLE runtime_hourly_rollups ADD COLUMN output_generation_tokens INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "output_generation_ms",
            "ALTER TABLE runtime_hourly_rollups ADD COLUMN output_generation_ms INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "output_generation_requests",
            "ALTER TABLE runtime_hourly_rollups ADD COLUMN output_generation_requests INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "token_accounting_semantics",
            "ALTER TABLE runtime_hourly_rollups ADD COLUMN token_accounting_semantics TEXT NOT NULL DEFAULT ''",
        ),
        (
            "token_accounting_quality",
            "ALTER TABLE runtime_hourly_rollups ADD COLUMN token_accounting_quality TEXT NOT NULL DEFAULT ''",
        ),
        (
            "cache_stat_hit_requests",
            "ALTER TABLE runtime_hourly_rollups ADD COLUMN cache_stat_hit_requests INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "cache_stat_miss_requests",
            "ALTER TABLE runtime_hourly_rollups ADD COLUMN cache_stat_miss_requests INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "cache_stat_unknown_requests",
            "ALTER TABLE runtime_hourly_rollups ADD COLUMN cache_stat_unknown_requests INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "cache_stat_pending_requests",
            "ALTER TABLE runtime_hourly_rollups ADD COLUMN cache_stat_pending_requests INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "cache_stat_not_applicable_requests",
            "ALTER TABLE runtime_hourly_rollups ADD COLUMN cache_stat_not_applicable_requests INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "cache_stat_applicability_unknown_requests",
            "ALTER TABLE runtime_hourly_rollups ADD COLUMN cache_stat_applicability_unknown_requests INTEGER NOT NULL DEFAULT 0",
        ),
    ] {
        if !columns.contains(name) {
            connection.execute_batch(ddl)?;
        }
    }
    Ok(())
}

fn ensure_inbound_token_backfill(connection: &Connection) -> crate::database::Result<()> {
    let meta_exists = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='runtime_meta')",
        crate::database::params![],
        |row| row.get::<_, bool>(0),
    )?;
    if meta_exists && meta_i64(connection, "inbound_token_backfilled")?.unwrap_or(0) == 1 {
        return Ok(());
    }
    connection.execute(
        "UPDATE runtime_events
            SET inbound_token_id = json_extract(payload_json, '$.inboundToken.id'),
                inbound_token_name = json_extract(payload_json, '$.inboundToken.name')
          WHERE inbound_token_id IS NULL
            AND instr(payload_json, '\"inboundToken\"') > 0
            AND json_valid(payload_json)",
        crate::database::params![],
    )?;
    if meta_exists {
        set_meta(connection, "inbound_token_backfilled", 1)?;
    }
    Ok(())
}

fn ensure_upstream_timing_columns(connection: &Connection) -> crate::database::Result<()> {
    let columns = connection
        .prepare("PRAGMA table_info(runtime_events)")?
        .query_map(crate::database::params![], |row| row.get::<_, String>(1))?
        .collect::<Result<HashSet<_>, _>>()?;
    for (name, ddl) in [
        (
            "output_span_ms",
            "ALTER TABLE runtime_events ADD COLUMN output_span_ms INTEGER",
        ),
        (
            "output_speed_tokens",
            "ALTER TABLE runtime_events ADD COLUMN output_speed_tokens INTEGER",
        ),
        (
            "upstream_duration_ms",
            "ALTER TABLE runtime_events ADD COLUMN upstream_duration_ms INTEGER",
        ),
        (
            "upstream_ttfb_ms",
            "ALTER TABLE runtime_events ADD COLUMN upstream_ttfb_ms INTEGER",
        ),
    ] {
        if !columns.contains(name) {
            connection.execute_batch(ddl)?;
        }
    }
    Ok(())
}

fn ensure_pricing_columns(connection: &Connection) -> crate::database::Result<()> {
    let price_columns = connection
        .prepare("PRAGMA table_info(runtime_model_prices)")?
        .query_map(crate::database::params![], |row| row.get::<_, String>(1))?
        .collect::<Result<HashSet<_>, _>>()?;
    if !price_columns.contains("tiers_json") {
        connection.execute_batch("ALTER TABLE runtime_model_prices ADD COLUMN tiers_json TEXT")?;
    }
    let meta_columns = connection
        .prepare("PRAGMA table_info(runtime_pricing_meta)")?
        .query_map(crate::database::params![], |row| row.get::<_, String>(1))?
        .collect::<Result<HashSet<_>, _>>()?;
    for (name, ddl) in [
        (
            "official_source",
            "ALTER TABLE runtime_pricing_meta ADD COLUMN official_source TEXT",
        ),
        (
            "official_updated_at",
            "ALTER TABLE runtime_pricing_meta ADD COLUMN official_updated_at REAL",
        ),
        (
            "official_model_count",
            "ALTER TABLE runtime_pricing_meta ADD COLUMN official_model_count INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "official_tiered_model_count",
            "ALTER TABLE runtime_pricing_meta ADD COLUMN official_tiered_model_count INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "official_sync_error",
            "ALTER TABLE runtime_pricing_meta ADD COLUMN official_sync_error TEXT",
        ),
        (
            "official_digest",
            "ALTER TABLE runtime_pricing_meta ADD COLUMN official_digest TEXT",
        ),
        (
            "official_snapshot_version",
            "ALTER TABLE runtime_pricing_meta ADD COLUMN official_snapshot_version INTEGER NOT NULL DEFAULT 0",
        ),
    ] {
        if !meta_columns.contains(name) {
            connection.execute_batch(ddl)?;
        }
    }
    Ok(())
}

fn ensure_builtin_official_pricing(
    connection: &mut Connection,
    has_retained_events: bool,
) -> crate::database::Result<bool> {
    let (builtin_version, builtin_models, builtin_digest) =
        crate::pricing_matcher::builtin_official_snapshot();
    let existing_count: i64 = connection.query_row(
        "SELECT COUNT(*) FROM runtime_official_model_prices",
        crate::database::params![],
        |row| row.get(0),
    )?;
    let (revision, source, snapshot_version): (i64, Option<String>, i64) = connection.query_row(
        "SELECT revision,official_source,COALESCE(official_snapshot_version,0)
         FROM runtime_pricing_meta WHERE id=1",
        crate::database::params![],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let is_builtin_source = source.as_deref().unwrap_or("builtin") == "builtin";
    let should_seed =
        existing_count == 0 || (is_builtin_source && snapshot_version < *builtin_version);
    if should_seed {
        let next_revision = if has_retained_events {
            revision.saturating_add(1)
        } else {
            revision
        };
        let apple_now = now() - sumpter_core::events::APPLE_EPOCH_OFFSET_SECS;
        let transaction = connection.transaction()?;
        super::models::save_official_pricing(
            &transaction,
            "builtin",
            builtin_models,
            builtin_digest,
            next_revision,
            apple_now,
            Some(*builtin_version),
        )?;
        transaction.commit()?;
        return Ok(has_retained_events);
    }

    if existing_count > 0 && !is_builtin_source && snapshot_version < *builtin_version {
        let transaction = connection.transaction()?;
        let mut existing_models = Vec::new();
        {
            let mut stmt = transaction.prepare(
                "SELECT model_key,provider,input_per_million_micros,output_per_million_micros,
                        cache_read_per_million_micros,cache_creation_per_million_micros,tiers_json
                 FROM runtime_official_model_prices ORDER BY model_key ASC",
            )?;
            let rows = stmt.query_map(crate::database::params![], |row| {
                let tiers_raw: Option<String> = row.get(6)?;
                Ok(crate::pricing_matcher::OfficialModelPriceInput {
                    model_key: row.get(0)?,
                    provider: row.get(1)?,
                    input_per_million_micros: row.get(2)?,
                    output_per_million_micros: row.get(3)?,
                    cache_read_per_million_micros: row.get(4)?,
                    cache_creation_per_million_micros: row.get(5)?,
                    tiers: crate::pricing_matcher::parse_tiers_json(tiers_raw.as_deref()),
                })
            })?;
            for row in rows {
                existing_models.push(row?);
            }
        }
        let existing_keys: HashSet<String> = existing_models
            .iter()
            .map(|item| item.model_key.trim().to_ascii_lowercase())
            .collect();
        let missing: Vec<crate::pricing_matcher::OfficialModelPriceInput> = builtin_models
            .iter()
            .filter(|item| !existing_keys.contains(&item.model_key))
            .cloned()
            .collect();
        if missing.is_empty() {
            transaction.execute(
                "UPDATE runtime_pricing_meta SET official_snapshot_version=?1 WHERE id=1",
                params![*builtin_version],
            )?;
            transaction.commit()?;
            return Ok(false);
        }
        let mut combined = existing_models;
        combined.extend(missing.iter().cloned());
        combined.sort_by(|left, right| left.model_key.cmp(&right.model_key));
        let new_digest = crate::pricing_matcher::official_prices_digest(&combined);
        let model_count = combined.len() as i64;
        let tiered_count = combined
            .iter()
            .filter(|item| !item.tiers.is_empty())
            .count() as i64;
        let next_revision = if has_retained_events {
            revision.saturating_add(1)
        } else {
            revision
        };
        let apple_now = now() - sumpter_core::events::APPLE_EPOCH_OFFSET_SECS;
        super::models::supplement_official_pricing_rows(
            &transaction,
            &missing,
            &new_digest,
            model_count,
            tiered_count,
            next_revision,
            apple_now,
            *builtin_version,
        )?;
        transaction.commit()?;
        return Ok(has_retained_events);
    }

    Ok(false)
}

/// Repair client rows written before upstream timing was persisted. The
/// latest successful upstream attempt is the source of the generation window;
/// client timing remains untouched for latency diagnostics.
fn backfill_upstream_timing(connection: &Connection) -> crate::database::Result<bool> {
    if meta_i64(connection, "upstream_timing_backfilled")? == Some(1) {
        return Ok(false);
    }
    let changed = connection.execute(
        "UPDATE runtime_events AS client
         SET payload_json=json_set(payload_json,
                 '$.upstreamDurationMS', (
                 SELECT upstream.duration_ms FROM runtime_events AS upstream
                 WHERE upstream.kind='upstream' AND upstream.outcome='succeeded'
                   AND upstream.request_id=client.request_id
                 ORDER BY upstream.seq DESC LIMIT 1
             ),
                 '$.upstreamTTFBMS', (
                 SELECT upstream.ttfb_ms FROM runtime_events AS upstream
                 WHERE upstream.kind='upstream' AND upstream.outcome='succeeded'
                   AND upstream.request_id=client.request_id
                 ORDER BY upstream.seq DESC LIMIT 1
             )),
             upstream_duration_ms=(
                 SELECT upstream.duration_ms FROM runtime_events AS upstream
                 WHERE upstream.kind='upstream' AND upstream.outcome='succeeded'
                   AND upstream.request_id=client.request_id
                 ORDER BY upstream.seq DESC LIMIT 1
             ),
             upstream_ttfb_ms=(
                 SELECT upstream.ttfb_ms FROM runtime_events AS upstream
                 WHERE upstream.kind='upstream' AND upstream.outcome='succeeded'
                   AND upstream.request_id=client.request_id
                 ORDER BY upstream.seq DESC LIMIT 1
             )
         WHERE json_valid(client.payload_json)
           AND client.kind='client' AND client.is_in_flight=0
           AND client.request_id IS NOT NULL
           AND (client.upstream_duration_ms IS NULL OR client.upstream_ttfb_ms IS NULL)
           AND EXISTS (
                 SELECT 1 FROM runtime_events AS upstream
                 WHERE upstream.kind='upstream' AND upstream.outcome='succeeded'
                   AND upstream.request_id=client.request_id
             )",
        crate::database::params![],
    )?;
    set_meta(connection, "upstream_timing_backfilled", 1)?;
    Ok(changed > 0)
}

fn ensure_sticky_index_maintenance(connection: &Connection) -> crate::database::Result<()> {
    let mut missing = false;
    for name in [
        "runtime_events_session_sticky_v2",
        "runtime_events_project_sticky_v2",
        "runtime_events_sticky_session_v2",
        "runtime_events_sticky_project_v2",
    ] {
        let exists = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1)",
            params![name],
            |row| row.get::<_, bool>(0),
        )?;
        missing |= !exists;
    }
    if missing {
        set_meta(connection, "projection_indexes_ready", 0)?;
    }
    Ok(())
}

/// 当前 schema 的增量迁移：保留历史行，只补首次完成水位。
fn ensure_completion_watermark(connection: &mut Connection) -> crate::database::Result<()> {
    let transaction = connection.transaction()?;
    let columns = transaction
        .prepare("PRAGMA table_info(runtime_events)")?
        .query_map(crate::database::params![], |row| row.get::<_, String>(1))?
        .collect::<Result<HashSet<_>, _>>()?;
    if !columns.contains("completed_change_seq") {
        transaction
            .execute_batch("ALTER TABLE runtime_events ADD COLUMN completed_change_seq INTEGER;")?;
    }
    if meta_i64(&transaction, "completion_watermark_version")? != Some(1) {
        transaction.execute(
            "UPDATE runtime_events SET completed_change_seq=change_seq
             WHERE is_in_flight=0 AND completed_change_seq IS NULL",
            crate::database::params![],
        )?;
        // 旧版计数可能包含已轮换事件；迁移时一次性修复，热写入只维护差量。
        let counters = super::counters_from_connection(&transaction)?;
        super::models::save_counters(&transaction, &counters)?;
        set_meta(&transaction, "completion_watermark_version", 1)?;
    }
    transaction.execute_batch(
        "CREATE INDEX IF NOT EXISTS runtime_events_completion_change
         ON runtime_events(completed_change_seq) WHERE is_in_flight=0;",
    )?;
    transaction.commit()
}

pub(super) fn create_projection_indexes(connection: &Connection) -> crate::database::Result<()> {
    connection.execute_batch(
        "CREATE INDEX IF NOT EXISTS runtime_events_inflight_change_v2
             ON runtime_events(change_seq) WHERE is_in_flight=1;
         CREATE INDEX IF NOT EXISTS runtime_events_outcome_seq_v2
             ON runtime_events(outcome,seq DESC) WHERE is_in_flight=0;
         CREATE INDEX IF NOT EXISTS runtime_events_time_seq_v2
             ON runtime_events(timestamp DESC,seq DESC) WHERE is_in_flight=0;
         CREATE INDEX IF NOT EXISTS runtime_events_session_time_v2
             ON runtime_events(session_key,timestamp DESC,seq DESC)
             WHERE is_in_flight=0 AND session_key IS NOT NULL;
         CREATE INDEX IF NOT EXISTS runtime_events_project_time_v2
             ON runtime_events(project_id,timestamp DESC,seq DESC)
             WHERE is_in_flight=0 AND project_id IS NOT NULL;
         CREATE INDEX IF NOT EXISTS runtime_events_session_sticky_v2
             ON runtime_events(session_key,sticky_key);
         CREATE INDEX IF NOT EXISTS runtime_events_project_sticky_v2
             ON runtime_events(project_id,sticky_key);
         CREATE INDEX IF NOT EXISTS runtime_events_sticky_session_v2
             ON runtime_events(sticky_key,session_key);
         CREATE INDEX IF NOT EXISTS runtime_events_sticky_project_v2
             ON runtime_events(sticky_key,project_id);
         CREATE INDEX IF NOT EXISTS runtime_events_endpoint_time_v2
             ON runtime_events(endpoint_id,timestamp DESC,seq DESC)
             WHERE is_in_flight=0 AND endpoint_id IS NOT NULL;
         CREATE INDEX IF NOT EXISTS runtime_events_model_time_v2
             ON runtime_events(effective_model,timestamp DESC,seq DESC)
             WHERE is_in_flight=0 AND effective_model IS NOT NULL;
         CREATE INDEX IF NOT EXISTS runtime_events_failure_time_v2
             ON runtime_events(failure_kind,failure_phase,timestamp DESC,seq DESC)
             WHERE is_in_flight=0 AND outcome='failed';
         DROP INDEX IF EXISTS runtime_events_seq;
         DROP INDEX IF EXISTS runtime_events_change_seq;
         PRAGMA optimize;",
    )?;
    set_meta(connection, "projection_indexes_ready", 1)
}

pub(super) fn hourly_bucket_start(timestamp: f64) -> i64 {
    (timestamp / 3_600.0).floor() as i64 * 3_600
}

pub(super) fn mark_hourly_rollup_bucket(
    connection: &Connection,
    bucket_start: i64,
) -> crate::database::Result<()> {
    connection.execute(
        "INSERT OR IGNORE INTO runtime_hourly_rollup_dirty(bucket_start) VALUES(?1)",
        params![bucket_start],
    )?;
    set_meta(connection, "hourly_rollup_complete", 0)
}

pub(super) fn mark_event_hourly_rollup_dirty(
    connection: &Connection,
    event: &RuntimeEvent,
) -> crate::database::Result<()> {
    if matches!(event.kind.as_str(), KIND_CLIENT | KIND_UPSTREAM) && !event.is_in_flight() {
        mark_hourly_rollup_bucket(connection, hourly_bucket_start(event.timestamp))?;
    }
    Ok(())
}

pub(super) fn mark_request_hourly_rollups_dirty(
    connection: &Connection,
    request_id: &str,
) -> crate::database::Result<()> {
    let mut statement = connection.prepare(
        "SELECT timestamp FROM runtime_events
         WHERE request_id=?1 AND kind IN (?2,?3) AND is_in_flight=0",
    )?;
    let timestamps = statement
        .query_map(params![request_id, KIND_CLIENT, KIND_UPSTREAM], |row| {
            row.get::<_, f64>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut buckets = std::collections::BTreeSet::new();
    for ts in timestamps {
        buckets.insert(hourly_bucket_start(ts));
    }
    for bucket in buckets {
        connection.execute(
            "INSERT OR IGNORE INTO runtime_hourly_rollup_dirty(bucket_start) VALUES(?1)",
            params![bucket],
        )?;
    }
    set_meta(connection, "hourly_rollup_complete", 0)
}

#[derive(Default)]
pub(super) struct HourlyRollupAccumulator {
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
    input_tokens: i64,
    output_tokens: i64,
    cache_read_input_tokens: i64,
    cache_creation_input_tokens: i64,
    reasoning_tokens: i64,
    uncached_input_tokens: i64,
    processed_input_tokens: i64,
    processed_total_tokens: i64,
    usage_present_requests: i64,
    accounting_known_requests: i64,
    accounting_unknown_requests: i64,
    cache_read_reported_requests: i64,
    cache_read_hit_requests: i64,
    cache_eligible_requests: i64,
    cache_unknown_requests: i64,
    cache_read_token_numerator: i64,
    cache_read_token_denominator: i64,
    input_tokens_present: i64,
    output_tokens_present: i64,
    cache_read_input_tokens_present: i64,
    cache_creation_input_tokens_present: i64,
    reasoning_tokens_present: i64,
    cost_accounting_complete_requests: i64,
    cost_unknown_accounting_requests: i64,
    cost_numerator: i128,
    cost_priced_requests: i64,
    cost_unpriced_requests: i64,
    cost_unknown_requests: i64,
    output_generation_tokens: i64,
    output_generation_ms: i64,
    output_generation_requests: i64,
    token_accounting_semantics: Option<String>,
    token_accounting_quality: Option<String>,
    cache_stat_hit_requests: i64,
    cache_stat_miss_requests: i64,
    cache_stat_unknown_requests: i64,
    cache_stat_pending_requests: i64,
    cache_stat_not_applicable_requests: i64,
    cache_stat_applicability_unknown_requests: i64,
}

#[cfg(test)]
#[derive(Clone)]
pub(super) struct RollupPrice {
    pub(super) endpoint_id: Option<String>,
    pub(super) model_key: String,
    pub(super) effective_from: f64,
    pub(super) effective_to: Option<f64>,
    pub(super) input_per_million_micros: Option<i64>,
}

const SCOPED_PRICE_SEPARATOR: char = '\u{1f}';

pub(super) fn split_rollup_price_key(value: String) -> (Option<String>, String) {
    match value.split_once(SCOPED_PRICE_SEPARATOR) {
        Some((endpoint_id, model_key)) if !endpoint_id.is_empty() && !model_key.is_empty() => {
            (Some(endpoint_id.to_owned()), model_key.to_owned())
        }
        _ => (None, value),
    }
}

pub(super) fn load_rollup_prices_cached(
    transaction: &crate::database::Transaction<'_>,
    cache: &mut Option<(
        Option<i64>,
        std::sync::Arc<crate::pricing_matcher::PriceBook>,
    )>,
) -> crate::database::Result<(
    Option<i64>,
    std::sync::Arc<crate::pricing_matcher::PriceBook>,
)> {
    let revision = transaction
        .query_row(
            "SELECT revision FROM runtime_pricing_meta WHERE id=1",
            crate::database::params![],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    if let Some((cached_revision, book)) = cache
        && *cached_revision == revision
    {
        return Ok((revision, book.clone()));
    }
    let book = std::sync::Arc::new(load_rollup_price_book(transaction)?);
    *cache = Some((revision, book.clone()));
    Ok((revision, book))
}

fn load_rollup_price_book(
    transaction: &crate::database::Transaction<'_>,
) -> crate::database::Result<crate::pricing_matcher::PriceBook> {
    let mut book = crate::pricing_matcher::PriceBook::default();
    let mut statement = transaction.prepare(
        "SELECT model_key,effective_from,effective_to,input_per_million_micros,
                output_per_million_micros,cache_read_per_million_micros,
                cache_creation_per_million_micros,tiers_json
         FROM runtime_model_prices ORDER BY model_key,effective_from DESC,id DESC",
    )?;
    let manual_rows = statement.query_map(crate::database::params![], |row| {
        let (endpoint_id, model_key) = split_rollup_price_key(row.get(0)?);
        let tiers_raw: Option<String> = row.get(7)?;
        Ok((
            model_key,
            crate::pricing_matcher::ResolvedRateEntry {
                endpoint_id,
                effective_from: row.get(1)?,
                effective_to: row.get(2)?,
                input_per_million_micros: row.get(3)?,
                output_per_million_micros: row.get(4)?,
                cache_read_per_million_micros: row.get(5)?,
                cache_creation_per_million_micros: row.get(6)?,
                tiers: crate::pricing_matcher::parse_tiers_json(tiers_raw.as_deref()),
            },
        ))
    })?;
    for row in manual_rows {
        let (model_key, entry) = row?;
        book.insert_manual(&model_key, entry);
    }

    let mut official_stmt = transaction.prepare(
        "SELECT model_key,input_per_million_micros,output_per_million_micros,
                cache_read_per_million_micros,cache_creation_per_million_micros,tiers_json
         FROM runtime_official_model_prices ORDER BY model_key ASC",
    )?;
    let official_rows = official_stmt.query_map(crate::database::params![], |row| {
        let model_key: String = row.get(0)?;
        let tiers_raw: Option<String> = row.get(5)?;
        Ok((
            model_key,
            crate::pricing_matcher::ResolvedRateEntry {
                endpoint_id: None,
                effective_from: f64::NEG_INFINITY,
                effective_to: None,
                input_per_million_micros: row.get(1)?,
                output_per_million_micros: row.get(2)?,
                cache_read_per_million_micros: row.get(3)?,
                cache_creation_per_million_micros: row.get(4)?,
                tiers: crate::pricing_matcher::parse_tiers_json(tiers_raw.as_deref()),
            },
        ))
    })?;
    for row in official_rows {
        let (model_key, entry) = row?;
        book.insert_official(&model_key, entry);
    }
    Ok(book)
}

#[cfg(test)]
pub(super) fn resolve_rollup_price<'a>(
    prices: &'a [RollupPrice],
    endpoint_id: Option<&str>,
    model: &str,
    timestamp: f64,
) -> Option<&'a RollupPrice> {
    let matches_timestamp = |price: &&RollupPrice| {
        price.model_key == model
            && timestamp >= price.effective_from
            && price.effective_to.is_none_or(|to| timestamp < to)
    };
    if let Some(endpoint_price) =
        endpoint_id
            .filter(|value| !value.is_empty())
            .and_then(|endpoint| {
                prices.iter().find(|price| {
                    price.endpoint_id.as_deref() == Some(endpoint) && matches_timestamp(price)
                })
            })
    {
        return Some(endpoint_price);
    }
    prices
        .iter()
        .find(|price| price.endpoint_id.is_none() && matches_timestamp(price))
}

// rollup 的一行成本由多个互不相关的维度共同决定;打包成结构体只会多一层
// 只在这里用到的类型。
#[allow(clippy::too_many_arguments)]
pub(super) fn add_rollup_cost(
    accumulator: &mut HourlyRollupAccumulator,
    request_purpose: Option<&str>,
    timestamp: f64,
    endpoint_id: Option<&str>,
    effective_model: Option<&str>,
    upstream_model: Option<&str>,
    uncached_input: Option<i64>,
    cache_read: Option<i64>,
    cache_creation: Option<i64>,
    output: Option<i64>,
    processed_input: Option<i64>,
    semantics: Option<&str>,
    quality: Option<&str>,
    prices: &crate::pricing_matcher::PriceBook,
) {
    if request_purpose == Some("token_count") {
        return;
    }
    let accounting_known =
        matches!(semantics, Some("subset" | "independent")) && quality == Some("complete");
    let Some((uncached_input, output)) = accounting_known
        .then_some((uncached_input, output))
        .and_then(|values| match values {
            (Some(uncached), Some(output)) => Some((uncached.max(0), output.max(0))),
            _ => None,
        })
    else {
        accumulator.cost_unknown_accounting_requests = accumulator
            .cost_unknown_accounting_requests
            .saturating_add(1);
        accumulator.cost_unknown_requests = accumulator.cost_unknown_requests.saturating_add(1);
        return;
    };
    accumulator.cost_accounting_complete_requests = accumulator
        .cost_accounting_complete_requests
        .saturating_add(1);
    let cache_read = cache_read.unwrap_or(0).max(0);
    let cache_creation = cache_creation.unwrap_or(0).max(0);
    if effective_model.is_none() && upstream_model.is_none() {
        accumulator.cost_unpriced_requests = accumulator.cost_unpriced_requests.saturating_add(1);
        return;
    }
    let Some(price) = prices.resolve(endpoint_id, effective_model, upstream_model, timestamp)
    else {
        accumulator.cost_unpriced_requests = accumulator.cost_unpriced_requests.saturating_add(1);
        return;
    };
    let Some(request_numerator) = price.compute_numerator(
        uncached_input,
        cache_read,
        cache_creation,
        output,
        processed_input,
    ) else {
        accumulator.cost_unpriced_requests = accumulator.cost_unpriced_requests.saturating_add(1);
        return;
    };
    accumulator.cost_numerator = accumulator.cost_numerator.saturating_add(request_numerator);
    accumulator.cost_priced_requests = accumulator.cost_priced_requests.saturating_add(1);
}

pub(super) fn add_optional_token(total: &mut i64, presence: &mut i64, value: Option<i64>) {
    if let Some(value) = value {
        *total = total.saturating_add(value.max(0));
        *presence = presence.saturating_add(1);
    }
}

pub(super) fn rebuild_hourly_rollup_bucket_with_prices(
    connection: &mut Connection,
    bucket_start: i64,
    price_cache: &mut Option<(
        Option<i64>,
        std::sync::Arc<crate::pricing_matcher::PriceBook>,
    )>,
) -> crate::database::Result<bool> {
    let transaction = connection.transaction()?;
    let bucket_end = bucket_start.saturating_add(3_600);
    let mut accumulator = HourlyRollupAccumulator::default();
    let (price_revision, prices) = load_rollup_prices_cached(&transaction, price_cache)?;
    {
        let mut statement = transaction.prepare(
            "SELECT seq,kind,outcome,failover,duration_ms,ttfb_ms,upstream_duration_ms,upstream_ttfb_ms,request_purpose,usage_present,
                    input_tokens,output_tokens,cache_read_input_tokens,
                    cache_creation_input_tokens,reasoning_tokens,uncached_input_tokens,
                    processed_input_tokens,processed_total_tokens,
                    token_accounting_semantics,token_accounting_quality,endpoint_id,timestamp,effective_model,output_span_ms,upstream_model,COALESCE(output_speed_tokens, output_tokens),
                    phase,cache_read_state,cache_read_reason
             FROM runtime_events
             WHERE projection_version=?1 AND is_in_flight=0 AND kind IN ('client','upstream')
               AND timestamp>=?2 AND timestamp<?3
             ORDER BY seq ASC",
        )?;
        let mut rows = statement.query(params![
            PROJECTION_VERSION,
            bucket_start as f64,
            bucket_end as f64
        ])?;
        while let Some(row) = rows.next()? {
            accumulator.max_seq = accumulator.max_seq.max(row.get::<_, i64>(0)?);
            let kind = row.get::<_, String>(1)?;
            if kind == KIND_UPSTREAM {
                accumulator.upstream_attempts = accumulator.upstream_attempts.saturating_add(1);
                match row.get::<_, Option<String>>(2)?.as_deref() {
                    Some("succeeded") => {
                        accumulator.upstream_successes =
                            accumulator.upstream_successes.saturating_add(1)
                    }
                    Some("failed") => {
                        accumulator.upstream_failures =
                            accumulator.upstream_failures.saturating_add(1)
                    }
                    _ => {}
                }
                continue;
            }
            accumulator.client_requests = accumulator.client_requests.saturating_add(1);
            if row.get::<_, Option<String>>(26)?.as_deref() == Some("completed") {
                match row.get::<_, Option<String>>(27)?.as_deref() {
                    Some("hit") => {
                        accumulator.cache_stat_hit_requests =
                            accumulator.cache_stat_hit_requests.saturating_add(1);
                    }
                    Some("miss") => {
                        accumulator.cache_stat_miss_requests =
                            accumulator.cache_stat_miss_requests.saturating_add(1);
                    }
                    Some("pending") => {
                        accumulator.cache_stat_pending_requests =
                            accumulator.cache_stat_pending_requests.saturating_add(1);
                    }
                    Some("not_applicable") => {
                        accumulator.cache_stat_not_applicable_requests = accumulator
                            .cache_stat_not_applicable_requests
                            .saturating_add(1);
                    }
                    _ => match row.get::<_, Option<String>>(28)?.as_deref() {
                        None | Some("unknown_applicability") => {
                            accumulator.cache_stat_applicability_unknown_requests = accumulator
                                .cache_stat_applicability_unknown_requests
                                .saturating_add(1);
                        }
                        Some(_) => {
                            accumulator.cache_stat_unknown_requests =
                                accumulator.cache_stat_unknown_requests.saturating_add(1);
                        }
                    },
                }
            }
            let outcome = row.get::<_, Option<String>>(2)?;
            match outcome.as_deref() {
                Some("succeeded") => {
                    accumulator.client_successes = accumulator.client_successes.saturating_add(1)
                }
                Some("failed") => {
                    accumulator.client_failures = accumulator.client_failures.saturating_add(1)
                }
                Some("cancelled") => {
                    accumulator.client_cancelled = accumulator.client_cancelled.saturating_add(1)
                }
                _ => {
                    accumulator.client_unknown_results =
                        accumulator.client_unknown_results.saturating_add(1)
                }
            }
            let failover = row.get::<_, Option<i64>>(3)?.unwrap_or(0) != 0;
            if failover {
                accumulator.failovers = accumulator.failovers.saturating_add(1);
                if outcome.is_some() {
                    accumulator.failover_terminal_requests =
                        accumulator.failover_terminal_requests.saturating_add(1);
                    if outcome.as_deref() == Some("succeeded") {
                        accumulator.failover_recovered_requests =
                            accumulator.failover_recovered_requests.saturating_add(1);
                    }
                }
            }
            if let Some(value) = row.get::<_, Option<i64>>(4)?.filter(|value| *value >= 0) {
                accumulator.duration_ms_sum = accumulator.duration_ms_sum.saturating_add(value);
                accumulator.duration_count = accumulator.duration_count.saturating_add(1);
                if value > DURATION_SLOW_MS {
                    accumulator.duration_slow_count =
                        accumulator.duration_slow_count.saturating_add(1);
                }
                if value > DURATION_CRITICAL_MS {
                    accumulator.duration_critical_count =
                        accumulator.duration_critical_count.saturating_add(1);
                }
            }
            if let Some(value) = row.get::<_, Option<i64>>(5)?.filter(|value| *value >= 0) {
                accumulator.ttfb_ms_sum = accumulator.ttfb_ms_sum.saturating_add(value);
                accumulator.ttfb_count = accumulator.ttfb_count.saturating_add(1);
                if value > TTFB_SLOW_MS {
                    accumulator.ttfb_slow_count = accumulator.ttfb_slow_count.saturating_add(1);
                }
                if value > TTFB_CRITICAL_MS {
                    accumulator.ttfb_critical_count =
                        accumulator.ttfb_critical_count.saturating_add(1);
                }
            }
            let request_purpose = row.get::<_, Option<String>>(8)?;
            let usage_present = row.get::<_, Option<i64>>(9)?.unwrap_or(0) != 0;
            let input = row.get::<_, Option<i64>>(10)?;
            let output = row.get::<_, Option<i64>>(11)?;
            if outcome.as_deref() == Some("succeeded")
                && let Some(sample) = crate::runtime_query::output_generation_sample(
                    "client",
                    outcome.as_deref(),
                    false,
                    row.get::<_, Option<String>>(8)?.as_deref(),
                    row.get(25)?,
                    row.get(23)?,
                )
            {
                accumulator.output_generation_tokens = accumulator
                    .output_generation_tokens
                    .saturating_add(sample.output_tokens);
                accumulator.output_generation_ms = accumulator
                    .output_generation_ms
                    .saturating_add(sample.generation_ms);
                accumulator.output_generation_requests =
                    accumulator.output_generation_requests.saturating_add(1);
            }
            let cache_read = row.get::<_, Option<i64>>(12)?;
            let cache_creation = row.get::<_, Option<i64>>(13)?;
            let reasoning = row.get::<_, Option<i64>>(14)?;
            let uncached = row.get::<_, Option<i64>>(15)?;
            let processed_input = row.get::<_, Option<i64>>(16)?;
            let processed_total = row.get::<_, Option<i64>>(17)?;
            let semantics = row.get::<_, Option<String>>(18)?;
            let quality = row.get::<_, Option<String>>(19)?;
            let endpoint_id = row.get::<_, Option<String>>(20)?;
            let event_timestamp = row.get::<_, f64>(21)?;
            let effective_model = row.get::<_, Option<String>>(22)?;
            let upstream_model = row.get::<_, Option<String>>(24)?;
            add_rollup_cost(
                &mut accumulator,
                request_purpose.as_deref(),
                event_timestamp,
                endpoint_id.as_deref(),
                effective_model.as_deref(),
                upstream_model.as_deref(),
                uncached,
                cache_read,
                cache_creation,
                output,
                processed_input,
                semantics.as_deref(),
                quality.as_deref(),
                &prices,
            );
            if request_purpose.as_deref() == Some("token_count") || !usage_present {
                continue;
            }
            if let Some(sem) = semantics.as_deref().filter(|s| !s.is_empty()) {
                match accumulator.token_accounting_semantics.as_deref() {
                    None => accumulator.token_accounting_semantics = Some(sem.to_owned()),
                    Some(cur) if cur == "unknown" || sem == "unknown" => {
                        accumulator.token_accounting_semantics = Some("unknown".into());
                    }
                    Some(cur) if cur == sem || cur == "mixed" => {}
                    Some(_) => accumulator.token_accounting_semantics = Some("mixed".into()),
                }
            }
            let row_quality = quality
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown");
            match accumulator.token_accounting_quality.as_deref() {
                None => accumulator.token_accounting_quality = Some(row_quality.to_owned()),
                Some(cur) if cur == row_quality || cur == "mixed" => {}
                Some(_) => accumulator.token_accounting_quality = Some("mixed".into()),
            }
            accumulator.usage_present_requests =
                accumulator.usage_present_requests.saturating_add(1);
            add_optional_token(
                &mut accumulator.input_tokens,
                &mut accumulator.input_tokens_present,
                input,
            );
            add_optional_token(
                &mut accumulator.output_tokens,
                &mut accumulator.output_tokens_present,
                output,
            );
            add_optional_token(
                &mut accumulator.cache_read_input_tokens,
                &mut accumulator.cache_read_input_tokens_present,
                cache_read,
            );
            add_optional_token(
                &mut accumulator.cache_creation_input_tokens,
                &mut accumulator.cache_creation_input_tokens_present,
                cache_creation,
            );
            add_optional_token(
                &mut accumulator.reasoning_tokens,
                &mut accumulator.reasoning_tokens_present,
                reasoning,
            );
            if let Some(value) = uncached {
                accumulator.uncached_input_tokens = accumulator
                    .uncached_input_tokens
                    .saturating_add(value.max(0));
            }
            if let Some(value) = processed_input {
                accumulator.processed_input_tokens = accumulator
                    .processed_input_tokens
                    .saturating_add(value.max(0));
            }
            if let Some(value) = processed_total {
                accumulator.processed_total_tokens = accumulator
                    .processed_total_tokens
                    .saturating_add(value.max(0));
            }
            if let Some(value) = cache_read {
                accumulator.cache_read_reported_requests =
                    accumulator.cache_read_reported_requests.saturating_add(1);
                if value > 0 {
                    accumulator.cache_read_hit_requests =
                        accumulator.cache_read_hit_requests.saturating_add(1);
                }
            }
            let accounting_known = matches!(semantics.as_deref(), Some("subset" | "independent"));
            if accounting_known {
                accumulator.accounting_known_requests =
                    accumulator.accounting_known_requests.saturating_add(1);
            } else {
                accumulator.accounting_unknown_requests =
                    accumulator.accounting_unknown_requests.saturating_add(1);
            }
            if accounting_known {
                if let (Some(cache_read), Some(processed_input)) = (cache_read, processed_input) {
                    accumulator.cache_eligible_requests =
                        accumulator.cache_eligible_requests.saturating_add(1);
                    accumulator.cache_read_token_numerator = accumulator
                        .cache_read_token_numerator
                        .saturating_add(cache_read.max(0));
                    accumulator.cache_read_token_denominator = accumulator
                        .cache_read_token_denominator
                        .saturating_add(processed_input.max(0));
                } else {
                    accumulator.cache_unknown_requests =
                        accumulator.cache_unknown_requests.saturating_add(1);
                }
            } else {
                accumulator.cache_unknown_requests =
                    accumulator.cache_unknown_requests.saturating_add(1);
            }
        }
    }
    if accumulator.client_requests == 0 && accumulator.upstream_attempts == 0 {
        transaction.execute(
            "DELETE FROM runtime_hourly_rollups WHERE bucket_start=?1",
            params![bucket_start],
        )?;
    } else {
        transaction.execute(
            "INSERT OR REPLACE INTO runtime_hourly_rollups(
                bucket_start,bucket_end,max_seq,client_requests,client_successes,
                client_failures,client_cancelled,client_unknown_results,failovers,
                failover_terminal_requests,failover_recovered_requests,upstream_attempts,
                upstream_successes,upstream_failures,duration_ms_sum,duration_count,
                duration_slow_count,duration_critical_count,ttfb_ms_sum,ttfb_count,
                ttfb_slow_count,ttfb_critical_count,input_tokens,output_tokens,
                cache_read_input_tokens,cache_creation_input_tokens,reasoning_tokens,
                uncached_input_tokens,processed_input_tokens,processed_total_tokens,
                usage_present_requests,accounting_known_requests,accounting_unknown_requests,
                cache_read_reported_requests,cache_read_hit_requests,cache_eligible_requests,
                cache_unknown_requests,cache_read_token_numerator,cache_read_token_denominator,
                input_tokens_present,output_tokens_present,cache_read_input_tokens_present,
                cache_creation_input_tokens_present,reasoning_tokens_present,
                cost_accounting_complete_requests,cost_unknown_accounting_requests,
                cost_numerator,cost_priced_requests,cost_unpriced_requests,cost_unknown_requests,
                cost_price_revision,output_generation_tokens,output_generation_ms,
                output_generation_requests,token_accounting_semantics,token_accounting_quality,
                cache_stat_hit_requests,cache_stat_miss_requests,cache_stat_unknown_requests,
                cache_stat_pending_requests,cache_stat_not_applicable_requests,
                cache_stat_applicability_unknown_requests,updated_at
             ) VALUES(
                ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,
                ?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,
                ?33,?34,?35,?36,?37,?38,?39,?40,?41,?42,?43,?44,?45,?46,?47,
                ?48,?49,?50,?51,?52,?53,?54,?55,?56,?57,?58,?59,?60,?61,?62,?63)",
            params![
                bucket_start,
                bucket_end,
                accumulator.max_seq,
                accumulator.client_requests,
                accumulator.client_successes,
                accumulator.client_failures,
                accumulator.client_cancelled,
                accumulator.client_unknown_results,
                accumulator.failovers,
                accumulator.failover_terminal_requests,
                accumulator.failover_recovered_requests,
                accumulator.upstream_attempts,
                accumulator.upstream_successes,
                accumulator.upstream_failures,
                accumulator.duration_ms_sum,
                accumulator.duration_count,
                accumulator.duration_slow_count,
                accumulator.duration_critical_count,
                accumulator.ttfb_ms_sum,
                accumulator.ttfb_count,
                accumulator.ttfb_slow_count,
                accumulator.ttfb_critical_count,
                accumulator.input_tokens,
                accumulator.output_tokens,
                accumulator.cache_read_input_tokens,
                accumulator.cache_creation_input_tokens,
                accumulator.reasoning_tokens,
                accumulator.uncached_input_tokens,
                accumulator.processed_input_tokens,
                accumulator.processed_total_tokens,
                accumulator.usage_present_requests,
                accumulator.accounting_known_requests,
                accumulator.accounting_unknown_requests,
                accumulator.cache_read_reported_requests,
                accumulator.cache_read_hit_requests,
                accumulator.cache_eligible_requests,
                accumulator.cache_unknown_requests,
                accumulator.cache_read_token_numerator,
                accumulator.cache_read_token_denominator,
                accumulator.input_tokens_present,
                accumulator.output_tokens_present,
                accumulator.cache_read_input_tokens_present,
                accumulator.cache_creation_input_tokens_present,
                accumulator.reasoning_tokens_present,
                accumulator.cost_accounting_complete_requests,
                accumulator.cost_unknown_accounting_requests,
                accumulator
                    .cost_numerator
                    .clamp(i64::MIN as i128, i64::MAX as i128) as i64,
                accumulator.cost_priced_requests,
                accumulator.cost_unpriced_requests,
                accumulator.cost_unknown_requests,
                price_revision,
                accumulator.output_generation_tokens,
                accumulator.output_generation_ms,
                accumulator.output_generation_requests,
                accumulator.token_accounting_semantics.unwrap_or_default(),
                accumulator.token_accounting_quality.unwrap_or_default(),
                accumulator.cache_stat_hit_requests,
                accumulator.cache_stat_miss_requests,
                accumulator.cache_stat_unknown_requests,
                accumulator.cache_stat_pending_requests,
                accumulator.cache_stat_not_applicable_requests,
                accumulator.cache_stat_applicability_unknown_requests,
                now(),
            ],
        )?;
    }
    transaction.execute(
        "DELETE FROM runtime_hourly_rollup_dirty WHERE bucket_start=?1",
        params![bucket_start],
    )?;
    let dirty_exists = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_hourly_rollup_dirty LIMIT 1)",
        crate::database::params![],
        |row| row.get::<_, bool>(0),
    )?;
    if !dirty_exists && meta_i64(&transaction, "projection_backfill_complete")?.unwrap_or(0) == 1 {
        let max_seq = transaction.query_row(
            "SELECT COALESCE(MAX(seq),0) FROM runtime_events WHERE is_in_flight=0",
            crate::database::params![],
            |row| row.get::<_, i64>(0),
        )?;
        set_meta(&transaction, "hourly_rollup_max_seq", max_seq)?;
        set_meta(
            &transaction,
            "hourly_rollup_history_generation",
            meta_i64(&transaction, "history_generation")?.unwrap_or(0),
        )?;
        set_meta(&transaction, "hourly_rollup_complete", 1)?;
        set_meta(&transaction, "hourly_rollup_failed", 0)?;
    }
    transaction.commit()?;
    Ok(dirty_exists)
}

pub(super) fn projection_maintenance_needed(
    connection: &Connection,
) -> crate::database::Result<bool> {
    let rollup_dirty = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_hourly_rollup_dirty LIMIT 1)",
        crate::database::params![],
        |row| row.get::<_, bool>(0),
    )?;
    Ok(
        meta_i64(connection, "projection_backfill_complete")?.unwrap_or(0) == 0
            || meta_i64(connection, "projection_indexes_ready")?.unwrap_or(0) == 0
            || meta_i64(connection, "hourly_rollup_complete")?.unwrap_or(0) == 0
            || rollup_dirty,
    )
}

pub(super) fn backfill_projection_batch(
    connection: &mut Connection,
) -> crate::database::Result<bool> {
    let transaction = connection.transaction()?;
    let rows = {
        let mut statement = transaction.prepare(
            "SELECT seq,payload_json FROM runtime_events
             WHERE projection_version>=0 AND projection_version<>?1
             ORDER BY seq ASC LIMIT ?2",
        )?;
        statement
            .query_map(
                params![PROJECTION_VERSION, PROJECTION_BACKFILL_BATCH as i64],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )?
            .collect::<Result<Vec<_>, _>>()?
    };
    if rows.is_empty() {
        set_meta(&transaction, "projection_backfill_complete", 1)?;
        transaction.commit()?;
        return Ok(false);
    }
    let mut cursor = 0;
    let mut failed = 0i64;
    for (seq, payload) in &rows {
        cursor = cursor.max(*seq);
        match serde_json::from_str::<RuntimeEvent>(payload) {
            Ok(mut event) => {
                event.refresh_cache_read();
                let normalized_payload = serde_json::to_string(&event)
                    .map_err(|error| crate::database::Error::Conversion(Box::new(error)))?;
                transaction.execute(
                    "UPDATE runtime_events SET payload_json=?2 WHERE seq=?1",
                    params![seq, normalized_payload],
                )?;
                update_event_projection(&transaction, *seq, &event, &normalized_payload)?;
                mark_event_hourly_rollup_dirty(&transaction, &event)?;
            }
            Err(_) => {
                failed += 1;
                transaction.execute(
                    "UPDATE runtime_events SET projection_version=-1,payload_bytes=?2 WHERE seq=?1",
                    params![seq, payload.len().min(i64::MAX as usize) as i64],
                )?;
            }
        }
    }
    set_meta(&transaction, "projection_backfill_cursor", cursor)?;
    if failed > 0 {
        let total = meta_i64(&transaction, "projection_backfill_failed")?
            .unwrap_or(0)
            .saturating_add(failed);
        set_meta(&transaction, "projection_backfill_failed", total)?;
    }
    let more = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events
                       WHERE projection_version>=0 AND projection_version<>?1 LIMIT 1)",
        params![PROJECTION_VERSION],
        |row| row.get::<_, bool>(0),
    )?;
    if !more {
        set_meta(&transaction, "projection_backfill_complete", 1)?;
    }
    transaction.commit()?;
    Ok(more)
}

pub(super) fn advance_projection_indexes(connection: &Connection) -> crate::database::Result<bool> {
    let indexes = [
        (
            "runtime_events_inflight_change_v2",
            "CREATE INDEX runtime_events_inflight_change_v2 ON runtime_events(change_seq) WHERE is_in_flight=1",
        ),
        (
            "runtime_events_outcome_seq_v2",
            "CREATE INDEX runtime_events_outcome_seq_v2 ON runtime_events(outcome,seq DESC) WHERE is_in_flight=0",
        ),
        (
            "runtime_events_time_seq_v2",
            "CREATE INDEX runtime_events_time_seq_v2 ON runtime_events(timestamp DESC,seq DESC) WHERE is_in_flight=0",
        ),
        (
            "runtime_events_session_time_v2",
            "CREATE INDEX runtime_events_session_time_v2 ON runtime_events(session_key,timestamp DESC,seq DESC) WHERE is_in_flight=0 AND session_key IS NOT NULL",
        ),
        (
            "runtime_events_project_time_v2",
            "CREATE INDEX runtime_events_project_time_v2 ON runtime_events(project_id,timestamp DESC,seq DESC) WHERE is_in_flight=0 AND project_id IS NOT NULL",
        ),
        (
            "runtime_events_session_sticky_v2",
            "CREATE INDEX runtime_events_session_sticky_v2 ON runtime_events(session_key,sticky_key)",
        ),
        (
            "runtime_events_project_sticky_v2",
            "CREATE INDEX runtime_events_project_sticky_v2 ON runtime_events(project_id,sticky_key)",
        ),
        (
            "runtime_events_sticky_session_v2",
            "CREATE INDEX runtime_events_sticky_session_v2 ON runtime_events(sticky_key,session_key)",
        ),
        (
            "runtime_events_sticky_project_v2",
            "CREATE INDEX runtime_events_sticky_project_v2 ON runtime_events(sticky_key,project_id)",
        ),
        (
            "runtime_events_endpoint_time_v2",
            "CREATE INDEX runtime_events_endpoint_time_v2 ON runtime_events(endpoint_id,timestamp DESC,seq DESC) WHERE is_in_flight=0 AND endpoint_id IS NOT NULL",
        ),
        (
            "runtime_events_model_time_v2",
            "CREATE INDEX runtime_events_model_time_v2 ON runtime_events(effective_model,timestamp DESC,seq DESC) WHERE is_in_flight=0 AND effective_model IS NOT NULL",
        ),
        (
            "runtime_events_failure_time_v2",
            "CREATE INDEX runtime_events_failure_time_v2 ON runtime_events(failure_kind,failure_phase,timestamp DESC,seq DESC) WHERE is_in_flight=0 AND outcome='failed'",
        ),
        (
            "runtime_events_kind_time_seq_v2",
            "CREATE INDEX runtime_events_kind_time_seq_v2 ON runtime_events(kind,timestamp ASC,seq ASC) WHERE is_in_flight=0",
        ),
    ];
    for (name, sql) in indexes {
        let exists = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1)",
            params![name],
            |row| row.get::<_, bool>(0),
        )?;
        if !exists {
            connection.execute(sql, crate::database::params![])?;
            return Ok(true);
        }
    }
    connection.execute_batch(
        "DROP INDEX IF EXISTS runtime_events_seq;
         DROP INDEX IF EXISTS runtime_events_change_seq;
         PRAGMA optimize;",
    )?;
    set_meta(connection, "projection_indexes_ready", 1)?;
    Ok(false)
}

pub(super) fn run_projection_maintenance_with_prices(
    connection: &mut Connection,
    price_cache: &mut Option<(
        Option<i64>,
        std::sync::Arc<crate::pricing_matcher::PriceBook>,
    )>,
) -> crate::database::Result<bool> {
    if meta_i64(connection, "projection_backfill_complete")?.unwrap_or(0) == 0 {
        let more = backfill_projection_batch(connection)?;
        if more {
            return Ok(true);
        }
    }
    if meta_i64(connection, "projection_indexes_ready")?.unwrap_or(0) == 0 {
        let more = advance_projection_indexes(connection)?;
        if more {
            return Ok(true);
        }
    }
    if meta_i64(connection, "hourly_rollup_rebuild_requested")?.unwrap_or(0) != 0 {
        let mut cursor = meta_i64(connection, "hourly_rollup_rebuild_cursor")?.unwrap_or(i64::MIN);
        let mut reached_end = false;
        for _ in 0..64 {
            let min_ts_bound = if cursor == i64::MIN {
                f64::NEG_INFINITY
            } else {
                (cursor.saturating_add(3_600)) as f64
            };
            let next_ts = connection.query_row(
                "SELECT MIN(timestamp)
                 FROM runtime_events
                 WHERE is_in_flight=0 AND kind IN ('client','upstream')
                   AND timestamp >= ?1",
                crate::database::params![min_ts_bound],
                |row| row.get::<_, Option<f64>>(0),
            )?;
            let Some(ts) = next_ts else {
                reached_end = true;
                break;
            };
            let bucket_start = super::hourly_bucket_start(ts);
            mark_hourly_rollup_bucket(connection, bucket_start)?;
            cursor = bucket_start;
        }
        if reached_end {
            set_meta(connection, "hourly_rollup_rebuild_requested", 0)?;
        } else {
            set_meta(connection, "hourly_rollup_rebuild_cursor", cursor)?;
        }
        return Ok(true);
    }
    let dirty_bucket = connection
        .query_row(
            "SELECT bucket_start FROM runtime_hourly_rollup_dirty ORDER BY bucket_start ASC LIMIT 1", crate::database::params![],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    if let Some(bucket_start) = dirty_bucket {
        return rebuild_hourly_rollup_bucket_with_prices(connection, bucket_start, price_cache);
    }
    if meta_i64(connection, "hourly_rollup_complete")?.unwrap_or(0) == 0 {
        let max_seq = connection.query_row(
            "SELECT COALESCE(MAX(seq),0) FROM runtime_events WHERE is_in_flight=0",
            crate::database::params![],
            |row| row.get::<_, i64>(0),
        )?;
        set_meta(connection, "hourly_rollup_max_seq", max_seq)?;
        set_meta(
            connection,
            "hourly_rollup_history_generation",
            meta_i64(connection, "history_generation")?.unwrap_or(0),
        )?;
        set_meta(connection, "hourly_rollup_complete", 1)?;
    }
    Ok(false)
}

// Role-only correction for the current schema/projection. Older schemas retain
// their existing compatibility boundary; no migration or deletion is performed.
fn refresh_codex_roles(connection: &mut Connection) -> crate::database::Result<()> {
    if meta_i64(connection, "codex_role_revision")? == Some(2) {
        return Ok(());
    }
    let transaction = connection.transaction()?;
    let mut cursor = 0i64;
    loop {
        let rows = transaction.prepare("SELECT seq,payload_json FROM runtime_events WHERE seq>?1 AND (codex_metadata_present=1 OR client_kind='codex') ORDER BY seq LIMIT 256")?
            .query_map([cursor], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        if rows.is_empty() {
            break;
        }
        for (seq, payload) in rows {
            cursor = seq;
            let Ok(event) = serde_json::from_str::<RuntimeEvent>(&payload) else {
                continue;
            };
            crate::codex_observation::write(&transaction, seq, &event)?;
            let role = event.derived_agent_role();
            transaction.execute("UPDATE runtime_events SET agent_role=?2,payload_json=json_set(payload_json,'$.agentRole',?2),payload_bytes=length(CAST(json_set(payload_json,'$.agentRole',?2) AS BLOB)) WHERE seq=?1 AND (agent_role IS NULL OR agent_role<>?2)", params![seq, role])?;
        }
    }
    set_meta(&transaction, "codex_role_revision", 2)?;
    transaction.commit()?;
    Ok(())
}

pub(super) fn database_issue_on(
    connection: &Connection,
) -> Result<Option<super::RuntimeDatabaseIssue>, String> {
    let inspect = || -> crate::database::Result<Option<super::RuntimeDatabaseIssue>> {
        let tables = connection
            .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'runtime_%'")?
            .query_map(crate::database::params![], |row| row.get::<_, String>(0))?
            .collect::<Result<HashSet<_>, _>>()?;
        if tables.is_empty() {
            return Ok(None);
        }
        let version = if tables.contains("runtime_meta") {
            meta_i64(connection, "schema_version")?.unwrap_or(0)
        } else {
            0
        };
        let projection = if tables.contains("runtime_meta") {
            meta_i64(connection, "projection_version")?
        } else {
            None
        };
        let newer = (version > SCHEMA_VERSION && !runtime_schema_supported(version))
            || projection.is_some_and(|value| value > PROJECTION_VERSION);
        let mut incompatible = !runtime_schema_supported(version)
            || projection.is_none()
            || projection.is_some_and(|value| !runtime_projection_supported(value))
            || !tables.contains("runtime_events");
        if !incompatible && tables.contains("runtime_events") {
            let columns = connection
                .prepare("PRAGMA table_info(runtime_events)")?
                .query_map(crate::database::params![], |row| row.get::<_, String>(1))?
                .collect::<Result<HashSet<_>, _>>()?;
            incompatible = [
                "projection_version",
                "client_variant",
                "agent_role",
                "agent_name",
                "parent_thread_id",
                "parent_turn_id",
                "root_turn_id",
                "cache_read_state",
                "cache_read_finality",
                "cache_read_reason",
                "hook_event",
            ]
            .iter()
            .any(|column| !columns.contains(*column));
        }
        if !incompatible {
            incompatible = connection.query_row(
                "SELECT EXISTS(
                   SELECT 1 FROM runtime_events
                   WHERE projection_version NOT IN (?1,?2)
                   LIMIT 1
                 )",
                params![PROJECTION_VERSION, COMPATIBLE_PREVIOUS_PROJECTION_VERSION],
                |row| row.get::<_, bool>(0),
            )?;
        }
        if !incompatible && !newer {
            return Ok(None);
        }
        Ok(Some(super::RuntimeDatabaseIssue {
            code: if newer {
                "runtime_schema_newer"
            } else {
                "runtime_recreate_required"
            },
            schema_version: version,
            supported_schema_version: SCHEMA_VERSION,
            projection_version: projection,
            supported_projection_version: PROJECTION_VERSION,
            requires_recreate: !newer,
            message: if newer {
                format!(
                    "runtime schema {version} / projection {projection:?} is newer than supported {SCHEMA_VERSION}/{PROJECTION_VERSION}; 请升级 Sumpter"
                )
            } else {
                format!(
                    "检测到旧版 runtime 数据库（schema {version}），代理已停止。请在统计页确认清空并重建；旧事件不迁移。"
                )
            },
        }))
    };
    inspect().map_err(|error| error.to_string())
}
