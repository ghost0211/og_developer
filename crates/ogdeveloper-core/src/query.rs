use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::connection::{AppState, PoolKind, TransactionSession, TxnConnection};
use crate::db;
use crate::models::connection::{ConnectionConfig, DatabaseType};
use crate::query_execution_sql::is_write_sql;
use crate::sql::{split_sql_statements, split_sql_statements_for_database, starts_with_executable_sql_keyword};

pub const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_ROWS: usize = 10000;
pub const QUERY_CANCELED: &str = "Query canceled";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolErrorAction {
    Keep,
    Discard,
    ReconnectAndRetry,
}

#[derive(Debug, Clone)]
pub enum QueryExecutionError {
    DuckDb { code: String, message: String },
    Canceled { stage: String, operation_outcome: String },
    Timeout(String),
    Sql(String),
    Legacy(String),
}

impl std::fmt::Display for QueryExecutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuckDb { message, .. } => write!(f, "{message}"),
            Self::Canceled { .. } => write!(f, "{}", canceled_error()),
            Self::Timeout(error) => write!(f, "{error}"),
            Self::Sql(error) => write!(f, "{error}"),
            Self::Legacy(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for QueryExecutionError {}

impl From<String> for QueryExecutionError {
    fn from(s: String) -> Self {
        Self::Legacy(s)
    }
}

impl From<&str> for QueryExecutionError {
    fn from(s: &str) -> Self {
        Self::Legacy(s.to_string())
    }
}

impl QueryExecutionError {
    pub fn into_legacy_string(self) -> String {
        self.to_string()
    }

    pub fn into_backend_error(self) -> crate::backend_error::BackendError {
        crate::backend_error::BackendError::from_legacy_backend(&self.to_string())
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecuteMultiResult {
    #[serde(flatten)]
    pub result: db::QueryResult,
    #[serde(skip_serializing_if = "is_false")]
    pub execution_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statement_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<crate::backend_error::BackendError>,
    #[serde(skip_serializing_if = "is_false")]
    pub server_message: bool,
}

impl ExecuteMultiResult {
    pub fn success(result: db::QueryResult) -> Self {
        Self { result, execution_error: false, statement_index: None, error: None, server_message: false }
    }

    pub fn success_with_index(result: db::QueryResult, statement_index: usize) -> Self {
        Self {
            result,
            execution_error: false,
            statement_index: Some(statement_index),
            error: None,
            server_message: false,
        }
    }

    pub fn execution_error(result: db::QueryResult) -> Self {
        let err_msg =
            result.rows.first().and_then(|row| row.first()).and_then(serde_json::Value::as_str).unwrap_or_default();
        let backend_error = crate::backend_error::BackendError::from_legacy_backend(err_msg);
        Self { result, execution_error: true, statement_index: None, error: Some(backend_error), server_message: false }
    }

    pub fn execution_error_with_index(result: db::QueryResult, statement_index: usize) -> Self {
        let err_msg =
            result.rows.first().and_then(|row| row.first()).and_then(serde_json::Value::as_str).unwrap_or_default();
        let backend_error = crate::backend_error::BackendError::from_legacy_backend(err_msg);
        Self {
            result,
            execution_error: true,
            statement_index: Some(statement_index),
            error: Some(backend_error),
            server_message: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExecuteMultiProgress {
    pub statement_index: usize,
    pub completed: usize,
    pub total: usize,
    pub success: bool,
    pub execution_time_ms: u128,
    pub affected_rows: u64,
    pub error: Option<crate::backend_error::BackendError>,
}

pub type ExecuteMultiProgressCallback = Arc<dyn Fn(ExecuteMultiProgress) + Send + Sync>;

#[derive(Debug, Clone)]
pub struct DbOperationBudget {
    pub checkout_timeout: Duration,
    pub connect_timeout: Duration,
    pub recycle_timeout: Duration,
    pub query_timeout: Option<Duration>,
    pub cancel_timeout: Duration,
    pub cleanup_timeout: Duration,
}

impl Default for DbOperationBudget {
    fn default() -> Self {
        Self {
            checkout_timeout: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(10),
            recycle_timeout: Duration::from_secs(5),
            query_timeout: Some(QUERY_TIMEOUT),
            cancel_timeout: Duration::from_secs(5),
            cleanup_timeout: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QueryExecutionMode {
    #[default]
    Normal,
    PostgresReadOnlyTransaction,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryExecutionOptions {
    #[serde(default)]
    pub max_rows: Option<usize>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub execution_id: Option<String>,
    #[serde(default)]
    pub execution_mode: QueryExecutionMode,
    #[serde(default)]
    pub stream_results: bool,
    #[serde(default)]
    pub result_session_id: Option<String>,
    #[serde(default)]
    pub page_size: Option<usize>,
    #[serde(default)]
    pub fetch_size: Option<usize>,
    #[serde(default)]
    pub client_session_id: Option<String>,
    #[serde(default)]
    pub use_transaction: Option<bool>,
    #[serde(default)]
    pub catalog: Option<String>,
    #[serde(default)]
    pub continue_on_error: bool,
}

fn empty_query_result(execution_time_ms: u128) -> db::QueryResult {
    db::QueryResult { execution_time_ms, ..Default::default() }
}

#[cfg(test)]
fn error_query_result(message: String) -> db::QueryResult {
    error_query_result_with_elapsed(message, 0)
}

fn error_query_result_with_elapsed(message: String, execution_time_ms: u128) -> db::QueryResult {
    db::QueryResult {
        columns: vec!["Error".to_string()],
        rows: vec![vec![serde_json::Value::String(message)]],
        execution_time_ms,
        ..Default::default()
    }
}

pub async fn check_read_only_for_connection(state: &AppState, pool_key: &str, sql: &str) -> Result<(), String> {
    let configs = state.configs.read().await;
    if let Some(config) = crate::connection::config_for_pool_key(pool_key, &configs) {
        if config.read_only {
            crate::query_execution_sql::check_read_only(sql, &config.name, config.db_type)?;
        }
    }
    Ok(())
}

pub async fn check_read_only_for_connection_multi(
    state: &AppState,
    pool_key: &str,
    statements: &[String],
) -> Result<(), String> {
    for stmt in statements {
        check_read_only_for_connection(state, pool_key, stmt).await?;
    }
    Ok(())
}

pub async fn connection_readonly_name(state: &AppState, connection_id: &str) -> Option<String> {
    let configs = state.configs.read().await;
    configs.get(connection_id).filter(|c| c.read_only).map(|c| c.name.clone())
}

async fn connection_database_type(state: &AppState, connection_id: &str) -> Option<DatabaseType> {
    let configs = state.configs.read().await;
    configs.get(connection_id).map(|c| c.db_type)
}

async fn connection_database_type_for_pool_key(state: &AppState, pool_key: &str) -> Option<DatabaseType> {
    let configs = state.configs.read().await;
    crate::connection::config_for_pool_key(pool_key, &configs).map(|c| c.db_type)
}

/// Whether the connection config is served by an external driver plugin: a
/// `DatabaseType::Jdbc` config, or an openGauss connection using the JDBC
/// driver profile (whose `db_type` stays `OpenGauss`, so `db_type` alone
/// cannot identify these pools).
pub(crate) fn config_uses_external_driver(config: &ConnectionConfig) -> bool {
    config.db_type == DatabaseType::Jdbc || crate::connection::opengauss_uses_jdbc_driver(config)
}

async fn pool_uses_external_driver(state: &AppState, pool_key: &str) -> bool {
    let configs = state.configs.read().await;
    crate::connection::config_for_pool_key(pool_key, &configs).is_some_and(config_uses_external_driver)
}

pub fn truncate_result(result: db::QueryResult) -> db::QueryResult {
    truncate_result_with_max_rows(result, Some(MAX_ROWS))
}

pub fn truncate_result_with_max_rows(mut result: db::QueryResult, max_rows: Option<usize>) -> db::QueryResult {
    if let Some(limit) = max_rows {
        if result.rows.len() > limit {
            result.rows.truncate(limit);
        }
    }
    result
}

pub fn is_connection_error(err: &str) -> bool {
    let lower = err.to_lowercase();
    lower.contains("connection closed")
        || lower.contains("broken pipe")
        || lower.contains("connection reset")
        || lower.contains("server closed the connection")
        || lower.contains("terminating connection")
        || lower.contains("connection refused")
        || lower.contains("timeout")
}

pub fn pool_error_action(db_type: Option<DatabaseType>, err: &str) -> PoolErrorAction {
    match db_type {
        Some(DatabaseType::Postgres | DatabaseType::OpenGauss) => {
            if is_connection_error(err) {
                // Stale pools (e.g. openGauss session_timeout terminating idle
                // sessions) must be rebuilt transparently instead of surfacing
                // SQLSTATE 57P01 to the user; see execute_with_connection_retry.
                PoolErrorAction::ReconnectAndRetry
            } else {
                PoolErrorAction::Keep
            }
        }
        _ => PoolErrorAction::Keep,
    }
}

pub fn should_discard_pool_after_error(db_type: Option<DatabaseType>, err: &str) -> bool {
    matches!(pool_error_action(db_type, err), PoolErrorAction::Discard | PoolErrorAction::ReconnectAndRetry)
}

/// Removes a stale pool so the next operation rebuilds it from scratch.
/// Deliberately does NOT wait for a graceful close: the server has already
/// terminated the session (e.g. openGauss session_timeout), so draining
/// would only delay the retry behind a doomed close.
async fn discard_pool_after_error(state: &AppState, pool_key: &str, db_type: Option<DatabaseType>, err: &str) {
    if should_discard_pool_after_error(db_type, err) {
        log::warn!("[query] discarding stale pool '{pool_key}' after connection error: {err}");
        let mut connections = state.connections.write().await;
        connections.remove(pool_key);
    }
}

pub fn timeout_error() -> String {
    "Query timed out".to_string()
}

pub fn canceled_error() -> String {
    "Query canceled".to_string()
}

pub fn is_canceled(cancel_token: &Option<CancellationToken>) -> bool {
    cancel_token.as_ref().is_some_and(|token| token.is_cancelled())
}

pub(crate) struct StreamProgressClock {
    started_at: tokio::time::Instant,
    last_progress_ms: AtomicU64,
}

impl StreamProgressClock {
    pub(crate) fn new() -> Self {
        Self { started_at: tokio::time::Instant::now(), last_progress_ms: AtomicU64::new(0) }
    }

    pub(crate) fn mark(&self) {
        self.last_progress_ms.store(self.started_at.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    fn elapsed_since_progress(&self) -> Duration {
        let last_progress_ms = self.last_progress_ms.load(Ordering::Relaxed);
        let elapsed_ms = self.started_at.elapsed().as_millis() as u64;
        Duration::from_millis(elapsed_ms.saturating_sub(last_progress_ms))
    }
}

pub(crate) async fn await_stream_with_progress_timeout<F, T>(
    stream_future: F,
    timeout: Option<Duration>,
    progress_clock: Arc<StreamProgressClock>,
    cancel_token: Option<&CancellationToken>,
    timeout_message: String,
) -> Result<T, String>
where
    F: Future<Output = Result<T, String>>,
{
    let Some(timeout) = timeout else {
        return match cancel_token {
            Some(token) => {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => Err(canceled_error()),
                    result = stream_future => result,
                }
            }
            None => stream_future.await,
        };
    };

    tokio::pin!(stream_future);
    loop {
        let remaining = timeout.saturating_sub(progress_clock.elapsed_since_progress());
        if remaining.is_zero() {
            return Err(timeout_message.clone());
        }
        let sleep = tokio::time::sleep(remaining);
        tokio::pin!(sleep);

        match cancel_token {
            Some(token) => {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => return Err(canceled_error()),
                    result = &mut stream_future => return result,
                    _ = &mut sleep => {},
                }
            }
            None => {
                tokio::select! {
                    biased;
                    result = &mut stream_future => return result,
                    _ = &mut sleep => {},
                }
            }
        }

        if progress_clock.elapsed_since_progress() >= timeout {
            return Err(timeout_message);
        }
    }
}

pub async fn wait_for_query<F>(cancel_token: Option<CancellationToken>, future: F) -> Result<db::QueryResult, String>
where
    F: std::future::Future<Output = Result<db::QueryResult, String>>,
{
    wait_for_query_opt(cancel_token, Some(QUERY_TIMEOUT), future).await
}

pub async fn wait_for_query_with_timeout<F>(
    cancel_token: Option<CancellationToken>,
    timeout_duration: Duration,
    future: F,
) -> Result<db::QueryResult, String>
where
    F: std::future::Future<Output = Result<db::QueryResult, String>>,
{
    wait_for_query_opt(cancel_token, Some(timeout_duration), future).await
}

pub async fn wait_for_query_opt<F>(
    cancel_token: Option<CancellationToken>,
    timeout_duration: Option<Duration>,
    future: F,
) -> Result<db::QueryResult, String>
where
    F: std::future::Future<Output = Result<db::QueryResult, String>>,
{
    if let Some(token) = cancel_token {
        tokio::select! {
            _ = token.cancelled() => Err(canceled_error()),
            result = async {
                if let Some(timeout_dur) = timeout_duration {
                    match tokio::time::timeout(timeout_dur, future).await {
                        Ok(res) => res,
                        Err(_) => Err(timeout_error()),
                    }
                } else {
                    future.await
                }
            } => result,
        }
    } else if let Some(timeout_dur) = timeout_duration {
        match tokio::time::timeout(timeout_dur, future).await {
            Ok(res) => res,
            Err(_) => Err(timeout_error()),
        }
    } else {
        future.await
    }
}

pub async fn operation_budget_for_pool_key(
    state: &AppState,
    pool_key: &str,
    query_timeout: Option<Duration>,
) -> DbOperationBudget {
    let configs = state.configs.read().await;
    let config = crate::connection::config_for_pool_key(pool_key, &configs);
    let connect_timeout =
        config.map(|c| Duration::from_secs(c.connect_timeout_secs)).unwrap_or(Duration::from_secs(10));
    DbOperationBudget { connect_timeout, query_timeout, ..Default::default() }
}

fn resolve_query_timeout(timeout_secs: Option<u64>) -> Option<Duration> {
    match timeout_secs {
        Some(0) => None,
        Some(s) => Some(Duration::from_secs(s)),
        None => Some(QUERY_TIMEOUT),
    }
}

fn postgres_prefers_text_protocol(_db_type: Option<DatabaseType>) -> bool {
    false
}

async fn guard_gms_output_capture_outcome(
    state: &AppState,
    pool_key: &str,
    capture_gms_output: bool,
    outcome: Result<db::QueryResult, String>,
) -> Result<db::QueryResult, String> {
    if capture_gms_output && outcome.is_err() {
        state.mark_gms_output_capture_unsupported(pool_key).await;
    }
    outcome
}

fn external_driver_query_params(
    config: &ConnectionConfig,
    database: &str,
    schema: Option<&str>,
    sql: &str,
    max_rows: Option<usize>,
) -> serde_json::Value {
    serde_json::json!({
        "connection": config,
        "sql": sql,
        "database": database,
        "schema": schema,
        "maxRows": max_rows,
    })
}

/// Connection-class error reported by the JDBC plugin after the server has
/// terminated the session (e.g. openGauss session_timeout, SQLSTATE 57P01).
/// The plugin session itself stays alive (it is a separate process), so the
/// pool is reused with a dead JDBC connection unless it is rebuilt.
fn is_external_driver_connection_error(err: &str) -> bool {
    let lower = err.to_lowercase();
    lower.contains("terminating connection")
        || lower.contains("server closed the connection")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("an i/o error occurred while sending to the backend")
        || lower.contains("this connection has been closed")
        || lower.contains("connection refused")
}

fn external_driver_fetch_query_page_params(
    config: &ConnectionConfig,
    session_id: &str,
    page_size: usize,
) -> serde_json::Value {
    serde_json::json!({
        "connection": config,
        "sessionId": session_id,
        "pageSize": page_size,
    })
}

pub fn agent_execute_query_params(
    database: &str,
    schema: Option<&str>,
    sql: &str,
    max_rows: Option<usize>,
) -> serde_json::Value {
    serde_json::json!({
        "database": database,
        "schema": schema,
        "sql": sql,
        "maxRows": max_rows,
    })
}

pub fn agent_execute_query_page_params(
    database: &str,
    schema: Option<&str>,
    sql: &str,
    page_size: usize,
) -> serde_json::Value {
    serde_json::json!({
        "database": database,
        "schema": schema,
        "sql": sql,
        "pageSize": page_size,
    })
}

pub fn agent_fetch_query_page_params(session_id: &str, page_size: usize) -> serde_json::Value {
    serde_json::json!({
        "sessionId": session_id,
        "pageSize": page_size,
    })
}

pub fn agent_close_query_session_params(session_id: &str) -> serde_json::Value {
    serde_json::json!({
        "sessionId": session_id,
    })
}

pub async fn do_execute(
    state: &AppState,
    pool_key: &str,
    database: Option<&str>,
    sql: &str,
    schema: Option<&str>,
    cancel_token: Option<CancellationToken>,
    options: QueryExecutionOptions,
) -> Result<db::QueryResult, String> {
    do_execute_typed(state, pool_key, database, sql, schema, cancel_token, options)
        .await
        .map_err(|e| e.into_legacy_string())
}

/// One fresh-pool retry is offered for connection-class failures: either the
/// native-pool classifier (`pool_error_action`) flags it, or an external
/// driver plugin reported a dead connection (e.g. pgjdbc's "This connection
/// has been closed." after the server terminated the session). `db_type`
/// alone cannot identify external driver pools — openGauss connections using
/// the JDBC profile keep `DatabaseType::OpenGauss` — hence the separate
/// `external_driver` flag.
fn should_retry_with_fresh_pool(
    db_type: Option<DatabaseType>,
    external_driver: bool,
    err: &QueryExecutionError,
) -> bool {
    matches!(query_execution_error_action(db_type, err), PoolErrorAction::ReconnectAndRetry)
        || (external_driver && matches!(err, QueryExecutionError::Sql(e) if is_external_driver_connection_error(e)))
}

async fn do_execute_typed_with_retry(
    state: &AppState,
    pool_key: &str,
    database: Option<&str>,
    sql: &str,
    schema: Option<&str>,
    cancel_token: Option<CancellationToken>,
    options: QueryExecutionOptions,
) -> Result<db::QueryResult, QueryExecutionError> {
    let db_type = connection_database_type_for_pool_key(state, pool_key).await;
    let external_driver = pool_uses_external_driver(state, pool_key).await;
    let connection_id = pool_key.split(':').next().unwrap_or(pool_key).to_string();
    let write_statement = is_write_sql(sql);
    let mut result =
        do_execute_typed(state, pool_key, database, sql, schema, cancel_token.clone(), options.clone()).await;
    if let Err(err) = &result {
        // Cancellation/timeout are never retried; connection-class errors on a
        // read-only statement get one fresh-pool attempt. Writes are not
        // replayed because the server may have already committed them.
        let retryable = should_retry_with_fresh_pool(db_type, external_driver, err);
        if retryable && !write_statement && !is_canceled(&cancel_token) {
            log::warn!("[query] retrying once on fresh pool after connection error: {err}");
            rebuild_pool_after_connection_error(
                state,
                &connection_id,
                database,
                pool_key,
                options.client_session_id.as_deref(),
            )
            .await;
            result = do_execute_typed(state, pool_key, database, sql, schema, cancel_token, options).await;
        }
    }
    result
}

/// The pool a failed attempt was served from may have been discarded by
/// `discard_pool_after_error`; rebuild it under the same key before retrying.
/// The client session id must be forwarded: session-scoped pools (e.g. the
/// desktop Explain session) live under a `:session:`-suffixed key, and
/// rebuilding without it would create a base-key pool the retry never
/// looks up.
async fn rebuild_pool_after_connection_error(
    state: &AppState,
    connection_id: &str,
    database: Option<&str>,
    pool_key: &str,
    client_session_id: Option<&str>,
) {
    state.remove_pool_by_key(pool_key).await;
    let database = database.filter(|db| !db.trim().is_empty());
    if let Err(err) = state.get_or_create_pool_for_session(connection_id, database, client_session_id).await {
        log::warn!("[query] pool rebuild for '{pool_key}' failed: {err}");
    }
}

fn query_execution_error_action(db_type: Option<DatabaseType>, err: &QueryExecutionError) -> PoolErrorAction {
    match err {
        // Cancellation and timeouts are not pool health signals; retrying a
        // timed-out statement could replay it on a fresh connection.
        QueryExecutionError::Canceled { .. } | QueryExecutionError::Timeout(_) => PoolErrorAction::Keep,
        QueryExecutionError::Sql(err) | QueryExecutionError::Legacy(err) => pool_error_action(db_type, err),
        QueryExecutionError::DuckDb { .. } => PoolErrorAction::Keep,
    }
}

async fn do_execute_typed(
    state: &AppState,
    pool_key: &str,
    database: Option<&str>,
    sql: &str,
    schema: Option<&str>,
    cancel_token: Option<CancellationToken>,
    options: QueryExecutionOptions,
) -> Result<db::QueryResult, QueryExecutionError> {
    if let Some(execution_id) = options.execution_id.as_deref() {
        state.running_queries.set_pool_key(execution_id, pool_key.to_string());
    }
    state.touch_pool_activity(pool_key).await;
    let _activity_touch = state.pool_activity_touch(pool_key);

    let query_timeout = resolve_query_timeout(options.timeout_secs);
    let read_only_connection = {
        let configs = state.configs.read().await;
        let config = crate::connection::config_for_pool_key(pool_key, &configs);
        config.filter(|config| config.read_only).map(|config| (config.name.clone(), config.db_type))
    };
    let operation_budget = operation_budget_for_pool_key(state, pool_key, query_timeout).await;
    if let Some((name, database_type)) = read_only_connection {
        crate::query_execution_sql::check_read_only(sql, &name, database_type).map_err(QueryExecutionError::Sql)?;
    }
    let pool_db_type = connection_database_type_for_pool_key(state, pool_key).await;
    let pool_external_driver = pool_uses_external_driver(state, pool_key).await;
    let connections = state.connections.read().await;
    let pool = connections
        .get(pool_key)
        .or_else(|| connections.get(pool_key.split(':').next().unwrap_or(pool_key)))
        .ok_or_else(|| QueryExecutionError::Legacy("Connection not found".to_string()))?;

    let result: Result<db::QueryResult, String> = match pool {
        PoolKind::Postgres(p) => {
            let p = p.clone();
            let schema = schema.map(|s| s.to_string());
            let max_rows = options.max_rows;
            let prefer_text_protocol = postgres_prefers_text_protocol(pool_db_type);
            let capture_gms_output = matches!(pool_db_type, Some(DatabaseType::OpenGauss))
                && !state.is_gms_output_capture_unsupported(pool_key).await;
            let notice_receiver = if matches!(pool_db_type, Some(DatabaseType::OpenGauss)) {
                state.get_postgres_notice_receiver(pool_key).await
            } else {
                None
            };
            let execution_mode = options.execution_mode;
            let cancel_context = state.get_postgres_cancel_context(pool_key).await;
            drop(connections);
            if execution_mode == QueryExecutionMode::PostgresReadOnlyTransaction {
                db::postgres::execute_query_in_read_only_transaction_with_rollback(
                    &p,
                    schema.as_deref(),
                    sql,
                    max_rows,
                    cancel_token,
                    operation_budget.clone(),
                    cancel_context,
                )
                .await
            } else if let Some(schema) = schema {
                let outcome = db::postgres::execute_query_with_schema_and_max_rows_and_cancel(
                    &p,
                    &schema,
                    sql,
                    max_rows,
                    cancel_token,
                    operation_budget.clone(),
                    cancel_context,
                    prefer_text_protocol,
                    capture_gms_output,
                    notice_receiver,
                )
                .await;
                guard_gms_output_capture_outcome(state, pool_key, capture_gms_output, outcome).await
            } else {
                let outcome = db::postgres::execute_query_with_max_rows_and_cancel(
                    &p,
                    sql,
                    max_rows,
                    cancel_token,
                    operation_budget.clone(),
                    cancel_context,
                    prefer_text_protocol,
                    capture_gms_output,
                    notice_receiver,
                )
                .await;
                guard_gms_output_capture_outcome(state, pool_key, capture_gms_output, outcome).await
            }
        }
        PoolKind::ExternalDriver { config, session, .. } => {
            let config = config.clone();
            let session = session.clone();
            let sql = sql.to_string();
            let schema = schema.map(str::to_string);
            let database = database.unwrap_or_else(|| config.effective_database().unwrap_or("")).to_string();
            let recovery_database = database.clone();
            let max_rows = options.max_rows;
            let plugin_timeout = query_timeout;
            drop(connections);
            let result = wait_for_query_opt(cancel_token, query_timeout, async move {
                if let Some(session_id) = options.result_session_id.as_deref() {
                    let params = external_driver_fetch_query_page_params(
                        config.as_ref(),
                        session_id,
                        options.page_size.unwrap_or(MAX_ROWS),
                    );
                    session.invoke_with_timeout::<db::QueryResult>("fetchQueryPage", params, plugin_timeout).await
                } else if options.stream_results || options.page_size.is_some() || options.fetch_size.is_some() {
                    let params = external_driver_query_params(
                        config.as_ref(),
                        &database,
                        schema.as_deref(),
                        &sql,
                        options.page_size.or(options.fetch_size).or(Some(MAX_ROWS)),
                    );
                    session.invoke_with_timeout::<db::QueryResult>("executeQueryPage", params, plugin_timeout).await
                } else {
                    let params =
                        external_driver_query_params(config.as_ref(), &database, schema.as_deref(), &sql, max_rows);
                    session.invoke_with_timeout::<db::QueryResult>("executeQuery", params, plugin_timeout).await
                }
            })
            .await;
            if let Err(ref err) = result {
                if db::postgres::is_aborted_transaction_error(err) {
                    recover_external_driver_aborted_transaction(state, pool_key, &recovery_database).await;
                }
            }
            result
        }
    };

    match result {
        Ok(res) => Ok(res),
        Err(err) => {
            if pool_external_driver && is_external_driver_connection_error(&err) {
                log::warn!("[query] discarding stale external driver pool '{pool_key}' after connection error: {err}");
                state.remove_pool_by_key(pool_key).await;
            } else {
                discard_pool_after_error(state, pool_key, pool_db_type, &err).await;
            }
            Err(QueryExecutionError::Sql(err))
        }
    }
}

pub async fn execute_sql_statement(
    state: &AppState,
    connection_id: &str,
    database: &str,
    sql: &str,
    schema: Option<&str>,
    cancel_token: Option<CancellationToken>,
    options: QueryExecutionOptions,
) -> Result<db::QueryResult, String> {
    execute_sql_statement_with_options(state, connection_id, database, sql, schema, cancel_token, options).await
}

pub async fn execute_sql_statement_with_options(
    state: &AppState,
    connection_id: &str,
    database: &str,
    sql: &str,
    schema: Option<&str>,
    cancel_token: Option<CancellationToken>,
    options: QueryExecutionOptions,
) -> Result<db::QueryResult, String> {
    let pool_key = state
        .get_or_create_pool_for_session(connection_id, Some(database), options.client_session_id.as_deref())
        .await?;
    do_execute_typed_with_retry(state, &pool_key, Some(database), sql, schema, cancel_token, options)
        .await
        .map_err(|e| e.into_legacy_string())
}

pub async fn execute_sql_statement_with_options_typed(
    state: &AppState,
    connection_id: &str,
    database: &str,
    sql: &str,
    schema: Option<&str>,
    cancel_token: Option<CancellationToken>,
    options: QueryExecutionOptions,
) -> Result<db::QueryResult, QueryExecutionError> {
    let pool_key = state
        .get_or_create_pool_for_session(connection_id, Some(database), options.client_session_id.as_deref())
        .await
        .map_err(QueryExecutionError::Legacy)?;
    do_execute_typed_with_retry(state, &pool_key, Some(database), sql, schema, cancel_token, options).await
}

pub async fn close_query_session(
    state: &AppState,
    connection_id: &str,
    database: &str,
    session_id: &str,
    client_session_id: Option<&str>,
    _catalog: Option<&str>,
) -> Result<(), String> {
    let pool_key = state
        .get_or_create_pool_for_session(connection_id, Some(database), client_session_id)
        .await
        .unwrap_or_else(|_| connection_id.to_string());
    let connections = state.connections.read().await;
    let pool = connections.get(&pool_key).or_else(|| connections.get(connection_id));
    let Some(pool) = pool else {
        return Ok(());
    };
    if let PoolKind::ExternalDriver { config, session, .. } = pool {
        let config = config.clone();
        let session = session.clone();
        drop(connections);
        let params = external_driver_fetch_query_page_params(config.as_ref(), session_id, 1);
        let _ = session.invoke::<serde_json::Value>("closeQuerySession", params).await;
    }
    Ok(())
}

pub async fn execute_multi_core(
    state: &AppState,
    connection_id: &str,
    database: &str,
    sql: &str,
    schema: Option<&str>,
    cancel_token: Option<CancellationToken>,
) -> Result<Vec<ExecuteMultiResult>, String> {
    execute_multi_core_with_options(
        state,
        connection_id,
        database,
        sql,
        schema,
        cancel_token,
        QueryExecutionOptions::default(),
    )
    .await
}

pub async fn execute_multi_core_with_options(
    state: &AppState,
    connection_id: &str,
    database: &str,
    sql: &str,
    schema: Option<&str>,
    cancel_token: Option<CancellationToken>,
    options: QueryExecutionOptions,
) -> Result<Vec<ExecuteMultiResult>, String> {
    execute_multi_core_with_options_for_client_and_progress_typed(
        state,
        connection_id,
        database,
        sql,
        schema,
        cancel_token,
        options,
        None,
    )
    .await
    .map_err(|e| e.into_legacy_string())
}

pub async fn execute_multi_core_with_options_for_client(
    state: &AppState,
    connection_id: &str,
    database: &str,
    sql: &str,
    schema: Option<&str>,
    cancel_token: Option<CancellationToken>,
    options: QueryExecutionOptions,
) -> Result<Vec<ExecuteMultiResult>, String> {
    execute_multi_core_with_options(state, connection_id, database, sql, schema, cancel_token, options).await
}

pub async fn execute_multi_core_with_options_for_client_typed(
    state: &AppState,
    connection_id: &str,
    database: &str,
    sql: &str,
    schema: Option<&str>,
    cancel_token: Option<CancellationToken>,
    options: QueryExecutionOptions,
) -> Result<Vec<ExecuteMultiResult>, QueryExecutionError> {
    execute_multi_core_with_options_for_client_and_progress_typed(
        state,
        connection_id,
        database,
        sql,
        schema,
        cancel_token,
        options,
        None,
    )
    .await
}

pub async fn execute_multi_core_with_options_for_client_and_progress(
    state: &AppState,
    connection_id: &str,
    database: &str,
    sql: &str,
    schema: Option<&str>,
    cancel_token: Option<CancellationToken>,
    options: QueryExecutionOptions,
    progress: Option<ExecuteMultiProgressCallback>,
) -> Result<Vec<ExecuteMultiResult>, String> {
    execute_multi_core_with_options_for_client_and_progress_typed(
        state,
        connection_id,
        database,
        sql,
        schema,
        cancel_token,
        options,
        progress,
    )
    .await
    .map_err(|e| e.into_legacy_string())
}

pub async fn execute_multi_core_with_options_for_client_and_progress_typed(
    state: &AppState,
    connection_id: &str,
    database: &str,
    sql: &str,
    schema: Option<&str>,
    cancel_token: Option<CancellationToken>,
    options: QueryExecutionOptions,
    _progress: Option<ExecuteMultiProgressCallback>,
) -> Result<Vec<ExecuteMultiResult>, QueryExecutionError> {
    let pool_key = format!("{connection_id}:{database}");
    // Database-aware splitting keeps PL/SQL blocks (BEGIN...END) intact for
    // openGauss; generic splitting would cut the block at its first semicolon.
    let db_type = connection_database_type_for_pool_key(state, &pool_key).await;
    let statements = match db_type {
        Some(db_type) => split_sql_statements_for_database(sql, db_type),
        None => split_sql_statements(sql),
    };
    if statements.is_empty() {
        return Ok(Vec::new());
    }

    let first_attempt = execute_multi_statements_once(
        state,
        connection_id,
        database,
        schema,
        cancel_token.clone(),
        &options,
        &statements,
        db_type,
    )
    .await;
    let external_driver = pool_uses_external_driver(state, &pool_key).await;
    let (ref attempt_results, ref attempt_failure) = first_attempt;
    let is_connection_failure = attempt_failure.as_ref().is_some_and(|(err, _)| {
        matches!(pool_error_action(db_type, err), PoolErrorAction::ReconnectAndRetry)
            || (external_driver && is_external_driver_connection_error(err))
    });
    let retryable = is_connection_failure
        && attempt_results.iter().all(|item| item.error.is_none() && !item.execution_error)
        && !statements.iter().any(|stmt| is_write_sql(stmt))
        && !is_canceled(&cancel_token);
    if retryable {
        let err = attempt_failure.as_ref().map(|(e, _)| e.clone()).unwrap_or_default();
        log::warn!("[query] retrying batch once on fresh pool after connection error: {err}");
        // The batch path resolves pools by the base `{connection}:{database}`
        // key and never by client session, so the rebuild must not be
        // session-scoped either.
        rebuild_pool_after_connection_error(state, connection_id, Some(database), &pool_key, None).await;
        let (mut results, retry_failure) = execute_multi_statements_once(
            state,
            connection_id,
            database,
            schema,
            cancel_token,
            &options,
            &statements,
            db_type,
        )
        .await;
        if let Some((err, elapsed_ms)) = retry_failure {
            let failed_index = results.len();
            results.push(ExecuteMultiResult::execution_error_with_index(
                error_query_result_with_elapsed(err, elapsed_ms),
                failed_index,
            ));
        }
        // The retried batch starts from a fresh pool and re-runs every
        // statement in order, superseding the partial first attempt.
        return Ok(results);
    }
    let (mut results, failure) = first_attempt;
    if let Some((err, elapsed_ms)) = failure {
        // Mark the failing statement so callers see the error in sequence.
        let failed_index = results.len();
        results.push(ExecuteMultiResult::execution_error_with_index(
            error_query_result_with_elapsed(err, elapsed_ms),
            failed_index,
        ));
    }
    Ok(results)
}

async fn recover_external_driver_aborted_transaction(state: &AppState, pool_key: &str, database: &str) {
    let target = {
        let connections = state.connections.read().await;
        match connections.get(pool_key).or_else(|| connections.get(pool_key.split(':').next().unwrap_or(pool_key))) {
            Some(PoolKind::ExternalDriver { config, session, .. }) => Some((config.clone(), session.clone())),
            _ => None,
        }
    };
    let Some((config, session)) = target else {
        return;
    };
    let params = external_driver_query_params(config.as_ref(), database, None, "ROLLBACK", Some(1));
    match session
        .invoke_with_timeout::<db::QueryResult>("executeQuery", params, Some(std::time::Duration::from_secs(5)))
        .await
    {
        Ok(_) => {
            log::info!("[query] rolled back aborted external driver transaction on '{pool_key}'");
        }
        Err(rb_err) => {
            log::warn!(
                "[query] failed to rollback aborted external driver transaction on '{pool_key}' ({rb_err}); discarding pool"
            );
            state.remove_pool_by_key(pool_key).await;
        }
    }
}

type MultiStatementAttempt = (Vec<ExecuteMultiResult>, Option<(String, u128)>);

async fn execute_multi_statements_once(
    state: &AppState,
    connection_id: &str,
    database: &str,
    schema: Option<&str>,
    cancel_token: Option<CancellationToken>,
    options: &QueryExecutionOptions,
    statements: &[String],
    db_type: Option<DatabaseType>,
) -> MultiStatementAttempt {
    let pool_key = format!("{connection_id}:{database}");
    let pool_db_type = db_type;
    let connections = state.connections.read().await;
    let pool =
        connections.get(&pool_key).ok_or_else(|| QueryExecutionError::Legacy("Connection not found".to_string()));
    let pool = match pool {
        Ok(pool) => pool,
        Err(err) => return (Vec::new(), Some((err.into_legacy_string(), 0))),
    };

    let outcome: Result<MultiStatementAttempt, QueryExecutionError> = match pool {
        PoolKind::Postgres(p) => {
            let p = p.clone();
            let schema = schema.map(|s| s.to_string());
            let cancel_context = state.get_postgres_cancel_context(&pool_key).await;
            let budget =
                operation_budget_for_pool_key(state, &pool_key, resolve_query_timeout(options.timeout_secs)).await;
            let prefer_text_protocol = postgres_prefers_text_protocol(pool_db_type);
            drop(connections);
            let uses_explicit_tx = statements.len() > 1
                && statements.iter().any(|stmt| crate::sql::statement_opens_explicit_transaction(stmt));
            if uses_explicit_tx {
                Ok(db::postgres::execute_multi_queries_on_single_connection(
                    &p,
                    schema.as_deref(),
                    statements,
                    options.max_rows,
                    cancel_token,
                    budget,
                    cancel_context,
                    prefer_text_protocol,
                )
                .await)
            } else {
                let mut results = Vec::new();
                let mut failure = None;
                for (i, stmt) in statements.iter().enumerate() {
                    let stmt_started = std::time::Instant::now();
                    let res = db::postgres::execute_query_with_schema_and_max_rows_and_cancel(
                        &p,
                        schema.as_deref().unwrap_or("public"),
                        stmt,
                        options.max_rows,
                        cancel_token.clone(),
                        budget.clone(),
                        cancel_context.clone(),
                        prefer_text_protocol,
                        false,
                        None,
                    )
                    .await;
                    match res {
                        Ok(r) => results.push(ExecuteMultiResult::success_with_index(r, i)),
                        Err(err) => {
                            failure = Some((err, stmt_started.elapsed().as_millis()));
                            break;
                        }
                    }
                }
                Ok((results, failure))
            }
        }
        PoolKind::ExternalDriver { config, session, .. } => {
            let config = config.clone();
            let session = session.clone();
            drop(connections);
            let mut results = Vec::new();
            let mut in_explicit_tx = false;
            let mut failure = None;
            for (i, stmt) in statements.iter().enumerate() {
                let stmt_started = std::time::Instant::now();
                let opens_tx = crate::sql::statement_opens_explicit_transaction(stmt);
                let closes_tx = crate::sql::statement_closes_explicit_transaction(stmt);
                // Avoid re-applying search_path inside an open transaction so
                // user `SET LOCAL search_path` stays intact.
                let stmt_schema = if in_explicit_tx { None } else { schema };
                let params =
                    external_driver_query_params(config.as_ref(), database, stmt_schema, stmt, options.max_rows);
                let res = session.invoke::<db::QueryResult>("executeQuery", params).await;
                match res {
                    Ok(r) => {
                        if opens_tx {
                            in_explicit_tx = true;
                        } else if closes_tx {
                            in_explicit_tx = false;
                        }
                        results.push(ExecuteMultiResult::success_with_index(r, i));
                    }
                    Err(e) => {
                        let elapsed_ms = stmt_started.elapsed().as_millis();
                        if in_explicit_tx || opens_tx || db::postgres::is_aborted_transaction_error(&e) {
                            let rb_params =
                                external_driver_query_params(config.as_ref(), database, None, "ROLLBACK", Some(1));
                            if let Err(rb_err) = session
                                .invoke_with_timeout::<db::QueryResult>(
                                    "executeQuery",
                                    rb_params,
                                    Some(std::time::Duration::from_secs(5)),
                                )
                                .await
                            {
                                log::warn!(
                                    "[query] failed to rollback aborted external driver transaction on '{pool_key}' ({rb_err}); discarding pool"
                                );
                                state.remove_pool_by_key(&pool_key).await;
                            }
                        }
                        failure = Some((e, elapsed_ms));
                        break;
                    }
                }
            }
            Ok((results, failure))
        }
    };

    match outcome {
        Ok((results, failure)) => {
            if let Some((ref err, _)) = failure {
                if pool_uses_external_driver(state, &pool_key).await && is_external_driver_connection_error(err) {
                    log::warn!(
                        "[query] discarding stale external driver pool '{pool_key}' after connection error: {err}"
                    );
                    state.remove_pool_by_key(&pool_key).await;
                } else {
                    discard_pool_after_error(state, &pool_key, pool_db_type, err).await;
                }
            }
            (results, failure)
        }
        Err(err) => (Vec::new(), Some((err.into_legacy_string(), 0))),
    }
}

pub async fn execute_statements(
    state: &AppState,
    connection_id: &str,
    database: &str,
    statements: &[String],
    schema: Option<&str>,
    cancel_token: Option<CancellationToken>,
) -> Result<Vec<db::QueryResult>, String> {
    let sql = statements.join(";\n");
    let multi_results = execute_multi_core(state, connection_id, database, &sql, schema, cancel_token).await?;
    Ok(multi_results.into_iter().map(|mr| mr.result).collect())
}

/// Outcome of a Schema Diff deploy, as reported to the UI.
///
/// Only the deploy path can decide this, so it travels with the result instead of being inferred by
/// each caller from `success`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaDiffDeployStatus {
    /// Every statement ran and the transaction committed.
    Committed,
    /// The deploy failed and the transaction was closed with a rollback rather than a commit, so no
    /// statement was applied.
    RolledBack,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaDiffDeployResult {
    pub success: bool,
    pub status: SchemaDiffDeployStatus,
    pub executed_statements: usize,
    pub total_statements: usize,
    pub error: Option<String>,
    /// Always true for the current deploy path: the statements run as one single-connection
    /// transaction (`BEGIN`/`COMMIT` on the native pool, one `executeTransaction` call on the JDBC
    /// session) and a failure rolls the whole transaction back.
    pub transactional: bool,
}

fn schema_diff_deploy_statements(scripts: &[String], db_type: Option<DatabaseType>) -> Vec<String> {
    scripts
        .iter()
        .flat_map(|script| match db_type {
            Some(db_type) => split_sql_statements_for_database(script, db_type),
            None => split_sql_statements(script),
        })
        .collect()
}
pub async fn execute_schema_diff_deploy(
    state: &AppState,
    connection_id: &str,
    database: &str,
    statements: &[String],
    schema: Option<&str>,
    catalog: Option<&str>,
) -> Result<SchemaDiffDeployResult, String> {
    // The desktop sends the whole script with its comment header in one entry.
    // Split using the dialect-aware parser: native execution needs one statement per call.
    let db_type = connection_database_type(state, connection_id).await;
    let statements = schema_diff_deploy_statements(statements, db_type);
    if statements.is_empty() {
        return Ok(SchemaDiffDeployResult {
            success: true,
            status: SchemaDiffDeployStatus::Committed,
            executed_statements: 0,
            total_statements: 0,
            error: None,
            transactional: true,
        });
    }

    let total_statements = statements.len();
    match execute_statements_in_transaction(state, connection_id, database, &statements, schema, catalog).await {
        Ok(_) => Ok(SchemaDiffDeployResult {
            success: true,
            status: SchemaDiffDeployStatus::Committed,
            executed_statements: total_statements,
            total_statements,
            error: None,
            transactional: true,
        }),
        // The transaction was closed with a rollback rather than a commit, so reporting zero
        // executed statements is accurate rather than a best-effort guess.
        Err(e) => Ok(SchemaDiffDeployResult {
            success: false,
            status: SchemaDiffDeployStatus::RolledBack,
            executed_statements: 0,
            total_statements,
            error: Some(e),
            transactional: true,
        }),
    }
}

pub async fn execute_statements_in_transaction(
    state: &AppState,
    connection_id: &str,
    database: &str,
    statements: &[String],
    schema: Option<&str>,
    _catalog: Option<&str>,
) -> Result<db::QueryResult, String> {
    let pool_key = format!("{connection_id}:{database}");
    execute_statements_in_transaction_on_pool(state, &pool_key, connection_id, database, statements, schema, None).await
}

pub async fn execute_statements_in_transaction_typed(
    state: &AppState,
    connection_id: &str,
    database: &str,
    statements: &[String],
    schema: Option<&str>,
    catalog: Option<&str>,
) -> Result<db::QueryResult, QueryExecutionError> {
    let pool_key = format!("{connection_id}:{database}");
    execute_statements_in_transaction_on_pool_typed(
        state,
        &pool_key,
        connection_id,
        database,
        statements,
        schema,
        catalog,
    )
    .await
}

pub async fn execute_statements_in_transaction_on_pool(
    state: &AppState,
    pool_key: &str,
    connection_id: &str,
    database: &str,
    statements: &[String],
    schema: Option<&str>,
    catalog: Option<&str>,
) -> Result<db::QueryResult, String> {
    execute_statements_in_transaction_on_pool_typed(
        state,
        pool_key,
        connection_id,
        database,
        statements,
        schema,
        catalog,
    )
    .await
    .map_err(|e| e.into_legacy_string())
}

pub async fn execute_statements_in_transaction_on_pool_typed(
    state: &AppState,
    pool_key: &str,
    connection_id: &str,
    database: &str,
    statements: &[String],
    schema: Option<&str>,
    _catalog: Option<&str>,
) -> Result<db::QueryResult, QueryExecutionError> {
    check_read_only_for_connection_multi(state, pool_key, statements).await.map_err(QueryExecutionError::Sql)?;

    let db_type = connection_database_type(state, connection_id).await;
    let mut result =
        execute_transaction_on_pool_once(state, pool_key, connection_id, database, statements, schema).await;
    if let Err(err) = &result {
        let err_text = err.to_string();
        let external_driver = pool_uses_external_driver(state, pool_key).await;
        let connection_failure = matches!(pool_error_action(db_type, &err_text), PoolErrorAction::ReconnectAndRetry)
            || (external_driver && is_external_driver_connection_error(&err_text));
        let retryable = connection_failure && !is_write_sql_for_statements(statements);
        if retryable {
            log::warn!("[query] retrying transaction once on fresh pool after connection error: {err}");
            // Transaction pools are addressed by the caller-supplied base key
            // (`{connection}:{database}`), never by client session.
            rebuild_pool_after_connection_error(state, connection_id, Some(database), pool_key, None).await;
            result =
                execute_transaction_on_pool_once(state, pool_key, connection_id, database, statements, schema).await;
        } else if connection_failure || should_discard_pool_after_error(db_type, &err_text) {
            // A dead external driver connection must not stay cached: the next
            // statement on this pool would fail with the same stale-session error.
            state.remove_pool_by_key(pool_key).await;
        }
    }
    result
}

fn is_write_sql_for_statements(statements: &[String]) -> bool {
    statements.iter().any(|stmt| is_write_sql(stmt))
}

async fn execute_transaction_on_pool_once(
    state: &AppState,
    pool_key: &str,
    _connection_id: &str,
    database: &str,
    statements: &[String],
    schema: Option<&str>,
) -> Result<db::QueryResult, QueryExecutionError> {
    check_read_only_for_connection_multi(state, pool_key, statements).await.map_err(QueryExecutionError::Sql)?;

    let connections = state.connections.read().await;
    let pool =
        connections.get(pool_key).ok_or_else(|| QueryExecutionError::Legacy("Connection not found".to_string()))?;

    let result = match pool {
        PoolKind::Postgres(pg) => {
            let conn = pg.get().await.map_err(|e| QueryExecutionError::Legacy(e.to_string()))?;
            conn.execute("BEGIN", &[])
                .await
                .map_err(|e| QueryExecutionError::Legacy(db::postgres::pg_error_to_string(e)))?;
            if let Err(error) = run_statements_in_open_transaction(&conn, statements, schema).await {
                // The pool recycles this connection with `RecyclingMethod::Fast`, which issues no
                // clean-up query, so an aborted transaction left open here would be handed to the
                // next checkout and fail it with SQLSTATE 25P02. Close it before returning.
                if let Err(rollback_error) = conn.batch_execute("ROLLBACK").await {
                    log::warn!("failed to roll back an aborted deploy transaction: {rollback_error:?}");
                }
                // `tokio_postgres::Error`'s Display drops the server message, so the raw `to_string()`
                // would report every failed deploy as the literal text "db error".
                return Err(QueryExecutionError::Legacy(db::postgres::pg_error_to_string(error)));
            }
            Ok(empty_query_result(0))
        }
        PoolKind::ExternalDriver { config, session, .. } => {
            let config = config.clone();
            let session = session.clone();
            drop(connections);
            let res = session
                .invoke::<db::QueryResult>(
                    "executeTransaction",
                    serde_json::json!({
                        "connection": config.as_ref(),
                        "statements": statements,
                        "database": database,
                        "schema": schema,
                    }),
                )
                .await;
            res.map_err(QueryExecutionError::Legacy)
        }
    };

    result
}

/// Applies `schema`, runs `statements`, and commits, inside the transaction already open on `conn`.
///
/// Every step is fallible, so the caller owns the rollback: it must close the transaction whenever
/// this returns an error, otherwise the pool hands the aborted connection to the next checkout.
///
/// An error from the final `COMMIT` is the one case where the outcome is genuinely unknown — a
/// dropped connection at that point can leave the server's decision unobserved. The caller still
/// rolls back and reports `RolledBack`, matching every other failure; distinguishing it would need
/// the transaction id to be reconciled with the server afterwards.
async fn run_statements_in_open_transaction(
    conn: &tokio_postgres::Client,
    statements: &[String],
    schema: Option<&str>,
) -> Result<(), tokio_postgres::Error> {
    if let Some(s) = schema {
        conn.execute(&format!("SET LOCAL search_path TO \"{s}\""), &[]).await?;
    }
    for stmt in statements {
        conn.execute(stmt.as_str(), &[]).await?;
    }
    conn.execute("COMMIT", &[]).await?;
    Ok(())
}

pub async fn begin_manual_transaction(
    state: &AppState,
    connection_id: &str,
    database: &str,
    schema: Option<&str>,
) -> Result<String, String> {
    let pool_key = format!("{connection_id}:{database}");
    let pool_kind = {
        let connections = state.connections.read().await;
        connections.get(&pool_key).cloned().or_else(|| connections.get(connection_id).cloned())
    };
    let Some(pool_kind) = pool_kind else {
        return Err("Connection not found".to_string());
    };

    let txn_conn = match pool_kind {
        PoolKind::Postgres(p) => {
            let conn = p.get().await.map_err(|e| format!("Failed to check out connection from pool: {e}"))?;
            conn.execute("BEGIN", &[]).await.map_err(|e| format!("Failed to BEGIN transaction: {e}"))?;
            if let Some(s) = schema {
                conn.execute(&format!("SET LOCAL search_path TO \"{s}\""), &[])
                    .await
                    .map_err(|e| format!("SET search_path failed: {e}"))?;
            }
            TxnConnection::Postgres(Box::new(conn))
        }
        PoolKind::ExternalDriver { .. } => {
            // openGauss JDBC (ExternalDriver) sessions cannot open a manual
            // transaction; use the native wire pool instead, which speaks
            // the postgres protocol and supports BEGIN snapshots.
            let config = state
                .configs
                .read()
                .await
                .get(connection_id)
                .cloned()
                .ok_or_else(|| format!("Connection config not found: {connection_id}"))?;
            if !crate::schema::is_opengauss_family_config(&config) {
                return Err("Manual transactions not supported for this database type".to_string());
            }
            let internal_pool =
                crate::schema::opengauss_metadata_postgres_pool(state, connection_id, database, &pool_key).await?;
            let Some(p) = internal_pool else {
                return Err("Cannot open a backup snapshot: native wire pool unavailable".to_string());
            };
            let conn = p.get().await.map_err(|e| format!("Failed to check out connection from pool: {e}"))?;
            conn.execute("BEGIN", &[]).await.map_err(|e| format!("Failed to BEGIN transaction: {e}"))?;
            if let Some(s) = schema {
                conn.execute(&format!("SET LOCAL search_path TO \"{s}\""), &[])
                    .await
                    .map_err(|e| format!("SET search_path failed: {e}"))?;
            }
            TxnConnection::Postgres(Box::new(conn))
        }
    };

    let txn_session_id = uuid::Uuid::new_v4().to_string();
    let session = TransactionSession {
        connection: Arc::new(tokio::sync::Mutex::new(txn_conn)),
        pool_key: pool_key.clone(),
        last_activity: std::time::Instant::now(),
        busy: false,
        connection_id: connection_id.to_string(),
        database: database.to_string(),
        schema: schema.map(|s| s.to_string()),
    };

    {
        let mut sessions = state.transaction_sessions.write().await;
        sessions.insert(txn_session_id.clone(), session);
    }

    spawn_txn_idle_watcher(state, txn_session_id.clone());
    Ok(txn_session_id)
}

pub async fn begin_database_backup_snapshot(
    state: &AppState,
    connection_id: &str,
    database: &str,
) -> Result<String, String> {
    begin_manual_transaction(state, connection_id, database, None).await
}

pub async fn stream_rows_in_manual_transaction<F>(
    state: &AppState,
    txn_session_id: &str,
    sql: &str,
    batch_size: usize,
    mut on_batch: F,
) -> Result<u64, String>
where
    F: FnMut(Vec<Vec<serde_json::Value>>) -> Result<(), String> + Send,
{
    let results = execute_in_manual_transaction(state, txn_session_id, sql, "", None, Some(batch_size)).await?;
    let mut total = 0u64;
    for result in results {
        let count = result.rows.len() as u64;
        total += count;
        on_batch(result.rows)?;
    }
    Ok(total)
}

pub async fn execute_in_manual_transaction(
    state: &AppState,
    txn_session_id: &str,
    sql: &str,
    _database: &str,
    _schema: Option<&str>,
    max_rows: Option<usize>,
) -> Result<Vec<db::QueryResult>, String> {
    let connection = {
        let sessions = state.transaction_sessions.read().await;
        sessions
            .get(txn_session_id)
            .map(|s| Arc::clone(&s.connection))
            .ok_or_else(|| "Transaction session not found".to_string())?
    };
    // The session is in active use: refresh the idle marker so the watcher does
    // not reap a live transaction five minutes after it was opened, and keep it
    // busy so the watcher never rolls back mid-statement.
    touch_transaction_session(state, txn_session_id, true).await;
    let result = run_manual_txn_statements(state, &connection, txn_session_id, sql, max_rows).await;
    touch_transaction_session(state, txn_session_id, false).await;
    result
}

async fn run_manual_txn_statements(
    state: &AppState,
    connection: &Arc<tokio::sync::Mutex<TxnConnection>>,
    txn_session_id: &str,
    sql: &str,
    max_rows: Option<usize>,
) -> Result<Vec<db::QueryResult>, String> {
    let row_limit = max_rows.unwrap_or(MAX_ROWS).max(1);
    let mut conn = connection.lock().await;
    // Database-aware splitting keeps PL/SQL blocks (BEGIN...END) intact for
    // openGauss when exporting through a snapshot session.
    let db_type = {
        let connection_id = {
            let sessions = state.transaction_sessions.read().await;
            sessions.get(txn_session_id).map(|session| session.connection_id.clone())
        };
        match connection_id {
            Some(connection_id) => {
                let configs = state.configs.read().await;
                configs.get(&connection_id).map(|config| config.db_type)
            }
            None => None,
        }
    };
    let statements = match db_type {
        Some(db_type) => split_sql_statements_for_database(sql, db_type),
        None => split_sql_statements(sql),
    };
    let mut results = Vec::with_capacity(statements.len());

    for statement in &statements {
        match &mut *conn {
            TxnConnection::Postgres(conn) => {
                let res = execute_manual_txn_postgres_statement(conn.as_ref(), statement, row_limit).await?;
                results.push(res);
            }
        }
    }

    Ok(results)
}

async fn execute_manual_txn_postgres_statement(
    conn: &deadpool_postgres::Object,
    sql: &str,
    row_limit: usize,
) -> Result<db::QueryResult, String> {
    if starts_with_executable_sql_keyword(sql, &["SELECT", "SHOW", "EXPLAIN", "WITH", "TABLE"]) {
        let start = std::time::Instant::now();
        let stmt = conn.prepare_cached(sql).await.map_err(|e| format!("Prepare failed: {e}"))?;
        let columns: Vec<String> = stmt.columns().iter().map(|c| c.name().to_string()).collect();
        let column_types: Vec<String> = stmt.columns().iter().map(|c| c.type_().name().to_string()).collect();
        let params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = Vec::new();
        let stream = conn.query_raw(&stmt, params).await.map_err(|e| format!("Query failed: {e}"))?;
        tokio::pin!(stream);
        let mut data: Vec<Vec<serde_json::Value>> = Vec::with_capacity(row_limit.min(1024));
        while let Some(row_result) = stream.next().await {
            if data.len() >= row_limit {
                break;
            }
            let row = row_result.map_err(|e| format!("Query failed: {e}"))?;
            let values: Vec<serde_json::Value> = (0..row.columns().len())
                .map(|i| db::postgres::pg_value_to_json(&row, i, column_types.get(i).map(String::as_str).unwrap_or("")))
                .collect();
            data.push(values);
        }
        Ok(db::QueryResult {
            columns,
            column_types,
            rows: data,
            execution_time_ms: start.elapsed().as_millis(),
            ..Default::default()
        })
    } else {
        let affected = conn.execute(sql, &[]).await.map_err(|e| format!("Query failed: {e}"))?;
        Ok(db::QueryResult { affected_rows: affected, ..Default::default() })
    }
}

async fn rollback_manual_txn_connection(conn: &mut TxnConnection) -> Result<(), String> {
    match conn {
        TxnConnection::Postgres(conn) => {
            conn.execute("ROLLBACK", &[]).await.map_err(|e| format!("ROLLBACK failed: {e}"))?;
        }
    }
    Ok(())
}

/// Emitted when the backend closes a manual transaction session outside of an
/// explicit commit/rollback (currently: idle watcher reclaim). The desktop
/// shell forwards this to the webview so commit/rollback buttons track the
/// real session state instead of a stale frontend id.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ManualTxnClosedEvent {
    pub txn_session_id: String,
    pub connection_id: String,
    pub database: String,
    pub reason: String,
}

const TXN_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
const TXN_IDLE_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// A manual transaction session may be rolled back and removed only when it is
/// idle (no statement in flight) AND has been unused for the whole timeout.
fn txn_session_is_reapable(busy: bool, idle_for: std::time::Duration) -> bool {
    !busy && idle_for >= TXN_IDLE_TIMEOUT
}

fn spawn_txn_idle_watcher(state: &AppState, txn_session_id: String) {
    let sessions = Arc::clone(&state.transaction_sessions);
    let events = state.manual_txn_events.clone();
    tokio::spawn(async move {
        // Poll instead of a single sleep: last_activity is refreshed on every
        // statement, so a one-shot timer would kill actively-used transactions
        // exactly five minutes after they began.
        loop {
            tokio::time::sleep(TXN_IDLE_CHECK_INTERVAL).await;

            let removed: Option<TransactionSession> = {
                let mut guard = sessions.write().await;
                match guard.get(&txn_session_id) {
                    Some(session) if txn_session_is_reapable(session.busy, session.last_activity.elapsed()) => {
                        guard.remove(&txn_session_id)
                    }
                    Some(_) => None,
                    None => break,
                }
            };

            if let Some(session) = removed {
                log::warn!(
                    "[query] rolling back idle manual transaction {} ({}:{}) after {:?}",
                    txn_session_id,
                    session.connection_id,
                    session.database,
                    TXN_IDLE_TIMEOUT,
                );
                let mut conn = session.connection.lock().await;
                let _ = rollback_manual_txn_connection(&mut conn).await;
                let _ = events.send(ManualTxnClosedEvent {
                    txn_session_id: txn_session_id.clone(),
                    connection_id: session.connection_id.clone(),
                    database: session.database.clone(),
                    reason: "idle-timeout".to_string(),
                });
                break;
            }
        }
    });
}

/// Marks a manual transaction session as (in)active and refreshes its idle
/// marker. `busy` keeps the watcher from rolling back mid-statement.
async fn touch_transaction_session(state: &AppState, txn_session_id: &str, busy: bool) {
    let mut sessions = state.transaction_sessions.write().await;
    if let Some(session) = sessions.get_mut(txn_session_id) {
        session.last_activity = std::time::Instant::now();
        session.busy = busy;
    }
}

pub async fn commit_manual_transaction(state: &AppState, txn_session_id: &str) -> Result<db::QueryResult, String> {
    let session = {
        let mut sessions = state.transaction_sessions.write().await;
        sessions.remove(txn_session_id).ok_or("Transaction session not found")?
    };

    let mut conn = session.connection.lock().await;
    match &mut *conn {
        TxnConnection::Postgres(conn) => {
            conn.execute("COMMIT", &[]).await.map_err(|e| format!("COMMIT failed: {e}"))?;
        }
    }

    Ok(empty_query_result(0))
}

pub async fn rollback_manual_transaction(state: &AppState, txn_session_id: &str) -> Result<db::QueryResult, String> {
    let session = {
        let mut sessions = state.transaction_sessions.write().await;
        sessions.remove(txn_session_id).ok_or("Transaction session not found")?
    };

    let mut conn = session.connection.lock().await;
    rollback_manual_txn_connection(&mut conn).await?;

    Ok(empty_query_result(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn txn_session_reapable_only_when_idle_past_timeout() {
        use std::time::Duration;
        // A busy session (statement in flight) must never be reclaimed, even
        // beyond the timeout.
        assert!(!txn_session_is_reapable(true, TXN_IDLE_TIMEOUT + Duration::from_secs(1)));
        // Recent activity resets the idle window.
        assert!(!txn_session_is_reapable(false, TXN_IDLE_TIMEOUT - Duration::from_secs(1)));
        assert!(txn_session_is_reapable(false, TXN_IDLE_TIMEOUT));
        assert!(txn_session_is_reapable(false, TXN_IDLE_TIMEOUT * 2));
        // The watcher polls strictly faster than the timeout so a session that
        // goes idle right after a check is still reclaimed near the boundary.
        assert!(TXN_IDLE_CHECK_INTERVAL < TXN_IDLE_TIMEOUT);
    }

    #[test]
    fn execution_error_results_preserve_message_in_rows_and_diagnostics() {
        let message = "ERROR: relation \"dual\" does not exist on dn_6001 Position: 15";
        for result in [
            ExecuteMultiResult::execution_error(error_query_result(message.to_string())),
            ExecuteMultiResult::execution_error_with_index(error_query_result(message.to_string()), 2),
        ] {
            let payload = serde_json::to_value(&result).unwrap();
            assert_eq!(payload["execution_error"], true);
            assert_eq!(payload["columns"], serde_json::json!(["Error"]));
            assert_eq!(payload["rows"], serde_json::json!([[message]]));
            assert_eq!(
                payload["error"],
                serde_json::to_value(crate::backend_error::BackendError::from_legacy_backend(message)).unwrap()
            );
            assert_eq!(payload["statement_index"], serde_json::json!(result.statement_index));
        }
    }

    #[test]
    fn successful_error_column_is_not_an_execution_error() {
        let result = ExecuteMultiResult::success_with_index(
            db::QueryResult {
                columns: vec!["Error".to_string()],
                rows: vec![vec![serde_json::json!("ordinary data")]],
                ..Default::default()
            },
            0,
        );
        let payload = serde_json::to_value(result).unwrap();
        assert!(payload.get("execution_error").is_none());
        assert!(payload.get("error").is_none());
        assert_eq!(payload["rows"], serde_json::json!([["ordinary data"]]));
    }

    #[test]
    fn deploy_splits_scripts_without_discarding_sql_after_comments() {
        let scripts = vec![
            "-- Create table\nCREATE TABLE example (id integer);\n-- Add column\nALTER TABLE example ADD COLUMN note text;".to_string(),
            "/* only a comment */; -- another comment".to_string(),
            "  ".to_string(),
        ];
        let statements = schema_diff_deploy_statements(&scripts, Some(DatabaseType::OpenGauss));
        assert_eq!(statements.len(), 2);
        assert!(statements[0].contains("CREATE TABLE example"));
        assert!(statements[1].contains("ALTER TABLE example"));
        assert!(schema_diff_deploy_statements(&scripts[1..], None).is_empty());
    }

    #[test]
    fn deploy_preserves_semicolons_inside_routine_bodies() {
        let routine =
            "CREATE FUNCTION sample() RETURNS void AS $$ BEGIN PERFORM 1; PERFORM 2; END; $$ LANGUAGE plpgsql;";
        let statements = schema_diff_deploy_statements(&[routine.to_string()], Some(DatabaseType::OpenGauss));
        assert_eq!(statements.len(), 1);
        assert!(statements[0].contains("PERFORM 1; PERFORM 2;"));
    }
    #[test]
    fn schema_diff_deploy_result_serializes_the_shape_the_desktop_client_reads() {
        // The desktop renderer switches on `status` and formats `executedStatements`/`totalStatements`.
        // Renaming any of these silently turns a successful deploy into an "unknown status" failure,
        // because the wire format is only checked at runtime.
        let committed = SchemaDiffDeployResult {
            success: true,
            status: SchemaDiffDeployStatus::Committed,
            executed_statements: 3,
            total_statements: 3,
            error: None,
            transactional: true,
        };
        assert_eq!(
            serde_json::to_value(&committed).unwrap(),
            serde_json::json!({
                "success": true,
                "status": "committed",
                "executedStatements": 3,
                "totalStatements": 3,
                "error": null,
                "transactional": true,
            })
        );

        let rolled_back = SchemaDiffDeployResult {
            success: false,
            status: SchemaDiffDeployStatus::RolledBack,
            executed_statements: 0,
            total_statements: 3,
            error: Some("syntax error at or near \"CREAT\"".to_string()),
            transactional: true,
        };
        let payload = serde_json::to_value(&rolled_back).unwrap();
        assert_eq!(payload["status"], serde_json::json!("rolled_back"));
        assert_eq!(payload["executedStatements"], serde_json::json!(0));
        assert_eq!(payload["totalStatements"], serde_json::json!(3));
        assert_eq!(payload["error"], serde_json::json!("syntax error at or near \"CREAT\""));
    }

    #[test]
    fn test_is_write_sql_basic() {
        assert!(crate::query_execution_sql::is_write_sql("INSERT INTO t VALUES (1)"));
        assert!(!crate::query_execution_sql::is_write_sql("SELECT 1"));
    }

    #[test]
    fn test_external_driver_query_params_includes_connection() {
        let config: ConnectionConfig = serde_json::from_value(serde_json::json!({
            "id": "conn-1",
            "name": "JDBC Conn",
            "db_type": "opengauss",
            "host": "localhost",
            "port": 5432,
            "username": "user",
            "password": "pwd",
            "database": "postgres"
        }))
        .unwrap();

        let params = external_driver_query_params(&config, "postgres", Some("public"), "SELECT 1", Some(100));
        assert!(params.get("connection").is_some(), "params must contain 'connection'");
        assert_eq!(params["connection"]["id"], "conn-1");
        assert_eq!(params["sql"], "SELECT 1");
        assert_eq!(params["database"], "postgres");
        assert_eq!(params["schema"], "public");
        assert_eq!(params["maxRows"], 100);
    }

    #[test]
    fn test_external_driver_fetch_query_page_params_includes_connection() {
        let config: ConnectionConfig = serde_json::from_value(serde_json::json!({
            "id": "conn-1",
            "name": "JDBC Conn",
            "db_type": "opengauss",
            "host": "localhost",
            "port": 5432,
            "username": "user",
            "password": "pwd",
            "database": "postgres"
        }))
        .unwrap();

        let params = external_driver_fetch_query_page_params(&config, "session-123", 500);
        assert!(params.get("connection").is_some(), "params must contain 'connection'");
        assert_eq!(params["connection"]["id"], "conn-1");
        assert_eq!(params["sessionId"], "session-123");
        assert_eq!(params["pageSize"], 500);
    }

    fn bare_config(db_type: &str, driver_profile: Option<&str>) -> ConnectionConfig {
        let mut value = serde_json::json!({
            "id": "conn-1",
            "name": "Conn",
            "db_type": db_type,
            "host": "localhost",
            "port": 5432,
            "username": "user",
            "password": "pwd"
        });
        if let Some(profile) = driver_profile {
            value["driver_profile"] = serde_json::json!(profile);
        }
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn config_uses_external_driver_covers_jdbc_configs_and_opengauss_jdbc_profile() {
        assert!(config_uses_external_driver(&bare_config("jdbc", None)));
        // The openGauss JDBC profile keeps db_type = opengauss: a db_type-only
        // check misses it, which used to disable the fresh-pool retry.
        assert!(config_uses_external_driver(&bare_config("opengauss", Some("opengauss-jdbc"))));
        assert!(config_uses_external_driver(&bare_config("opengauss", Some("OpenGauss-JDBC"))));
        assert!(!config_uses_external_driver(&bare_config("opengauss", None)));
        assert!(!config_uses_external_driver(&bare_config("postgres", None)));
    }

    #[test]
    fn pgjdbc_closed_connection_message_retries_only_for_external_driver_pools() {
        // pgjdbc raises this when a statement runs on a closed connection, e.g.
        // after the server terminated the session. The message deliberately
        // does not feed the native-pool classifier (native pools never emit
        // it), so the retry must come from the external-driver branch.
        let err = QueryExecutionError::Sql("This connection has been closed.".to_string());
        assert!(is_external_driver_connection_error("This connection has been closed."));
        assert!(should_retry_with_fresh_pool(Some(DatabaseType::Opengauss), true, &err));
        assert!(should_retry_with_fresh_pool(Some(DatabaseType::Jdbc), true, &err));
        assert!(!should_retry_with_fresh_pool(Some(DatabaseType::Opengauss), false, &err));
    }

    #[test]
    fn should_retry_with_fresh_pool_keeps_existing_classifications() {
        // Native openGauss session termination (SQLSTATE 57P01) still retries.
        let terminated = QueryExecutionError::Sql("terminating connection due to administrator command".to_string());
        assert!(should_retry_with_fresh_pool(Some(DatabaseType::Opengauss), false, &terminated));
        // Cancellation/timeout and ordinary SQL errors never retry.
        let canceled = QueryExecutionError::Canceled { stage: "run".to_string(), operation_outcome: String::new() };
        assert!(!should_retry_with_fresh_pool(Some(DatabaseType::Opengauss), true, &canceled));
        assert!(!should_retry_with_fresh_pool(
            Some(DatabaseType::Opengauss),
            true,
            &QueryExecutionError::Timeout("t".to_string())
        ));
        let syntax = QueryExecutionError::Sql("syntax error at or near \"SELEC\"".to_string());
        assert!(!should_retry_with_fresh_pool(Some(DatabaseType::Opengauss), true, &syntax));
        assert!(!should_retry_with_fresh_pool(Some(DatabaseType::Jdbc), true, &syntax));
    }

    #[test]
    fn error_query_result_with_elapsed_preserves_measured_duration() {
        let result = error_query_result_with_elapsed("boom".to_string(), 47);
        assert_eq!(result.execution_time_ms, 47);
        assert_eq!(result.columns, vec!["Error".to_string()]);
        assert_eq!(result.rows, vec![vec![serde_json::Value::String("boom".to_string())]]);
    }

    #[test]
    fn detects_aborted_transaction_errors() {
        assert!(db::postgres::is_aborted_transaction_error(
            "ERROR: current transaction is aborted, commands ignored until end of transaction block"
        ));
        assert!(db::postgres::is_aborted_transaction_error("SQLSTATE 25P02"));
        assert!(!db::postgres::is_aborted_transaction_error("ERROR: invalid input syntax for integer"));
    }
}
