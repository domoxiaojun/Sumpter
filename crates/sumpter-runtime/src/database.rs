//! SeaORM boundary for the synchronous engine and its single write worker.
//!
//! All connections, transactions and SQL execution belong to SeaORM. The
//! dedicated executor avoids nested Tokio runtimes when Admin calls a sync
//! query. Raw analytics retain their SQL; streaming uses bounded delivery and
//! cancels the database cursor when an export consumer stops reading.

use futures_util::{StreamExt, future::BoxFuture, stream::BoxStream};
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DatabaseTransaction, DbBackend,
    DbErr, ExecResult, QueryResult, Statement as OrmStatement, StreamTrait, TransactionTrait,
    TryGetable,
};
use std::{
    collections::{HashMap, VecDeque},
    fmt,
    future::Future,
    marker::PhantomData,
    ops::Deref,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Database(DbErr),
    QueryReturnedNoRows,
    InvalidQuery,
    InvalidParameterName(String),
    Conversion(Box<dyn std::error::Error + Send + Sync>),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => error.fmt(f),
            // Existing Admin adapters use this message to preserve HTTP 404.
            Self::QueryReturnedNoRows => f.write_str("Query returned no rows"),
            Self::InvalidQuery => f.write_str("invalid query"),
            Self::InvalidParameterName(message) => f.write_str(message),
            Self::Conversion(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Conversion(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<DbErr> for Error {
    fn from(error: DbErr) -> Self {
        Self::Database(error)
    }
}

pub trait OptionalExtension<T> {
    fn optional(self) -> Result<Option<T>>;
}
impl<T> OptionalExtension<T> for Result<T> {
    fn optional(self) -> Result<Option<T>> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(Error::QueryReturnedNoRows) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

fn executor() -> Result<&'static tokio::runtime::Runtime> {
    static EXECUTOR: OnceLock<std::result::Result<tokio::runtime::Runtime, String>> =
        OnceLock::new();
    EXECUTOR
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("runtime-orm")
                .enable_all()
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| Error::InvalidParameterName(error.clone()))
}

fn run<T: Send + 'static>(
    future: impl Future<Output = std::result::Result<T, DbErr>> + Send + 'static,
) -> Result<T> {
    // These futures are polled synchronously outside the caller's Tokio
    // scheduler. Its cooperative budget cannot be replenished until we
    // return, so inherited budget exhaustion would otherwise deadlock.
    let mut cancelled = crate::query_executor::cancellation();
    let mut task = executor()?.spawn(future);
    futures_executor::block_on(tokio::task::unconstrained(async move {
        if let Some(ref mut receiver) = cancelled {
            tokio::select! {
                biased;
                _ = async {
                    if !*receiver.borrow() { let _ = receiver.changed().await; }
                } => {
                    task.abort();
                    let _ = task.await;
                    Ok(Err(DbErr::Custom("runtime query cancelled".into())))
                }
                result = &mut task => result,
            }
        } else {
            task.await
        }
    }))
    .map_err(|error| Error::InvalidParameterName(format!("ORM executor: {error}")))?
    .map_err(Error::from)
}

pub(crate) enum Session {
    Connection(DatabaseConnection),
    Transaction(DatabaseTransaction),
}

#[async_trait::async_trait]
impl ConnectionTrait for Session {
    fn get_database_backend(&self) -> DbBackend {
        DbBackend::Sqlite
    }
    async fn execute(&self, statement: OrmStatement) -> std::result::Result<ExecResult, DbErr> {
        match self {
            Self::Connection(db) => db.execute(statement).await,
            Self::Transaction(db) => db.execute(statement).await,
        }
    }
    async fn execute_unprepared(&self, sql: &str) -> std::result::Result<ExecResult, DbErr> {
        match self {
            Self::Connection(db) => db.execute_unprepared(sql).await,
            Self::Transaction(db) => db.execute_unprepared(sql).await,
        }
    }
    async fn query_one(
        &self,
        statement: OrmStatement,
    ) -> std::result::Result<Option<QueryResult>, DbErr> {
        match self {
            Self::Connection(db) => db.query_one(statement).await,
            Self::Transaction(db) => db.query_one(statement).await,
        }
    }
    async fn query_all(
        &self,
        statement: OrmStatement,
    ) -> std::result::Result<Vec<QueryResult>, DbErr> {
        match self {
            Self::Connection(db) => db.query_all(statement).await,
            Self::Transaction(db) => db.query_all(statement).await,
        }
    }
}

impl StreamTrait for Session {
    type Stream<'a> = BoxStream<'a, std::result::Result<QueryResult, DbErr>>;
    fn stream<'a>(
        &'a self,
        statement: OrmStatement,
    ) -> BoxFuture<'a, std::result::Result<Self::Stream<'a>, DbErr>> {
        Box::pin(async move {
            let stream: Self::Stream<'a> = match self {
                Self::Connection(db) => Box::pin(db.stream(statement).await?),
                Self::Transaction(db) => Box::pin(db.stream(statement).await?),
            };
            Ok(stream)
        })
    }
}

const MAX_READ_POOL_PATHS: usize = 8;
const MAX_READ_POOL_CONNS_PER_PATH: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(not(unix))]
    len: u64,
    #[cfg(not(unix))]
    modified_nanos: u128,
}

