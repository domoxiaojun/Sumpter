use super::{
    AnalyticsFilter, Arc, AtomicBool, AtomicUsize, BACKPRESSURE_BYTES, BACKPRESSURE_EVENTS,
    BATCH_BYTES, BATCH_EVENTS, Command, Connection, Duration, HashMap, HashSet, Inner, Mutex,
    Ordering, PENDING_BYTES_LIMIT, PENDING_EVENTS_LIMIT, Path, PathBuf, PendingBatch,
    RETENTION_IDLE_CHECK_INTERVAL, RETRY_INITIAL, RETRY_MAX, RuntimeChange, RuntimeCleanupMutation,
    RuntimeCleanupPreview, RuntimeCounters, RuntimeEvent, RuntimeEventListItem,
    RuntimePricingMutation, RuntimePricingUpdate, RuntimeRetentionMutation, RuntimeRetentionUpdate,
    RuntimeSnapshot, RuntimeStorageStatus, RuntimeStore, RuntimeSummary, SessionMutation,
    StickyKeysQueryTiming, Value, WriteMessage, check_existing_schema, cleanup_before_database,
    cleanup_before_preview_database, commit_pending, database_file_sizes, delete_session_database,
    export_session_json, harden_database_file, load_snapshot, load_state, meta_i64, mpsc,
    normalize_startup, now, option_token, params, projection_maintenance_needed, read_connection,
    recreate_database, refresh_cached_storage, replace_pricing_database, reset_database,
    rotate_retention_now, run_projection_maintenance_with_prices, run_retention_maintenance,
    set_meta, set_retention_database, setup_connection_with_preflight, thread,
    validate_cleanup_cutoff, validate_pricing_update, validate_retention_update,
};

/// Interruptible backoff sleep so `RuntimeStore::shutdown()` wakes the SQLite
/// writer promptly without touching or reordering queued channel commands.
fn sleep_or_shutdown(worker_inner: &Arc<Inner>, delay: Duration) -> bool {
    let (lock, cvar) = &worker_inner.shutdown_signal;
    let guard = lock.lock().unwrap();
    let (guard, _) = cvar
        .wait_timeout_while(guard, delay, |stopping| !*stopping)
        .unwrap();
    *guard
}

/// Checkpoint WAL and close the writer without manually unlinking `-wal` or
/// `-shm` sidecar files; SQLite removes them once the last connection closes.
fn release_sqlite_sidecars(connection: Connection, path: &Path) {
    crate::database::invalidate_read_pool(path);
    for _ in 0..8 {
        match connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", params![], |row| {
            row.get::<_, i64>(0)
        }) {
            Ok(0) => break,
            _ => thread::sleep(Duration::from_millis(50)),
        }
    }
    drop(connection);
}

fn log_throttled_worker_error(
    worker_inner: &Arc<Inner>,
    last_logged: &mut Option<(String, std::time::Instant)>,
    context: &str,
    error_text: &str,
) {
    let now = std::time::Instant::now();
    let should_log = match last_logged {
        None => true,
        Some((previous_error, logged_at)) => {
            previous_error != error_text
                || now.duration_since(*logged_at) >= Duration::from_secs(30)
        }
    };
    if should_log {
        *last_logged = Some((error_text.to_owned(), now));
        eprintln!(
            "sumpter-runtime {context}: {error_text} (pending_events={}, pending_bytes={})",
            worker_inner.pending_events.load(Ordering::Acquire),
            worker_inner.pending_bytes.load(Ordering::Acquire),
        );
    }
}

fn record_write_error(
    worker_inner: &Arc<Inner>,
    last_logged: &mut Option<(String, std::time::Instant)>,
    context: &str,
    error_text: String,
) {
    log_throttled_worker_error(worker_inner, last_logged, context, &error_text);
    let mut state = worker_inner.state.lock().unwrap();
    state.last_write_error = Some(error_text.clone());
    state.last_error = Some(error_text);
}

fn drain_overflow_completions(worker_inner: &Arc<Inner>, pending: &mut PendingBatch) {
    let mut overflow = worker_inner.overflow_completions.lock().unwrap();
    while let Some(msg) = overflow.pop_front() {
        pending.upsert(msg, worker_inner);
    }
}

fn drain_shutdown_writes(
    receiver: &mpsc::Receiver<Command>,
    worker_inner: &Arc<Inner>,
    connection: &mut Connection,
    pending: &mut PendingBatch,
) {
    drain_overflow_completions(worker_inner, pending);
    while let Ok(command) = receiver.try_recv() {
        match command {
            Command::Write(message) => {
                pending.upsert(message, worker_inner);
                if pending.len() >= BATCH_EVENTS || pending.bytes >= BATCH_BYTES {
                    let _ = commit_pending(worker_inner, connection, pending);
                }
            }
            Command::Flush(reply) => {
                let res = commit_pending(worker_inner, connection, pending)
                    .map_err(|error| error.to_string());
                let _ = reply.send(res);
            }
            Command::Reset(reply) | Command::Recreate(reply) => {
                let _ = reply.send(Err("runtime store shutting down".into()));
            }
            Command::CleanupBefore { reply, .. } => {
                let _ = reply.send(Err("runtime store shutting down".into()));
            }
            Command::DeleteSession { reply, .. } => {
                let _ = reply.send(Err("runtime store shutting down".into()));
            }
            Command::SetRetention { reply, .. } => {
                let _ = reply.send(Err("runtime store shutting down".into()));
            }
            Command::ReplacePricing { reply, .. } => {
                let _ = reply.send(Err("runtime store shutting down".into()));
            }
            Command::SyncOfficialPricing { reply, .. } => {
                let _ = reply.send(Err("runtime store shutting down".into()));
            }
            Command::Shutdown => {}
        }
    }
    drain_overflow_completions(worker_inner, pending);
    let _ = commit_pending(worker_inner, connection, pending);
}

fn clear_logged_write_recovery(last_logged: &mut Option<(String, std::time::Instant)>) {
    if last_logged.take().is_some() {
        eprintln!("sumpter-runtime sqlite commit recovered");
    }
}

