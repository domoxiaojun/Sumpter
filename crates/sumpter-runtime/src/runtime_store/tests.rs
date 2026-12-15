use super::*;

#[test]
fn historical_responses_websocket_trace_survives_reopen_queries_and_export() {
    let dir = test_dir("historical-responses-ws");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let trace = json!({"websocketTrace": {
        "stage":"relay", "handshakeStatus":101, "clientHandshakeStatus":101,
        "firstMessageWaitMS":300, "clientMessageCount":2, "upstreamMessageCount":4,
        "requests":{"counts":{"turn":2},"controls":{},"recent":[
            {"sequence":1,"kind":"turn","turnId":"turn-1","responseId":"resp-1","generate":true,"terminal":"response.completed"},
            {"sequence":2,"kind":"turn","turnId":"turn-2","responseId":"resp-2","generate":true,"terminal":"response.completed"}
        ],"dropped":0,"unobservedFrames":0,"unassociatedEvents":0}
    }});
    let mut value = event(
        "old-ws",
        KIND_CLIENT,
        101,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    value.transport = Some(sumpter_core::events::RuntimeTransport::Websocket);
    value.client_kind = Some(sumpter_core::events::ClientKind::Codex);
    value.session_id = Some("old-ws-session".into());
    value.route_intent = Some("responses_websocket".into());
    value.stream_trace = Some(serde_json::from_value(trace).unwrap());
    let original_trace = value.stream_trace.clone();
    store.enqueue(value, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();
    drop(store);
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let restored = store.event("old-ws").unwrap().unwrap().event;
    assert_eq!(restored.stream_trace, original_trace);
    assert_eq!(restored.status_code, 101);
    assert_eq!(restored.outcome, Some(RuntimeEventOutcome::Succeeded));
    let page =
        crate::runtime_query::events_page(&path, &crate::runtime_query::EventPageQuery::default())
            .unwrap();
    assert_eq!(page.events.len(), 1);
    let exported = store.export_session("old-ws-session").unwrap();
    let exported_trace = &exported["events"][0]["event"]["streamTrace"];
    assert_eq!(
        exported_trace["websocketTrace"]["requests"]["counts"]["turn"],
        2
    );
    assert!(exported_trace.get("usage").is_none());
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn source_ip_survives_persistence_restart_and_page_projection() {
    let dir = test_dir("source-ip");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    for (id, ip) in [
        ("v4", Some("192.0.2.25")),
        ("v6", Some("2001:db8::25")),
        ("legacy", None),
    ] {
        let mut value = event(
            id,
            KIND_CLIENT,
            200,
            RuntimeEventPhase::Completed,
            Some(RuntimeEventOutcome::Succeeded),
            event_now(),
        );
        value.source_ip = ip.map(str::to_owned);
        store.enqueue(value, RuntimeCounters::default()).unwrap();
    }
    store.flush().unwrap();
    drop(store);
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let page =
        crate::runtime_query::events_page(&path, &crate::runtime_query::EventPageQuery::default())
            .unwrap();
    for (id, ip) in [
        ("v4", Some("192.0.2.25")),
        ("v6", Some("2001:db8::25")),
        ("legacy", None),
    ] {
        assert_eq!(
            store.event(id).unwrap().unwrap().event.source_ip.as_deref(),
            ip
        );
        assert_eq!(
            page.events
                .iter()
                .find(|event| event.id == id)
                .unwrap()
                .source_ip
                .as_deref(),
            ip
        );
    }
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn last_store_handle_closes_writer_before_returning() {
    let dir = test_dir("orm-writer-shutdown");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let remaining = store.clone();
    let inner = Arc::downgrade(&store.inner);
    drop(store);
    remaining.flush().unwrap();
    assert!(inner.upgrade().is_some());
    drop(remaining);
    assert!(
        inner.upgrade().is_none(),
        "the worker must not retain the final store state"
    );
    assert!(
        !path.with_extension("sqlite3-wal").exists(),
        "the last writer must finish closing before a new reader opens the database"
    );
    remove_test_dir(&dir);
}

#[test]
fn pi_persistence_filters_and_session_export_preserve_attribution() {
    let dir = test_dir("pi-attribution");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let mut value = event(
        "pi-client",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    value.client_kind = Some(ClientKind::Pi);
    value.session_id = Some("pi-session".into());
    value.request_id = Some("pi-request".into());
    value.client_declared = ClientDeclaredMetadata::from_headers(&[
        ("x-sumpter-project".into(), "pi-project".into()),
        ("x-sumpter-workspace".into(), "/work/pi-project".into()),
        ("x-sumpter-user".into(), "local-user".into()),
        ("x-sumpter-agent-role".into(), "memory".into()),
        (
            "x-sumpter-agent-name".into(),
            "observational-memory/observer".into(),
        ),
    ]);
    store.enqueue(value, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();
    drop(store);
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let analytics = store
        .analytics_filtered(
            "24h",
            &AnalyticsFilter {
                client_kind: Some("pi".into()),
                session_id: Some("pi-session".into()),
                project: Some("pi-project".into()),
                agent_role: Some("memory".into()),
                agent_name: Some("observational-memory/observer".into()),
                ..AnalyticsFilter::default()
            },
        )
        .unwrap();
    assert_eq!(analytics["clientRequests"], 1);
    assert_eq!(analytics["projects"][0]["clientKinds"], json!(["pi"]));
    assert_eq!(analytics["projects"][0]["projectSource"], "workspace_local");
    assert_eq!(analytics["sessions"][0]["name"], "pi-session");
    let export = store.export_session("pi-session").unwrap();
    assert_eq!(export["clientKinds"], json!(["pi"]));
    let exported = &export["events"][0]["event"];
    assert_eq!(exported["clientKind"], "pi");
    assert!(exported["codexMetadata"].is_null());
    assert_eq!(exported["agentRole"], "memory");
    assert_eq!(exported["agentName"], "observational-memory/observer");
    assert!(exported["parentThreadID"].is_null());
    let page =
        crate::runtime_query::events_page(&path, &crate::runtime_query::EventPageQuery::default())
            .unwrap();
    let row = page
        .events
        .iter()
        .find(|row| row.id == "pi-client")
        .unwrap();
    assert!(row.details_omitted);
    assert!(row.client_declared.is_none());
    assert_eq!(row.agent_role.as_deref(), Some("memory"));
    assert_eq!(
        row.agent_name.as_deref(),
        Some("observational-memory/observer")
    );
    assert_eq!(row.session_id.as_deref(), Some("pi-session"));
    let connection = Connection::open(&path).unwrap();
    let projection: (String, String, Option<String>, Option<String>) = connection.query_row(
        "SELECT client_kind,session_key,codex_thread_class,attribution_scope FROM runtime_events WHERE event_id='pi-client'", crate::database::params![], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    ).unwrap();
    assert_eq!(projection, ("pi".into(), "pi-session".into(), None, None));
    drop(connection);
    drop(store);
    remove_test_dir(&dir);
}

fn test_dir(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "sumpter-runtime-store-{label}-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn event(
    id: &str,
    kind: &str,
    status_code: i64,
    phase: RuntimeEventPhase,
    outcome: Option<RuntimeEventOutcome>,
    timestamp: f64,
) -> RuntimeEvent {
    serde_json::from_value(json!({
        "id": id,
        "kind": kind,
        "durationMS": 25,
        "failover": false,
        "statusCode": status_code,
        "timestamp": timestamp,
        "phase": phase,
        "outcome": outcome,
    }))
    .unwrap()
}

fn remove_test_dir(path: &Path) {
    for _ in 0..20 {
        if std::fs::remove_dir_all(path).is_ok() || !path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn unknown_token_accounting_is_not_reported_as_mixed() {
    assert_eq!(
        merge_semantics(
            TokenAccountingSemantics::Subset,
            TokenAccountingSemantics::Unknown
        )
        .as_str(),
        "unknown"
    );
    assert_eq!(
        merge_semantics(
            TokenAccountingSemantics::Unknown,
            TokenAccountingSemantics::Independent
        )
        .as_str(),
        "unknown"
    );
    assert_eq!(
        merge_semantics(
            TokenAccountingSemantics::Subset,
            TokenAccountingSemantics::Independent
        )
        .as_str(),
        "mixed"
    );
}

#[test]
fn cleanup_before_deletes_only_complete_old_request_groups() {
    let dir = test_dir("cleanup-before");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let now = event_now();
    for (id, request_id, kind, timestamp, phase) in [
        (
            "old-client",
            Some("old-request"),
            KIND_CLIENT,
            now - 200.0,
            RuntimeEventPhase::Completed,
        ),
        (
            "old-upstream",
            Some("old-request"),
            KIND_UPSTREAM,
            now - 190.0,
            RuntimeEventPhase::Completed,
        ),
        (
            "mixed-client",
            Some("mixed-request"),
            KIND_CLIENT,
            now - 200.0,
            RuntimeEventPhase::Completed,
        ),
        (
            "mixed-upstream",
            Some("mixed-request"),
            KIND_UPSTREAM,
            now - 10.0,
            RuntimeEventPhase::Completed,
        ),
        (
            "active-client",
            Some("active-request"),
            KIND_CLIENT,
            now - 200.0,
            RuntimeEventPhase::Completed,
        ),
        (
            "active-upstream",
            Some("active-request"),
            KIND_UPSTREAM,
            now - 190.0,
            RuntimeEventPhase::InFlight,
        ),
    ] {
        let mut value = event(
            id,
            kind,
            200,
            phase,
            if phase == RuntimeEventPhase::Completed {
                Some(RuntimeEventOutcome::Succeeded)
            } else {
                None
            },
            timestamp,
        );
        value.request_id = request_id.map(str::to_owned);
        store.enqueue(value, RuntimeCounters::default()).unwrap();
    }
    store.flush().unwrap();

    let cutoff = now - 100.0;
    let preview = store.cleanup_before_preview(cutoff).unwrap();
    assert_eq!(preview.deletable_events, 2);
    assert_eq!(preview.deletable_requests, 1);
    let mutation = store.cleanup_before(cutoff).unwrap();
    assert_eq!(mutation.deleted_events, 2);
    assert_eq!(mutation.deleted_requests, 1);
    assert!(store.event("old-client").unwrap().is_none());
    assert!(store.event("old-upstream").unwrap().is_none());
    assert!(store.event("mixed-client").unwrap().is_some());
    assert!(store.event("active-upstream").unwrap().is_some());
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn schema_bootstrap_is_private_and_integral() {
    let dir = test_dir("schema");
    let path = dir.join("runtime.sqlite3");
    let (store, snapshot) = RuntimeStore::new(&path).unwrap();
    assert_eq!(snapshot, RuntimeSnapshot::default());
    store.flush().unwrap();
    let summary = store.summary();
    assert_eq!(summary.storage.schema_version, SCHEMA_VERSION);
    assert!(summary.storage.backfill_complete);
    assert!(summary.storage.indexes_ready);
    assert!(summary.storage.rollup_complete);
    assert_eq!(summary.storage.rollup_dirty_buckets, 0);

    let connection = Connection::open(&path).unwrap();
    assert_eq!(
        meta_i64(&connection, "schema_version").unwrap(),
        Some(SCHEMA_VERSION)
    );
    assert_eq!(
        connection
            .query_row(
                "PRAGMA integrity_check",
                crate::database::params![],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
        "ok"
    );
    for table in [
        "runtime_storage_metrics",
        "runtime_hourly_rollups",
        "runtime_hourly_rollup_dirty",
        "runtime_retention",
        "runtime_pricing_meta",
        "runtime_model_prices",
    ] {
        assert!(
            connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master
                         WHERE type='table' AND name=?1)",
                    [table],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap(),
            "missing table {table}"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    drop(connection);
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn legacy_schema_is_unchanged_until_explicit_recreation() {
    let dir = test_dir("schema-v2-migration");
    let path = dir.join("runtime.sqlite3");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE runtime_meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
                 INSERT INTO runtime_meta(key,value) VALUES('schema_version','1');
                 CREATE TABLE runtime_counters(
                    id INTEGER PRIMARY KEY,client_requests INTEGER NOT NULL,
                    client_successes INTEGER NOT NULL,client_failures INTEGER NOT NULL,
                    upstream_attempts INTEGER NOT NULL,upstream_successes INTEGER NOT NULL,
                    upstream_failures INTEGER NOT NULL,failovers INTEGER NOT NULL);
                 INSERT INTO runtime_counters VALUES(1,0,0,0,0,0,0,0);
                 CREATE TABLE runtime_events(
                    seq INTEGER PRIMARY KEY,change_seq INTEGER NOT NULL UNIQUE,
                    event_id TEXT NOT NULL UNIQUE,request_id TEXT,timestamp REAL NOT NULL,
                    kind TEXT NOT NULL,phase TEXT,outcome TEXT,status_code INTEGER NOT NULL,
                    client_kind TEXT,request_purpose TEXT,endpoint_id TEXT,failure_kind TEXT,
                    is_in_flight INTEGER NOT NULL,payload_json TEXT NOT NULL,
                    created_at REAL NOT NULL,updated_at REAL NOT NULL);",
        )
        .unwrap();
    let mut valid = event(
        "legacy-valid",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    valid.session_id = Some("legacy-session".into());
    let valid_payload = serde_json::to_string(&valid).unwrap();
    connection
        .execute(
            "INSERT INTO runtime_events VALUES(
                    1,1,'legacy-valid',NULL,?1,'client','completed','succeeded',200,
                    NULL,NULL,NULL,NULL,0,?2,0,0)",
            params![valid.timestamp, valid_payload],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO runtime_events VALUES(
                    2,2,'legacy-bad',NULL,?1,'client','completed','failed',500,
                    NULL,NULL,NULL,NULL,0,'{bad-json',0,0)",
            params![valid.timestamp],
        )
        .unwrap();

    drop(connection);
    let before = std::fs::read(&path).unwrap();
    let issue = RuntimeStore::database_issue(&path).unwrap().unwrap();
    assert_eq!(issue.code, "runtime_recreate_required");
    assert!(issue.requires_recreate);
    assert!(RuntimeStore::new(&path).is_err());
    assert!(
        std::fs::read(&path).unwrap() == before,
        "read-only rejection must preserve database bytes"
    );
    let (store, snapshot) = RuntimeStore::recreate_legacy(&path).unwrap();
    assert!(snapshot.recent_events.is_empty());
    assert_eq!(store.summary().storage.event_count, 0);
    assert!(RuntimeStore::database_issue(&path).unwrap().is_none());
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn projection_preserves_null_zero_and_protocol_cache_semantics() {
    use sumpter_core::config::ProviderProtocol;

    let dir = test_dir("projection-token-semantics");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let mut openai = event(
        "projection-openai",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    openai.target_format = Some(ProviderProtocol::OpenAIResponses);
    openai.stream_trace = serde_json::from_value(json!({
        "usage": {"inputTokens": 100, "outputTokens": 0, "cacheReadInputTokens": 60}
    }))
    .ok();
    store.enqueue(openai, RuntimeCounters::default()).unwrap();

    let mut anthropic = event(
        "projection-anthropic",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    anthropic.target_format = Some(ProviderProtocol::Anthropic);
    anthropic.stream_trace = serde_json::from_value(json!({
        "usage": {"inputTokens": 10, "cacheReadInputTokens": 5, "cacheCreationInputTokens": 2}
    }))
    .ok();
    store
        .enqueue(anthropic, RuntimeCounters::default())
        .unwrap();
    store.flush().unwrap();
    let connection = Connection::open(&path).unwrap();
    let openai_row = connection
        .query_row(
            "SELECT output_tokens,cache_creation_input_tokens,processed_input_tokens,
                        uncached_input_tokens,token_accounting_semantics,
                        token_accounting_quality FROM runtime_events WHERE event_id=?1",
            ["projection-openai"],
            |row| {
                Ok((
                    row.get::<_, Option<i64>>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(openai_row.0, Some(0), "显式 0 不能退化成 NULL");
    assert_eq!(openai_row.1, None, "上游缺失字段必须保留 NULL");
    assert_eq!(openai_row.2, Some(100));
    assert_eq!(openai_row.3, Some(40));
    assert_eq!(openai_row.4, "subset");
    assert_eq!(openai_row.5, "complete");
    let anthropic_row = connection
        .query_row(
            "SELECT output_tokens,processed_input_tokens,uncached_input_tokens,
                        token_accounting_semantics,token_accounting_quality
                 FROM runtime_events WHERE event_id=?1",
            ["projection-anthropic"],
            |row| {
                Ok((
                    row.get::<_, Option<i64>>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(anthropic_row.0, None);
    assert_eq!(anthropic_row.1, Some(17));
    assert_eq!(anthropic_row.2, Some(10));
    assert_eq!(anthropic_row.3, "independent");
    assert_eq!(anthropic_row.4, "partial");
    drop(connection);
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn sqlite_roundtrip_preserves_source_session_attribution() {
    let dir = test_dir("source-session-roundtrip");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let mut value = event(
        "source-session-event",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    value.session_id = Some("session-header-source".into());
    value.codex_metadata = serde_json::from_value(json!({
        "installationID": "sha256:display-only",
        "sourceInstallationID": "install-source-value",
        "sessionID": "codex-session-source",
        "threadID": "thread-source",
        "turnID": "turn-source",
        "windowNumber": 0, "contextWindowID": "context-source",
        "forkedFromOrdinalExclusive": 42, "turnTrigger": "user_input",
        "historyIngestRequested": false,
        "sourceWorkspacePaths": ["/Users/kkl/Documents/automode-proxy"],
    }))
    .ok();
    value.client_declared = serde_json::from_value(json!({
        "project": ".../automode-proxy",
        "workspace": ".../.claude/automode-proxy",
        "sourceProject": "automode-proxy",
        "sourceWorkspace": "/Users/kkl/.claude/automode-proxy",
    }))
    .ok();
    store.enqueue(value, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();
    drop(store);

    let (reopened, _) = RuntimeStore::new(&path).unwrap();
    let stored = reopened
        .event("source-session-event")
        .unwrap()
        .expect("source event survives reopen")
        .event;
    let codex = stored.codex_metadata.expect("codex source metadata");
    assert_eq!(
        codex.source_installation_id.as_deref(),
        Some("install-source-value")
    );
    assert_eq!(codex.session_id.as_deref(), Some("codex-session-source"));
    assert_eq!(codex.thread_id.as_deref(), Some("thread-source"));
    assert_eq!(codex.turn_id.as_deref(), Some("turn-source"));
    assert_eq!(codex.window_number, Some(0));
    assert_eq!(codex.context_window_id.as_deref(), Some("context-source"));
    assert_eq!(codex.forked_from_ordinal_exclusive, Some(42));
    assert_eq!(codex.turn_trigger.as_deref(), Some("user_input"));
    assert_eq!(codex.history_ingest_requested, Some(false));
    assert_eq!(
        codex.source_workspace_paths,
        vec!["/Users/kkl/Documents/automode-proxy"]
    );
    let declared = stored.client_declared.expect("client source metadata");
    assert_eq!(declared.source_project.as_deref(), Some("automode-proxy"));
    assert_eq!(
        declared.source_workspace.as_deref(),
        Some("/Users/kkl/.claude/automode-proxy")
    );

    let connection = Connection::open(&path).unwrap();
    let payload: String = connection
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE event_id=?1",
            ["source-session-event"],
            |row| row.get(0),
        )
        .unwrap();
    assert!(payload.contains("install-source-value"));
    assert!(payload.contains("/Users/kkl/.claude/automode-proxy"));
    drop(connection);
    drop(reopened);
    remove_test_dir(&dir);
}

#[test]
fn model_group_attribution_survives_update_reopen_and_list_projection() {
    let dir = test_dir("model-group-roundtrip");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let mut value = event(
        "group-event",
        KIND_CLIENT,
        0,
        RuntimeEventPhase::InFlight,
        None,
        event_now(),
    );
    value.model_group_id = Some("main".into());
    value.model_group_name = Some("主用".into());
    store
        .enqueue(value.clone(), RuntimeCounters::default())
        .unwrap();
    store.flush().unwrap();
    value.model_group_id = Some("backup".into());
    value.model_group_name = Some("备用".into());
    value.phase = Some(RuntimeEventPhase::Completed);
    value.outcome = Some(RuntimeEventOutcome::Succeeded);
    value.status_code = 200;
    store.enqueue(value, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();
    drop(store);
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let detail = store.event("group-event").unwrap().unwrap();
    let page = store
        .events(None, None, 10, None, None, None, None, None)
        .unwrap();
    assert_eq!(detail.event.model_group_id.as_deref(), Some("backup"));
    assert_eq!(page[0].model_group_name.as_deref(), Some("备用"));
    let row: (String, String) = Connection::open(&path).unwrap().query_row(
        "SELECT model_group_id,model_group_name FROM runtime_events WHERE event_id='group-event'", crate::database::params![], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(row, ("backup".into(), "备用".into()));
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn sticky_keys_for_project_aggregates_affinity_hashes_per_project() {
    let dir = test_dir("sticky-keys");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let push = |id: &str, workspace: &str, sticky: Option<&str>| {
        let mut value = event(
            id,
            KIND_CLIENT,
            200,
            RuntimeEventPhase::Completed,
            Some(RuntimeEventOutcome::Succeeded),
            event_now(),
        );
        value.codex_metadata = Some(
            serde_json::from_value(json!({
                "workspaces": { workspace: {} }
            }))
            .unwrap(),
        );
        value.sticky_key = sticky.map(str::to_owned);
        store.enqueue(value, RuntimeCounters::default()).unwrap();
    };
    push("alpha-1", ".../demo/alpha", Some("affinity-alpha"));
    push("alpha-2", ".../demo/alpha", Some("affinity-alpha"));
    push("beta-1", ".../demo/beta", Some("affinity-beta"));
    push("alpha-rejected", ".../demo/alpha", None);
    store.flush().unwrap();
    let project_of = |event_id: &str| -> String {
        Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT project_id FROM runtime_events WHERE event_id=?1",
                params![event_id],
                |row| row.get(0),
            )
            .unwrap()
    };
    let alpha = project_of("alpha-1");
    let beta = project_of("beta-1");
    assert_ne!(alpha, beta);
    // 同键去重、None 不入结果、按项目隔离。
    assert_eq!(
        store.sticky_keys_for_project(&alpha).unwrap(),
        vec!["affinity-alpha".to_owned()]
    );
    assert_eq!(
        store.sticky_keys_for_project(&beta).unwrap(),
        vec!["affinity-beta".to_owned()]
    );
    // 事件 payload 里的 stickyKey 保持亲和哈希原文。
    let detail = store.event("alpha-1").unwrap().unwrap();
    assert_eq!(detail.event.sticky_key.as_deref(), Some("affinity-alpha"));
    assert!(
        store
            .event("alpha-rejected")
            .unwrap()
            .unwrap()
            .event
            .sticky_key
            .is_none()
    );
    // 空项目号在 store 边界直接拒绝。
    assert!(store.sticky_keys_for_project("  ").is_err());
    // 同一 affinity 出现在两个项目时整次拒绝，不能把共享键交给全局归属表删除。
    push("beta-shared", ".../demo/beta", Some("affinity-alpha"));
    assert!(
        store
            .sticky_keys_for_project(&alpha)
            .unwrap_err()
            .contains("共享")
    );
    assert!(
        store
            .sticky_keys_for_project(&beta)
            .unwrap_err()
            .contains("共享")
    );
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn sticky_keys_for_session_isolates_conversations_and_collects_all_models() {
    let dir = test_dir("session-sticky-keys");
    let (store, _) = RuntimeStore::new(dir.join("runtime.sqlite3")).unwrap();
    let push = |id: &str, session: &str, key: Option<&str>, model: &str| {
        let mut value = event(
            id,
            KIND_CLIENT,
            200,
            RuntimeEventPhase::Completed,
            Some(RuntimeEventOutcome::Succeeded),
            event_now(),
        );
        value.session_id = Some(session.into());
        value.client_model = Some(model.into());
        value.sticky_key = key.map(str::to_owned);
        store.enqueue(value, RuntimeCounters::default()).unwrap();
    };
    push("a1", "session-a", Some("a-model-1"), "model-1");
    push("a2", "session-a", Some("a-model-1"), "model-1");
    push("a3", "session-a", Some("a-model-2"), "model-2");
    push("a4", "session-a", None, "model-3");
    push("a5", "session-a", Some(""), "model-3");
    push("b1", "session-b", Some("b-model-1"), "model-1");
    let mut in_flight = event(
        "a-inflight",
        KIND_CLIENT,
        0,
        RuntimeEventPhase::InFlight,
        None,
        event_now(),
    );
    in_flight.session_id = Some("session-a".into());
    in_flight.sticky_key = Some("a-inflight".into());
    store
        .enqueue(in_flight, RuntimeCounters::default())
        .unwrap();
    let mut keys = store.sticky_keys_for_session(" session-a ").unwrap();
    keys.sort();
    assert_eq!(keys, vec!["a-inflight", "a-model-1", "a-model-2"]);
    assert_eq!(
        store.sticky_keys_for_session("session-b").unwrap(),
        vec!["b-model-1"]
    );
    assert!(store.sticky_keys_for_session("absent").unwrap().is_empty());
    assert!(store.sticky_keys_for_session("  ").is_err());
    assert!(
        store
            .sticky_keys_for_session("unidentified_session")
            .is_err()
    );
    // Codex 只提供 threadID 时，复用统计页同一会话键。
    let mut thread = event(
        "thread",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    thread.codex_metadata = Some(serde_json::from_value(json!({"threadID": "thread-a"})).unwrap());
    thread.sticky_key = Some("thread-key".into());
    store.enqueue(thread, RuntimeCounters::default()).unwrap();
    assert_eq!(
        store.sticky_keys_for_session("thread-a").unwrap(),
        vec!["thread-key"]
    );
    push("shared", "session-b", Some("a-model-1"), "model-1");
    assert!(
        store
            .sticky_keys_for_session("session-a")
            .unwrap_err()
            .contains("共享")
    );
    assert!(
        store
            .sticky_keys_for_session("session-b")
            .unwrap_err()
            .contains("共享")
    );
    assert!(store.event("a1").unwrap().is_some());
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn sticky_queries_use_deduplicated_covering_indexes() {
    let dir = test_dir("sticky-query-plan");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    store.flush().unwrap();
    drop(store);
    let connection = Connection::open(&path).unwrap();
    for (sql, expected) in [
        (
            "EXPLAIN QUERY PLAN WITH keys AS (
                 SELECT DISTINCT sticky_key FROM runtime_events
                 WHERE session_key=?1 AND sticky_key IS NOT NULL AND sticky_key!=''
             ) SELECT keys.sticky_key, EXISTS (
                 SELECT 1 FROM runtime_events other
                 WHERE other.sticky_key=keys.sticky_key AND other.session_key IS NOT ?1
             ) FROM keys",
            [
                "runtime_events_session_sticky_v2",
                "runtime_events_sticky_session_v2",
            ],
        ),
        (
            "EXPLAIN QUERY PLAN WITH keys AS (
                 SELECT DISTINCT sticky_key FROM runtime_events
                 WHERE project_id=?1 AND sticky_key IS NOT NULL AND sticky_key!=''
             ) SELECT keys.sticky_key, EXISTS (
                 SELECT 1 FROM runtime_events other
                 WHERE other.sticky_key=keys.sticky_key AND other.project_id IS NOT ?1
             ) FROM keys",
            [
                "runtime_events_project_sticky_v2",
                "runtime_events_sticky_project_v2",
            ],
        ),
    ] {
        let plan = connection
            .prepare(sql)
            .unwrap()
            .query_map(params!["session-or-project"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join("\n");
        for index in expected {
            assert!(
                plan.contains(index),
                "query plan did not use {index}: {plan}"
            );
        }
    }
    remove_test_dir(&dir);
}

#[test]
fn sticky_indexes_upgrade_without_resetting_projection_state() {
    let dir = test_dir("sticky-index-upgrade");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    store
        .enqueue(
            event(
                "sticky-history",
                KIND_CLIENT,
                200,
                RuntimeEventPhase::Completed,
                Some(RuntimeEventOutcome::Succeeded),
                event_now(),
            ),
            RuntimeCounters::default(),
        )
        .unwrap();
    store.flush().unwrap();
    drop(store);
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "DROP INDEX runtime_events_session_sticky_v2;
             DROP INDEX runtime_events_project_sticky_v2;
             DROP INDEX runtime_events_sticky_session_v2;
             DROP INDEX runtime_events_sticky_project_v2;
             UPDATE runtime_meta SET value='1' WHERE key='projection_indexes_ready';",
        )
        .unwrap();
    drop(connection);

    let (store, _) = RuntimeStore::new(&path).unwrap();
    let connection = Connection::open(&path).unwrap();
    // Maintenance is incremental and flush only drains the command queue.
    // Wait for its actual completion, including the final readiness update.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let ready = connection
            .query_row(
                "SELECT value FROM runtime_meta WHERE key='projection_indexes_ready'",
                params![],
                |row| row.get::<_, String>(0),
            )
            .unwrap();
        if ready == "1" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "index maintenance timed out"
        );
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    let missing = connection
        .query_row(
            "SELECT COUNT(*) FROM (SELECT name FROM sqlite_master WHERE type='index' AND name IN
             ('runtime_events_session_sticky_v2','runtime_events_project_sticky_v2',
              'runtime_events_sticky_session_v2','runtime_events_sticky_project_v2'))",
            params![],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(missing, 4);
    assert_eq!(
        connection
            .query_row(
                "SELECT value FROM runtime_meta WHERE key='projection_indexes_ready'",
                params![],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
        "1"
    );
    assert!(
        connection
            .query_row(
                "SELECT COUNT(*) FROM runtime_events WHERE event_id='sticky-history'",
                params![],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
            == 1
    );
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn pending_upsert_keeps_seq_and_advances_change_seq() {
    let dir = test_dir("upsert");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let first = store
        .enqueue(
            event(
                "event-1",
                KIND_CLIENT,
                0,
                RuntimeEventPhase::InFlight,
                None,
                event_now(),
            ),
            RuntimeCounters::default(),
        )
        .unwrap();
    let second = store
        .enqueue(
            event(
                "event-1",
                KIND_CLIENT,
                200,
                RuntimeEventPhase::Completed,
                Some(RuntimeEventOutcome::Succeeded),
                event_now(),
            ),
            RuntimeCounters {
                client_requests: 1,
                client_successes: 1,
                ..RuntimeCounters::default()
            },
        )
        .unwrap();
    assert_eq!(first.seq, second.seq);
    assert!(second.change_seq > first.change_seq);
    store.flush().unwrap();
    let stored = store.event("event-1").unwrap().unwrap();
    assert_eq!(stored.seq, first.seq);
    assert_eq!(stored.change_seq, second.change_seq);
    assert_eq!(stored.event.phase, Some(RuntimeEventPhase::Completed));
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn hourly_rollup_waits_for_terminal_event_and_never_double_counts_upsert() {
    use sumpter_core::config::ProviderProtocol;

    let dir = test_dir("hourly-rollup-upsert");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let timestamp = event_now();
    let mut in_flight = event(
        "rollup-upsert",
        KIND_CLIENT,
        0,
        RuntimeEventPhase::InFlight,
        None,
        timestamp,
    );
    in_flight.target_format = Some(ProviderProtocol::OpenAIResponses);
    store
        .enqueue(in_flight.clone(), RuntimeCounters::default())
        .unwrap();
    store.flush().unwrap();

    in_flight.phase = Some(RuntimeEventPhase::Completed);
    in_flight.outcome = Some(RuntimeEventOutcome::Succeeded);
    in_flight.status_code = 200;
    in_flight.duration_ms = 120;
    in_flight.ttfb_ms = Some(30);
    in_flight.stream_trace = serde_json::from_value(json!({
        "usage": {
            "inputTokens": 100,
            "outputTokens": 20,
            "cacheReadInputTokens": 60,
            "cacheCreationInputTokens": 0
        }
    }))
    .ok();
    store
        .enqueue(
            in_flight,
            RuntimeCounters {
                client_requests: 1,
                client_successes: 1,
                ..RuntimeCounters::default()
            },
        )
        .unwrap();
    store.flush().unwrap();
    for _ in 0..200 {
        let connection = Connection::open(&path).unwrap();
        if meta_i64(&connection, "hourly_rollup_complete").unwrap() == Some(1) {
            break;
        }
        drop(connection);
        thread::sleep(Duration::from_millis(10));
    }
    let connection = Connection::open(&path).unwrap();
    let row = connection
        .query_row(
            "SELECT client_requests,client_successes,duration_count,duration_ms_sum,
                        input_tokens,output_tokens,cache_read_input_tokens,
                        processed_input_tokens,cache_read_token_numerator,
                        cache_read_token_denominator
                 FROM runtime_hourly_rollups WHERE bucket_start=?1",
            params![hourly_bucket_start(timestamp)],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, i64>(9)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(row, (1, 1, 1, 120, 100, 20, 60, 100, 60, 100));
    assert_eq!(
        meta_i64(&connection, "hourly_rollup_max_seq").unwrap(),
        Some(1)
    );
    drop(connection);
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn hourly_rollup_price_prefers_endpoint_rule_and_falls_back_to_global() {
    let make_price = |endpoint_id: Option<&str>, input_rate| RollupPrice {
        endpoint_id: endpoint_id.map(ToOwned::to_owned),
        model_key: "rollup-model".into(),
        effective_from: 0.0,
        effective_to: None,
        input_per_million_micros: Some(input_rate),
    };
    let prices = vec![make_price(None, 1), make_price(Some("endpoint-a"), 9)];
    assert_eq!(
        resolve_rollup_price(&prices, Some("endpoint-a"), "rollup-model", 10.0)
            .and_then(|price| price.input_per_million_micros),
        Some(9)
    );
    assert_eq!(
        resolve_rollup_price(&prices, Some("endpoint-b"), "rollup-model", 10.0)
            .and_then(|price| price.input_per_million_micros),
        Some(1)
    );
    assert_eq!(
        split_rollup_price_key("endpoint-a\u{1f}rollup-model".into()),
        (Some("endpoint-a".into()), "rollup-model".into())
    );
}

#[test]
fn retention_and_pricing_mutations_are_serialized_by_the_worker() {
    let dir = test_dir("retention-pricing-worker");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    for index in 0..3 {
        let mut value = event(
            &format!("retained-{index}"),
            KIND_CLIENT,
            200,
            RuntimeEventPhase::Completed,
            Some(RuntimeEventOutcome::Succeeded),
            event_now() + index as f64,
        );
        value.request_id = Some(format!("request-{index}"));
        store.enqueue(value, RuntimeCounters::default()).unwrap();
    }
    store.flush().unwrap();
    let retention = store
        .set_retention(RuntimeRetentionUpdate {
            expected_revision: 1,
            max_age_days: None,
            storage_limit_bytes: None,
        })
        .unwrap();
    assert_eq!(retention.revision, 2);
    let with_storage_limit = store
        .set_retention(RuntimeRetentionUpdate {
            expected_revision: 2,
            max_age_days: None,
            storage_limit_bytes: Some(8 * 1_048_576),
        })
        .unwrap();
    assert_eq!(with_storage_limit.revision, 3);
    assert_eq!(with_storage_limit.storage_limit_bytes, Some(8 * 1_048_576));
    assert!(
        store
            .set_retention(RuntimeRetentionUpdate {
                expected_revision: 1,
                max_age_days: None,
                storage_limit_bytes: None,
            })
            .unwrap_err()
            .contains("retention_revision_conflict")
    );

    let pricing = store
        .replace_pricing(RuntimePricingUpdate {
            expected_revision: 1,
            currency: "USD".into(),
            prices: vec![RuntimeModelPriceInput {
                endpoint_id: None,
                model_key: "gpt-test".into(),
                effective_from: 0.0,
                effective_to: None,
                input_per_million_micros: Some(1_000_000),
                output_per_million_micros: Some(2_000_000),
                cache_read_per_million_micros: Some(100_000),
                cache_creation_per_million_micros: None,
                tiers: Vec::new(),
            }],
        })
        .unwrap();
    assert_eq!(pricing.revision, 2);
    assert_eq!(pricing.price_count, 1);
    assert!(
        store
            .replace_pricing(RuntimePricingUpdate {
                expected_revision: 1,
                currency: "USD".into(),
                prices: Vec::new(),
            })
            .unwrap_err()
            .contains("pricing_revision_conflict")
    );
    let connection = Connection::open(&path).unwrap();
    assert_eq!(
        connection
            .query_row(
                "SELECT COUNT(*) FROM runtime_events",
                crate::database::params![],
                |row| { row.get::<_, i64>(0) }
            )
            .unwrap(),
        3
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT model_key FROM runtime_model_prices",
                crate::database::params![],
                |row| { row.get::<_, String>(0) }
            )
            .unwrap(),
        "gpt-test"
    );
    let overlap = store
        .replace_pricing(RuntimePricingUpdate {
            expected_revision: 2,
            currency: "USD".into(),
            prices: vec![
                RuntimeModelPriceInput {
                    endpoint_id: Some("endpoint-a".into()),
                    model_key: "gpt-test".into(),
                    effective_from: 0.0,
                    effective_to: Some(100.0),
                    input_per_million_micros: Some(1),
                    output_per_million_micros: Some(1),
                    cache_read_per_million_micros: None,
                    cache_creation_per_million_micros: None,
                    tiers: Vec::new(),
                },
                RuntimeModelPriceInput {
                    endpoint_id: Some("endpoint-a".into()),
                    model_key: "gpt-test".into(),
                    effective_from: 50.0,
                    effective_to: None,
                    input_per_million_micros: Some(1),
                    output_per_million_micros: Some(1),
                    cache_read_per_million_micros: None,
                    cache_creation_per_million_micros: None,
                    tiers: Vec::new(),
                },
            ],
        })
        .unwrap_err();
    assert!(overlap.contains("区间不能重叠"));
    drop(connection);
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn official_pricing_seeds_tiered_rates_recomputes_on_sync_and_respects_manual_override() {
    use crate::pricing_matcher::{
        ModelPriceTier, OfficialModelPriceInput, OfficialPricingSyncUpdate,
    };
    use crate::runtime_query::{
        DimensionKind, DimensionQuery, RuntimeFilter, TrendGranularity, TrendQuery, dimension_page,
        pricing, trends,
    };

    let dir = test_dir("official-pricing-sync-and-tiers");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let ts = 3_600.0;

    let wait_rollups = || {
        for _ in 0..300 {
            let connection = Connection::open(&path).unwrap();
            if meta_i64(&connection, "hourly_rollup_complete").unwrap() == Some(1)
                && meta_i64(&connection, "projection_indexes_ready").unwrap() == Some(1)
            {
                break;
            }
            drop(connection);
            thread::sleep(Duration::from_millis(10));
        }
    };

    // Event 1: Standard context (100k uncached input, 0 cache, 10k output) on prefixed snapshot model
    // `anthropic/claude-sonnet-4.6-20260514` -> matches builtin `claude-sonnet-4-6` ($3/$15 per 1M).
    // Expected cost = 0.1 * $3.00 + 0.01 * $15.00 = $0.30 + $0.15 = $0.45 = 450,000 micros.
    let mut standard_ev = event(
        "ev-std",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        ts + 10.0,
    );
    standard_ev.request_id = Some("req-std".into());
    standard_ev.endpoint_id = Some("ep-main".into());
    standard_ev.effective_model = Some("anthropic/claude-sonnet-4.6-20260514".into());
    standard_ev.upstream_model = Some("opaque-relay-alias".into());
    standard_ev.target_format = Some(ProviderProtocol::Anthropic);
    standard_ev.stream_trace = serde_json::from_value(json!({
        "usage": {
            "inputTokens": 100_000,
            "outputTokens": 10_000,
            "cacheReadInputTokens": 0,
            "cacheCreationInputTokens": 0
        }
    }))
    .ok();
    store
        .enqueue(standard_ev, RuntimeCounters::default())
        .unwrap();

    // Event 2: Long context >200k (250k uncached input, 0 cache, 10k output) on same model.
    // Builtin >200k tier for `claude-sonnet-4-6` is $6/$22.50 per 1M.
    // Expected cost = 0.25 * $6.00 + 0.01 * $22.50 = $1.50 + $0.225 = $1.725 = 1,725,000 micros.
    let mut long_ev = event(
        "ev-long",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        ts + 20.0,
    );
    long_ev.request_id = Some("req-long".into());
    long_ev.endpoint_id = Some("ep-main".into());
    long_ev.effective_model = Some("anthropic/claude-sonnet-4.6-20260514".into());
    long_ev.target_format = Some(ProviderProtocol::Anthropic);
    long_ev.stream_trace = serde_json::from_value(json!({
        "usage": {
            "inputTokens": 250_000,
            "outputTokens": 10_000,
            "cacheReadInputTokens": 0,
            "cacheCreationInputTokens": 0
        }
    }))
    .ok();
    store.enqueue(long_ev, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();
    wait_rollups();

    let initial_pricing = pricing(&path).unwrap();
    assert_eq!(initial_pricing.revision, 1);
    assert!(initial_pricing.prices.is_empty());
    assert_eq!(initial_pricing.official_catalog.source, "builtin");
    assert!(initial_pricing.official_catalog.model_count >= 30);

    let trend_res = trends(
        &path,
        &TrendQuery {
            from: 0.0,
            to: 7_200.0,
            granularity: TrendGranularity::Hour,
            snapshot_seq: None,
            snapshot_change_seq: None,
            history_generation: None,
            filter: RuntimeFilter::default(),
        },
    )
    .unwrap();
    assert!(trend_res.rollup_used);
    assert_eq!(trend_res.totals.cost.priced_requests, 2);
    assert_eq!(trend_res.totals.cost.estimated_cost_micros, 2_175_000);

    let dim_res = dimension_page(&path, DimensionKind::Model, &DimensionQuery::default()).unwrap();
    assert_eq!(dim_res.rows[0].cost.estimated_cost_micros, 2_175_000);

    // Plan A: Sync updated official pricing ($2 / $10 base, $4 / $15 >200k) -> recomputes all historical events!
    // Expected new cost = (0.1 * $2 + 0.01 * $10) + (0.25 * $4 + 0.01 * $15)
    //                   = ($0.20 + $0.10) + ($1.00 + $0.15) = $0.30 + $1.15 = $1.45 = 1,450,000 micros.
    let sync_mut = store
        .sync_official_pricing(OfficialPricingSyncUpdate {
            source: "models.dev".into(),
            prices: vec![OfficialModelPriceInput {
                model_key: "claude-sonnet-4-6".into(),
                provider: Some("anthropic".into()),
                input_per_million_micros: Some(2_000_000),
                output_per_million_micros: Some(10_000_000),
                cache_read_per_million_micros: Some(200_000),
                cache_creation_per_million_micros: Some(2_500_000),
                tiers: vec![ModelPriceTier {
                    above_input_tokens: 200_000,
                    input_per_million_micros: Some(4_000_000),
                    output_per_million_micros: Some(15_000_000),
                    cache_read_per_million_micros: Some(400_000),
                    cache_creation_per_million_micros: Some(5_000_000),
                }],
            }],
            sync_error: None,
        })
        .unwrap();
    assert!(sync_mut.changed);
    assert_eq!(sync_mut.revision, 2);

    // Idempotent sync with identical prices does not advance revision.
    let noop_mut = store
        .sync_official_pricing(OfficialPricingSyncUpdate {
            source: "models.dev".into(),
            prices: vec![OfficialModelPriceInput {
                model_key: "claude-sonnet-4-6".into(),
                provider: Some("anthropic".into()),
                input_per_million_micros: Some(2_000_000),
                output_per_million_micros: Some(10_000_000),
                cache_read_per_million_micros: Some(200_000),
                cache_creation_per_million_micros: Some(2_500_000),
                tiers: vec![ModelPriceTier {
                    above_input_tokens: 200_000,
                    input_per_million_micros: Some(4_000_000),
                    output_per_million_micros: Some(15_000_000),
                    cache_read_per_million_micros: Some(400_000),
                    cache_creation_per_million_micros: Some(5_000_000),
                }],
            }],
            sync_error: None,
        })
        .unwrap();
    assert!(!noop_mut.changed);
    assert_eq!(noop_mut.revision, 2);

    wait_rollups();
    let recomputed = trends(
        &path,
        &TrendQuery {
            from: 0.0,
            to: 7_200.0,
            granularity: TrendGranularity::Hour,
            snapshot_seq: None,
            snapshot_change_seq: None,
            history_generation: None,
            filter: RuntimeFilter::default(),
        },
    )
    .unwrap();
    assert_eq!(recomputed.totals.cost.estimated_cost_micros, 1_450_000);

    // Manual override on endpoint `ep-main` ($1 / $1 flat) takes precedence over official catalog!
    // Total input = 350k ($0.35), total output = 20k ($0.02) => 370,000 micros.
    store
        .replace_pricing(RuntimePricingUpdate {
            expected_revision: 2,
            currency: "USD".into(),
            prices: vec![RuntimeModelPriceInput {
                endpoint_id: Some("ep-main".into()),
                model_key: "claude-sonnet-4-6".into(),
                effective_from: 0.0,
                effective_to: None,
                input_per_million_micros: Some(1_000_000),
                output_per_million_micros: Some(1_000_000),
                cache_read_per_million_micros: Some(0),
                cache_creation_per_million_micros: Some(0),
                tiers: Vec::new(),
            }],
        })
        .unwrap();
    wait_rollups();
    let overridden = trends(
        &path,
        &TrendQuery {
            from: 0.0,
            to: 7_200.0,
            granularity: TrendGranularity::Hour,
            snapshot_seq: None,
            snapshot_change_seq: None,
            history_generation: None,
            filter: RuntimeFilter::default(),
        },
    )
    .unwrap();
    assert_eq!(overridden.totals.cost.estimated_cost_micros, 370_000);

    let unchanged = store
        .replace_pricing(RuntimePricingUpdate {
            expected_revision: 3,
            currency: "USD".into(),
            prices: vec![RuntimeModelPriceInput {
                endpoint_id: Some("ep-main".into()),
                model_key: "claude-sonnet-4-6".into(),
                effective_from: 0.0,
                effective_to: None,
                input_per_million_micros: Some(1_000_000),
                output_per_million_micros: Some(1_000_000),
                cache_read_per_million_micros: Some(0),
                cache_creation_per_million_micros: Some(0),
                tiers: Vec::new(),
            }],
        })
        .unwrap();
    assert_eq!(unchanged.revision, 3);
    assert_eq!(unchanged.price_count, 1);

    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn gemini_4_hydrogen_xhigh_auto_prices_upgrades_synced_db_and_supports_wildcards() {
    use crate::runtime_query::{
        DimensionKind, DimensionQuery, RuntimeFilter, TrendGranularity, TrendQuery, dimension_page,
        pricing, trends,
    };

    let dir = test_dir("gemini-4-hydrogen-xhigh-upgrade");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let ts = 3_600.0;

    let wait_rollups = || {
        for _ in 0..300 {
            let connection = Connection::open(&path).unwrap();
            if meta_i64(&connection, "hourly_rollup_complete").unwrap() == Some(1)
                && meta_i64(&connection, "projection_indexes_ready").unwrap() == Some(1)
            {
                break;
            }
            drop(connection);
            thread::sleep(Duration::from_millis(10));
        }
    };

    // 1. Ingest `gemini-4-hydrogen-xhigh` and `gemini-4-hydrogen(xhigh)[1m]` without any manual rule.
    // Builtin `gemini-4-hydrogen` rate: $1.50/1M input, $7.50/1M output, $0.075/1M cache read.
    // Request A: 1,000,000 uncached input + 100,000 output = $1.50 + $0.75 = $2.25 = 2,250,000 micros.
    let mut ev_xhigh = event(
        "ev-h4-xhigh",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        ts + 10.0,
    );
    ev_xhigh.request_id = Some("req-h4-xhigh".into());
    ev_xhigh.endpoint_id = Some("ep-main".into());
    ev_xhigh.effective_model = Some("gemini-4-hydrogen-xhigh".into());
    ev_xhigh.target_format = Some(ProviderProtocol::Gemini);
    ev_xhigh.stream_trace = serde_json::from_value(json!({
        "usage": {
            "inputTokens": 1_000_000,
            "outputTokens": 100_000,
            "cacheReadInputTokens": 0,
            "cacheCreationInputTokens": 0
        }
    }))
    .ok();
    store.enqueue(ev_xhigh, RuntimeCounters::default()).unwrap();

    // Request B: 1,000,000 cache read + 100,000 output on `gemini-4-hydrogen(xhigh)[1m]`
    // = $0.075 + $0.75 = $0.825 = 825,000 micros.
    let mut ev_paren = event(
        "ev-h4-paren",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        ts + 20.0,
    );
    ev_paren.request_id = Some("req-h4-paren".into());
    ev_paren.endpoint_id = Some("ep-main".into());
    ev_paren.effective_model = Some("gemini-4-hydrogen(xhigh)[1m]".into());
    ev_paren.target_format = Some(ProviderProtocol::Gemini);
    ev_paren.stream_trace = serde_json::from_value(json!({
        "usage": {
            "inputTokens": 1_000_000,
            "outputTokens": 100_000,
            "cacheReadInputTokens": 1_000_000,
            "cacheCreationInputTokens": 0
        }
    }))
    .ok();
    store.enqueue(ev_paren, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();
    wait_rollups();

    let trend_res = trends(
        &path,
        &TrendQuery {
            from: 0.0,
            to: 7_200.0,
            granularity: TrendGranularity::Hour,
            snapshot_seq: None,
            snapshot_change_seq: None,
            history_generation: None,
            filter: RuntimeFilter::default(),
        },
    )
    .unwrap();
    assert_eq!(trend_res.totals.cost.priced_requests, 2);
    assert_eq!(trend_res.totals.cost.unpriced_requests, 0);
    assert_eq!(trend_res.totals.cost.estimated_cost_micros, 3_075_000);

    let dim_res = dimension_page(&path, DimensionKind::Model, &DimensionQuery::default()).unwrap();
    assert_eq!(
        dim_res
            .rows
            .iter()
            .map(|row| row.cost.estimated_cost_micros)
            .sum::<i64>(),
        3_075_000
    );

    // 2. Simulate upgrading an older synced DB:
    //    - remove `pricing_matcher_rollup` meta
    //    - downgrade `official_snapshot_version` to 1 and mark `official_source = 'models.dev'`
    //    - delete `gemini-4-hydrogen` from `runtime_official_model_prices`
    //    - customize `claude-sonnet-4-6` in `runtime_official_model_prices` ($2.50 / $12.50)
    //    - wipe `cost_numerator` on `runtime_hourly_rollups` to prove upgrade triggers full rebuild
    drop(store);
    {
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "DELETE FROM runtime_meta WHERE key='pricing_matcher_rollup'",
                crate::database::params![],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE runtime_pricing_meta SET official_source='models.dev', official_snapshot_version=1 WHERE id=1",
                crate::database::params![],
            )
            .unwrap();
        connection
            .execute(
                "DELETE FROM runtime_official_model_prices WHERE model_key='gemini-4-hydrogen'",
                crate::database::params![],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE runtime_official_model_prices
                 SET input_per_million_micros=2500000, output_per_million_micros=12500000
                 WHERE model_key='claude-sonnet-4-6'",
                crate::database::params![],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE runtime_hourly_rollups SET cost_numerator=0, cost_priced_requests=0, cost_unpriced_requests=2",
                crate::database::params![],
            )
            .unwrap();
    }

    let (store, _) = RuntimeStore::new(&path).unwrap();
    wait_rollups();

    // Synced `claude-sonnet-4-6` rate must be preserved while missing `gemini-4-hydrogen` is supplemented.
    {
        let connection = Connection::open(&path).unwrap();
        let sonnet_input: i64 = connection
            .query_row(
                "SELECT input_per_million_micros FROM runtime_official_model_prices WHERE model_key='claude-sonnet-4-6'",
                crate::database::params![],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sonnet_input, 2_500_000);
        let snapshot_ver: i64 = connection
            .query_row(
                "SELECT official_snapshot_version FROM runtime_pricing_meta WHERE id=1",
                crate::database::params![],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(snapshot_ver, 2);
    }

    let upgraded_trends = trends(
        &path,
        &TrendQuery {
            from: 0.0,
            to: 7_200.0,
            granularity: TrendGranularity::Hour,
            snapshot_seq: None,
            snapshot_change_seq: None,
            history_generation: None,
            filter: RuntimeFilter::default(),
        },
    )
    .unwrap();
    assert_eq!(upgraded_trends.totals.cost.priced_requests, 2);
    assert_eq!(upgraded_trends.totals.cost.unpriced_requests, 0);
    assert_eq!(upgraded_trends.totals.cost.estimated_cost_micros, 3_075_000);

    // 3. Manual wildcard rule `my-relay-gemini-*` prices custom relay models & recomputes history.
    let mut ev_relay = event(
        "ev-relay",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        ts + 30.0,
    );
    ev_relay.request_id = Some("req-relay".into());
    ev_relay.endpoint_id = Some("ep-main".into());
    ev_relay.effective_model = Some("my-relay-gemini-exp-xhigh".into());
    ev_relay.target_format = Some(ProviderProtocol::Gemini);
    ev_relay.stream_trace = serde_json::from_value(json!({
        "usage": {
            "inputTokens": 1_000_000,
            "outputTokens": 0,
            "cacheReadInputTokens": 0,
            "cacheCreationInputTokens": 0
        }
    }))
    .ok();
    store.enqueue(ev_relay, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();
    wait_rollups();

    let current_pricing = pricing(&path).unwrap();
    store
        .replace_pricing(RuntimePricingUpdate {
            expected_revision: current_pricing.revision,
            currency: "USD".into(),
            prices: vec![RuntimeModelPriceInput {
                endpoint_id: None,
                model_key: "my-relay-gemini-*".into(),
                effective_from: 0.0,
                effective_to: None,
                input_per_million_micros: Some(2_000_000),
                output_per_million_micros: Some(10_000_000),
                cache_read_per_million_micros: Some(0),
                cache_creation_per_million_micros: Some(0),
                tiers: Vec::new(),
            }],
        })
        .unwrap();
    wait_rollups();

    let wildcard_trends = trends(
        &path,
        &TrendQuery {
            from: 0.0,
            to: 7_200.0,
            granularity: TrendGranularity::Hour,
            snapshot_seq: None,
            snapshot_change_seq: None,
            history_generation: None,
            filter: RuntimeFilter::default(),
        },
    )
    .unwrap();
    assert_eq!(wildcard_trends.totals.cost.priced_requests, 3);
    assert_eq!(wildcard_trends.totals.cost.unpriced_requests, 0);
    assert_eq!(wildcard_trends.totals.cost.estimated_cost_micros, 5_075_000);

    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn omitted_cache_fields_price_accurately_across_rollups_and_dimensions_without_double_counting() {
    use crate::runtime_query::{
        DimensionKind, DimensionQuery, RuntimeFilter, TrendGranularity, TrendQuery, dimension_page,
        trends,
    };

    let dir = test_dir("omitted-cache-fields-cost");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let ts = 3_600.0;

    let wait_rollups = || {
        for _ in 0..300 {
            let connection = Connection::open(&path).unwrap();
            if meta_i64(&connection, "hourly_rollup_complete").unwrap() == Some(1)
                && meta_i64(&connection, "projection_indexes_ready").unwrap() == Some(1)
            {
                break;
            }
            drop(connection);
            thread::sleep(Duration::from_millis(10));
        }
    };

    // 1. Gemini `gemini-4-neon-xhigh`: omits both cacheReadInputTokens & cacheCreationInputTokens.
    //    $3.00/1M input * 0.1M + $15.00/1M output * 0.01M = $0.45 = 450,000 micros.
    let mut ev_neon = event(
        "ev-neon-nocache",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        ts + 10.0,
    );
    ev_neon.request_id = Some("req-neon".into());
    ev_neon.endpoint_id = Some("ep-gemini".into());
    ev_neon.effective_model = Some("gemini-4-neon-xhigh".into());
    ev_neon.target_format = Some(ProviderProtocol::Gemini);
    ev_neon.stream_trace = serde_json::from_value(json!({
        "usage": {
            "inputTokens": 100_000,
            "outputTokens": 10_000
        }
    }))
    .ok();
    store.enqueue(ev_neon, RuntimeCounters::default()).unwrap();

    // 2. Gemini `gemini-4-hydrogen-xhigh`: reports cacheReadInputTokens, omits cacheCreationInputTokens.
    //    subset semantics: 60k uncached ($0.09) + 40k cache read ($0.003) + 10k output ($0.075)
    //    = $0.168 = 168,000 micros.
    let mut ev_hydrogen = event(
        "ev-h4-cache-read",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        ts + 20.0,
    );
    ev_hydrogen.request_id = Some("req-h4".into());
    ev_hydrogen.endpoint_id = Some("ep-gemini".into());
    ev_hydrogen.effective_model = Some("gemini-4-hydrogen-xhigh".into());
    ev_hydrogen.target_format = Some(ProviderProtocol::Gemini);
    ev_hydrogen.stream_trace = serde_json::from_value(json!({
        "usage": {
            "inputTokens": 100_000,
            "outputTokens": 10_000,
            "cacheReadInputTokens": 40_000
        }
    }))
    .ok();
    store
        .enqueue(ev_hydrogen, RuntimeCounters::default())
        .unwrap();

    // 3. OpenAI `gpt-5.4-xhigh`: omits cache fields (under 272k tier).
    //    $2.50/1M input * 0.1M + $15.00/1M output * 0.01M = $0.40 = 400,000 micros.
    let mut ev_openai = event(
        "ev-gpt54-nocache",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        ts + 30.0,
    );
    ev_openai.request_id = Some("req-gpt".into());
    ev_openai.endpoint_id = Some("ep-openai".into());
    ev_openai.effective_model = Some("gpt-5.4-xhigh".into());
    ev_openai.target_format = Some(ProviderProtocol::OpenAIResponses);
    ev_openai.stream_trace = serde_json::from_value(json!({
        "usage": {
            "inputTokens": 100_000,
            "outputTokens": 10_000
        }
    }))
    .ok();
    store
        .enqueue(ev_openai, RuntimeCounters::default())
        .unwrap();

    // 4. Anthropic `claude-sonnet-4-6`: omits cache fields (under 200k tier).
    //    $3.00/1M input * 0.1M + $15.00/1M output * 0.01M = $0.45 = 450,000 micros.
    let mut ev_claude = event(
        "ev-claude-nocache",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        ts + 40.0,
    );
    ev_claude.request_id = Some("req-claude".into());
    ev_claude.endpoint_id = Some("ep-anthropic".into());
    ev_claude.effective_model = Some("claude-sonnet-4-6".into());
    ev_claude.target_format = Some(ProviderProtocol::Anthropic);
    ev_claude.stream_trace = serde_json::from_value(json!({
        "usage": {
            "inputTokens": 100_000,
            "outputTokens": 10_000
        }
    }))
    .ok();
    store
        .enqueue(ev_claude, RuntimeCounters::default())
        .unwrap();

    // 5. Partial usage (missing outputTokens -> quality = "partial") -> unknown_accounting_requests.
    let mut ev_partial = event(
        "ev-partial",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        ts + 50.0,
    );
    ev_partial.request_id = Some("req-partial".into());
    ev_partial.endpoint_id = Some("ep-gemini".into());
    ev_partial.effective_model = Some("gemini-4-neon-xhigh".into());
    ev_partial.target_format = Some(ProviderProtocol::Gemini);
    ev_partial.stream_trace = serde_json::from_value(json!({
        "usage": {
            "inputTokens": 50_000
        }
    }))
    .ok();
    store
        .enqueue(ev_partial, RuntimeCounters::default())
        .unwrap();

    // 6. Failed request without usage -> unknown_accounting_requests (must not double count).
    let mut ev_failed = event(
        "ev-failed-no-usage",
        KIND_CLIENT,
        502,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Failed),
        ts + 60.0,
    );
    ev_failed.request_id = Some("req-failed".into());
    ev_failed.endpoint_id = Some("ep-gemini".into());
    ev_failed.effective_model = Some("gemini-4-neon-xhigh".into());
    ev_failed.target_format = Some(ProviderProtocol::Gemini);
    store
        .enqueue(ev_failed, RuntimeCounters::default())
        .unwrap();

    store.flush().unwrap();
    wait_rollups();

    let trend_res = trends(
        &path,
        &TrendQuery {
            from: 0.0,
            to: 7_200.0,
            granularity: TrendGranularity::Hour,
            snapshot_seq: None,
            snapshot_change_seq: None,
            history_generation: None,
            filter: RuntimeFilter::default(),
        },
    )
    .unwrap();
    assert!(trend_res.rollup_used);
    assert_eq!(trend_res.totals.cost.priced_requests, 4);
    assert_eq!(trend_res.totals.cost.unpriced_requests, 0);
    assert_eq!(trend_res.totals.cost.unknown_accounting_requests, 2);
    assert_eq!(trend_res.totals.cost.estimated_cost_micros, 1_468_000);
    assert_eq!(trend_res.totals.tokens.cache_read_reported_requests, 1);

    let dim_res = dimension_page(&path, DimensionKind::Model, &DimensionQuery::default()).unwrap();
    let total_dim_priced: i64 = dim_res.rows.iter().map(|r| r.cost.priced_requests).sum();
    let total_dim_unpriced: i64 = dim_res.rows.iter().map(|r| r.cost.unpriced_requests).sum();
    let total_dim_unknown: i64 = dim_res
        .rows
        .iter()
        .map(|r| r.cost.unknown_accounting_requests)
        .sum();
    let total_dim_cost: i64 = dim_res
        .rows
        .iter()
        .map(|r| r.cost.estimated_cost_micros)
        .sum();
    assert_eq!(total_dim_priced, 4);
    assert_eq!(total_dim_unpriced, 0);
    assert_eq!(total_dim_unknown, 2);
    assert_eq!(total_dim_cost, 1_468_000);

    let neon_row = dim_res
        .rows
        .iter()
        .find(|r| r.key == "gemini-4-neon-xhigh")
        .unwrap();
    assert_eq!(neon_row.requests, 3);
    assert_eq!(neon_row.cost.priced_requests, 1);
    assert_eq!(neon_row.cost.unpriced_requests, 0);
    assert_eq!(neon_row.cost.unknown_accounting_requests, 2);
    assert_eq!(neon_row.cost.estimated_cost_micros, 450_000);

    let hydrogen_row = dim_res
        .rows
        .iter()
        .find(|r| r.key == "gemini-4-hydrogen-xhigh")
        .unwrap();
    assert_eq!(hydrogen_row.cost.priced_requests, 1);
    assert_eq!(hydrogen_row.cost.estimated_cost_micros, 168_000);

    // Simulate restarting a DB that ran on PRICING_MATCHER_VERSION == 2 with stale zeroed rollups.
    drop(store);
    {
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE runtime_meta SET value='2' WHERE key='pricing_matcher_rollup'",
                crate::database::params![],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE runtime_hourly_rollups
                 SET cost_numerator=0, cost_priced_requests=0, cost_unknown_accounting_requests=6, cost_unknown_requests=6",
                crate::database::params![],
            )
            .unwrap();
    }
    let (store, _) = RuntimeStore::new(&path).unwrap();
    wait_rollups();
    {
        let connection = Connection::open(&path).unwrap();
        assert_eq!(
            meta_i64(&connection, "pricing_matcher_rollup").unwrap(),
            Some(crate::pricing_matcher::PRICING_MATCHER_VERSION)
        );
    }
    let rebuilt_trends = trends(
        &path,
        &TrendQuery {
            from: 0.0,
            to: 7_200.0,
            granularity: TrendGranularity::Hour,
            snapshot_seq: None,
            snapshot_change_seq: None,
            history_generation: None,
            filter: RuntimeFilter::default(),
        },
    )
    .unwrap();
    assert!(rebuilt_trends.rollup_used);
    assert_eq!(rebuilt_trends.totals.cost.priced_requests, 4);
    assert_eq!(rebuilt_trends.totals.cost.unknown_accounting_requests, 2);
    assert_eq!(rebuilt_trends.totals.cost.estimated_cost_micros, 1_468_000);

    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn storage_limit_rotates_oldest_completed_request_groups_and_preserves_in_flight() {
    let dir = test_dir("storage-limit-rotation");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let old_timestamp = event_now() - 10_000.0;
    let mut old_client = event(
        "rotation-old-client",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        old_timestamp,
    );
    old_client.request_id = Some("rotation-old-request".into());
    old_client.message = Some("x".repeat(1_200_000));
    let mut old_upstream = old_client.clone();
    old_upstream.id = "rotation-old-upstream".into();
    old_upstream.kind = KIND_UPSTREAM.into();
    store
        .enqueue(old_client, RuntimeCounters::default())
        .unwrap();
    store
        .enqueue(old_upstream, RuntimeCounters::default())
        .unwrap();

    let mut retained = event(
        "rotation-retained",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    retained.request_id = Some("rotation-retained-request".into());
    store
        .enqueue(
            retained,
            RuntimeCounters {
                client_requests: 1,
                client_successes: 1,
                ..RuntimeCounters::default()
            },
        )
        .unwrap();

    let mut in_flight = event(
        "rotation-in-flight",
        KIND_CLIENT,
        0,
        RuntimeEventPhase::InFlight,
        None,
        event_now() + 1.0,
    );
    in_flight.request_id = Some("rotation-live-request".into());
    store
        .enqueue(in_flight, RuntimeCounters::default())
        .unwrap();
    store.flush().unwrap();

    let mutation = store
        .set_retention(RuntimeRetentionUpdate {
            expected_revision: 1,
            max_age_days: None,
            storage_limit_bytes: Some(1_048_576),
        })
        .unwrap();
    assert_eq!(mutation.storage_limit_bytes, Some(1_048_576));
    assert!(store.event("rotation-old-client").unwrap().is_none());
    assert!(store.event("rotation-old-upstream").unwrap().is_none());
    assert!(store.event("rotation-retained").unwrap().is_some());
    assert!(store.event("rotation-in-flight").unwrap().is_some());
    let summary = store.summary();
    assert_eq!(summary.storage.in_flight_event_count, 1);
    let connection = Connection::open(&path).unwrap();
    crate::storage_metrics::tests::assert_matches_scan(&connection);
    drop(connection);
    assert_eq!(summary.counters.client_requests, 1);
    assert_eq!(summary.counters.client_successes, 1);

    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn max_age_rotates_expired_completed_request_groups_and_keeps_fresh_rows() {
    let dir = test_dir("max-age-rotation");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let old_timestamp = event_now() - (3.0 * 86_400.0);
    let mut old_client = event(
        "age-old-client",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        old_timestamp,
    );
    old_client.request_id = Some("age-old-request".into());
    let mut old_upstream = old_client.clone();
    old_upstream.id = "age-old-upstream".into();
    old_upstream.kind = KIND_UPSTREAM.into();
    store
        .enqueue(old_client, RuntimeCounters::default())
        .unwrap();
    store
        .enqueue(old_upstream, RuntimeCounters::default())
        .unwrap();

    let mut fresh = event(
        "age-fresh-client",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    fresh.request_id = Some("age-fresh-request".into());
    store.enqueue(fresh, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();

    let mutation = store
        .set_retention(RuntimeRetentionUpdate {
            expected_revision: 1,
            max_age_days: Some(1),
            storage_limit_bytes: None,
        })
        .unwrap();
    assert_eq!(mutation.max_age_days, Some(1));
    assert_eq!(mutation.storage_limit_bytes, None);
    assert!(store.event("age-old-client").unwrap().is_none());
    assert!(store.event("age-old-upstream").unwrap().is_none());
    assert!(store.event("age-fresh-client").unwrap().is_some());
    assert_eq!(store.summary().storage.event_count, 1);

    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn max_age_protects_an_entire_request_group_while_any_event_is_in_flight() {
    let dir = test_dir("max-age-in-flight-group");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let old_timestamp = event_now() - (3.0 * 86_400.0);
    let request_id = "age-live-request";

    let mut completed = event(
        "age-live-client",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        old_timestamp,
    );
    completed.request_id = Some(request_id.into());
    store
        .enqueue(completed, RuntimeCounters::default())
        .unwrap();

    let mut active = event(
        "age-live-upstream",
        KIND_UPSTREAM,
        0,
        RuntimeEventPhase::InFlight,
        None,
        old_timestamp,
    );
    active.request_id = Some(request_id.into());
    store.enqueue(active, RuntimeCounters::default()).unwrap();

    let mut unrelated = event(
        "age-unrelated-client",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        old_timestamp,
    );
    unrelated.request_id = Some("age-unrelated-request".into());
    store
        .enqueue(unrelated, RuntimeCounters::default())
        .unwrap();
    store.flush().unwrap();

    store
        .set_retention(RuntimeRetentionUpdate {
            expected_revision: 1,
            max_age_days: Some(1),
            storage_limit_bytes: None,
        })
        .unwrap();

    assert!(store.event("age-live-client").unwrap().is_some());
    assert!(store.event("age-live-upstream").unwrap().is_some());
    assert!(store.event("age-unrelated-client").unwrap().is_none());

    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn max_age_can_be_disabled_without_deleting_existing_events() {
    let dir = test_dir("max-age-disable");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let mut old = event(
        "age-disabled-client",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now() - (3.0 * 86_400.0),
    );
    old.request_id = Some("age-disabled-request".into());
    store.enqueue(old, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();

    let enabled = store
        .set_retention(RuntimeRetentionUpdate {
            expected_revision: 1,
            max_age_days: Some(1),
            storage_limit_bytes: None,
        })
        .unwrap();
    assert_eq!(enabled.max_age_days, Some(1));
    assert!(store.event("age-disabled-client").unwrap().is_none());

    let disabled = store
        .set_retention(RuntimeRetentionUpdate {
            expected_revision: 2,
            max_age_days: None,
            storage_limit_bytes: None,
        })
        .unwrap();
    assert_eq!(disabled.max_age_days, None);

    let mut second_old = event(
        "age-disabled-client-2",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now() - (3.0 * 86_400.0),
    );
    second_old.request_id = Some("age-disabled-request-2".into());
    store
        .enqueue(second_old, RuntimeCounters::default())
        .unwrap();
    store.flush().unwrap();
    assert!(store.event("age-disabled-client-2").unwrap().is_some());

    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn startup_detects_legacy_retention_without_migration() {
    let dir = test_dir("retention-startup-migration");
    let path = dir.join("runtime.sqlite3");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE runtime_meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
                 INSERT INTO runtime_meta(key,value) VALUES('schema_version','3');
                 CREATE TABLE runtime_retention(
                    id INTEGER PRIMARY KEY CHECK(id=1),
                    revision INTEGER NOT NULL DEFAULT 1,
                    max_events INTEGER,
                    max_age_days INTEGER,
                    max_live_bytes INTEGER,
                    evicted_events INTEGER NOT NULL DEFAULT 0,
                    evicted_requests INTEGER NOT NULL DEFAULT 0,
                    last_pruned_at REAL,
                    over_limit INTEGER NOT NULL DEFAULT 0,
                    updated_at REAL NOT NULL);
                 INSERT INTO runtime_retention VALUES(1,7,10000,30,1048576,4,2,1234.0,1,1234.0);",
        )
        .unwrap();
    drop(connection);
    let error = match RuntimeStore::new(&path) {
        Ok(_) => panic!("legacy database must require recreation"),
        Err(error) => error,
    };
    assert!(error.contains("旧版 runtime 数据库"));
    let connection = Connection::open(&path).unwrap();

    let retention = connection
        .query_row(
            "SELECT revision FROM runtime_retention WHERE id=1",
            crate::database::params![],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(retention, 7);
    drop(connection);
    let (store, _) = RuntimeStore::recreate_legacy(&path).unwrap();
    let after_recreate = crate::runtime_query::storage_details(&path).unwrap();
    assert!(!after_recreate.legacy_retention_detected);
    let connection = Connection::open(&path).unwrap();
    let columns = connection
        .prepare("PRAGMA table_info(runtime_retention)")
        .unwrap()
        .query_map(crate::database::params![], |row| row.get::<_, String>(1))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(columns, vec!["id", "revision", "updated_at"]);

    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn reset_clears_rows_without_reusing_sequences_or_touching_stats_json() {
    let dir = test_dir("reset");
    let path = dir.join("runtime.sqlite3");
    let stats_path = dir.join("stats.json");
    std::fs::write(&stats_path, b"{\"archived\":true}\n").unwrap();
    let before = std::fs::metadata(&stats_path).unwrap().modified().unwrap();
    let before_bytes = std::fs::read(&stats_path).unwrap();
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let first = store
        .enqueue(
            event(
                "event-before-reset",
                KIND_CLIENT,
                500,
                RuntimeEventPhase::Completed,
                Some(RuntimeEventOutcome::Failed),
                event_now(),
            ),
            RuntimeCounters {
                client_requests: 1,
                client_failures: 1,
                ..RuntimeCounters::default()
            },
        )
        .unwrap();
    store.flush().unwrap();
    assert_eq!(store.reset().unwrap(), 1);
    assert!(store.event("event-before-reset").unwrap().is_none());
    let second = store
        .enqueue(
            event(
                "event-after-reset",
                KIND_CLIENT,
                200,
                RuntimeEventPhase::Completed,
                Some(RuntimeEventOutcome::Succeeded),
                event_now(),
            ),
            RuntimeCounters {
                client_requests: 1,
                client_successes: 1,
                ..RuntimeCounters::default()
            },
        )
        .unwrap();
    assert!(second.seq > first.seq);
    assert!(second.change_seq > first.change_seq);
    store.flush().unwrap();
    assert_eq!(std::fs::read(&stats_path).unwrap(), before_bytes);
    assert_eq!(
        std::fs::metadata(&stats_path).unwrap().modified().unwrap(),
        before
    );
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn startup_normalizes_crash_leftovers_conservatively() {
    let dir = test_dir("startup");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    store
        .enqueue(
            event(
                "no-headers",
                KIND_CLIENT,
                0,
                RuntimeEventPhase::InFlight,
                None,
                event_now(),
            ),
            RuntimeCounters::default(),
        )
        .unwrap();
    store
        .enqueue(
            event(
                "headers-seen",
                KIND_CLIENT,
                200,
                RuntimeEventPhase::InFlight,
                None,
                event_now(),
            ),
            RuntimeCounters::default(),
        )
        .unwrap();
    store.flush().unwrap();
    drop(store);
    thread::sleep(Duration::from_millis(20));

    let (reopened, snapshot) = RuntimeStore::new(&path).unwrap();
    assert!(reopened.event("no-headers").unwrap().is_none());
    let normalized = reopened.event("headers-seen").unwrap().unwrap();
    assert_eq!(normalized.event.phase, Some(RuntimeEventPhase::Completed));
    assert_eq!(normalized.event.outcome, Some(RuntimeEventOutcome::Failed));
    assert_eq!(
        normalized.event.failure_kind,
        Some(RuntimeFailureKind::StreamInterrupted)
    );
    assert_eq!(snapshot.client_requests, 1);
    assert_eq!(snapshot.client_failures, 1);
    drop(reopened);
    remove_test_dir(&dir);
}

#[test]
fn analytics_uses_apple_epoch_and_streams_aggregation() {
    let dir = test_dir("analytics");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let mut value = event(
        "recent-event",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    value.endpoint_id = Some("primary-id".into());
    value.endpoint_name = Some("primary".into());
    value.target_format = Some(sumpter_core::config::ProviderProtocol::Anthropic);
    value.tool_calls = Some(vec!["shell".into()]);
    value.stream_trace = Some(
        serde_json::from_value(json!({
            "usage": {
                "inputTokens": 12,
                "outputTokens": 7,
                "cacheReadInputTokens": 4,
                "cacheCreationInputTokens": 2
            }
        }))
        .unwrap(),
    );
    value.codex_metadata = Some(
        serde_json::from_value(json!({
            "workspaces": {
                ".../demo/automode-proxy": {
                    "associatedRemoteURLs": {
                        "origin": "https://github.com/example/sumpter.git"
                    }
                }
            }
        }))
        .unwrap(),
    );
    store
        .enqueue(
            value,
            RuntimeCounters {
                client_requests: 1,
                client_successes: 1,
                ..RuntimeCounters::default()
            },
        )
        .unwrap();
    store.flush().unwrap();
    let analytics = store.analytics("24h").unwrap();
    assert_eq!(analytics["clientRequests"], 1);
    assert_eq!(analytics["clientSuccesses"], 1);
    assert_eq!(analytics["endpoints"][0]["name"], "primary");
    assert_eq!(analytics["toolCalls"][0]["name"], "shell");
    assert_eq!(analytics["tokenUsage"]["inputTokens"], 12);
    assert_eq!(analytics["tokenUsage"]["outputTokens"], 7);
    assert_eq!(analytics["tokenUsage"]["totalTokens"], 19);
    assert_eq!(analytics["tokenUsage"]["processedInputTokens"], 18);
    assert_eq!(analytics["tokenUsage"]["processedTotalTokens"], 25);
    assert!(
        (analytics["tokenUsage"]["cacheReadTokenRate"]
            .as_f64()
            .unwrap()
            - (4.0 / 18.0))
            .abs()
            < 0.000_001
    );
    assert_eq!(analytics["tokenUsage"]["cacheReadRequestRate"], 1.0);
    assert_eq!(analytics["tokenUsage"]["cacheReadTokenEligibleRequests"], 1);
    assert_eq!(
        analytics["tokenUsage"]["tokenAccountingSemantics"],
        "independent"
    );
    assert_eq!(analytics["tokenUsage"]["observedRequests"], 1);
    assert_eq!(analytics["projects"][0]["name"], "automode-proxy");
    assert_eq!(analytics["projects"][0]["totalTokens"], 19);
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn request_trace_survives_sqlite_payload_roundtrip() {
    use sumpter_core::request_policy::{RequestTrace, RequestTraceStep};
    let dir = test_dir("request-trace");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let mut value = event(
        "trace",
        KIND_CLIENT,
        429,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Failed),
        event_now(),
    );
    value.failure_kind = Some(RuntimeFailureKind::LocalAdmissionRejected);
    value.request_trace = Some(RequestTrace {
        steps: vec![RequestTraceStep {
            at_ms: 12,
            action: "admission_rejected".into(),
            detail: "queue_full".into(),
            duration_ms: Some(10),
            ..Default::default()
        }],
        omitted: 0,
    });
    store
        .enqueue(value.clone(), RuntimeCounters::default())
        .unwrap();
    store.flush().unwrap();
    let saved = store.event("trace").unwrap().unwrap().event;
    assert_eq!(saved.request_trace, value.request_trace);
    assert_eq!(saved.failure_kind, value.failure_kind);
    drop(store);
    let (store, _) = RuntimeStore::new(&path).unwrap();
    assert_eq!(
        store.event("trace").unwrap().unwrap().event.request_trace,
        value.request_trace
    );
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn analytics_filters_client_project_session_and_uses_protocol_token_semantics() {
    use sumpter_core::config::ProviderProtocol;

    let dir = test_dir("analytics-filters");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();

    let mut claude = event(
        "client-claude",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    claude.request_id = Some("request-claude".into());
    claude.session_id = Some("session-claude-header".into());
    claude.client_kind = Some(ClientKind::ClaudeCode);
    claude.target_format = Some(ProviderProtocol::Anthropic);
    claude.stream_trace = serde_json::from_value(json!({
            "usage": {"inputTokens": 14, "outputTokens": 4, "cacheReadInputTokens": 0, "cacheCreationInputTokens": 13503}
        })).ok();
    claude.codex_metadata = serde_json::from_value(json!({
        "sessionID": "session-claude-metadata",
        "workspaces": {".../projects/project-a": {}}
    }))
    .ok();
    store.enqueue(claude, RuntimeCounters::default()).unwrap();

    let mut upstream = event(
        "upstream-claude",
        KIND_UPSTREAM,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    upstream.request_id = Some("request-claude".into());
    upstream.endpoint_name = Some("agent-domo".into());
    store.enqueue(upstream, RuntimeCounters::default()).unwrap();

    let mut codex = event(
        "client-codex",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    codex.request_id = Some("request-codex".into());
    codex.client_kind = Some(ClientKind::Codex);
    codex.target_format = Some(ProviderProtocol::OpenAIResponses);
    codex.stream_trace = serde_json::from_value(json!({
            "usage": {"inputTokens": 100, "outputTokens": 20, "cacheReadInputTokens": 60, "cacheCreationInputTokens": 0, "reasoningTokens": 5}
        })).ok();
    codex.codex_metadata = serde_json::from_value(json!({
        "sessionID": "session-codex",
        "workspaces": {".../projects/project-b": {}}
    }))
    .ok();
    store.enqueue(codex, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();

    let all = store.analytics("24h").unwrap();
    assert_eq!(all["tokenUsage"]["processedInputTokens"], 13_617);
    assert_eq!(all["tokenUsage"]["processedTotalTokens"], 13_641);
    assert_eq!(all["tokenUsage"]["uncachedInputTokens"], 54);
    assert_eq!(all["tokenUsage"]["reasoningTokens"], 5);
    assert_eq!(all["tokenUsage"]["tokenAccountingSemantics"], "mixed");
    assert_eq!(all["facets"]["clientKinds"].as_array().unwrap().len(), 2);

    let claude_only = store
        .analytics_filtered(
            "24h",
            &AnalyticsFilter {
                client_kind: Some("claude_code".into()),
                ..AnalyticsFilter::default()
            },
        )
        .unwrap();
    assert_eq!(claude_only["clientRequests"], 1);
    assert_eq!(claude_only["upstreamAttempts"], 1);
    assert_eq!(claude_only["tokenUsage"]["processedInputTokens"], 13_517);
    assert_eq!(claude_only["projects"][0]["name"], "project-a");

    let claude_session = store
        .analytics_filtered(
            "24h",
            &AnalyticsFilter {
                session_id: Some("session-claude-header".into()),
                ..AnalyticsFilter::default()
            },
        )
        .unwrap();
    assert_eq!(claude_session["clientRequests"], 1);
    assert_eq!(claude_session["upstreamAttempts"], 1);
    assert_eq!(
        claude_session["sessions"][0]["name"],
        "session-claude-header"
    );
    assert_eq!(
        claude_session["sessions"][0]["projects"],
        json!(["project-a"])
    );
    assert_eq!(
        claude_session["sessions"][0]["clientKinds"],
        json!(["claude_code"])
    );

    let codex_session = store
        .analytics_filtered(
            "24h",
            &AnalyticsFilter {
                project: Some("project-b".into()),
                session_id: Some("session-codex".into()),
                ..AnalyticsFilter::default()
            },
        )
        .unwrap();
    assert_eq!(codex_session["clientRequests"], 1);
    assert_eq!(codex_session["upstreamAttempts"], 0);
    assert_eq!(codex_session["tokenUsage"]["processedInputTokens"], 100);
    assert_eq!(codex_session["sessions"][0]["name"], "session-codex");
    assert_eq!(
        codex_session["sessions"][0]["projects"],
        json!(["project-b"])
    );

    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn analytics_attributes_client_declared_projects_below_codex_workspaces() {
    let dir = test_dir("analytics-client-declared");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();

    // wrapper 带了工作区路径时升格为本地项目，不再标 client_declared。
    let mut declared = event(
        "declared-only",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    declared.client_kind = Some(ClientKind::ClaudeCode);
    declared.client_declared = serde_json::from_value(json!({
        "project": "automode-proxy",
        "workspace": ".../.claude/automode-proxy",
        "gitRemote": "https://github.com/domoxiaojun/sumpter.git"
    }))
    .ok();
    store.enqueue(declared, RuntimeCounters::default()).unwrap();

    // 两者都在时 Codex 结构化 workspace 必须胜出,声明值不得覆盖它。
    let mut both = event(
        "codex-wins",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    both.client_kind = Some(ClientKind::Codex);
    both.codex_metadata = serde_json::from_value(json!({
        "workspaces": {"/Users/kkl/Documents/projects/codex-demo": {}}
    }))
    .ok();
    both.client_declared = serde_json::from_value(json!({"project": "declared-loser"})).ok();
    store.enqueue(both, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();

    let analytics = store.analytics("24h").unwrap();
    let projects = analytics["projects"].as_array().expect("projects");
    let row = |name: &str| {
        projects
            .iter()
            .find(|row| row["name"] == name)
            .unwrap_or_else(|| panic!("缺少项目行 {name}: {projects:?}"))
            .clone()
    };

    let declared_row = row("automode-proxy");
    assert_eq!(declared_row["projectSource"], "workspace_local");
    assert_eq!(
        declared_row["workspacePaths"],
        json!([".../.claude/automode-proxy"]),
        "声明的工作区只以脱敏尾段暴露"
    );

    let codex_row = row("codex-demo");
    assert_eq!(
        codex_row["projectSource"], "workspace_local",
        "Codex 结构化 workspace 优先,可信度词不被声明值降级"
    );
    assert!(
        !projects.iter().any(|row| row["name"] == "declared-loser"),
        "声明值不得在 Codex workspace 存在时另立项目行"
    );
}

#[test]
fn analytics_reports_filter_state_usage_presence_and_project_source() {
    let dir = test_dir("analytics-contract-fields");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();

    let mut local = event(
        "contract-local",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    local.client_kind = Some(ClientKind::Codex);
    local.endpoint_id = Some("endpoint-local".into());
    local.stream_trace = serde_json::from_value(json!({
        "usage": {
            "inputTokens": 0,
            "outputTokens": 0,
            "cacheReadInputTokens": 0
        }
    }))
    .ok();
    local.codex_metadata = serde_json::from_value(json!({
        "workspaces": {"/Users/kkl/Documents/projects/local-demo": {}}
    }))
    .ok();
    store.enqueue(local, RuntimeCounters::default()).unwrap();

    let mut missing = event(
        "contract-missing",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    missing.client_kind = Some(ClientKind::Codex);
    missing.endpoint_id = Some("endpoint-other".into());
    missing.stream_trace = serde_json::from_value(json!({
        "usage": {"inputTokens": 3}
    }))
    .ok();
    store.enqueue(missing, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();

    let analytics = store.analytics("24h").unwrap();
    assert_eq!(analytics["filtersApplied"], true);
    assert_eq!(analytics["filterWarning"], Value::Null);
    assert_eq!(
        analytics["appliedFilters"],
        json!({
            "clientKind": null, "endpointID": null, "projectID": null, "project": null, "sessionID": null
        })
    );
    assert_eq!(analytics["tokenUsage"]["observedRequests"], 2);
    assert_eq!(
        analytics["tokenUsage"]["usageFieldPresence"],
        json!({
            "inputTokens": 2,
            "outputTokens": 1,
            "cacheReadInputTokens": 1,
            "cacheCreationInputTokens": 0,
            "reasoningTokens": 0
        })
    );
    let local_row = analytics["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "local-demo")
        .unwrap();
    assert_eq!(local_row["projectSource"], "workspace_local");
    assert_eq!(
        local_row["workspacePaths"],
        json!([".../projects/local-demo"])
    );
    let missing_row = analytics["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "unidentified_project")
        .unwrap();
    assert_eq!(missing_row["projectSource"], "missing_workspace_metadata");

    let filtered = store
        .analytics_filtered(
            "24h",
            &AnalyticsFilter {
                client_kind: Some(" codex ".into()),
                ..AnalyticsFilter::default()
            },
        )
        .unwrap();
    assert_eq!(filtered["filtersApplied"], true);
    assert_eq!(filtered["appliedFilters"]["clientKind"], "codex");
    let endpoint_filtered = store
        .analytics_filtered(
            "24h",
            &AnalyticsFilter {
                endpoint_id: Some("endpoint-local".into()),
                ..AnalyticsFilter::default()
            },
        )
        .unwrap();
    assert_eq!(endpoint_filtered["clientRequests"], 1);
    assert_eq!(
        endpoint_filtered["appliedFilters"]["endpointID"],
        "endpoint-local"
    );
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn unidentified_session_requires_explicit_confirmation_to_delete() {
    let dir = test_dir("delete-unidentified");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let mut unknown = event(
        "unknown-session-event",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    unknown.request_id = Some("unknown-session-request".into());
    store.enqueue(unknown, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();
    assert!(store.delete_session("unidentified_session").is_err());
    let mutation = store
        .delete_session_confirmed("unidentified_session", true)
        .unwrap();
    assert_eq!(mutation.deleted_requests, 1);
    assert_eq!(mutation.deleted_events, 1);
    assert_eq!(store.analytics("all").unwrap()["clientRequests"], 0);
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn analytics_keeps_multiple_sessions_in_one_local_project_separate() {
    let dir = test_dir("analytics-session-project");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    for (id, session) in [
        ("client-session-a", "session-a"),
        ("client-session-b", "session-b"),
    ] {
        let mut value = event(
            id,
            KIND_CLIENT,
            200,
            RuntimeEventPhase::Completed,
            Some(RuntimeEventOutcome::Succeeded),
            event_now(),
        );
        value.session_id = Some(session.into());
        value.codex_metadata = serde_json::from_value(json!({
                "workspaces": {".../automode-proxy": {"associatedRemoteURLs": {"origin": "https://github.com/example/sumpter.git"}}}
            })).ok();
        store.enqueue(value, RuntimeCounters::default()).unwrap();
    }
    store.flush().unwrap();
    let analytics = store.analytics("24h").unwrap();
    let sessions = analytics["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    assert!(
        sessions
            .iter()
            .all(|row| row["projects"] == json!(["automode-proxy"]))
    );
    assert!(
        sessions
            .iter()
            .all(|row| row["clientKinds"] == json!(["unrecorded_client"]))
    );

    let selected_session = store
        .analytics_filtered(
            "24h",
            &AnalyticsFilter {
                project: Some("automode-proxy".into()),
                session_id: Some("session-a".into()),
                ..AnalyticsFilter::default()
            },
        )
        .unwrap();
    assert_eq!(selected_session["clientRequests"], 1);
    assert_eq!(
        selected_session["facets"]["sessions"],
        json!([
            {"value": "session-a", "count": 1},
            {"value": "session-b", "count": 1}
        ]),
        "session facet must ignore the selected session while respecting the project"
    );
    assert_eq!(
        selected_session["facets"]["projects"],
        json!([{"value": "automode-proxy", "count": 1}]),
        "project facet must respect the selected session"
    );

    let incompatible_selection = store
        .analytics_filtered(
            "24h",
            &AnalyticsFilter {
                client_kind: Some("claude_code".into()),
                project: Some("automode-proxy".into()),
                session_id: Some("session-a".into()),
                ..AnalyticsFilter::default()
            },
        )
        .unwrap();
    assert_eq!(incompatible_selection["clientRequests"], 0);
    assert_eq!(
        incompatible_selection["facets"]["clientKinds"],
        json!([
            {"value": "claude_code", "count": 0},
            {"value": "unrecorded_client", "count": 1}
        ])
    );
    assert_eq!(
        incompatible_selection["facets"]["projects"],
        json!([{"value": "automode-proxy", "count": 0}])
    );
    assert_eq!(
        incompatible_selection["facets"]["sessions"],
        json!([{"value": "session-a", "count": 0}])
    );
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn analytics_attributes_client_usage_to_final_endpoint_without_duplicate_attempts() {
    let dir = test_dir("analytics-endpoint-usage");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let mut client = event(
        "client-endpoint-usage",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    client.request_id = Some("request-endpoint-usage".into());
    client.session_id = Some("session-endpoint-usage".into());
    client.stream_trace = serde_json::from_value(json!({
        "usage": {"inputTokens": 10, "outputTokens": 2, "cacheReadInputTokens": 4}
    }))
    .ok();
    store.enqueue(client, RuntimeCounters::default()).unwrap();

    for (id, endpoint, outcome, status) in [
        (
            "upstream-endpoint-a",
            "entry-a",
            RuntimeEventOutcome::Failed,
            502,
        ),
        (
            "upstream-endpoint-b",
            "entry-b",
            RuntimeEventOutcome::Succeeded,
            200,
        ),
    ] {
        let mut upstream = event(
            id,
            KIND_UPSTREAM,
            status,
            RuntimeEventPhase::Completed,
            Some(outcome),
            event_now(),
        );
        upstream.request_id = Some("request-endpoint-usage".into());
        upstream.endpoint_id = Some(endpoint.into());
        upstream.endpoint_name = Some(endpoint.into());
        store.enqueue(upstream, RuntimeCounters::default()).unwrap();
    }
    store.flush().unwrap();
    let analytics = store.analytics("24h").unwrap();
    assert_eq!(analytics["clientSuccessRate"], 100.0);
    assert_eq!(analytics["clientPending"], 0);
    assert_eq!(analytics["endpoints"].as_array().unwrap().len(), 2);
    assert_eq!(analytics["endpoints"][0]["name"], "entry-a");
    assert_eq!(analytics["endpoints"][0]["inputTokens"], 0);
    assert_eq!(analytics["endpoints"][1]["name"], "entry-b");
    assert_eq!(analytics["endpoints"][1]["attempts"], 1);
    assert_eq!(analytics["endpoints"][1]["inputTokens"], 10);
    assert_eq!(analytics["endpoints"][1]["cacheReadInputTokens"], 4);
    let mutation = store.delete_session("session-endpoint-usage").unwrap();
    assert_eq!(mutation.deleted_requests, 1);
    assert_eq!(mutation.deleted_events, 3);
    assert_eq!(store.analytics("24h").unwrap()["clientRequests"], 0);
    assert!(store.export_session("session-endpoint-usage").is_err());
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn analytics_attributes_usage_to_last_endpoint_when_all_attempts_fail() {
    let dir = test_dir("analytics-last-failed-endpoint-usage");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let mut client = event(
        "client-last-failed-usage",
        KIND_CLIENT,
        502,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Failed),
        event_now(),
    );
    client.request_id = Some("request-last-failed-usage".into());
    client.stream_trace = serde_json::from_value(json!({
        "usage": {"inputTokens": 7, "outputTokens": 1}
    }))
    .ok();
    store.enqueue(client, RuntimeCounters::default()).unwrap();
    for (id, endpoint) in [
        ("upstream-failed-a", "entry-a"),
        ("upstream-failed-b", "entry-b"),
    ] {
        let mut upstream = event(
            id,
            KIND_UPSTREAM,
            502,
            RuntimeEventPhase::Completed,
            Some(RuntimeEventOutcome::Failed),
            event_now(),
        );
        upstream.request_id = Some("request-last-failed-usage".into());
        upstream.endpoint_id = Some(endpoint.into());
        upstream.endpoint_name = Some(endpoint.into());
        store.enqueue(upstream, RuntimeCounters::default()).unwrap();
    }
    store.flush().unwrap();
    let analytics = store.analytics("24h").unwrap();
    assert_eq!(analytics["endpoints"][0]["name"], "entry-a");
    assert_eq!(analytics["endpoints"][1]["name"], "entry-b");
    assert_eq!(analytics["endpoints"][0]["inputTokens"], 0);
    assert_eq!(analytics["endpoints"][1]["inputTokens"], 7);
    assert_eq!(analytics["endpoints"][1]["outputTokens"], 1);
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn analytics_keeps_unknown_protocol_unverifiable() {
    use sumpter_core::config::ProviderProtocol;

    let dir = test_dir("analytics-mixed-unknown");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();

    let mut unknown = event(
        "unknown-protocol",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    unknown.stream_trace = serde_json::from_value(json!({
        "usage": {"inputTokens": 3, "outputTokens": 1}
    }))
    .ok();
    store.enqueue(unknown, RuntimeCounters::default()).unwrap();

    let mut anthropic = event(
        "known-protocol",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    anthropic.target_format = Some(ProviderProtocol::Anthropic);
    anthropic.stream_trace = serde_json::from_value(json!({
        "usage": {"inputTokens": 5, "outputTokens": 2}
    }))
    .ok();
    store
        .enqueue(anthropic, RuntimeCounters::default())
        .unwrap();
    store.flush().unwrap();

    let analytics = store.analytics("24h").unwrap();
    assert_eq!(
        analytics["tokenUsage"]["tokenAccountingSemantics"],
        "unknown"
    );

    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn event_pages_support_keyset_cursors_filters_and_change_replay() {
    let dir = test_dir("pages");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let base = event_now();

    let mut first = event(
        "client-a",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        base - 2.0,
    );
    first.request_id = Some("request-a".into());
    let first_change = store.enqueue(first, RuntimeCounters::default()).unwrap();

    let mut second = event(
        "client-b",
        KIND_CLIENT,
        0,
        RuntimeEventPhase::InFlight,
        None,
        base - 1.0,
    );
    second.request_id = Some("request-b".into());
    let second_in_flight = store
        .enqueue(second.clone(), RuntimeCounters::default())
        .unwrap();
    second.status_code = 500;
    second.phase = Some(RuntimeEventPhase::Completed);
    second.outcome = Some(RuntimeEventOutcome::Failed);
    second.failure_kind = Some(RuntimeFailureKind::UpstreamHttpStatus);
    let second_completed = store.enqueue(second, RuntimeCounters::default()).unwrap();

    let mut third = event(
        "upstream-a",
        KIND_UPSTREAM,
        503,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Failed),
        base,
    );
    third.request_id = Some("request-a".into());
    let third_change = store.enqueue(third, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();

    let newest = store
        .events(None, None, 2, None, None, None, None, None)
        .unwrap();
    assert_eq!(newest.len(), 3, "store returns limit + 1 for hasMore");
    assert_eq!(newest[0].id, "upstream-a");
    assert_eq!(newest[1].id, "client-b");

    let zero_cursor = store
        .events(Some(0), Some(0), 2, None, None, None, None, None)
        .unwrap();
    assert_eq!(zero_cursor[0].id, "upstream-a");

    let older = store
        .events(Some(newest[1].seq), None, 50, None, None, None, None, None)
        .unwrap();
    assert_eq!(
        older
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["client-a"]
    );

    let filtered = store
        .events(
            None,
            None,
            50,
            Some(KIND_CLIENT),
            Some("request-b"),
            Some("failed"),
            Some(base - 1.5),
            Some(base - 0.5),
        )
        .unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, "client-b");

    let changes = store
        .events(
            None,
            Some(first_change.change_seq),
            50,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        changes
            .iter()
            .map(|item| item.change_seq)
            .collect::<Vec<_>>(),
        vec![
            second_in_flight.change_seq,
            second_completed.change_seq,
            third_change.change_seq,
        ]
    );
    assert_eq!(changes[0].seq, second_in_flight.seq);
    assert_eq!(changes[1].seq, second_in_flight.seq);
    assert!(
        store
            .change_cursor_valid(Some(first_change.change_seq))
            .unwrap()
    );
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn change_window_keeps_the_newest_changes_and_rejects_expired_cursors() {
    let dir = test_dir("change-window");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let mut first_change_seq = 0;
    let mut latest_change_seq = 0;
    for index in 0..(RECENT_CHANGES_LIMIT + 5) {
        let change = store
            .enqueue(
                event(
                    &format!("window-{index}"),
                    KIND_CLIENT,
                    200,
                    RuntimeEventPhase::Completed,
                    Some(RuntimeEventOutcome::Succeeded),
                    event_now(),
                ),
                RuntimeCounters::default(),
            )
            .unwrap();
        if index == 0 {
            first_change_seq = change.change_seq;
        }
        latest_change_seq = change.change_seq;
    }
    assert!(!store.change_cursor_valid(Some(first_change_seq)).unwrap());
    assert!(
        store
            .change_cursor_valid(Some(latest_change_seq - 1))
            .unwrap()
    );
    let latest = store
        .events(
            None,
            Some(latest_change_seq - 1),
            50,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].change_seq, latest_change_seq);
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn analytics_excludes_in_flight_rows() {
    let dir = test_dir("analytics-in-flight");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    store
        .enqueue(
            event(
                "pending-client",
                KIND_CLIENT,
                200,
                RuntimeEventPhase::InFlight,
                None,
                event_now(),
            ),
            RuntimeCounters::default(),
        )
        .unwrap();
    store.flush().unwrap();
    let analytics = store.analytics("all").unwrap();
    assert_eq!(analytics["clientRequests"], 0);
    assert_eq!(analytics["latencyBuckets"]["under1s"], 0);
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn newer_schema_is_rejected_before_writes() {
    let dir = test_dir("future-schema");
    let path = dir.join("runtime.sqlite3");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE runtime_meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
                 INSERT INTO runtime_meta(key,value) VALUES('schema_version','999');",
        )
        .unwrap();
    drop(connection);
    let before = std::fs::read(&path).unwrap();
    let error = match RuntimeStore::new(&path) {
        Ok(_) => panic!("future schema must be rejected"),
        Err(error) => error,
    };
    assert!(error.contains("newer than supported"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    remove_test_dir(&dir);
}

#[test]
fn schema_five_keeps_events_when_output_speed_columns_are_added() {
    let dir = test_dir("schema-five-output-speed");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    store
        .enqueue(
            event(
                "keep-me",
                KIND_CLIENT,
                200,
                RuntimeEventPhase::Completed,
                Some(RuntimeEventOutcome::Succeeded),
                event_now(),
            ),
            RuntimeCounters::default(),
        )
        .unwrap();
    store.flush().unwrap();
    drop(store);

    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "ALTER TABLE runtime_events DROP COLUMN output_span_ms;
             ALTER TABLE runtime_events DROP COLUMN output_speed_tokens;
             ALTER TABLE runtime_hourly_rollups DROP COLUMN output_generation_tokens;
             ALTER TABLE runtime_hourly_rollups DROP COLUMN output_generation_ms;
             ALTER TABLE runtime_hourly_rollups DROP COLUMN output_generation_requests;
             UPDATE runtime_meta SET value='1' WHERE key='output_generation_rollup';
             UPDATE runtime_meta SET value='5' WHERE key='schema_version';",
        )
        .unwrap();
    drop(connection);

    let (store, _) = RuntimeStore::new(&path).unwrap();
    assert!(store.event("keep-me").unwrap().is_some());
    assert_eq!(store.summary().storage.schema_version, 5);
    drop(store);

    let connection = Connection::open(&path).unwrap();
    assert_eq!(
        meta_i64(&connection, "output_generation_rollup").unwrap(),
        Some(3)
    );
    let (span, speed_tokens): (Option<i64>, Option<i64>) = connection
        .query_row(
            "SELECT output_span_ms, output_speed_tokens FROM runtime_events WHERE event_id='keep-me'",
            crate::database::params![],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(span, None);
    assert_eq!(speed_tokens, None);
    let columns = connection
        .prepare("PRAGMA table_info(runtime_hourly_rollups)")
        .unwrap()
        .query_map(crate::database::params![], |row| row.get::<_, String>(1))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    for name in [
        "output_generation_tokens",
        "output_generation_ms",
        "output_generation_requests",
    ] {
        assert!(columns.iter().any(|column| column == name), "{name}");
    }
    assert_eq!(meta_i64(&connection, "schema_version").unwrap(), Some(5));
    connection
        .execute(
            "UPDATE runtime_meta SET value='6' WHERE key='schema_version'",
            crate::database::params![],
        )
        .unwrap();
    drop(connection);

    let (store, _) = RuntimeStore::new(&path).unwrap();
    assert!(store.event("keep-me").unwrap().is_some());
    assert_eq!(store.summary().storage.schema_version, 5);
    drop(store);
    let connection = Connection::open(&path).unwrap();
    assert_eq!(meta_i64(&connection, "schema_version").unwrap(), Some(5));
    drop(connection);
    remove_test_dir(&dir);
}

#[test]
fn previous_projection_upgrades_in_place_and_repairs_attribution() {
    let dir = test_dir("projection-ten-attribution-upgrade");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let mut retained = event(
        "projection-ten-codex",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    retained.client_kind = Some(ClientKind::Unknown);
    retained.codex_metadata =
        CodexMetadata::from_request(&[("originator".into(), "codex_work_web".into())], None);
    store.enqueue(retained, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();
    drop(store);

    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "UPDATE runtime_meta SET value='10' WHERE key='projection_version';
             UPDATE runtime_events SET projection_version=10,client_kind='unknown';
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    drop(connection);

    assert!(RuntimeStore::database_issue(&path).unwrap().is_none());
    let (store, _) = RuntimeStore::new(&path).unwrap();
    assert!(store.event("projection-ten-codex").unwrap().is_some());
    store.flush().unwrap();
    for _ in 0..100 {
        let connection = Connection::open(&path).unwrap();
        let projection: i64 = connection
            .query_row(
                "SELECT projection_version FROM runtime_events WHERE event_id='projection-ten-codex'",
                crate::database::params![],
                |row| row.get(0),
            )
            .unwrap();
        if projection == 11 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    drop(store);

    let connection = Connection::open(&path).unwrap();
    let projection: (i64, String, String) = connection
        .query_row(
            "SELECT projection_version,client_kind,client_variant FROM runtime_events WHERE event_id='projection-ten-codex'",
            crate::database::params![],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(projection, (11, "codex".into(), "work_web".into()));
    assert_eq!(
        meta_i64(&connection, "projection_version").unwrap(),
        Some(11)
    );
    drop(connection);
    remove_test_dir(&dir);
}

#[test]
fn successful_commit_clears_degraded_and_backpressure_state() {
    let dir = test_dir("recovery");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    store.inner.backpressure.store(true, Ordering::Release);
    store.inner.hard_backpressure.store(true, Ordering::Release);
    store.inner.state.lock().unwrap().last_error = Some("temporary failure".into());
    store
        .enqueue(
            event(
                "recovery-event",
                KIND_CLIENT,
                200,
                RuntimeEventPhase::Completed,
                Some(RuntimeEventOutcome::Succeeded),
                event_now(),
            ),
            RuntimeCounters {
                client_requests: 1,
                client_successes: 1,
                ..RuntimeCounters::default()
            },
        )
        .unwrap();
    store.flush().unwrap();
    let summary = store.summary();
    assert_eq!(summary.storage.state, "ready");
    assert!(!store.is_backpressured());
    assert!(summary.storage.last_error.is_none());
    assert_eq!(summary.storage.pending_events, 0);
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn failed_flush_keeps_pending_and_recovers_without_losing_the_event() {
    let dir = test_dir("write-failure");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    store.set_test_write_failure(true);
    store
        .enqueue(
            event(
                "write-failure-event",
                KIND_CLIENT,
                200,
                RuntimeEventPhase::Completed,
                Some(RuntimeEventOutcome::Succeeded),
                event_now(),
            ),
            RuntimeCounters {
                client_requests: 1,
                client_successes: 1,
                ..RuntimeCounters::default()
            },
        )
        .unwrap();
    assert!(store.flush().is_err());
    let degraded = store.summary();
    assert_eq!(degraded.storage.state, "degraded");
    assert!(degraded.storage.pending_events > 0);

    store.set_test_write_failure(false);
    store.flush().unwrap();
    let recovered = store.summary();
    assert_eq!(recovered.storage.state, "ready");
    assert_eq!(recovered.storage.pending_events, 0);
    assert!(store.event("write-failure-event").unwrap().is_some());
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn hard_backpressure_is_bounded_and_clears_after_recovery() {
    let dir = test_dir("backpressure");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    store.set_test_write_failure(true);
    let mut rejected = false;
    for index in 0..(PENDING_EVENTS_LIMIT + 128) {
        let result = store.enqueue(
            event(
                &format!("backpressure-{index}"),
                KIND_CLIENT,
                200,
                RuntimeEventPhase::Completed,
                Some(RuntimeEventOutcome::Succeeded),
                event_now(),
            ),
            RuntimeCounters::default(),
        );
        if result.is_err() {
            rejected = true;
            break;
        }
    }
    assert!(rejected, "pending hard limit must reject new events");
    assert!(store.is_backpressured());
    let summary = store.summary();
    assert_eq!(summary.storage.state, "backpressure");
    assert!(summary.storage.pending_events <= PENDING_EVENTS_LIMIT);

    store.set_test_write_failure(false);
    store.flush().unwrap();
    assert!(!store.is_backpressured());
    assert_eq!(store.summary().storage.pending_events, 0);
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn pending_batch_resets_local_byte_accounting_after_take() {
    let mut pending = PendingBatch::default();
    let message = WriteMessage {
        seq: 1,
        change_seq: 1,
        event: event(
            "pending-bytes",
            KIND_CLIENT,
            200,
            RuntimeEventPhase::Completed,
            Some(RuntimeEventOutcome::Succeeded),
            event_now(),
        ),
        payload_json: "{}".into(),
        bytes: 17,
    };
    let inner = Arc::new(Inner {
        path: PathBuf::from("pending-bytes.sqlite3"),
        sender: mpsc::sync_channel(1).0,
        overflow_completions: Mutex::new(VecDeque::new()),
        state: Mutex::new(StoreState {
            next_seq: 1,
            next_change_seq: 1,
            reset_generation: 0,
            history_generation: 0,
            counters: RuntimeCounters::default(),
            source_counters: RuntimeCounters::default(),
            pending_counter_deltas: BTreeMap::new(),
            active_sequences: HashMap::new(),
            recent_changes: VecDeque::new(),
            latest_event: None,
            last_commit_at: None,
            last_error: None,
            last_write_error: None,
            storage: CachedStorageMetrics::default(),
            storage_refreshed_at: std::time::Instant::now(),
        }),
        pending_events: AtomicUsize::new(0),
        pending_bytes: AtomicUsize::new(0),
        backpressure: AtomicBool::new(false),
        hard_backpressure: AtomicBool::new(false),
        shutdown_signal: (Mutex::new(false), std::sync::Condvar::new()),
        #[cfg(test)]
        fail_writes: AtomicBool::new(false),
    });
    pending.upsert(message, &inner);
    assert_eq!(pending.bytes, 17);
    assert_eq!(pending.take().len(), 1);
    assert_eq!(pending.bytes, 0);
}

/// 列表投影是 macOS App 的主加载路径(单事件详情只在选中时才拉),漏掉客户端声明
/// 那边就恒显示「未识别项目」。同时钉住 codexMetadata 仍在:两个归因来源并存,
/// 不是互斥的。
#[test]
fn list_item_wire_carries_client_declared_project_attribution() {
    let mut value = event(
        "wire-declared",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    value.client_declared = serde_json::from_value(json!({
        "project": "automode-proxy",
        "workspace": ".../.claude/automode-proxy",
        "gitRemote": "https://github.com/domoxiaojun/sumpter.git",
        "user": "kkl",
    }))
    .ok();
    let wire = serde_json::to_value(RuntimeEventListItem::from_change(1, 2, value)).unwrap();

    assert_eq!(wire["projectName"], "automode-proxy");
    assert_eq!(wire["projectSource"], "workspace_local");
    assert_eq!(wire["localUser"], "kkl");
    assert_eq!(wire["clientDeclared"]["project"], "automode-proxy");
    assert_eq!(wire["clientDeclared"]["user"], "kkl");
    assert_eq!(
        wire["clientDeclared"]["workspace"],
        ".../.claude/automode-proxy"
    );
    assert_eq!(
        wire["clientDeclared"]["gitRemote"],
        "https://github.com/domoxiaojun/sumpter.git"
    );
    assert!(
        wire.get("client_declared").is_none(),
        "列表投影只能是 camelCase 形状"
    );
}

#[test]
fn list_item_wire_carries_grok_client_metadata() {
    let mut value = event(
        "wire-grok",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    value.grok_metadata = serde_json::from_value(json!({
        "sessionID": "sess-1",
        "convID": "conv-1",
        "clientIdentifier": "grok-shell",
        "clientVersion": "0.2.119",
    }))
    .ok();
    let wire = serde_json::to_value(RuntimeEventListItem::from_change(1, 2, value)).unwrap();
    assert_eq!(wire["grokMetadata"]["sessionID"], "sess-1");
    assert_eq!(wire["grokMetadata"]["convID"], "conv-1");
    assert_eq!(wire["grokMetadata"]["clientIdentifier"], "grok-shell");
    assert!(wire.get("grok_metadata").is_none());
}

#[test]
fn list_item_wire_carries_codex_local_user_from_source_workspace_path() {
    let mut value = event(
        "wire-codex-local",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    value.client_kind = Some(ClientKind::Codex);
    value.codex_metadata = serde_json::from_value(json!({
        "workspaces": {".../claude/sumpter": {}},
        "sourceWorkspacePaths": ["/Users/kkl/Documents/claude/sumpter"],
    }))
    .ok();
    let wire = serde_json::to_value(RuntimeEventListItem::from_change(1, 2, value)).unwrap();
    assert_eq!(wire["projectName"], "sumpter");
    assert_eq!(wire["projectSource"], "workspace_local");
    assert_eq!(wire["localUser"], "kkl");
}

#[test]
fn list_item_wire_carries_codex_thread_scope() {
    let mut value = event(
        "wire-ambient",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    value.client_kind = Some(ClientKind::Codex);
    value.codex_metadata = serde_json::from_value(json!({
        "threadSource": "ambient_suggestion_safety"
    }))
    .ok();
    let wire = serde_json::to_value(RuntimeEventListItem::from_change(1, 2, value)).unwrap();
    assert_eq!(wire["codexThreadClass"], "ambient");
    assert_eq!(wire["attributionScope"], "internal_feature");
}

#[test]
fn old_event_projection_requires_recreation_without_backfill() {
    let dir = test_dir("guardian-projection");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let mut value = event(
        "guardian",
        KIND_CLIENT,
        400,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Failed),
        event_now(),
    );
    value.client_kind = Some(ClientKind::Codex);
    value.codex_metadata =
        CodexMetadata::from_request(&[("x-openai-subagent".into(), "guardian".into())], None);
    store.enqueue(value, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();
    drop(store);
    let connection = Connection::open(&path).unwrap();
    connection.execute("UPDATE runtime_events SET projection_version=7,codex_thread_class='unknown',attribution_scope='unknown'", crate::database::params![]).unwrap();
    connection
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(connection);
    let before = std::fs::read(&path).unwrap();
    assert!(RuntimeStore::new(&path).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let (store, _) = RuntimeStore::recreate_legacy(&path).unwrap();
    assert_eq!(store.summary().storage.event_count, 0);
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn codex_roles_refresh_current_storage_without_deleting_history_or_double_counting() {
    let dir = test_dir("codex-role-refresh");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let mut value = event(
        "memory-role",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    value.client_kind = Some(ClientKind::Codex);
    value.codex_metadata = CodexMetadata::from_request(
        &[("x-openai-subagent".into(), "memory_consolidation".into())],
        None,
    );
    value.agent_role = Some("subagent".into());
    store
        .enqueue(value.clone(), RuntimeCounters::default())
        .unwrap();
    value.id = "ws-counts".into();
    value.stream_trace = Some(serde_json::from_value(json!({"websocketTrace":{"requests":{"counts":{"prewarm":1,"turn":2,"compaction":1},"controls":{"response.interrupt":1},"recent":[],"dropped":0,"unobservedFrames":0,"unassociatedEvents":0}}})).unwrap());
    store
        .enqueue(value.clone(), RuntimeCounters::default())
        .unwrap();
    value.id = "ws-old".into();
    value.stream_trace =
        Some(serde_json::from_value(json!({"websocketTrace":{"stage":"relay"}})).unwrap());
    store.enqueue(value, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();
    drop(store);
    let connection = Connection::open(&path).unwrap();
    connection.execute_batch("DELETE FROM runtime_meta WHERE key='codex_role_revision'; UPDATE runtime_events SET agent_role='subagent',payload_json=json_set(payload_json,'$.agentRole','subagent');").unwrap();
    drop(connection);
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let analytics = store.analytics("all").unwrap();
    assert_eq!(analytics["clientRequests"], 3);
    assert_eq!(analytics["codexRequests"]["counts"]["prewarm"], 1);
    assert_eq!(analytics["codexRequests"]["counts"]["turn"], 2);
    assert_eq!(analytics["codexRequests"]["counts"]["compaction"], 1);
    assert_eq!(analytics["codexRequests"]["counts"]["memory"], 1);
    assert_eq!(analytics["codexRequests"]["counts"]["unknown"], 0);
    assert_eq!(
        analytics["codexRequests"]["unobservedWebsocketConnections"],
        1
    );
    assert_eq!(
        analytics["agentRoles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == "memory")
            .unwrap()["attempts"],
        3
    );
    let connection = Connection::open(&path).unwrap();
    let (role,payload_role):(String,String) = connection.query_row("SELECT agent_role,json_extract(payload_json,'$.agentRole') FROM runtime_events WHERE event_id='memory-role'",crate::database::params![],|row|Ok((row.get(0)?,row.get(1)?))).unwrap();
    assert_eq!((role.as_str(), payload_role.as_str()), ("memory", "memory"));
    assert_eq!(store.summary().storage.event_count, 3);
    connection
        .execute(
            "DELETE FROM runtime_events WHERE event_id='ws-counts'",
            crate::database::params![],
        )
        .unwrap();
    let remaining: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM runtime_codex_requests",
            crate::database::params![],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 2);
    drop(connection);
    drop(store);
    // Missing auxiliary data is recoverable without resetting event history.
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch("DROP TABLE runtime_codex_requests;")
        .unwrap();
    drop(connection);
    let (store, _) = RuntimeStore::new(&path).unwrap();
    assert_eq!(store.summary().storage.event_count, 2);
    assert_eq!(
        store.analytics("all").unwrap()["codexRequests"]["unobservedWebsocketConnections"],
        1
    );
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn resource_requests_are_not_attributed_to_unidentified_project() {
    let mut value = event(
        "wire-resource",
        KIND_CLIENT,
        499,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Cancelled),
        event_now(),
    );
    value.client_kind = Some(ClientKind::Codex);
    value.client_model = Some(RESOURCE_ROUTING_MODEL.into());
    value.codex_metadata = serde_json::from_value(json!({
        "originator": "Codex Desktop"
    }))
    .ok();

    let wire = serde_json::to_value(RuntimeEventListItem::from_change(1, 2, value)).unwrap();
    assert_eq!(wire["projectName"], "internal_feature");
    assert_eq!(wire["projectSource"], "internal_feature");
    assert_eq!(wire["attributionScope"], "internal_feature");
}

#[test]
fn list_item_wire_preserves_id_and_ms_acronyms() {
    let mut value = event(
        "wire-acronyms",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    value.request_id = Some("request-wire".into());
    value.session_id = Some("session-wire".into());
    value.endpoint_id = Some("endpoint-wire".into());
    value.message = Some("bridge openai-responses".into());
    value.duration_ms = 42;
    value.ttfb_ms = Some(7);
    let wire = serde_json::to_value(RuntimeEventListItem::from_change(1, 2, value)).unwrap();

    assert_eq!(wire["requestID"], "request-wire");
    assert_eq!(wire["sessionID"], "session-wire");
    assert_eq!(wire["endpointID"], "endpoint-wire");
    assert_eq!(wire["message"], "bridge openai-responses");
    assert_eq!(wire["durationMS"], 42);
    assert_eq!(wire["ttfbMS"], 7);
    for legacy in ["requestId", "endpointId", "durationMs", "ttfbMs"] {
        assert!(wire.get(legacy).is_none(), "unexpected wire key {legacy}");
    }
}
#[test]
fn cache_projection_detail_statistics_and_gemini_export_agree() {
    use sumpter_core::cache_read::CacheReadState;
    let dir = test_dir("cache-projection");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    for (id, read, outcome) in [
        ("hit", Some(20), RuntimeEventOutcome::Failed),
        ("miss", Some(0), RuntimeEventOutcome::Succeeded),
        ("unknown", None, RuntimeEventOutcome::Cancelled),
    ] {
        let mut value = event(
            id,
            KIND_CLIENT,
            200,
            RuntimeEventPhase::Completed,
            Some(outcome),
            event_now(),
        );
        value.session_id = Some("cache-session".into());
        value.session_source = Some("claude_metadata".into());
        value.route_intent = Some("gemini-generate".into());
        value.target_format = Some(ProviderProtocol::Gemini);
        value.stream_trace = Some(serde_json::from_value(json!({
            "usage":{"inputTokens":100,"outputTokens":12,"reasoningTokens":2,"cacheReadInputTokens":read},
            "cacheReadEvidence":{"finality":if read.is_some() {"confirmed"} else {"unknown"},"observed":true,"complete":true,"truncated":false,"issue":null}
        })).unwrap());
        store.enqueue(value, RuntimeCounters::default()).unwrap();
    }
    store.flush().unwrap();
    let page =
        crate::runtime_query::events_page(&path, &crate::runtime_query::EventPageQuery::default())
            .unwrap();
    let hit = page.events.iter().find(|event| event.id == "hit").unwrap();
    assert!(hit.details_omitted);
    assert!(hit.stream_trace.is_some());
    assert_eq!(hit.cache_read.state, CacheReadState::Hit);
    assert_eq!(hit.usage_summary.as_ref().unwrap().input_tokens, Some(100));
    assert_eq!(hit.session_id.as_deref(), Some("cache-session"));
    assert_eq!(hit.session_source.as_deref(), Some("claude_metadata"));
    let detail = store.event("hit").unwrap().unwrap();
    assert_eq!(detail.event.cache_read.as_ref(), Some(&hit.cache_read));
    let analytics = crate::runtime_query::analytics(
        &path,
        "all",
        &crate::runtime_query::RuntimeFilter::default(),
    )
    .unwrap();
    assert_eq!(analytics.cache_read.hit_requests, 1);
    assert_eq!(analytics.cache_read.miss_requests, 1);
    assert_eq!(analytics.cache_read.unknown_requests, 1);
    assert_eq!(analytics.cache_read.confirmed_hit_rate, Some(0.5));
    assert_eq!(analytics.cache_read.confirmation_coverage, Some(2.0 / 3.0));
    let export = store.export_session("cache-session").unwrap();
    assert_eq!(
        export["analytics"]["tokenUsage"]["tokenAccountingSemantics"],
        "subset"
    );
    assert_eq!(
        export["analytics"]["tokenUsage"]["processedInputTokens"],
        analytics.token_usage.processed_input_tokens
    );
    assert_eq!(
        export["analytics"]["tokenUsage"]["processedTotalTokens"],
        analytics.token_usage.processed_total_tokens
    );
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn output_generation_speed_matches_across_raw_scan_and_hourly_rollup() {
    use crate::runtime_query::{
        DimensionKind, DimensionPageQuery, DimensionSort, SortOrder, TrendGranularity, TrendRequest,
    };
    use sumpter_core::routing::RequestPurpose;

    let dir = test_dir("output-generation-speed");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let bucket = 700_000_000_i64 / 3_600 * 3_600;
    let timestamp = bucket as f64 + 30.0;

    let mut fast = event(
        "speed-fast",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        timestamp,
    );
    // Keep client-visible timing different from the final upstream attempt so
    // every stats surface must use the same upstream generation window.
    fast.duration_ms = 11_100;
    fast.ttfb_ms = Some(100);
    fast.upstream_duration_ms = Some(1_100);
    fast.upstream_ttfb_ms = Some(100);
    fast.effective_model = Some("speed-model".into());
    fast.request_purpose = Some(RequestPurpose::Standard);
    fast.stream_trace = serde_json::from_value(json!({
        "outputSpanMS": 1000,
        "usage": {"inputTokens": 10, "outputTokens": 100}
    }))
    .ok();

    let mut slow = event(
        "speed-slow",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        timestamp + 1.0,
    );
    slow.duration_ms = 9_100;
    slow.ttfb_ms = Some(100);
    slow.upstream_duration_ms = Some(9_100);
    slow.upstream_ttfb_ms = Some(100);
    slow.effective_model = Some("speed-model".into());
    slow.stream_trace = serde_json::from_value(json!({
        "outputSpanMS": 9000,
        "usage": {"outputTokens": 100}
    }))
    .ok();

    let mut zero = event(
        "speed-zero",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        timestamp + 2.0,
    );
    zero.duration_ms = 2_100;
    zero.ttfb_ms = Some(100);
    zero.upstream_duration_ms = Some(2_100);
    zero.upstream_ttfb_ms = Some(100);
    zero.effective_model = Some("speed-model".into());
    zero.stream_trace = serde_json::from_value(json!({
        "outputSpanMS": 2000,
        "usage": {"outputTokens": 0}
    }))
    .ok();

    let mut probe = event(
        "speed-probe",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        timestamp + 3.0,
    );
    probe.duration_ms = 2_000;
    probe.ttfb_ms = Some(100);
    probe.effective_model = Some("speed-model".into());
    probe.request_purpose = Some(RequestPurpose::TokenCount);
    probe.stream_trace = serde_json::from_value(json!({
        "usage": {"outputTokens": 9000}
    }))
    .ok();

    let mut upstream = event(
        "speed-upstream",
        KIND_UPSTREAM,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        timestamp + 4.0,
    );
    upstream.duration_ms = 2_000;
    upstream.ttfb_ms = Some(100);
    upstream.effective_model = Some("speed-model".into());
    upstream.stream_trace = serde_json::from_value(json!({
        "usage": {"outputTokens": 9000}
    }))
    .ok();

    let mut missing_ttfb = event(
        "speed-no-ttfb",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        timestamp + 5.0,
    );
    missing_ttfb.duration_ms = 5_000;
    missing_ttfb.effective_model = Some("speed-model".into());
    missing_ttfb.stream_trace = serde_json::from_value(json!({
        "usage": {"outputTokens": 40}
    }))
    .ok();

    let mut failed = event(
        "speed-failed",
        KIND_CLIENT,
        502,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Failed),
        timestamp + 6.0,
    );
    failed.duration_ms = 10_100;
    failed.ttfb_ms = Some(100);
    failed.upstream_duration_ms = Some(1_100);
    failed.upstream_ttfb_ms = Some(100);
    failed.effective_model = Some("speed-model".into());
    failed.stream_trace = serde_json::from_value(json!({
        "outputSpanMS": 1000,
        "usage": {"outputTokens": 10_000}
    }))
    .ok();

    let mut implicit_reasoning = fast.clone();
    implicit_reasoning.id = "speed-implicit-reasoning".into();
    implicit_reasoning.timestamp = timestamp + 1.5;
    implicit_reasoning.stream_trace = serde_json::from_value(json!({
        "outputSpanMS": 1000,
        "reasoningOutputObserved": false,
        "usage": {"outputTokens": 2100, "reasoningTokens": 2000}
    }))
    .ok();

    let mut pure_implicit_reasoning = fast.clone();
    pure_implicit_reasoning.id = "speed-pure-implicit".into();
    pure_implicit_reasoning.timestamp = timestamp + 1.8;
    pure_implicit_reasoning.stream_trace = serde_json::from_value(json!({
        "outputSpanMS": 1000,
        "reasoningOutputObserved": false,
        "usage": {"outputTokens": 2000, "reasoningTokens": 2000}
    }))
    .ok();

    let mut burst = fast.clone();
    burst.id = "speed-burst".into();
    let trace = burst.stream_trace.as_mut().unwrap();
    trace.output_span_ms = Some(12);
    trace.provider_response_duration_ms = Some(9000);
    let mut legacy = fast.clone();
    legacy.id = "speed-legacy".into();
    legacy.stream_trace.as_mut().unwrap().output_span_ms = None;
    let mut cancelled = failed.clone();
    cancelled.id = "speed-cancelled".into();
    cancelled.outcome = Some(RuntimeEventOutcome::Cancelled);
    for value in [
        fast,
        slow,
        zero,
        implicit_reasoning,
        pure_implicit_reasoning,
        probe,
        upstream,
        missing_ttfb,
        failed,
        burst,
        legacy,
        cancelled,
    ] {
        store.enqueue(value, RuntimeCounters::default()).unwrap();
    }
    store.flush().unwrap();
    for _ in 0..200 {
        let connection = Connection::open(&path).unwrap();
        if meta_i64(&connection, "hourly_rollup_complete").unwrap() == Some(1) {
            break;
        }
        drop(connection);
        thread::sleep(Duration::from_millis(10));
    }

    let stored = store.event("speed-fast").unwrap().unwrap();
    let payload = serde_json::to_value(&stored.event).unwrap();
    assert!(payload.get("outputTokensPerSecond").is_none());
    let mut detail = serde_json::to_value(&stored).unwrap();
    crate::runtime_query::decorate_runtime_change_value(&mut detail);
    assert!((detail["event"]["outputTokensPerSecond"].as_f64().unwrap() - 100.0).abs() < 1e-9);

    let page = crate::runtime_query::events_page(
        &path,
        &crate::runtime_query::EventPageQuery {
            page_size: 25,
            ..crate::runtime_query::EventPageQuery::default()
        },
    )
    .unwrap();
    let listed = page
        .events
        .iter()
        .find(|event| event.id == "speed-fast")
        .unwrap();
    assert!((listed.output_tokens_per_second.unwrap() - 100.0).abs() < 1e-9);
    assert!(
        page.events
            .iter()
            .find(|event| event.id == "speed-no-ttfb")
            .unwrap()
            .output_tokens_per_second
            .is_none()
    );

    for id in [
        "speed-zero",
        "speed-pure-implicit",
        "speed-failed",
        "speed-cancelled",
        "speed-burst",
        "speed-legacy",
    ] {
        let listed = page.events.iter().find(|event| event.id == id).unwrap();
        assert!(listed.output_tokens_per_second.is_none(), "{id}");
        let mut detail = serde_json::to_value(store.event(id).unwrap().unwrap()).unwrap();
        crate::runtime_query::decorate_runtime_change_value(&mut detail);
        assert!(detail["event"]["outputTokensPerSecond"].is_null(), "{id}");
        if id == "speed-burst" {
            let trace = listed.stream_trace.as_ref().unwrap();
            assert_eq!(trace.provider_response_duration_ms, Some(9000));
            assert_eq!(
                detail["event"]["streamTrace"]["providerResponseDurationMS"],
                9000
            );
        }
    }
    let implicit_listed = page
        .events
        .iter()
        .find(|event| event.id == "speed-implicit-reasoning")
        .unwrap();
    assert!((implicit_listed.output_tokens_per_second.unwrap() - 100.0).abs() < 1e-9);

    let mut unfiltered = TrendRequest {
        from: bucket as f64,
        to: bucket as f64 + 3_600.0,
        granularity: TrendGranularity::Hour,
        snapshot_seq: None,
        snapshot_change_seq: None,
        history_generation: None,
        filter: crate::runtime_query::RuntimeFilter::default(),
    };
    let rollup = crate::runtime_query::trends(&path, &unfiltered).unwrap();
    assert!(
        rollup.rollup_used,
        "hour-aligned unfiltered trend should use rollups"
    );
    unfiltered.filter.model = Some("speed-model".into());
    let raw = crate::runtime_query::trends(&path, &unfiltered).unwrap();
    assert!(!raw.rollup_used);
    assert_eq!(rollup.totals.output_speed_requests, 3);
    assert_eq!(
        raw.totals.output_speed_requests,
        rollup.totals.output_speed_requests
    );
    let rollup_rate = rollup.totals.output_tokens_per_second.unwrap();
    let raw_rate = raw.totals.output_tokens_per_second.unwrap();
    // 100 (fast) + 100 (slow) + 100 visible (implicit_reasoning) = 300 output tokens over 1s + 9s + 1s = 11s.
    assert!((rollup_rate - (300.0 / 11.0)).abs() < 1e-9);
    assert!((raw_rate - rollup_rate).abs() < 1e-9);

    let analytics = crate::runtime_query::analytics(
        &path,
        "all",
        &crate::runtime_query::RuntimeFilter::default(),
    )
    .unwrap();
    assert_eq!(analytics.output_speed_requests, 3);
    assert!((analytics.output_tokens_per_second.unwrap() - rollup_rate).abs() < 1e-9);
    let model = analytics
        .models
        .iter()
        .find(|row| row.name == "speed-model")
        .unwrap();
    assert_eq!(model.output_speed_requests, 3);
    assert!((model.output_tokens_per_second.unwrap() - rollup_rate).abs() < 1e-9);

    let mut other = event(
        "speed-other-model",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        timestamp + 6.0,
    );
    other.duration_ms = 1_100;
    other.ttfb_ms = Some(100);
    other.upstream_duration_ms = Some(1_100);
    other.upstream_ttfb_ms = Some(100);
    other.effective_model = Some("other-model".into());
    other.stream_trace = serde_json::from_value(json!({
        "outputSpanMS": 1000,
        "usage": {"outputTokens": 10}
    }))
    .ok();
    store.enqueue(other, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();
    for _ in 0..200 {
        let connection = Connection::open(&path).unwrap();
        if meta_i64(&connection, "hourly_rollup_complete").unwrap() == Some(1) {
            break;
        }
        drop(connection);
        thread::sleep(Duration::from_millis(10));
    }
    let page = crate::runtime_query::dimension_page(
        &path,
        DimensionKind::Model,
        &DimensionPageQuery {
            page: 1,
            page_size: 10,
            sort: DimensionSort::OutputTokensPerSecond,
            order: SortOrder::Desc,
            ..DimensionPageQuery::default()
        },
    )
    .unwrap();
    assert_eq!(page.rows[0].name, "speed-model");
    assert!(
        page.rows[0].output_tokens_per_second.unwrap()
            > page.rows[1].output_tokens_per_second.unwrap()
    );
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn live_codex_write_populates_codex_requests_and_inbound_token_columns() {
    let dir = test_dir("live-codex-write-and-token-cols");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let mut value = event(
        "codex-live-1",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    value.client_kind = Some(sumpter_core::events::ClientKind::Codex);
    value.inbound_token = Some(sumpter_core::config::InboundTokenIdentity {
        id: "tok-live".into(),
        name: "Live Token".into(),
    });
    value.stream_trace = serde_json::from_value(json!({
        "websocketTrace": {
            "stage": "relay",
            "handshakeStatus": 101,
            "clientHandshakeStatus": 101,
            "firstMessageWaitMS": 50,
            "clientMessageCount": 2,
            "upstreamMessageCount": 2,
            "requests": {
                "counts": {"turn": 2, "prewarm": 1},
                "controls": {},
                "recent": [],
                "dropped": 0,
                "unobservedFrames": 0,
                "unassociatedEvents": 0
            }
        }
    }))
    .ok();
    store.enqueue(value, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();

    let connection = Connection::open(&path).unwrap();
    let (turn, prewarm): (i64, i64) = connection
        .query_row(
            "SELECT r.turn, r.prewarm FROM runtime_codex_requests r JOIN runtime_events e ON e.seq = r.event_seq WHERE e.event_id = 'codex-live-1'",
            params![],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((turn, prewarm), (2, 1));
    let (tok_id, tok_name): (Option<String>, Option<String>) = connection
        .query_row(
            "SELECT inbound_token_id, inbound_token_name FROM runtime_events WHERE event_id = 'codex-live-1'",
            params![],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(tok_id.as_deref(), Some("tok-live"));
    assert_eq!(tok_name.as_deref(), Some("Live Token"));
    drop(connection);

    let facets =
        crate::runtime_query::facets(&path, &crate::runtime_query::RuntimeFilter::default())
            .unwrap();
    assert!(
        facets
            .facets
            .inbound_tokens
            .iter()
            .any(|t| t.value == "tok-live" && t.name == "Live Token")
    );

    store.shutdown();
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn runtime_store_shutdown_commits_pending_and_is_idempotent() {
    let dir = test_dir("runtime-store-shutdown-idempotent");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    let value = event(
        "shutdown-evt-1",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    store.enqueue(value, RuntimeCounters::default()).unwrap();

    store.shutdown();
    store.shutdown();

    let connection = Connection::open(&path).unwrap();
    let count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM runtime_events WHERE event_id = 'shutdown-evt-1'",
            params![],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    drop(connection);
    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn closing_one_store_never_unlinks_wal_or_shm_while_another_connection_is_open() {
    let dir = test_dir("no-manual-unlink-sidecars");
    let path = dir.join("runtime.sqlite3");
    let shm_path = PathBuf::from(format!("{}-shm", path.display()));
    let wal_path = PathBuf::from(format!("{}-wal", path.display()));

    let (store, _) = RuntimeStore::new(&path).unwrap();
    let initial = event(
        "sidecar-initial-1",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    store.enqueue(initial, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();

    // 模拟重开过渡窗口内的另一个并发进程连接（空闲状态会让 wal_checkpoint 返回 busy=0）。
    let other = Connection::open(&path).unwrap();
    let count: i64 = other
        .query_row("SELECT COUNT(*) FROM runtime_events", params![], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 1);
    assert!(shm_path.exists());

    drop(store);

    assert!(
        shm_path.exists(),
        "closing one store must not unlink -shm while another connection is open"
    );
    other
        .execute(
            "INSERT OR REPLACE INTO runtime_meta (key, value) VALUES (?1, ?2)",
            params!["sidecar_guard_check", "ok"],
        )
        .unwrap();

    let (store2, _) = RuntimeStore::new(&path).unwrap();
    let followup = event(
        "sidecar-followup-2",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    store2
        .enqueue(followup, RuntimeCounters::default())
        .unwrap();
    store2.flush().unwrap();
    assert!(store2.event("sidecar-followup-2").unwrap().is_some());

    drop(other);
    drop(store2);

    assert!(
        !wal_path.exists(),
        "SQLite should remove -wal when the last connection closes"
    );
    assert!(
        !shm_path.exists(),
        "SQLite should remove -shm when the last connection closes"
    );
    remove_test_dir(&dir);
}

#[test]
fn hard_backpressure_preserves_underlying_write_error_and_clears_on_recovery() {
    let dir = test_dir("backpressure-preserves-error");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();
    store.set_test_write_failure(true);

    store
        .enqueue(
            event(
                "seed-write-failure",
                KIND_CLIENT,
                200,
                RuntimeEventPhase::Completed,
                Some(RuntimeEventOutcome::Succeeded),
                event_now(),
            ),
            RuntimeCounters::default(),
        )
        .unwrap();
    assert!(store.flush().is_err());

    let mut rejected_error = None;
    for index in 0..(PENDING_EVENTS_LIMIT + 128) {
        let result = store.enqueue(
            event(
                &format!("backpressure-cause-{index}"),
                KIND_CLIENT,
                200,
                RuntimeEventPhase::Completed,
                Some(RuntimeEventOutcome::Succeeded),
                event_now(),
            ),
            RuntimeCounters::default(),
        );
        if let Err(error) = result {
            rejected_error = Some(error);
            break;
        }
    }
    let error = rejected_error.expect("pending hard limit must reject new events");
    assert!(error.contains("runtime_storage_backpressure"));
    assert!(
        error.contains("invalid query"),
        "backpressure error must preserve underlying write failure, got: {error}"
    );
    let summary = store.summary();
    assert_eq!(summary.storage.state, "backpressure");
    let stored_error = summary.storage.last_error.as_deref().unwrap_or("");
    assert!(stored_error.contains("runtime_storage_backpressure"));
    assert!(stored_error.contains("invalid query"));

    store.set_test_write_failure(false);
    store.flush().unwrap();
    let recovered = store.summary();
    assert_eq!(recovered.storage.state, "ready");
    assert!(recovered.storage.last_error.is_none());
    assert!(!store.is_backpressured());

    drop(store);
    remove_test_dir(&dir);
}

#[test]
fn full_channel_shutdown_drains_queued_and_overflow_completion_without_deadlock() {
    let dir = test_dir("full-channel-shutdown");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();

    // Persist an initial in-flight event on disk.
    let mut inflight = event(
        "active-req-1",
        KIND_CLIENT,
        0,
        RuntimeEventPhase::InFlight,
        None,
        event_now(),
    );
    inflight.request_id = Some("req-active-1".into());
    store.enqueue(inflight, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();

    // Pause commits so the 4096-slot sync_channel fills completely.
    store.set_test_write_failure(true);
    for index in 0..(PENDING_EVENTS_LIMIT + 32) {
        let _ = store.enqueue(
            event(
                &format!("queued-fill-{index}"),
                KIND_CLIENT,
                200,
                RuntimeEventPhase::Completed,
                Some(RuntimeEventOutcome::Succeeded),
                event_now(),
            ),
            RuntimeCounters::default(),
        );
    }

    // Completing the active in-flight event while channel is full must succeed via overflow_completions.
    let mut completed = event(
        "active-req-1",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        event_now(),
    );
    completed.request_id = Some("req-active-1".into());
    store
        .enqueue(completed, RuntimeCounters::default())
        .expect("completion of active in-flight row must not fail on full channel");

    // Re-enable writes and drop store immediately while channel is still full:
    // shutdown must not deadlock and must drain both channel and overflow completion.
    store.set_test_write_failure(false);
    let started = std::time::Instant::now();
    drop(store);
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "shutdown took too long: {:?}",
        started.elapsed()
    );

    let conn = Connection::open(&path).unwrap();
    let stuck_inflight: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM runtime_events WHERE is_in_flight=1",
            params![],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stuck_inflight, 0, "no orphaned in-flight row may remain");
    let total_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM runtime_events", params![], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(
        total_rows >= PENDING_EVENTS_LIMIT as i64,
        "queued writes must be drained before worker exit, got {total_rows}"
    );
    drop(conn);
    remove_test_dir(&dir);
}

#[test]
fn hourly_rollup_preserves_accounting_semantics_and_recovers_failed_flag() {
    let dir = test_dir("rollup-semantics-recovery");
    let path = dir.join("runtime.sqlite3");
    let (store, _) = RuntimeStore::new(&path).unwrap();

    let base_hour = ((event_now() as i64) / 3_600) * 3_600;
    let mut ev = event(
        "rollup-ev-1",
        KIND_CLIENT,
        200,
        RuntimeEventPhase::Completed,
        Some(RuntimeEventOutcome::Succeeded),
        (base_hour + 120) as f64,
    );
    ev.source_format = Some(sumpter_core::config::ProviderProtocol::Anthropic);
    ev.target_format = Some(sumpter_core::config::ProviderProtocol::Anthropic);
    ev.stream_trace = Some(
        serde_json::from_value(json!({
            "usage": {"inputTokens": 500, "outputTokens": 100, "cacheReadInputTokens": 200},
            "responseComplete": true,
            "streamTruncated": false,
        }))
        .unwrap(),
    );
    store.enqueue(ev, RuntimeCounters::default()).unwrap();
    store.flush().unwrap();

    // Simulate a previous transient maintenance failure counter >= 2.
    {
        let conn = Connection::open(&path).unwrap();
        set_meta(&conn, "hourly_rollup_failed", 2).unwrap();
        mark_hourly_rollup_bucket(&conn, base_hour).unwrap();
    }
    let broken_status = crate::runtime_query::storage_details(&path).unwrap();
    assert!(
        broken_status.hourly_rollup_failed,
        "failed count >= 2 must still report hourlyRollupFailed=true"
    );

    // Wait briefly for worker projection maintenance to rebuild dirty bucket and reset failed flag.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let st = crate::runtime_query::storage_details(&path).unwrap();
        if st.hourly_rollup_complete && !st.hourly_rollup_failed {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "rollup did not recover: {st:?}"
        );
        thread::sleep(Duration::from_millis(25));
    }

    let query = crate::runtime_query::TrendQuery {
        from: base_hour as f64,
        to: (base_hour + 7_200) as f64,
        granularity: crate::runtime_query::TrendGranularity::Hour,
        filter: crate::runtime_query::RuntimeFilter::default(),
        snapshot_seq: None,
        snapshot_change_seq: None,
        history_generation: None,
    };
    let series = crate::runtime_query::trends(&path, &query).unwrap();
    assert!(series.rollup_used, "hour-aligned query should use rollup");
    assert_eq!(
        series.points[0].tokens.token_accounting_semantics,
        "independent"
    );
    assert_eq!(series.points[0].tokens.token_accounting_quality, "complete");
    assert_eq!(
        series.points[1].tokens.token_accounting_semantics,
        "unknown"
    );
    assert_eq!(
        series.totals.tokens.token_accounting_semantics,
        "independent"
    );
    assert_eq!(series.totals.tokens.token_accounting_quality, "complete");

    drop(store);
    remove_test_dir(&dir);
}