pub(crate) fn file_identity(path: &Path) -> Option<FileIdentity> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        let modified_nanos = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Some(FileIdentity {
            len: meta.len(),
            modified_nanos,
        })
    }
}

struct CancelSlot {
    armed: AtomicBool,
    triggered: AtomicBool,
    receiver: Mutex<Option<tokio::sync::watch::Receiver<bool>>>,
}

impl CancelSlot {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            armed: AtomicBool::new(false),
            triggered: AtomicBool::new(false),
            receiver: Mutex::new(None),
        })
    }

    fn reset(&self, receiver: Option<tokio::sync::watch::Receiver<bool>>) {
        self.triggered.store(false, Ordering::Release);
        let has_receiver = receiver.is_some();
        *self.receiver.lock().unwrap() = receiver;
        self.armed.store(has_receiver, Ordering::Release);
    }

    fn clear(&self) {
        self.armed.store(false, Ordering::Release);
        *self.receiver.lock().unwrap() = None;
    }

    fn was_triggered(&self) -> bool {
        self.triggered.load(Ordering::Acquire)
    }

    fn was_cancelled(&self) -> bool {
        self.triggered.load(Ordering::Acquire)
            || self
                .receiver
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|rx| *rx.borrow())
    }
}

struct IdleReadConn {
    db: DatabaseConnection,
    cancel_slot: Arc<CancelSlot>,
}

struct ReadPoolBucket {
    identity: FileIdentity,
    last_used_seq: u64,
    conns: Vec<IdleReadConn>,
}

#[derive(Default)]
struct ReadPool {
    next_seq: u64,
    path_epochs: HashMap<PathBuf, u64>,
    buckets: HashMap<PathBuf, ReadPoolBucket>,
    closing_by_path: HashMap<PathBuf, usize>,
}

fn read_pool() -> &'static (Mutex<ReadPool>, std::sync::Condvar) {
    static POOL: OnceLock<(Mutex<ReadPool>, std::sync::Condvar)> = OnceLock::new();
    POOL.get_or_init(|| (Mutex::new(ReadPool::default()), std::sync::Condvar::new()))
}

fn canonical_pool_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

async fn close_database_connection(db: DatabaseConnection) -> std::result::Result<(), DbErr> {
    let pool = db.get_sqlite_connection_pool().clone();
    let result = db.close().await;
    // `sqlx::Pool::close()` (`1..=max_connections`, with `max_connections = 1`)
    // can exit after `semaphore.acquire(1)` if an in-flight `PoolConnection::drop()`
    // task finishes `ping()` and returns its connection into `idle_conns` after
    // `mark_closed()`. Keeping a clone of `pool` prevents premature async drop and
    // lets the next `pool.close().await` pop and await `SqliteConnection::close()`
    // until `sqlite3_close()` completes (`pool.size() == 0`).
    for _ in 0..8 {
        if pool.size() == 0 {
            break;
        }
        pool.close().await;
    }
    result
}

fn close_idle_conns(conns: Vec<IdleReadConn>) {
    if conns.is_empty() {
        return;
    }
    let _ = crate::query_executor::without_cancellation(|| {
        run(async move {
            for conn in conns {
                let _ = close_database_connection(conn.db).await;
            }
            Ok(())
        })
    });
}

fn push_close_batch(
    closing_by_path: &mut HashMap<PathBuf, usize>,
    batches: &mut Vec<(PathBuf, Vec<IdleReadConn>)>,
    key: PathBuf,
    conns: Vec<IdleReadConn>,
) {
    if conns.is_empty() {
        return;
    }
    *closing_by_path.entry(key.clone()).or_insert(0) += conns.len();
    batches.push((key, conns));
}

struct TrackedCloseGuard {
    counts: Vec<(PathBuf, usize)>,
}

impl Drop for TrackedCloseGuard {
    fn drop(&mut self) {
        if self.counts.is_empty() {
            return;
        }
        let (lock, cvar) = read_pool();
        let mut pool = lock.lock().unwrap();
        for (key, count) in self.counts.drain(..) {
            if let Some(remaining) = pool.closing_by_path.get_mut(&key) {
                *remaining = remaining.saturating_sub(count);
                if *remaining == 0 {
                    pool.closing_by_path.remove(&key);
                }
            }
        }
        cvar.notify_all();
    }
}

fn close_tracked_conns(batches: Vec<(PathBuf, Vec<IdleReadConn>)>) {
    if batches.is_empty() {
        return;
    }
    let _guard = TrackedCloseGuard {
        counts: batches
            .iter()
            .map(|(key, conns)| (key.clone(), conns.len()))
            .collect(),
    };
    for (_, conns) in batches {
        close_idle_conns(conns);
    }
}