impl RuntimeStore {
    pub fn new(path: impl Into<PathBuf>) -> Result<(Self, RuntimeSnapshot), String> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let existed = path.exists();
        if existed {
            check_existing_schema(&path)?;
        }
        let mut connection = Connection::open(&path).map_err(|error| error.to_string())?;
        setup_connection_with_preflight(&mut connection, true)
            .map_err(|error| error.to_string())?;
        harden_database_file(&path);
        let normalized_changes =
            normalize_startup(&mut connection).map_err(|error| error.to_string())?;
        let startup_rotation =
            rotate_retention_now(&mut connection).map_err(|error| error.to_string())?;
        let rotated_ids = startup_rotation
            .deleted_event_ids
            .into_iter()
            .collect::<HashSet<_>>();
        let mut state = load_state(&connection).map_err(|error| error.to_string())?;
        for change in normalized_changes
            .into_iter()
            .filter(|change| !rotated_ids.contains(&change.event.id))
        {
            state.remember_change(change);
        }
        let snapshot = load_snapshot(&connection)?;
        let initial_projection_maintenance =
            projection_maintenance_needed(&connection).unwrap_or(true);
        let (sender, receiver) = mpsc::sync_channel::<Command>(PENDING_EVENTS_LIMIT);
        let worker_path = path.clone();
        let inner = Arc::new(Inner {
            path,
            sender,
            overflow_completions: Mutex::new(std::collections::VecDeque::new()),
            state: Mutex::new(state),
            pending_events: AtomicUsize::new(0),
            pending_bytes: AtomicUsize::new(0),
            backpressure: AtomicBool::new(false),
            hard_backpressure: AtomicBool::new(false),
            shutdown_signal: (Mutex::new(false), std::sync::Condvar::new()),
            #[cfg(test)]
            fail_writes: AtomicBool::new(false),
        });
        // The worker must not keep an `Arc<Inner>` alive: `Inner` owns the
        // channel sender, so holding a strong reference here would create a
        // self-retaining cycle and leave one blocked thread per store.
        let worker_ref = Arc::downgrade(&inner);
        let worker_thread = thread::Builder::new()
            .name("runtime-sqlite".into())
            .spawn(move || {
                let mut connection = connection;
                let mut projection_maintenance = initial_projection_maintenance;
                let mut rollup_prices_cache: Option<(
                    Option<i64>,
                    Arc<crate::pricing_matcher::PriceBook>,
                )> = None;
                let mut rollup_debounce_until: Option<std::time::Instant> = None;
                let mut pending = PendingBatch::default();
                let mut retry_delay = RETRY_INITIAL;
                let mut last_logged_write_error: Option<(String, std::time::Instant)> = None;
                let mut last_logged_maintenance_error: Option<(String, std::time::Instant)> = None;
                loop {
                    if let Some(worker_inner) = worker_ref.upgrade() {
                        drain_overflow_completions(&worker_inner, &mut pending);
                        if *worker_inner.shutdown_signal.0.lock().unwrap() {
                            drain_shutdown_writes(
                                &receiver,
                                &worker_inner,
                                &mut connection,
                                &mut pending,
                            );
                            break;
                        }
                    } else {
                        break;
                    }
                    let command = if pending.is_empty() {
                        if projection_maintenance {
                            let wait = rollup_debounce_until
                                .map(|until| {
                                    until.saturating_duration_since(std::time::Instant::now())
                                })
                                .unwrap_or_else(|| Duration::from_millis(25));
                            match receiver.recv_timeout(wait) {
                                Ok(command) => command,
                                Err(mpsc::RecvTimeoutError::Timeout) => {
                                    let Some(worker_inner) = worker_ref.upgrade() else {
                                        break;
                                    };
                                    rollup_debounce_until = None;
                                    match run_projection_maintenance_with_prices(
                                        &mut connection,
                                        &mut rollup_prices_cache,
                                    ) {
                                        Ok(more) => {
                                            projection_maintenance = more;
                                            if !more {
                                                let _ = set_meta(
                                                    &connection,
                                                    "hourly_rollup_failed",
                                                    0,
                                                );
                                            }
                                            let _ = refresh_cached_storage(
                                                &worker_inner,
                                                &connection,
                                                !more,
                                            );
                                        }
                                        Err(error) => {
                                            let failed =
                                                meta_i64(&connection, "hourly_rollup_failed")
                                                    .ok()
                                                    .flatten()
                                                    .unwrap_or(0)
                                                    .saturating_add(1);
                                            let _ = set_meta(
                                                &connection,
                                                "hourly_rollup_failed",
                                                failed,
                                            );
                                            let error_text = format!(
                                                "runtime projection maintenance failed: {error}"
                                            );
                                            log_throttled_worker_error(
                                                &worker_inner,
                                                &mut last_logged_maintenance_error,
                                                "projection maintenance",
                                                &error_text,
                                            );
                                            worker_inner.state.lock().unwrap().last_error =
                                                Some(error_text);
                                        }
                                    }
                                    continue;
                                }
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            }
                        } else {
                            match receiver.recv_timeout(RETENTION_IDLE_CHECK_INTERVAL) {
                                Ok(command) => command,
                                Err(mpsc::RecvTimeoutError::Timeout) => {
                                    let Some(worker_inner) = worker_ref.upgrade() else {
                                        break;
                                    };
                                    match run_retention_maintenance(&worker_inner, &mut connection)
                                    {
                                        Ok(true) => projection_maintenance = true,
                                        Ok(false) => {}
                                        Err(error) => {
                                            let error_text = format!(
                                                "runtime retention maintenance failed: {error}"
                                            );
                                            log_throttled_worker_error(
                                                &worker_inner,
                                                &mut last_logged_maintenance_error,
                                                "retention maintenance",
                                                &error_text,
                                            );
                                            worker_inner.state.lock().unwrap().last_error =
                                                Some(error_text);
                                        }
                                    }
                                    continue;
                                }
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            }
                        }
                    } else {
                        match receiver.recv_timeout(pending.flush_wait()) {
                            Ok(command) => command,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                let Some(worker_inner) = worker_ref.upgrade() else {
                                    break;
                                };
                                match commit_pending(&worker_inner, &mut connection, &mut pending) {
                                    Ok(()) => {
                                        clear_logged_write_recovery(&mut last_logged_write_error);
                                        retry_delay = RETRY_INITIAL;
                                        projection_maintenance = true;
                                        rollup_debounce_until = Some(
                                            std::time::Instant::now() + Duration::from_millis(250),
                                        );
                                    }
                                    Err(error) => {
                                        record_write_error(
                                            &worker_inner,
                                            &mut last_logged_write_error,
                                            "commit pending (timeout)",
                                            error.to_string(),
                                        );
                                        if sleep_or_shutdown(&worker_inner, retry_delay) {
                                            drain_shutdown_writes(
                                                &receiver,
                                                &worker_inner,
                                                &mut connection,
                                                &mut pending,
                                            );
                                            break;
                                        }
                                        retry_delay = retry_delay.saturating_mul(2).min(RETRY_MAX);
                                    }
                                }
                                continue;
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    };
                    match command {
                        Command::Shutdown => {
                            if let Some(worker_inner) = worker_ref.upgrade() {
                                drain_shutdown_writes(
                                    &receiver,
                                    &worker_inner,
                                    &mut connection,
                                    &mut pending,
                                );
                            }
                            break;
                        }
                        Command::Write(message) => {
                            let Some(worker_inner) = worker_ref.upgrade() else {
                                break;
                            };
                            pending.upsert(message, &worker_inner);
                            if pending.len() >= BATCH_EVENTS || pending.bytes >= BATCH_BYTES {
                                match commit_pending(&worker_inner, &mut connection, &mut pending) {
                                    Ok(()) => {
                                        clear_logged_write_recovery(&mut last_logged_write_error);
                                        retry_delay = RETRY_INITIAL;
                                        projection_maintenance = true;
                                        rollup_debounce_until = Some(
                                            std::time::Instant::now() + Duration::from_millis(250),
                                        );
                                    }
                                    Err(error) => {
                                        record_write_error(
                                            &worker_inner,
                                            &mut last_logged_write_error,
                                            "commit pending (batch)",
                                            error.to_string(),
                                        );
                                        if sleep_or_shutdown(&worker_inner, retry_delay) {
                                            drain_shutdown_writes(
                                                &receiver,
                                                &worker_inner,
                                                &mut connection,
                                                &mut pending,
                                            );
                                            break;
                                        }
                                        retry_delay = retry_delay.saturating_mul(2).min(RETRY_MAX);
                                    }
                                }
                            }
                        }
                        Command::Flush(reply) => {
                            let Some(worker_inner) = worker_ref.upgrade() else {
                                let _ = reply.send(Err("runtime store closed".into()));
                                break;
                            };
                            let result =
                                commit_pending(&worker_inner, &mut connection, &mut pending)
                                    .map_err(|error| error.to_string());
                            if result.is_ok() {
                                clear_logged_write_recovery(&mut last_logged_write_error);
                                retry_delay = RETRY_INITIAL;
                                projection_maintenance = true;
                                rollup_debounce_until = None;
                            } else if let Err(error) = &result {
                                record_write_error(
                                    &worker_inner,
                                    &mut last_logged_write_error,
                                    "flush",
                                    error.clone(),
                                );
                            }
                            let _ = reply.send(result);
                        }
                        Command::Reset(reply) => {
                            let Some(worker_inner) = worker_ref.upgrade() else {
                                let _ = reply.send(Err("runtime store closed".into()));
                                break;
                            };
                            let result =
                                commit_pending(&worker_inner, &mut connection, &mut pending)
                                    .and_then(|_| reset_database(&worker_inner, &mut connection))
                                    .map_err(|error| error.to_string());
                            let succeeded = result.is_ok();
                            if let Err(error) = &result {
                                worker_inner.state.lock().unwrap().last_error = Some(error.clone());
                            }
                            let _ = reply.send(result);
                            if succeeded {
                                projection_maintenance = true;
                                let _ = connection.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                                if std::fs::metadata(&worker_inner.path)
                                    .map(|metadata| metadata.len() >= 64 * 1024 * 1024)
                                    .unwrap_or(false)
                                {
                                    let _ = connection.execute_batch("VACUUM;");
                                }
                            }
                        }
                        Command::Recreate(reply) => {
                            let Some(worker_inner) = worker_ref.upgrade() else {
                                let _ = reply.send(Err("runtime store closed".into()));
                                break;
                            };
                            let result =
                                commit_pending(&worker_inner, &mut connection, &mut pending)
                                    .and_then(|_| recreate_database(&worker_inner, &mut connection))
                                    .map_err(|error| error.to_string());
                            let succeeded = result.is_ok();
                            if let Err(error) = &result {
                                worker_inner.state.lock().unwrap().last_error = Some(error.clone());
                            }
                            let _ = reply.send(result);
                            if succeeded {
                                projection_maintenance = false;
                                let _ =
                                    connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                            }
                        }
                        Command::CleanupBefore { older_than, reply } => {
                            let Some(worker_inner) = worker_ref.upgrade() else {
                                let _ = reply.send(Err("runtime store closed".into()));
                                break;
                            };
                            let result =
                                commit_pending(&worker_inner, &mut connection, &mut pending)
                                    .and_then(|_| {
                                        cleanup_before_database(
                                            &worker_inner,
                                            &mut connection,
                                            older_than,
                                        )
                                    })
                                    .map_err(|error| error.to_string());
                            if let Err(error) = &result {
                                worker_inner.state.lock().unwrap().last_error = Some(error.clone());
                            } else {
                                projection_maintenance = true;
                            }
                            let _ = reply.send(result);
                        }
                        Command::DeleteSession { session_id, reply } => {
                            let Some(worker_inner) = worker_ref.upgrade() else {
                                let _ = reply.send(Err("runtime store closed".into()));
                                break;
                            };
                            let result =
                                commit_pending(&worker_inner, &mut connection, &mut pending)
                                    .and_then(|_| {
                                        delete_session_database(
                                            &worker_inner,
                                            &mut connection,
                                            &session_id,
                                        )
                                    })
                                    .map_err(|error| error.to_string());
                            if let Err(error) = &result {
                                worker_inner.state.lock().unwrap().last_error = Some(error.clone());
                            } else {
                                projection_maintenance = true;
                            }
                            let _ = reply.send(result);
                        }
                        Command::SetRetention { update, reply } => {
                            let Some(worker_inner) = worker_ref.upgrade() else {
                                let _ = reply.send(Err("runtime store closed".into()));
                                break;
                            };
                            let result =
                                commit_pending(&worker_inner, &mut connection, &mut pending)
                                    .map_err(|error| error.to_string())
                                    .and_then(|_| {
                                        set_retention_database(
                                            &worker_inner,
                                            &mut connection,
                                            update,
                                        )
                                    });
                            if let Err(error) = &result {
                                worker_inner.state.lock().unwrap().last_error = Some(error.clone());
                            } else {
                                projection_maintenance = true;
                            }
                            let _ = reply.send(result);
                        }
                        Command::ReplacePricing { update, reply } => {
                            let Some(worker_inner) = worker_ref.upgrade() else {
                                let _ = reply.send(Err("runtime store closed".into()));
                                break;
                            };
                            let result =
                                commit_pending(&worker_inner, &mut connection, &mut pending)
                                    .map_err(|error| error.to_string())
                                    .and_then(|_| {
                                        replace_pricing_database(&mut connection, update)
                                    });
                            if let Err(error) = &result {
                                worker_inner.state.lock().unwrap().last_error = Some(error.clone());
                            } else {
                                projection_maintenance = true;
                            }
                            let _ = reply.send(result);
                        }
                        Command::SyncOfficialPricing { update, reply } => {
                            let Some(worker_inner) = worker_ref.upgrade() else {
                                let _ = reply.send(Err("runtime store closed".into()));
                                break;
                            };
                            let result =
                                commit_pending(&worker_inner, &mut connection, &mut pending)
                                    .map_err(|error| error.to_string())
                                    .and_then(|_| {
                                        super::maintenance::sync_official_pricing_database(
                                            &mut connection,
                                            update,
                                        )
                                    });
                            match &result {
                                Err(error) => {
                                    worker_inner.state.lock().unwrap().last_error =
                                        Some(error.clone());
                                }
                                Ok(mutation) if mutation.changed => {
                                    projection_maintenance = true;
                                }
                                Ok(_) => {}
                            }
                            let _ = reply.send(result);
                        }
                    }
                }
                if let Some(worker_inner) = worker_ref.upgrade() {
                    let _ = commit_pending(&worker_inner, &mut connection, &mut pending);
                }
                // 线程退出前尽力把 WAL 折进主库并关掉连接；绝不可手工删除 `-wal`/`-shm`，
                // SQLite 会在全系统最后一个连接关闭时自动清理它们，避免破坏并发连接。
                release_sqlite_sidecars(connection, &worker_path);
            })
            .map_err(|error| error.to_string())?;
        let worker = Arc::new(super::WorkerLifecycle {
            inner: inner.clone(),
            thread: Mutex::new(Some(worker_thread)),
        });
        Ok((
            Self {
                inner,
                _worker: worker,
            },
            snapshot,
        ))
    }

    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    pub fn database_path(&self) -> &Path {
        &self.inner.path
    }