fn take_pooled_read_conn(path: &Path) -> Option<(IdleReadConn, PathBuf, FileIdentity, u64)> {
    let key = canonical_pool_path(path);
    let identity = file_identity(&key)?;
    let mut evicted = Vec::new();
    let (hit, epoch) = {
        let (lock, _) = read_pool();
        let mut guard = lock.lock().unwrap();
        let pool = &mut *guard;
        let epoch = *pool.path_epochs.get(&key).unwrap_or(&0);
        pool.next_seq = pool.next_seq.wrapping_add(1);
        let seq = pool.next_seq;
        let hit = if let Some(bucket) = pool.buckets.get_mut(&key) {
            if bucket.identity != identity {
                if let Some(old) = pool.buckets.remove(&key) {
                    push_close_batch(
                        &mut pool.closing_by_path,
                        &mut evicted,
                        key.clone(),
                        old.conns,
                    );
                }
                None
            } else {
                bucket.last_used_seq = seq;
                let conn = bucket.conns.pop();
                if bucket.conns.is_empty() {
                    pool.buckets.remove(&key);
                }
                conn
            }
        } else {
            None
        };
        (hit, epoch)
    };
    close_tracked_conns(evicted);
    hit.map(|conn| (conn, key, identity, epoch))
}

fn return_pooled_read_conn(key: PathBuf, identity: FileIdentity, epoch: u64, conn: IdleReadConn) {
    if file_identity(&key).is_none_or(|current| current != identity) {
        let mut to_close = Vec::new();
        {
            let (lock, _) = read_pool();
            let mut pool = lock.lock().unwrap();
            push_close_batch(&mut pool.closing_by_path, &mut to_close, key, vec![conn]);
        }
        close_tracked_conns(to_close);
        return;
    }
    let mut to_close = Vec::new();
    {
        let (lock, _) = read_pool();
        let mut guard = lock.lock().unwrap();
        let pool = &mut *guard;
        let current_epoch = *pool.path_epochs.get(&key).unwrap_or(&0);
        if current_epoch != epoch {
            push_close_batch(&mut pool.closing_by_path, &mut to_close, key, vec![conn]);
        } else {
            pool.next_seq = pool.next_seq.wrapping_add(1);
            let seq = pool.next_seq;
            if let Some(bucket) = pool.buckets.get_mut(&key) {
                if bucket.identity != identity {
                    let stale = std::mem::take(&mut bucket.conns);
                    push_close_batch(&mut pool.closing_by_path, &mut to_close, key.clone(), stale);
                    bucket.identity = identity;
                }
                bucket.last_used_seq = seq;
                if bucket.conns.len() < MAX_READ_POOL_CONNS_PER_PATH {
                    bucket.conns.push(conn);
                } else {
                    push_close_batch(&mut pool.closing_by_path, &mut to_close, key, vec![conn]);
                }
            } else {
                while pool.buckets.len() >= MAX_READ_POOL_PATHS {
                    let oldest_key = pool
                        .buckets
                        .iter()
                        .min_by_key(|(_, b)| b.last_used_seq)
                        .map(|(k, _)| k.clone());
                    let Some(oldest_key) = oldest_key else {
                        break;
                    };
                    if let Some(removed) = pool.buckets.remove(&oldest_key) {
                        push_close_batch(
                            &mut pool.closing_by_path,
                            &mut to_close,
                            oldest_key,
                            removed.conns,
                        );
                    }
                }
                pool.buckets.insert(
                    key,
                    ReadPoolBucket {
                        identity,
                        last_used_seq: seq,
                        conns: vec![conn],
                    },
                );
            }
        }
    }
    close_tracked_conns(to_close);
}

pub(crate) fn invalidate_read_pool(path: &Path) {
    let canonical = canonical_pool_path(path);
    let raw = path.to_path_buf();
    let mut evicted = Vec::new();
    {
        let (lock, _) = read_pool();
        let mut guard = lock.lock().unwrap();
        let pool = &mut *guard;
        let next_epoch_canonical = pool.path_epochs.get(&canonical).copied().unwrap_or(0) + 1;
        pool.path_epochs
            .insert(canonical.clone(), next_epoch_canonical);
        if raw != canonical {
            let next_epoch_raw = pool.path_epochs.get(&raw).copied().unwrap_or(0) + 1;
            pool.path_epochs.insert(raw.clone(), next_epoch_raw);
        }
        if let Some(bucket) = pool.buckets.remove(&canonical) {
            push_close_batch(
                &mut pool.closing_by_path,
                &mut evicted,
                canonical.clone(),
                bucket.conns,
            );
        }
        if raw != canonical
            && let Some(bucket) = pool.buckets.remove(&raw)
        {
            push_close_batch(
                &mut pool.closing_by_path,
                &mut evicted,
                raw.clone(),
                bucket.conns,
            );
        }
    }
    close_tracked_conns(evicted);
    let (lock, cvar) = read_pool();
    let pool = lock.lock().unwrap();
    let _pool = cvar
        .wait_while(pool, |pool| {
            pool.closing_by_path.get(&canonical).copied().unwrap_or(0) > 0
                || (raw != canonical && pool.closing_by_path.get(&raw).copied().unwrap_or(0) > 0)
        })
        .unwrap();
}

struct ReadPoolMeta {
    key: PathBuf,
    identity: FileIdentity,
    epoch: u64,
}

/// One physical SQLite connection. Each read transaction keeps its snapshot;
/// the writer never competes with another writer inside an implicit pool.
pub struct Connection {
    session: Option<Arc<Session>>,
    cancel_slot: Option<Arc<CancelSlot>>,
    read_pool_meta: Option<ReadPoolMeta>,
}

#[derive(Clone, Copy)]
pub enum OpenFlags {
    ReadOnly,
}
impl OpenFlags {
    pub const SQLITE_OPEN_READ_ONLY: Self = Self::ReadOnly;
}

impl Connection {
    pub(crate) fn pool_identity(&self) -> Option<(PathBuf, FileIdentity, u64)> {
        self.read_pool_meta
            .as_ref()
            .map(|meta| (meta.key.clone(), meta.identity, meta.epoch))
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::connect(path.as_ref(), false, false)
    }
    pub fn open_with_flags(path: impl AsRef<Path>, _flags: OpenFlags) -> Result<Self> {
        if let Some((conn, key, identity, epoch)) = take_pooled_read_conn(path.as_ref()) {
            conn.cancel_slot
                .reset(crate::query_executor::cancellation());
            return Ok(Self {
                session: Some(Arc::new(Session::Connection(conn.db))),
                cancel_slot: Some(conn.cancel_slot),
                read_pool_meta: Some(ReadPoolMeta {
                    key,
                    identity,
                    epoch,
                }),
            });
        }
        Self::connect(path.as_ref(), true, false)
    }
    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        Self::connect(Path::new(":memory:"), false, true)
    }

    fn connect(path: &Path, read_only: bool, in_memory: bool) -> Result<Self> {
        let pool_meta = if read_only && !in_memory {
            let key = canonical_pool_path(path);
            let identity = file_identity(&key);
            identity.map(|identity| {
                let epoch = {
                    let (lock, _) = read_pool();
                    let pool = lock.lock().unwrap();
                    *pool.path_epochs.get(&key).unwrap_or(&0)
                };
                ReadPoolMeta {
                    key,
                    identity,
                    epoch,
                }
            })
        } else {
            None
        };
        let path_owned = path.to_owned();
        let mut options = ConnectOptions::new("sqlite://runtime");
        options
            .max_connections(1)
            .min_connections(1)
            .sqlx_logging(false)
            .connect_timeout(Duration::from_secs(5))
            .acquire_timeout(Duration::from_secs(5));
        options.map_sqlx_sqlite_opts(move |options| {
            let opts = options
                .filename(&path_owned)
                .in_memory(in_memory)
                .shared_cache(false)
                .read_only(read_only)
                .create_if_missing(!read_only)
                .busy_timeout(Duration::from_secs(5))
                .pragma("foreign_keys", "ON")
                .pragma("cache_size", "-16384")
                .pragma("temp_store", "MEMORY");
            if read_only {
                opts.pragma("query_only", "ON")
            } else {
                opts
            }
        });
        let db = run(async move { Database::connect(options).await })?;
        let cancel_slot = if read_only {
            let slot = CancelSlot::new();
            slot.reset(crate::query_executor::cancellation());
            let callback_slot = slot.clone();
            let pool = db.get_sqlite_connection_pool().clone();
            run(async move {
                let mut connection = pool
                    .acquire()
                    .await
                    .map_err(|error| DbErr::Custom(error.to_string()))?;
                let mut handle = connection
                    .lock_handle()
                    .await
                    .map_err(|error| DbErr::Custom(error.to_string()))?;
                handle.set_progress_handler(10_000, move || {
                    if !callback_slot.armed.load(Ordering::Relaxed) || callback_slot.was_triggered()
                    {
                        return true;
                    }
                    let cancelled = callback_slot
                        .receiver
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|rx| *rx.borrow());
                    if !cancelled {
                        return true;
                    }
                    // Stop the current statement once; allow the queued
                    // read-transaction rollback to finish after SQLITE_INTERRUPT.
                    callback_slot.triggered.store(true, Ordering::Release);
                    callback_slot.armed.store(false, Ordering::Release);
                    false
                });
                Ok(())
            })?;
            Some(slot)
        } else {
            None
        };
        Ok(Self {
            session: Some(Arc::new(Session::Connection(db))),
            cancel_slot,
            read_pool_meta: pool_meta,
        })
    }

    pub(crate) fn orm<T, F, Fut>(&self, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Session>) -> Fut,
        Fut: Future<Output = std::result::Result<T, DbErr>> + Send + 'static,
    {
        run(operation(
            self.session.as_ref().expect("open ORM connection").clone(),
        ))
    }

    pub fn busy_timeout(&self, duration: Duration) -> Result<()> {
        self.execute_batch(&format!(
            "PRAGMA busy_timeout = {}",
            duration.as_millis().min(i32::MAX as u128)
        ))
    }

    pub fn execute_batch(&self, sql: &str) -> Result<()> {
        let sql = sql.to_owned();
        self.orm(move |db| async move { db.execute_unprepared(&sql).await.map(|_| ()) })
    }

    pub fn execute(&self, sql: &str, params: impl Params) -> Result<usize> {
        let statement = statement(sql, params);
        self.orm(move |db| async move {
            db.execute(statement)
                .await
                .map(|result| result.rows_affected() as usize)
        })
    }

    pub fn query_row<T>(
        &self,
        sql: &str,
        params: impl Params,
        map: impl FnOnce(&Row) -> Result<T>,
    ) -> Result<T> {
        let statement = statement(sql, params);
        let row = self
            .orm(move |db| async move { db.query_one(statement).await })?
            .ok_or(Error::QueryReturnedNoRows)?;
        map(&Row(row))
    }

    pub fn prepare<'a>(&'a self, sql: &str) -> Result<Statement<'a>> {
        Ok(Statement {
            connection: self,
            sql: sql.to_owned(),
        })
    }

    pub fn transaction(&mut self) -> Result<Transaction<'_>> {
        self.transaction_with_behavior(TransactionBehavior::Deferred)
    }

    pub fn transaction_with_behavior(&mut self, _: TransactionBehavior) -> Result<Transaction<'_>> {
        if let Some(slot) = &self.cancel_slot {
            let has_receiver = slot.receiver.lock().unwrap().is_some();
            slot.armed.store(has_receiver, Ordering::Release);
        }
        let transaction = self.orm(|db| async move {
            match db.as_ref() {
                Session::Connection(db) => db.begin().await,
                Session::Transaction(_) => Err(DbErr::Custom("nested runtime transaction".into())),
            }
        })?;
        Ok(Transaction {
            connection: Connection {
                session: Some(Arc::new(Session::Transaction(transaction))),
                cancel_slot: self.cancel_slot.clone(),
                read_pool_meta: None,
            },
            pool_identity: self.pool_identity(),
            parent: PhantomData,
        })
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(session) = self
            .session
            .take()
            .and_then(|session| Arc::try_unwrap(session).ok())
        {
            let cancel_slot = self.cancel_slot.take();
            let pool_meta = self.read_pool_meta.take();
            match session {
                Session::Connection(db) => {
                    if let Some(meta) = pool_meta {
                        let mut return_slot = None;
                        if let Some(slot) = cancel_slot {
                            // Never recycle a pooled read connection if cancellation was signalled
                            // (even when Tokio aborted the task before SQLite's progress handler ran).
                            let dirty = slot.was_cancelled();
                            slot.clear();
                            if !dirty {
                                return_slot = Some(slot);
                            }
                        }
                        if let Some(slot) = return_slot {
                            return_pooled_read_conn(
                                meta.key,
                                meta.identity,
                                meta.epoch,
                                IdleReadConn {
                                    db,
                                    cancel_slot: slot,
                                },
                            );
                            return;
                        }
                        let key = meta.key;
                        {
                            let (lock, _) = read_pool();
                            let mut pool = lock.lock().unwrap();
                            *pool.closing_by_path.entry(key.clone()).or_insert(0) += 1;
                        }
                        let _guard = TrackedCloseGuard {
                            counts: vec![(key, 1)],
                        };
                        let _ = crate::query_executor::without_cancellation(|| {
                            run(async move { close_database_connection(db).await })
                        });
                        return;
                    }
                    let _ = crate::query_executor::without_cancellation(|| {
                        run(async move { close_database_connection(db).await })
                    });
                }
                Session::Transaction(tx) => {
                    let _ = crate::query_executor::without_cancellation(|| {
                        run(async move {
                            // Do not disable the handler before the SQLite worker has
                            // drained the cancelled statement ahead of this cleanup.
                            let result = tx.rollback().await;
                            if let Some(slot) = cancel_slot {
                                slot.armed.store(false, Ordering::Release);
                            }
                            result
                        })
                    });
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
pub enum TransactionBehavior {
    Deferred,
}
pub struct Transaction<'a> {
    connection: Connection,
    pool_identity: Option<(PathBuf, FileIdentity, u64)>,
    parent: PhantomData<&'a mut Connection>,
}
impl Transaction<'_> {
    pub(crate) fn pool_identity(&self) -> Option<&(PathBuf, FileIdentity, u64)> {
        self.pool_identity.as_ref()
    }
}
impl Deref for Transaction<'_> {
    type Target = Connection;
    fn deref(&self) -> &Self::Target {
        &self.connection
    }
}
impl Transaction<'_> {
    pub fn commit(mut self) -> Result<()> {
        if let Some(slot) = &self.connection.cancel_slot {
            slot.armed.store(false, Ordering::Release);
        }
        let session = self.connection.session.take().expect("open transaction");
        let session = Arc::try_unwrap(session).map_err(|_| {
            Error::InvalidParameterName("transaction still has an active cursor".into())
        })?;
        run(async move {
            match session {
                Session::Transaction(db) => db.commit().await,
                Session::Connection(_) => unreachable!("transaction session"),
            }
        })
    }
}