    pub fn shutdown(&self) {
        self._worker.shutdown();
    }

    pub fn recent_changes_for_request(&self, request_id: &str) -> Vec<RuntimeChange> {
        let request_id = request_id.trim();
        if request_id.is_empty() {
            return Vec::new();
        }
        self.inner
            .state
            .lock()
            .unwrap()
            .recent_changes
            .iter()
            .filter(|change| change.event.request_id.as_deref() == Some(request_id))
            .cloned()
            .collect()
    }

    #[cfg(test)]
    pub(super) fn set_test_write_failure(&self, enabled: bool) {
        self.inner.fail_writes.store(enabled, Ordering::Release);
    }

    pub fn enqueue(
        &self,
        mut event: RuntimeEvent,
        counters: RuntimeCounters,
    ) -> Result<RuntimeChange, String> {
        event.refresh_cache_read();
        let payload_json = serde_json::to_string(&event).map_err(|error| error.to_string())?;
        let payload_size = payload_json.len();
        let mut state = self.inner.state.lock().unwrap();
        let previous_counters = state.counters;
        let previous_source_counters = state.source_counters;
        let previous_next_seq = state.next_seq;
        let previous_next_change_seq = state.next_change_seq;
        let mut counter_delta = RuntimeCounters::default();
        counter_delta.adjust(state.source_counters, counters);
        state.source_counters = counters;
        let previous_latest_event = state.latest_event.clone();
        let previous_active_sequence = state.active_sequences.get(&event.id).copied();
        let replacing_active = state.active_sequences.contains_key(&event.id);
        let bytes_cap = if replacing_active {
            PENDING_BYTES_LIMIT.saturating_mul(2)
        } else {
            PENDING_BYTES_LIMIT
        };
        if self.inner.pending_bytes.load(Ordering::Acquire) + payload_size > bytes_cap
            || (!replacing_active
                && self.inner.pending_events.load(Ordering::Acquire) >= PENDING_EVENTS_LIMIT)
        {
            state.source_counters = previous_source_counters;
            self.inner.backpressure.store(true, Ordering::Release);
            self.inner.hard_backpressure.store(true, Ordering::Release);
            let message = match state.last_write_error.as_deref() {
                Some(cause) if !cause.is_empty() => {
                    format!("runtime_storage_backpressure ({cause})")
                }
                _ => "runtime_storage_backpressure".into(),
            };
            state.last_error = Some(message.clone());
            return Err(message);
        }
        let seq = if let Some(seq) = state.active_sequences.get(&event.id).copied().or_else(|| {
            state
                .recent_changes
                .iter()
                .rev()
                .find(|change| change.event.id == event.id)
                .map(|change| change.seq)
        }) {
            if !event.is_in_flight() {
                state.active_sequences.remove(&event.id);
            }
            seq
        } else {
            let seq = state.next_seq;
            state.next_seq += 1;
            if event.is_in_flight() {
                state.active_sequences.insert(event.id.clone(), seq);
            }
            seq
        };
        let change_seq = state.next_change_seq;
        state.next_change_seq += 1;
        state
            .counters
            .adjust(RuntimeCounters::default(), counter_delta);
        state
            .pending_counter_deltas
            .insert(change_seq, counter_delta);
        state.latest_event = Some(event.clone());
        // Admission and reservation share the state lock. Without reserving
        // before releasing it, concurrent request threads could all pass the
        // hard-limit check and temporarily exceed the memory budget.
        self.inner.pending_events.fetch_add(1, Ordering::AcqRel);
        self.inner
            .pending_bytes
            .fetch_add(payload_size, Ordering::AcqRel);
        let message = WriteMessage {
            seq,
            change_seq,
            event: event.clone(),
            payload_json,
            bytes: payload_size,
        };
        match self.inner.sender.try_send(Command::Write(message)) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(Command::Write(msg))) if replacing_active => {
                // 完成已持久化的 in-flight 事件不可因通道满而遗留孤儿 is_in_flight=1 行；
                // 暂存到旁路队列由 worker 下一轮优先合并提交，并唤醒可能在退避睡眠中的写线程。
                self.inner
                    .overflow_completions
                    .lock()
                    .unwrap()
                    .push_back(msg);
                self.inner.shutdown_signal.1.notify_all();
            }
            Err(error) => {
                self.inner.pending_events.fetch_sub(1, Ordering::AcqRel);
                self.inner
                    .pending_bytes
                    .fetch_sub(payload_size, Ordering::AcqRel);
                state.next_seq = previous_next_seq;
                state.next_change_seq = previous_next_change_seq;
                state.source_counters = previous_source_counters;
                state.counters = previous_counters;
                state.pending_counter_deltas.remove(&change_seq);
                state.latest_event = previous_latest_event;
                match previous_active_sequence {
                    Some(previous) => {
                        state.active_sequences.insert(event.id.clone(), previous);
                    }
                    None => {
                        state.active_sequences.remove(&event.id);
                    }
                }
                self.inner.backpressure.store(true, Ordering::Release);
                self.inner.hard_backpressure.store(true, Ordering::Release);
                state.last_error = Some(error.to_string());
                return Err(error.to_string());
            }
        }
        drop(state);
        let change = RuntimeChange {
            seq,
            change_seq,
            event,
        };
        {
            let mut state = self.inner.state.lock().unwrap();
            state.remember_change(change.clone());
        }
        if self.inner.pending_bytes.load(Ordering::Acquire) >= BACKPRESSURE_BYTES
            || self.inner.pending_events.load(Ordering::Acquire) >= BACKPRESSURE_EVENTS
        {
            self.inner.backpressure.store(true, Ordering::Release);
        }
        Ok(change)
    }

    pub fn flush(&self) -> Result<(), String> {
        let (sender, receiver) = mpsc::channel();
        self.inner
            .sender
            .send(Command::Flush(sender))
            .map_err(|e| e.to_string())?;
        receiver.recv().map_err(|e| e.to_string())??;
        Ok(())
    }

    pub fn set_retention(
        &self,
        update: RuntimeRetentionUpdate,
    ) -> Result<RuntimeRetentionMutation, String> {
        validate_retention_update(&update)?;
        let (sender, receiver) = mpsc::channel();
        self.inner
            .sender
            .send(Command::SetRetention {
                update,
                reply: sender,
            })
            .map_err(|error| error.to_string())?;
        receiver.recv().map_err(|error| error.to_string())?
    }

    pub fn replace_pricing(
        &self,
        update: RuntimePricingUpdate,
    ) -> Result<RuntimePricingMutation, String> {
        validate_pricing_update(&update)?;
        let (sender, receiver) = mpsc::channel();
        self.inner
            .sender
            .send(Command::ReplacePricing {
                update,
                reply: sender,
            })
            .map_err(|error| error.to_string())?;
        receiver.recv().map_err(|error| error.to_string())?
    }

    pub fn sync_official_pricing(
        &self,
        update: crate::pricing_matcher::OfficialPricingSyncUpdate,
    ) -> Result<crate::pricing_matcher::OfficialPricingSyncMutation, String> {
        let (sender, receiver) = mpsc::channel();
        self.inner
            .sender
            .send(Command::SyncOfficialPricing {
                update,
                reply: sender,
            })
            .map_err(|error| error.to_string())?;
        receiver.recv().map_err(|error| error.to_string())?
    }

    pub fn reset(&self) -> Result<i64, String> {
        let (sender, receiver) = mpsc::channel();
        self.inner
            .sender
            .send(Command::Reset(sender))
            .map_err(|e| e.to_string())?;
        let generation = receiver.recv().map_err(|e| e.to_string())??;
        let mut state = self.inner.state.lock().unwrap();
        state.counters = RuntimeCounters::default();
        state.source_counters = RuntimeCounters::default();
        state.pending_counter_deltas.clear();
        state.latest_event = None;
        state.reset_generation = generation;
        state.active_sequences.clear();
        state.recent_changes.clear();
        state.last_error = None;
        self.inner.backpressure.store(false, Ordering::Release);
        self.inner.hard_backpressure.store(false, Ordering::Release);
        Ok(generation)
    }

    /// Replace the runtime statistics schema with a fresh current-version
    /// database. Unlike `reset`, this removes legacy table columns as well as
    /// all retained rows, while leaving diagnostic capture outside the scope
    /// of the operation.
    pub fn recreate(&self) -> Result<i64, String> {
        let (sender, receiver) = mpsc::channel();
        self.inner
            .sender
            .send(Command::Recreate(sender))
            .map_err(|e| e.to_string())?;
        let generation = receiver.recv().map_err(|e| e.to_string())??;
        let mut state = self.inner.state.lock().unwrap();
        state.counters = RuntimeCounters::default();
        state.source_counters = RuntimeCounters::default();
        state.pending_counter_deltas.clear();
        state.latest_event = None;
        state.reset_generation = generation;
        state.history_generation = state.history_generation.saturating_add(1);
        state.active_sequences.clear();
        state.recent_changes.clear();
        state.last_error = None;
        self.inner.backpressure.store(false, Ordering::Release);
        self.inner.hard_backpressure.store(false, Ordering::Release);
        Ok(generation)
    }

    /// Preview a one-off age cleanup after flushing queued events, so the
    /// confirmation count is based on the same durable request groups the
    /// mutation will evaluate. The cutoff uses Apple reference-date seconds,
    /// matching every runtime event timestamp exposed by Admin.
    pub fn cleanup_before_preview(&self, older_than: f64) -> Result<RuntimeCleanupPreview, String> {
        validate_cleanup_cutoff(older_than)?;
        self.flush()?;
        let connection = read_connection(&self.inner.path)?;
        cleanup_before_preview_database(&connection, older_than).map_err(|error| error.to_string())
    }

    pub fn cleanup_before(&self, older_than: f64) -> Result<RuntimeCleanupMutation, String> {
        validate_cleanup_cutoff(older_than)?;
        let (sender, receiver) = mpsc::channel();
        self.inner
            .sender
            .send(Command::CleanupBefore {
                older_than,
                reply: sender,
            })
            .map_err(|error| error.to_string())?;
        let mutation = receiver.recv().map_err(|error| error.to_string())??;
        let refreshed =
            load_state(&read_connection(&self.inner.path)?).map_err(|error| error.to_string())?;
        let mut state = self.inner.state.lock().unwrap();
        state.counters = refreshed.counters;
        state.source_counters = refreshed.counters;
        state.latest_event = refreshed.latest_event;
        state.history_generation = mutation.history_generation;
        state.recent_changes.clear();
        state.last_commit_at = Some(now());
        state.last_error = None;
        Ok(mutation)
    }

    pub fn delete_session(&self, session_id: &str) -> Result<SessionMutation, String> {
        self.delete_session_confirmed(session_id, false)
    }

    /// Delete a session, optionally allowing the aggregate unidentified
    /// bucket.  The explicit confirmation is deliberately kept at the store
    /// boundary so non-HTTP callers cannot accidentally turn a UI affordance
    /// into a destructive all-unknown operation.
    pub fn delete_session_confirmed(
        &self,
        session_id: &str,
        confirm_unidentified: bool,
    ) -> Result<SessionMutation, String> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Err("不能删除空会话；请使用完整 sessionID/threadID".into());
        }
        if session_id == "unidentified_session" && !confirm_unidentified {
            return Err("不能删除未识别会话；请使用完整 sessionID/threadID".into());
        }
        let (sender, receiver) = mpsc::channel();
        self.inner
            .sender
            .send(Command::DeleteSession {
                session_id: session_id.to_owned(),
                reply: sender,
            })
            .map_err(|error| error.to_string())?;
        let mutation = receiver.recv().map_err(|error| error.to_string())??;
        let refreshed =
            load_state(&read_connection(&self.inner.path)?).map_err(|error| error.to_string())?;
        let mut state = self.inner.state.lock().unwrap();
        state.counters = refreshed.counters;
        state.source_counters = refreshed.counters;
        state.latest_event = refreshed.latest_event;
        state.reset_generation = mutation.reset_generation;
        state.recent_changes.clear();
        state.last_commit_at = Some(now());
        state.last_error = None;
        Ok(mutation)
    }

    pub fn export_session(&self, session_id: &str) -> Result<Value, String> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Err("sessionID 不能为空".into());
        }
        self.flush()?;
        export_session_json(&read_connection(&self.inner.path)?, session_id)
    }

    /// 列出某项目下出现过的会话粘性归属键(affinity 哈希)。
    /// Admin 读面的只读聚合:先 flush 保证事件已落库,再用短连接查询,
    /// 不碰代理热路径状态。返回的键交给引擎 `clear_session_sticky`
    /// 清除内存与 session_affinity.json。若现存事件显示键被其他项目共享，
    /// 整次拒绝清除，避免部分成功或删除其他项目仍在使用的归属。
    pub fn sticky_keys_for_project(&self, project_id: &str) -> Result<Vec<String>, String> {
        Ok(self.sticky_keys_for_project_timed(project_id)?.keys)
    }

    pub fn sticky_keys_for_project_timed(
        &self,
        project_id: &str,
    ) -> Result<StickyKeysQueryTiming, String> {
        let project_id = project_id.trim();
        if project_id.is_empty() {
            return Err("projectID 不能为空".into());
        }
        let flush_started = std::time::Instant::now();
        self.flush()?;
        let flush_ms = flush_started.elapsed().as_millis() as u64;
        let query_started = std::time::Instant::now();
        let connection = read_connection(&self.inner.path)?;
        let mut statement = connection
            .prepare(
                "WITH keys AS (
                     SELECT DISTINCT sticky_key
                     FROM runtime_events
                     WHERE project_id=?1
                       AND sticky_key IS NOT NULL AND sticky_key!=''
                   )
                 SELECT keys.sticky_key, EXISTS (
                     SELECT 1 FROM runtime_events other
                     WHERE other.sticky_key=keys.sticky_key
                       AND other.project_id IS NOT ?1
                   ) FROM keys",
            )
            .map_err(|error| error.to_string())?;
        let keys = statement
            .query_map(params![project_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
            })
            .map_err(|error| error.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        let query_ms = query_started.elapsed().as_millis() as u64;
        let returned_rows = keys.len();
        if keys.iter().any(|(_, shared)| *shared) {
            return Err("该项目存在与其他项目共享的粘性归属，未执行清除".into());
        }
        Ok(StickyKeysQueryTiming {
            keys: keys.into_iter().map(|(key, _)| key).collect(),
            flush_ms,
            query_ms,
            returned_rows,
        })
    }

    /// 按统计页的完整会话键聚合所有模型的粘性归属，不受页面筛选限制。
    /// 未识别会话是多个对话的合计，不能作为单个对话清除。
    pub fn sticky_keys_for_session(&self, session_id: &str) -> Result<Vec<String>, String> {
        Ok(self.sticky_keys_for_session_timed(session_id)?.keys)
    }

    pub fn sticky_keys_for_session_timed(
        &self,
        session_id: &str,
    ) -> Result<StickyKeysQueryTiming, String> {
        let session_id = session_id.trim();
        if session_id.is_empty() || session_id == "unidentified_session" {
            return Err("必须提供已识别会话的完整 sessionID/threadID".into());
        }
        let flush_started = std::time::Instant::now();
        self.flush()?;
        let flush_ms = flush_started.elapsed().as_millis() as u64;
        let query_started = std::time::Instant::now();
        let connection = read_connection(&self.inner.path)?;
        let mut statement = connection
            .prepare(
                "WITH keys AS (
                     SELECT DISTINCT sticky_key
                     FROM runtime_events
                     WHERE session_key=?1
                       AND sticky_key IS NOT NULL AND sticky_key!=''
                   )
                 SELECT keys.sticky_key, EXISTS (
                     SELECT 1 FROM runtime_events other
                     WHERE other.sticky_key=keys.sticky_key
                       AND other.session_key IS NOT ?1
                   ) FROM keys",
            )
            .map_err(|error| error.to_string())?;
        let keys = statement
            .query_map(params![session_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
            })
            .map_err(|error| error.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        let query_ms = query_started.elapsed().as_millis() as u64;
        let returned_rows = keys.len();
        if keys.iter().any(|(_, shared)| *shared) {
            return Err("该会话存在与其他会话共享的粘性归属，未执行清除".into());
        }
        Ok(StickyKeysQueryTiming {
            keys: keys.into_iter().map(|(key, _)| key).collect(),
            flush_ms,
            query_ms,
            returned_rows,
        })
    }

    pub fn counters(&self) -> RuntimeCounters {
        self.inner.state.lock().unwrap().counters
    }

    pub fn summary(&self) -> RuntimeSummary {
        let (
            reset_generation,
            history_generation,
            counters,
            latest_event,
            last_commit_at,
            last_error,
            storage,
        ) = {
            let state = self.inner.state.lock().unwrap();
            (
                state.reset_generation,
                state.history_generation,
                state.counters,
                state.latest_event.clone(),
                state.last_commit_at,
                state.last_error.clone(),
                state.storage.clone(),
            )
        };
        let (db_bytes, wal_bytes) = database_file_sizes(&self.inner.path);
        let pending_events = self.inner.pending_events.load(Ordering::Acquire);
        let pending_bytes = self.inner.pending_bytes.load(Ordering::Acquire);
        RuntimeSummary {
            api_version: 1,
            storage: RuntimeStorageStatus {
                backend: "sqlite",
                state: if self.inner.backpressure.load(Ordering::Acquire)
                    || pending_bytes >= BACKPRESSURE_BYTES
                    || pending_events >= BACKPRESSURE_EVENTS
                {
                    "backpressure"
                } else if last_error.is_some() {
                    "degraded"
                } else {
                    "ready"
                },
                pending_events,
                pending_bytes,
                event_count: storage.event_count,
                completed_event_count: storage.completed_event_count,
                in_flight_event_count: storage.in_flight_event_count,
                oldest_event_at: storage.oldest_event_at,
                newest_event_at: storage.newest_event_at,
                retained_from_seq: storage.retained_from_seq,
                payload_bytes: storage.payload_bytes,
                live_bytes: storage.live_bytes,
                allocated_bytes: storage.allocated_bytes,
                db_bytes,
                wal_bytes,
                schema_version: storage.schema_version,
                backfill_cursor: storage.backfill_cursor,
                backfill_complete: storage.backfill_complete,
                backfill_failed: storage.backfill_failed,
                indexes_ready: storage.indexes_ready,
                rollup_complete: storage.rollup_complete,
                rollup_max_seq: storage.rollup_max_seq,
                rollup_history_generation: storage.rollup_history_generation,
                rollup_failed: storage.rollup_failed,
                rollup_dirty_buckets: storage.rollup_dirty_buckets,
                user_deleted_events: storage.user_deleted_events,
                user_deleted_requests: storage.user_deleted_requests,
                last_commit_at,
                last_error,
            },
            reset_generation,
            history_generation,
            counters,
            latest_event,
        }
    }

    pub fn snapshot(&self) -> Result<RuntimeSnapshot, String> {
        load_snapshot(&read_connection(&self.inner.path)?)
    }

    pub fn is_backpressured(&self) -> bool {
        self.inner.hard_backpressure.load(Ordering::Acquire)
            || self.inner.pending_bytes.load(Ordering::Acquire) >= PENDING_BYTES_LIMIT
            || self.inner.pending_events.load(Ordering::Acquire) >= PENDING_EVENTS_LIMIT
    }

    // 事件查询的过滤条件就是这么多维,合并成 struct 会让调用方多写一层构造。
    #[allow(clippy::too_many_arguments)]
    pub fn events(
        &self,
        before_seq: Option<i64>,
        after_change_seq: Option<i64>,
        limit: usize,
        kind: Option<&str>,
        request_id: Option<&str>,
        outcome: Option<&str>,
        from: Option<f64>,
        to: Option<f64>,
    ) -> Result<Vec<RuntimeEventListItem>, String> {
        // Zero is the client-side sentinel for "no cursor". Treating it as
        // an actual cursor would return an empty/incorrect page (`seq < 0` or
        // the oldest in-memory changes) rather than the newest page expected
        // by the list API.
        let before_seq = before_seq.filter(|value| *value > 0);
        let after_change_seq = after_change_seq.filter(|value| *value > 0);
        let limit = limit.clamp(1, 200);
        let query_limit = limit + 1;
        // Select under the lock before cloning large event payloads. Change
        // order is append order; incremental pages need only limit + 1 items.
        let matches = |change: &&RuntimeChange| {
            let event = &change.event;
            before_seq.is_none_or(|value| change.seq < value)
                && after_change_seq.is_none_or(|value| change.change_seq > value)
                && kind.is_none_or(|value| value == event.kind)
                && request_id.is_none_or(|value| event.request_id.as_deref() == Some(value))
                && outcome.is_none_or(|value| option_token(event.outcome) == Some(value.into()))
                && !from.is_some_and(|value| event.timestamp < value)
                && !to.is_some_and(|value| event.timestamp > value)
        };
        let recent_changes = {
            let state = self.inner.state.lock().unwrap();
            if after_change_seq.is_some() {
                state
                    .recent_changes
                    .iter()
                    .filter(matches)
                    .take(query_limit)
                    .cloned()
                    .collect::<Vec<_>>()
            } else {
                // Collapse updates of the same event before bounding the live
                // overlay, so repeated deltas cannot crowd out another row.
                let mut by_id = HashMap::new();
                for change in state.recent_changes.iter().filter(matches) {
                    by_id.insert(&change.event.id, change);
                }
                let mut selected = by_id.into_values().collect::<Vec<_>>();
                selected.sort_by_key(|change| std::cmp::Reverse(change.seq));
                selected
                    .into_iter()
                    .take(query_limit)
                    .cloned()
                    .collect::<Vec<_>>()
            }
        };
        if after_change_seq.is_some() {
            return Ok(recent_changes
                .into_iter()
                .map(|change| {
                    RuntimeEventListItem::from_change(change.seq, change.change_seq, change.event)
                })
                .collect());
        }

        let connection = read_connection(&self.inner.path)?;
        let order = if after_change_seq.is_some() {
            "change_seq ASC"
        } else {
            "seq DESC"
        };
        // Keep one positional parameter set for every branch.  This avoids
        // binding optional named parameters that are absent from a dynamically
        // assembled statement; every binding must correspond to a parameter.
        let sql = format!(
            "SELECT seq,change_seq,payload_json FROM runtime_events
             WHERE (?1 IS NULL OR seq < ?1)
               AND (?2 IS NULL OR change_seq > ?2)
               AND (?3 IS NULL OR kind = ?3)
               AND (?4 IS NULL OR request_id = ?4)
               AND (?5 IS NULL OR outcome = ?5)
               AND (?6 IS NULL OR timestamp >= ?6)
               AND (?7 IS NULL OR timestamp <= ?7)
             ORDER BY {order} LIMIT ?8"
        );
        let mut statement = connection.prepare(&sql).map_err(|e| e.to_string())?;
        let mut rows = statement
            .query(params![
                before_seq,
                after_change_seq,
                kind,
                request_id,
                outcome,
                from,
                to,
                query_limit as i64,
            ])
            .map_err(|e| e.to_string())?;
        let mut result = Vec::new();
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let seq: i64 = row.get(0).map_err(|e| e.to_string())?;
            let change_seq: i64 = row.get(1).map_err(|e| e.to_string())?;
            let payload: String = row.get(2).map_err(|e| e.to_string())?;
            let event = serde_json::from_str(&payload).map_err(|e| e.to_string())?;
            result.push(RuntimeEventListItem::from_change(seq, change_seq, event));
        }
        let mut merged = result
            .into_iter()
            .map(|item| (item.id.clone(), item))
            .collect::<HashMap<_, _>>();
        for change in recent_changes {
            let event = &change.event;
            if before_seq.is_some_and(|value| change.seq >= value)
                || after_change_seq.is_some_and(|value| change.change_seq <= value)
                || kind.is_some_and(|value| value != event.kind)
                || request_id.is_some_and(|value| event.request_id.as_deref() != Some(value))
                || outcome.is_some_and(|value| option_token(event.outcome) != Some(value.into()))
                || from.is_some_and(|value| event.timestamp < value)
                || to.is_some_and(|value| event.timestamp > value)
            {
                continue;
            }
            let item =
                RuntimeEventListItem::from_change(change.seq, change.change_seq, change.event);
            if merged
                .get(&item.id)
                .is_none_or(|current| item.change_seq > current.change_seq)
            {
                merged.insert(item.id.clone(), item);
            }
        }
        let mut result = merged.into_values().collect::<Vec<_>>();
        result.sort_by_key(|row| std::cmp::Reverse(row.seq));
        result.truncate(query_limit);
        Ok(result)
    }

    /// A cursor older than the oldest retained change cannot be completed by
    /// this in-memory change window. The caller must reload summary and the
    /// newest page instead of treating the current database row as every
    /// intermediate in-flight/completed update.
    pub fn change_cursor_valid(&self, cursor: Option<i64>) -> Result<bool, String> {
        let Some(cursor) = cursor.filter(|value| *value > 0) else {
            return Ok(true);
        };
        let (latest, recent_oldest) = {
            let state = self.inner.state.lock().unwrap();
            (
                state.next_change_seq.saturating_sub(1),
                state.recent_changes.front().map(|change| change.change_seq),
            )
        };
        if cursor > latest {
            return Ok(false);
        }
        Ok(recent_oldest.map_or(cursor == latest, |value| cursor >= value - 1))
    }

    pub fn event(&self, id: &str) -> Result<Option<RuntimeChange>, String> {
        if let Some(change) = self
            .inner
            .state
            .lock()
            .unwrap()
            .recent_changes
            .iter()
            .rev()
            .find(|change| change.event.id == id)
            .cloned()
        {
            return Ok(Some(change));
        }
        let connection = read_connection(&self.inner.path)?;
        use crate::entities::runtime_events::{Column, Entity};
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};
        #[derive(sea_orm::FromQueryResult)]
        struct Detail {
            seq: i64,
            change_seq: i64,
            payload_json: String,
        }
        let id = id.to_owned();
        let detail = connection
            .orm(move |db| async move {
                Entity::find()
                    .select_only()
                    .columns([Column::Seq, Column::ChangeSeq, Column::PayloadJson])
                    .filter(Column::EventId.eq(id))
                    .into_model::<Detail>()
                    .one(db.as_ref())
                    .await
            })
            .map_err(|error| error.to_string())?;
        detail
            .map(|detail| {
                let event = serde_json::from_str(&detail.payload_json)
                    .map_err(|error| error.to_string())?;
                Ok(RuntimeChange {
                    seq: detail.seq,
                    change_seq: detail.change_seq,
                    event,
                })
            })
            .transpose()
    }

    pub fn analytics(&self, range: &str) -> Result<Value, String> {
        self.analytics_filtered(range, &AnalyticsFilter::default())
    }

    pub fn analytics_filtered(
        &self,
        range: &str,
        filter: &AnalyticsFilter,
    ) -> Result<Value, String> {
        let query_filter = filter.to_runtime_filter();
        let summary = crate::runtime_query::analytics(&self.inner.path, range, &query_filter)
            .map_err(|error| error.to_string())?;
        serde_json::to_value(summary).map_err(|error| error.to_string())
    }
}