pub struct Row(QueryResult);
impl Row {
    pub fn get<I: sea_orm::ColIdx, T: TryGetable>(&self, index: I) -> Result<T> {
        self.0.try_get_by(index).map_err(Error::from)
    }

    pub fn model<T: sea_orm::FromQueryResult>(&self) -> Result<T> {
        T::from_query_result(&self.0, "").map_err(Error::from)
    }
}

pub struct Statement<'a> {
    connection: &'a Connection,
    sql: String,
}
impl Statement<'_> {
    pub fn query(&mut self, params: impl Params) -> Result<Rows> {
        let statement = statement(&self.sql, params);
        let session = self
            .connection
            .session
            .as_ref()
            .expect("open connection")
            .clone();
        // Amortize the async/sync boundary without accumulating a whole query.
        const ROW_BATCH_SIZE: usize = 16;
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let task = executor()?.spawn(async move {
            let mut batch = Vec::with_capacity(ROW_BATCH_SIZE);
            let result = async {
                let mut stream = session.stream(statement).await?;
                loop {
                    tokio::select! {
                        _ = sender.closed() => break,
                        row = stream.next() => match row {
                            Some(Ok(row)) => {
                                batch.push(Row(row));
                                if batch.len() == ROW_BATCH_SIZE
                                    && sender.send(Ok(std::mem::take(&mut batch))).await.is_err()
                                {
                                    break;
                                }
                            },
                            Some(Err(error)) => return Err(error),
                            None => break,
                        }
                    }
                }
                Ok::<_, DbErr>(())
            }
            .await;
            if !batch.is_empty() {
                let _ = sender.send(Ok(batch)).await;
            }
            if let Err(error) = result {
                let _ = sender.send(Err(Error::from(error))).await;
            }
            drop(session);
        });
        Ok(Rows {
            receiver,
            task: Some(task),
            current: None,
            buffered: VecDeque::new(),
        })
    }
    pub fn query_map<T, F: FnMut(&Row) -> Result<T>>(
        &mut self,
        params: impl Params,
        map: F,
    ) -> Result<MappedRows<F>> {
        Ok(MappedRows {
            rows: self.query(params)?,
            map,
        })
    }
}

pub struct Rows {
    receiver: tokio::sync::mpsc::Receiver<Result<Vec<Row>>>,
    task: Option<tokio::task::JoinHandle<()>>,
    current: Option<Row>,
    buffered: VecDeque<Row>,
}
impl Rows {
    pub fn next(&mut self) -> Result<Option<&Row>> {
        let mut cancelled = crate::query_executor::cancellation();
        if cancelled
            .as_ref()
            .is_some_and(|receiver| *receiver.borrow())
        {
            return Err(Error::Database(DbErr::Custom(
                "runtime query cancelled".into(),
            )));
        }
        if let Some(row) = self.buffered.pop_front() {
            self.current = Some(row);
            return Ok(self.current.as_ref());
        }
        let batch = futures_executor::block_on(tokio::task::unconstrained(async {
            if let Some(ref mut receiver) = cancelled {
                tokio::select! {
                    biased;
                    _ = async { if !*receiver.borrow() { let _ = receiver.changed().await; } } => {
                        Some(Err(Error::Database(DbErr::Custom("runtime query cancelled".into()))))
                    }
                    row = self.receiver.recv() => row,
                }
            } else {
                self.receiver.recv().await
            }
        }))
        .transpose()?;
        self.buffered = batch.unwrap_or_default().into();
        self.current = self.buffered.pop_front();
        if self.current.is_none()
            && let Some(task) = self.task.take()
        {
            futures_executor::block_on(tokio::task::unconstrained(task))
                .map_err(|error| Error::InvalidParameterName(format!("ORM stream: {error}")))?;
        }
        Ok(self.current.as_ref())
    }
}
impl Drop for Rows {
    fn drop(&mut self) {
        self.receiver.close();
        if let Some(task) = self.task.take() {
            task.abort();
            // Release the cursor and transaction lock before the caller proceeds.
            let _ = futures_executor::block_on(tokio::task::unconstrained(task));
        }
    }
}
pub struct MappedRows<F> {
    rows: Rows,
    map: F,
}
impl<T, F: FnMut(&Row) -> Result<T>> Iterator for MappedRows<F> {
    type Item = Result<T>;
    fn next(&mut self) -> Option<Self::Item> {
        match self.rows.next() {
            Ok(Some(row)) => Some((self.map)(row)),
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        }
    }
}

pub trait BindValue {
    fn bind_value(&self) -> sea_orm::Value;
}
macro_rules! bind_value {
    ($($ty:ty),*) => { $(impl BindValue for $ty { fn bind_value(&self) -> sea_orm::Value { (*self).into() } })* };
}
bind_value!(bool, i8, i16, i32, i64, u8, u16, u32, f32, f64);
impl BindValue for str {
    fn bind_value(&self) -> sea_orm::Value {
        self.to_owned().into()
    }
}
impl BindValue for String {
    fn bind_value(&self) -> sea_orm::Value {
        self.clone().into()
    }
}
impl<T: BindValue + ?Sized> BindValue for &T {
    fn bind_value(&self) -> sea_orm::Value {
        (*self).bind_value()
    }
}
impl<T: BindValue> BindValue for Option<T> {
    fn bind_value(&self) -> sea_orm::Value {
        self.as_ref()
            .map_or(sea_orm::Value::String(None), BindValue::bind_value)
    }
}
impl BindValue for sea_orm::Value {
    fn bind_value(&self) -> sea_orm::Value {
        self.clone()
    }
}

pub trait Params {
    fn values(self) -> Vec<sea_orm::Value>;
}
impl<T: BindValue, const N: usize> Params for [T; N] {
    fn values(self) -> Vec<sea_orm::Value> {
        self.iter().map(BindValue::bind_value).collect()
    }
}
impl Params for Vec<sea_orm::Value> {
    fn values(self) -> Vec<sea_orm::Value> {
        self
    }
}
macro_rules! tuple_params {
    ($($name:ident),+) => {
        impl<$($name: BindValue),+> Params for ($($name,)+) {
            #[allow(non_snake_case)]
            fn values(self) -> Vec<sea_orm::Value> { let ($($name,)+) = self; vec![$($name.bind_value()),+] }
        }
    }
}
tuple_params!(A);
tuple_params!(A, B);
tuple_params!(A, B, C);
tuple_params!(A, B, C, D);
tuple_params!(A, B, C, D, E);
tuple_params!(A, B, C, D, E, F);

macro_rules! params {
    ($($value:expr),* $(,)?) => { vec![$($crate::database::BindValue::bind_value(&$value)),*] as Vec<sea_orm::Value> };
}
pub(crate) use params;
pub fn params_from_iter<T: BindValue>(values: impl IntoIterator<Item = T>) -> Vec<sea_orm::Value> {
    values.into_iter().map(|value| value.bind_value()).collect()
}

pub mod types {
    #[derive(Debug, Clone)]
    pub enum Value {
        Integer(i64),
        Real(f64),
        Text(String),
    }
}
impl BindValue for types::Value {
    fn bind_value(&self) -> sea_orm::Value {
        match self {
            Self::Integer(value) => (*value).into(),
            Self::Real(value) => (*value).into(),
            Self::Text(value) => value.clone().into(),
        }
    }
}

fn statement(sql: &str, params: impl Params) -> OrmStatement {
    OrmStatement::from_sql_and_values(DbBackend::Sqlite, sql, params.values())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entities::runtime_meta;
    use sea_orm::{EntityTrait, Set};

    #[tokio::test(flavor = "current_thread")]
    async fn orm_failure_rolls_back_inside_a_sync_api_called_from_tokio() {
        let mut connection = Connection::open_in_memory().unwrap();
        crate::entities::create_schema(&mut connection).unwrap();
        {
            let transaction = connection.transaction().unwrap();
            let result = transaction.orm(|db| async move {
                let model = runtime_meta::ActiveModel {
                    key: Set("atomic".into()),
                    value: Set("first".into()),
                };
                runtime_meta::Entity::insert(model.clone())
                    .exec_without_returning(db.as_ref())
                    .await?;
                runtime_meta::Entity::insert(model)
                    .exec_without_returning(db.as_ref())
                    .await?;
                Ok(())
            });
            assert!(
                result.is_err(),
                "duplicate key must fail after the first insert"
            );
        }
        let count = connection
            .query_row("SELECT COUNT(*) FROM runtime_meta", params![], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        assert_eq!(
            count, 0,
            "dropping a failed transaction must roll back its earlier writes"
        );
    }

    #[test]
    fn synchronous_calls_and_streams_do_not_exhaust_the_callers_tokio_budget() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let connection = Connection::open_in_memory().unwrap();
                // Engine startup performs many synchronous database calls
                // before returning control to its current-thread runtime.
                for _ in 0..256 {
                    assert_eq!(connection.query_row("SELECT 1", params![], |row| row.get::<_, i64>(0)).unwrap(), 1);
                }
                let mut statement = connection.prepare("WITH RECURSIVE numbers(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n<1024) SELECT n FROM numbers").unwrap();
                let rows = statement.query_map(params![], |row| row.get::<_, i64>(0)).unwrap().collect::<Result<Vec<_>>>().unwrap();
                assert_eq!(rows.len(), 1024);
            });
            sender.send(()).unwrap();
        });
        receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("sync ORM bridge must complete without yielding the caller's Tokio task");
        thread.join().unwrap();
    }

    #[test]
    fn dropping_a_large_stream_releases_the_transaction_cursor() {
        let mut connection = Connection::open_in_memory().unwrap();
        let transaction = connection.transaction().unwrap();
        {
            let mut statement = transaction.prepare("WITH RECURSIVE numbers(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n<1000000) SELECT n FROM numbers").unwrap();
            let mut rows = statement.query(params![]).unwrap();
            assert_eq!(rows.next().unwrap().unwrap().get::<_, i64>(0).unwrap(), 1);
            // Cancel before consuming a million rows. Drop must release both
            // the bounded channel and SeaORM's transaction stream lock.
        }
        assert_eq!(
            transaction
                .query_row("SELECT 42", params![], |row| row.get::<_, i64>(0))
                .unwrap(),
            42
        );
        transaction.commit().unwrap();
    }

    #[test]
    fn readonly_connections_reject_writes_and_never_create_missing_files() {
        let root = std::env::temp_dir().join(format!(
            "sumpter-orm-readonly-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("runtime.sqlite3");
        let missing = root.join("missing.sqlite3");
        assert!(Connection::open_with_flags(&missing, OpenFlags::SQLITE_OPEN_READ_ONLY).is_err());
        assert!(!missing.exists());
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch("CREATE TABLE test(value INTEGER NOT NULL); INSERT INTO test VALUES(7)")
            .unwrap();
        drop(connection);
        let before = std::fs::read(&path).unwrap();
        let reader = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(
            reader
                .query_row("SELECT value FROM test", params![], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            7
        );
        assert!(
            reader
                .execute("INSERT INTO test VALUES(8)", params![])
                .is_err()
        );
        drop(reader);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn cancelled_count_interrupts_sqlite_before_its_first_row() {
        use std::time::{Duration, SystemTime, UNIX_EPOCH};
        let root = std::env::temp_dir().join(format!(
            "sumpter-cancel-count-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("test.sqlite3");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch("CREATE TABLE sentinel(value INTEGER); INSERT INTO sentinel VALUES(1);")
            .unwrap();
        drop(writer);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (finished, done) = tokio::sync::oneshot::channel();
        let query_path = path.clone();
        let task = tokio::spawn(crate::query_executor::run(move || {
            let mut reader =
                Connection::open_with_flags(query_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            let transaction = reader.transaction().unwrap();
            let _ = started.send(());
            let result = transaction.query_row(
                "WITH RECURSIVE n(x) AS (SELECT 0 UNION ALL SELECT x+1 FROM n WHERE x<10000)
                 SELECT COUNT(*) FROM n a,n b,n c",
                params![],
                |row| row.get::<_, i64>(0),
            );
            drop(transaction);
            drop(reader);
            let _ = finished.send(result.is_err());
        }));
        ready.await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        task.abort();
        assert!(
            tokio::time::timeout(Duration::from_secs(3), done)
                .await
                .unwrap()
                .unwrap()
        );
        // Cancellation of a read must not poison the next writer or leave a lock.
        let writer = Connection::open(&path).unwrap();
        writer
            .execute("INSERT INTO sentinel VALUES(2)", params![])
            .unwrap();
        assert_eq!(
            writer
                .query_row("SELECT COUNT(*) FROM sentinel", params![], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            2
        );
        drop(writer);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn entity_schema_keeps_singletons_price_constraints_and_event_nulls() {
        let mut connection = Connection::open_in_memory().unwrap();
        crate::entities::create_schema(&mut connection).unwrap();
        assert!(
            connection
                .execute(
                    "INSERT INTO runtime_retention(id,revision,updated_at) VALUES(2,1,0)",
                    params![]
                )
                .is_err()
        );
        assert!(connection.execute("INSERT INTO runtime_model_prices(model_key,effective_from,input_per_million_micros,created_at,updated_at) VALUES('test',1,-1,0,0)", params![]).is_err());
        assert!(connection.execute("INSERT INTO runtime_model_prices(model_key,effective_from,effective_to,created_at,updated_at) VALUES('test',2,1,0,0)", params![]).is_err());
        connection.execute("INSERT INTO runtime_events(seq,change_seq,event_id,timestamp,kind,status_code,is_in_flight,payload_json,created_at,updated_at) VALUES(1,1,'nullable',0,'client',200,0,'{}',0,0)", params![]).unwrap();
        let row = connection
            .orm(|db| async move {
                crate::entities::runtime_events::Entity::find_by_id(1_i64)
                    .one(db.as_ref())
                    .await
            })
            .unwrap()
            .unwrap();
        assert_eq!(row.projection_version, 0);
        assert_eq!(row.payload_bytes, 0);
        assert_eq!(row.input_tokens, None);
        assert_eq!(row.agent_role, None);
        assert!(connection.execute("INSERT INTO runtime_events(seq,change_seq,event_id,timestamp,kind,status_code,is_in_flight,payload_json,created_at,updated_at) VALUES(2,2,'nullable',0,'client',200,0,'{}',0,0)", params![]).is_err());
    }

    #[tokio::test]
    async fn read_pool_reuses_healthy_connections_and_discards_interrupted_ones() {
        use std::time::{Duration, SystemTime, UNIX_EPOCH};
        let root = std::env::temp_dir().join(format!(
            "sumpter-read-pool-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("pool.sqlite3");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode = WAL; CREATE TABLE sentinel(value INTEGER); INSERT INTO sentinel VALUES(1);",
            )
            .unwrap();

        // 正常读取：归还并复用池中同一物理连接。
        let reader1 = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let count1: i64 = reader1
            .query_row("SELECT COUNT(*) FROM sentinel", params![], |row| row.get(0))
            .unwrap();
        assert_eq!(count1, 1);
        drop(reader1);

        // 取消读取：中断之后不得归还池中污染下一次读取。
        let (started, ready) = tokio::sync::oneshot::channel();
        let query_path = path.clone();
        let cancelled_task = tokio::spawn(crate::query_executor::run(move || {
            let mut reader =
                Connection::open_with_flags(query_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            let tx = reader.transaction().unwrap();
            let _ = started.send(());
            let res = tx.query_row(
                "WITH RECURSIVE n(x) AS (SELECT 0 UNION ALL SELECT x+1 FROM n WHERE x<10000)
                 SELECT COUNT(*) FROM n a,n b,n c",
                params![],
                |row| row.get::<_, i64>(0),
            );
            res.is_err()
        }));
        ready.await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancelled_task.abort();
        let _ = cancelled_task.await;

        writer
            .execute("INSERT INTO sentinel VALUES(2)", params![])
            .unwrap();
        drop(writer);

        let reader2 = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let count2: i64 = reader2
            .query_row("SELECT COUNT(*) FROM sentinel", params![], |row| row.get(0))
            .unwrap();
        assert_eq!(count2, 2);
        drop(reader2);
        invalidate_read_pool(&path);
        std::fs::remove_dir_all(root).unwrap();
    }
}
