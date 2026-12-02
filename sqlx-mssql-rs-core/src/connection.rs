use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_core::future::BoxFuture;
use futures_core::stream::BoxStream;
use futures_util::StreamExt;

use mssql_tds::connection::tds_client::{ExecuteOptions, ResultSet, StatementResult, TdsClient};
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::datatypes::column_values::ColumnValues;
use mssql_tds::datatypes::sql_string::SqlString;
use mssql_tds::datatypes::sqltypes::SqlType;
use mssql_tds::error::{Error as TdsError, TimeoutErrorType};
use mssql_tds::message::parameters::rpc_parameters::{RpcParameter, StatusFlags};
use mssql_tds::message::transaction_management::TransactionIsolationLevel;
use mssql_tds::query::metadata::ColumnMetadata;

use sqlx_core::connection::{Connection, LogSettings};
use sqlx_core::executor::{Execute, Executor};
use sqlx_core::sql_str::SqlStr;
use sqlx_core::transaction::Transaction;
use sqlx_core::Either;

use crate::error::database_error_with_context;
use crate::param_markers::rewrite_param_markers;
use crate::statement::ParamInfo;
use crate::type_info::from_system_type_name;
use crate::value::sql_string_to_utf8;
use crate::{
    Mssql, MssqlArguments, MssqlColumn, MssqlConnectOptions, MssqlQueryResult, MssqlRow,
    MssqlStatement, MssqlTypeInfo, MssqlValue,
};

/// Maximum time spent cancelling an abandoned query and draining its response.
///
/// Recovery runs on the return path, so it must not depend on the server
/// answering promptly: a query blocked on a lock can otherwise hold the pool
/// slot after its stream was dropped.
const RESET_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum time spent on a connection health check.
///
/// `sqlx-core` calls `ping` when returning a connection to the pool without a
/// timeout of its own. Bounding it here keeps an unresponsive peer from keeping
/// the pool slot checked out indefinitely.
const PING_TIMEOUT: Duration = Duration::from_secs(5);

/// A live connection to SQL Server over TDS.
pub struct MssqlConnection {
    /// `mssql-tds` owns the transport, login state and result-set cursor. It is
    /// boxed because `ClientContext` makes it large.
    client: Box<TdsClient>,
    transaction_depth: usize,
    /// Set when a row stream was dropped before it finished. The result set is
    /// then half-read, and the connection has to drain it before anything else
    /// can be sent.
    needs_reset: bool,
    /// Set when a transaction was dropped without being committed. The rollback
    /// is issued lazily on next use, because `TransactionManager::start_rollback`
    /// is synchronous.
    pending_rollback: bool,
    /// Statement logging configuration, copied from the connect options.
    log_settings: LogSettings,
    /// Optional client-side deadline applied to each command.
    command_timeout: Option<Duration>,
}

impl MssqlConnection {
    /// Connects to SQL Server using the given options.
    pub(crate) async fn connect_with(
        options: &MssqlConnectOptions,
    ) -> Result<Self, sqlx_core::Error> {
        let datasource = options.datasource();
        let context = options.client_context();

        // `mssql-tds`'s client-creation future is deeply nested. Awaiting it
        // unboxed splices that type into this opaque future, where it counts
        // against the recursion limit of every crate that connects. Coerce it
        // to a trait object so the concrete type is erased, not just moved to
        // the heap.
        let connect: Pin<
            Box<dyn Future<Output = mssql_tds::core::TdsResult<TdsClient>> + Send + '_>,
        > = Box::pin(TdsConnectionProvider.create_client(context, &datasource, None));
        let client = connect.await.map_err(|error| {
            sqlx_core::Error::from(database_error_with_context(
                error,
                format!("failed to connect to SQL Server at {datasource}"),
            ))
        })?;

        Ok(Self {
            client: Box::new(client),
            transaction_depth: 0,
            needs_reset: false,
            pending_rollback: false,
            log_settings: options.log_settings().clone(),
            command_timeout: options.command_timeout_setting(),
        })
    }

    /// The current transaction nesting depth.
    pub(crate) fn transaction_depth(&self) -> usize {
        self.transaction_depth
    }

    /// Records that an abandoned transaction still needs rolling back.
    pub(crate) fn queue_rollback(&mut self) {
        self.pending_rollback = true;
        self.transaction_depth = 0;
    }

    /// Issues any work left pending by an earlier dropped stream or transaction.
    pub(crate) async fn drain_pending(&mut self) -> Result<(), sqlx_core::Error> {
        self.reset_abandoned_query().await?;

        if self.pending_rollback {
            self.pending_rollback = false;
            self.client
                .rollback_transaction(None, None)
                .await
                .map_err(|error| {
                    sqlx_core::Error::from(database_error_with_context(
                        error,
                        "failed to roll back the abandoned transaction",
                    ))
                })?;
        }

        Ok(())
    }

    /// Cancels a query whose stream was dropped before it finished.
    ///
    /// Draining the unread response alone has no deadline: if the server is
    /// blocked (for example on a lock), `close_query` waits as long as the query
    /// runs. Sending ATTENTION first both stops the server-side request and
    /// drains the response through its acknowledgement, so recovery is bounded
    /// by [`RESET_TIMEOUT`]. If the server does not acknowledge, the response
    /// stream may be desynchronized, so the transport is retired rather than
    /// reused.
    async fn reset_abandoned_query(&mut self) -> Result<(), sqlx_core::Error> {
        if !self.needs_reset {
            return Ok(());
        }

        // Clear first: if recovery is interrupted or fails, the connection is
        // either retired or discarded by the pool, never reset twice.
        self.needs_reset = false;

        if !self.client.has_open_batch() {
            // Nothing to drain; this just resets the cursor state.
            return self.client.close_query().await.map_err(|error| {
                sqlx_core::Error::from(database_error_with_context(
                    error,
                    "failed to close the previous result set",
                ))
            });
        }

        match self.client.send_attention_with_timeout(RESET_TIMEOUT).await {
            // `send_attention_with_timeout` drains through DONE_ATTN and resets
            // the client's cursor state on success.
            Ok(true) => Ok(()),
            Ok(false) => {
                self.retire_after_failed_reset().await;
                Err(sqlx_core::Error::from(database_error_with_context(
                    TdsError::TimeoutError(TimeoutErrorType::String(format!(
                        "server did not acknowledge cancellation within {}s",
                        RESET_TIMEOUT.as_secs()
                    ))),
                    "failed to cancel the previous result set",
                )))
            }
            Err(error) => {
                self.retire_after_failed_reset().await;
                Err(sqlx_core::Error::from(database_error_with_context(
                    error,
                    "failed to cancel the previous result set",
                )))
            }
        }
    }

    /// Closes a transport that could not be resynchronized.
    ///
    /// The TDS transport marks itself dead when ATTENTION fails, but closing the
    /// socket promptly releases the server-side session. The close is bounded
    /// too: a peer that stopped reading can stall the TLS shutdown.
    async fn retire_after_failed_reset(&mut self) {
        let _ = tokio::time::timeout(RESET_TIMEOUT, self.client.close_connection()).await;
    }

    /// Per-command options derived from the connect options.
    fn execute_options(&self) -> ExecuteOptions<'static> {
        ExecuteOptions {
            timeout: self.command_timeout.and_then(command_timeout_secs),
            ..ExecuteOptions::default()
        }
    }

    pub(crate) async fn begin_transaction(&mut self) -> Result<(), sqlx_core::Error> {
        self.drain_pending().await?;

        if self.transaction_depth == 0 {
            let options = self.execute_options();
            self.client
                .begin_transaction_with_options(
                    TransactionIsolationLevel::ReadCommitted,
                    None,
                    options,
                )
                .await
        } else {
            // SQL Server has no real nested transactions. Nesting is emulated
            // with a savepoint so an inner rollback only undoes the inner work.
            self.client
                .save_transaction(format!("sqlx_sp_{}", self.transaction_depth))
                .await
        }
        .map_err(|error| {
            sqlx_core::Error::from(database_error_with_context(
                error,
                "failed to begin a transaction",
            ))
        })?;

        self.transaction_depth += 1;
        Ok(())
    }

    pub(crate) async fn commit_transaction(&mut self) -> Result<(), sqlx_core::Error> {
        if self.transaction_depth == 0 {
            return Ok(());
        }

        // Committing an inner "transaction" is a no-op in SQL Server: only the
        // outermost commit ends the transaction.
        if self.transaction_depth == 1 {
            self.client
                .commit_transaction(None, None)
                .await
                .map_err(|error| {
                    sqlx_core::Error::from(database_error_with_context(
                        error,
                        "failed to commit the transaction",
                    ))
                })?;
        }

        self.transaction_depth -= 1;
        Ok(())
    }

    pub(crate) async fn rollback_transaction(&mut self) -> Result<(), sqlx_core::Error> {
        if self.transaction_depth == 0 {
            return Ok(());
        }

        if self.transaction_depth == 1 {
            self.client
                .rollback_transaction(None, None)
                .await
                .map_err(|error| {
                    sqlx_core::Error::from(database_error_with_context(
                        error,
                        "failed to roll back the transaction",
                    ))
                })?;
        } else {
            self.client
                .rollback_transaction(Some(format!("sqlx_sp_{}", self.transaction_depth - 1)), None)
                .await
                .map_err(|error| {
                    sqlx_core::Error::from(database_error_with_context(
                        error,
                        "failed to roll back to the nested transaction savepoint",
                    ))
                })?;
        }

        self.transaction_depth -= 1;
        Ok(())
    }

    /// Describes a statement without running it.
    ///
    /// Uses `sp_describe_first_result_set`, which asks the server to parse the
    /// statement and report its result shape, plus
    /// `sp_describe_undeclared_parameters` to learn its parameter types.
    async fn describe_statement(
        &mut self,
        sql: &str,
    ) -> Result<DescribedStatement, sqlx_core::Error> {
        let (rewritten, marker_count) = rewrite_param_markers(sql);

        // `sp_describe_first_result_set` only understands `@P1`-style names and
        // requires each parameter to be declared. The types come from
        // `sp_describe_undeclared_parameters`, which infers them from context.
        let (declarations, parameter_types) = if marker_count > 0 {
            let inferred = self.infer_parameters(&rewritten).await?;
            (inferred.declarations, inferred.types)
        } else {
            // No parameters: an empty list is exact rather than merely a count.
            (String::new(), Some(Vec::new()))
        };

        let (metadata, rows) = if declarations.is_empty() {
            self.collect_rows(
                "EXEC sp_describe_first_result_set @tsql = @P1, @params = NULL, @options = 0",
                vec![nvarchar_parameter("@P1", &rewritten)],
            )
            .await?
        } else {
            self.collect_rows(
                "EXEC sp_describe_first_result_set @tsql = @P1, @params = @P2, @options = 0",
                vec![
                    nvarchar_parameter("@P1", &rewritten),
                    nvarchar_parameter("@P2", &declarations),
                ],
            )
            .await?
        };

        let index_of = |name: &str| {
            metadata
                .iter()
                .position(|column| column.column_name.eq_ignore_ascii_case(name))
        };

        let name_column = index_of("name");
        let nullable_column = index_of("is_nullable");
        let hidden_column = index_of("is_hidden");
        let type_name_column = index_of("system_type_name");
        let tds_type_column = index_of("tds_type_id");
        let length_column = index_of("tds_length");
        let precision_column = index_of("precision");
        let scale_column = index_of("scale");

        let mut columns = Vec::new();

        for values in &rows {
            if bool_at(values, hidden_column).unwrap_or(false) {
                continue;
            }

            let ordinal = columns.len();
            let name = text_at(values, name_column).unwrap_or_default();
            let type_name =
                text_at(values, type_name_column).unwrap_or_else(|| "unknown".to_owned());
            let tds_type = integer_at(values, tds_type_column).unwrap_or_default();
            let length = integer_at(values, length_column).unwrap_or_default();
            let raw_type = u8::try_from(tds_type).unwrap_or(0);
            let raw_precision = integer_at(values, precision_column)
                .and_then(|value| u8::try_from(value).ok());
            let raw_scale =
                integer_at(values, scale_column).and_then(|value| u8::try_from(value).ok());

            // `sp_describe_first_result_set` reports the storage type in
            // `tds_type_id` — every nullable integer is `IntN`, for example —
            // and fills precision and scale for every numeric type. The
            // `system_type_name` is the logical type, and it is the same text
            // the parameter path parses, so prefer it: it normalizes to the
            // constructors, which is what the query macros match against.
            let info = from_system_type_name(&type_name)
                .unwrap_or_else(|| {
                    MssqlTypeInfo::new(
                        type_name,
                        raw_type,
                        u32::try_from(length).unwrap_or(0),
                        raw_precision,
                        raw_scale,
                    )
                })
                .with_precision_scale(raw_precision, raw_scale);

            columns.push(MssqlColumn::new(
                ordinal,
                name,
                info,
                Some(bool_at(values, nullable_column).unwrap_or(true)),
            ));
        }

        // Report the individual types only when they are known for every
        // parameter, because the macros use this list to check each bound
        // argument, and a wrong entry would reject a valid one. A count is
        // always safe: it drives the arity check.
        let parameters = match parameter_types {
            Some(types) if types.len() == marker_count => Some(Either::Left(types)),
            _ => Some(Either::Right(marker_count)),
        };

        Ok(DescribedStatement {
            columns,
            parameters,
        })
    }

    /// Runs a statement through `sp_executesql` and collects one result set.
    ///
    /// Returns the result set's column metadata alongside its rows, so callers
    /// can address columns by name.
    async fn collect_rows(
        &mut self,
        sql: &str,
        params: Vec<RpcParameter>,
    ) -> Result<(Vec<ColumnMetadata>, Vec<Vec<ColumnValues>>), sqlx_core::Error> {
        self.drain_pending().await?;

        let options = self.execute_options();
        let result = self
            .client
            .execute_sp_executesql(sql.to_owned(), params, options)
            .await
            .map_err(|error| {
                sqlx_core::Error::from(database_error_with_context(
                    error,
                    "failed to describe the statement",
                ))
            })?;

        if !matches!(result, StatementResult::Rows) {
            let positioned = self.client.advance_to_rows().await.map_err(|error| {
                sqlx_core::Error::from(database_error_with_context(
                    error,
                    "failed to read statement metadata",
                ))
            })?;

            if !positioned {
                self.client.close_query().await.ok();
                return Ok((Vec::new(), Vec::new()));
            }
        }

        let metadata = self.client.get_metadata().clone();
        let mut rows = Vec::new();

        while let Some(values) = self.client.next_row().await.map_err(|error| {
            sqlx_core::Error::from(database_error_with_context(
                error,
                "failed to read statement metadata",
            ))
        })? {
            rows.push(values);
        }

        self.client.close_query().await.map_err(|error| {
            sqlx_core::Error::from(database_error_with_context(
                error,
                "failed to close the metadata result set",
            ))
        })?;

        Ok((metadata, rows))
    }

    /// Infers the type of every parameter in a rewritten statement.
    ///
    /// `sp_describe_first_result_set` requires every parameter to be declared,
    /// and `sp_describe_undeclared_parameters` lets SQL Server infer the types
    /// from how each parameter is used. The same rows also give the driver
    /// per-parameter type information, which is reported to sqlx whenever it is
    /// specific enough to be useful.
    async fn infer_parameters(
        &mut self,
        rewritten_sql: &str,
    ) -> Result<InferredParameters, sqlx_core::Error> {
        let (metadata, rows) = self
            .collect_rows(
                "EXEC sp_describe_undeclared_parameters @tsql = @P1",
                vec![nvarchar_parameter("@P1", rewritten_sql)],
            )
            .await?;

        let index_of = |name: &str| {
            metadata
                .iter()
                .position(|column| column.column_name.eq_ignore_ascii_case(name))
        };

        let ordinal_column = index_of("parameter_ordinal");
        let name_column = index_of("name");
        let type_column = index_of("suggested_system_type_name");

        let mut inferred = Vec::with_capacity(rows.len());

        for values in &rows {
            let ordinal = integer_at(values, ordinal_column).unwrap_or_default();
            let name =
                text_at(values, name_column).unwrap_or_else(|| format!("@P{ordinal}"));
            // A parameter whose type cannot be inferred is declared as text,
            // which SQL Server converts from for most target types.
            let type_name = text_at(values, type_column)
                .unwrap_or_else(|| "nvarchar(4000)".to_owned());

            inferred.push((ordinal, name, type_name));
        }

        // The declaration list is positional, so do not depend on the order the
        // rows happen to arrive in.
        inferred.sort_by_key(|(ordinal, _, _)| *ordinal);

        let mut declarations = Vec::with_capacity(inferred.len());
        let mut types = Vec::with_capacity(inferred.len());
        let mut every_type_is_known = true;

        for (_, name, type_name) in &inferred {
            declarations.push(format!("{name} {type_name}"));

            // A type this driver cannot pin to one Rust type is only useful to
            // sqlx as part of the parameter count.
            match from_system_type_name(type_name) {
                Some(info) if info.has_exact_rust_mapping() => types.push(info),
                _ => every_type_is_known = false,
            }
        }

        Ok(InferredParameters {
            declarations: declarations.join(", "),
            types: every_type_is_known.then_some(types),
        })
    }

    /// Runs a statement that is not expected to return rows.
    async fn execute_simple(&mut self, sql: &'static str) -> Result<(), sqlx_core::Error> {
        self.drain_pending().await?;

        let options = self.execute_options();
        self.client
            .execute(sql.to_owned(), options)
            .await
            .map_err(|error| {
                sqlx_core::Error::from(database_error_with_context(error, "query failed"))
            })?;

        self.client.close_query().await.map_err(|error| {
            sqlx_core::Error::from(database_error_with_context(
                error,
                "failed to close the result set",
            ))
        })
    }
}

impl std::fmt::Debug for MssqlConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MssqlConnection")
            .field("transaction_depth", &self.transaction_depth)
            .field("needs_reset", &self.needs_reset)
            .field("pending_rollback", &self.pending_rollback)
            .field("command_timeout", &self.command_timeout)
            .finish_non_exhaustive()
    }
}

/// The parameter types inferred for a statement.
struct InferredParameters {
    /// The `@P1 type, @P2 type` list `sp_describe_first_result_set` requires.
    declarations: String,
    /// One entry per parameter, or `None` when a type could not be pinned down.
    types: Option<Vec<MssqlTypeInfo>>,
}

/// A statement's shape, as reported by the server without running it.
struct DescribedStatement {
    columns: Vec<MssqlColumn>,
    parameters: ParamInfo,
}

/// Sets the recovery flag if the row stream was dropped before finishing.
struct ResetGuard<'a> {
    flag: &'a mut bool,
    armed: bool,
}

impl<'a> ResetGuard<'a> {
    fn new(flag: &'a mut bool) -> Self {
        Self { flag, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ResetGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            *self.flag = true;
        }
    }
}

/// Converts a configured timeout to the whole seconds `mssql-tds` accepts.
///
/// Sub-second values are rounded up so they do not silently become "unlimited"
/// (`Some(0)` means no deadline in TDS). Zero stays `None`, the same as the
/// default.
fn command_timeout_secs(timeout: Duration) -> Option<u32> {
    let seconds = timeout
        .as_secs()
        .saturating_add(u64::from(timeout.subsec_nanos() > 0));
    let seconds = u32::try_from(seconds).unwrap_or(u32::MAX);
    (seconds > 0).then_some(seconds)
}

/// Rewrites `?` markers and builds the RPC parameters for `sp_executesql`.
fn build_request(
    sql: &str,
    arguments: Option<MssqlArguments>,
) -> Result<(String, Vec<RpcParameter>), sqlx_core::Error> {
    let arguments = arguments.unwrap_or_default();

    if arguments.is_empty() {
        return Ok((sql.to_owned(), Vec::new()));
    }

    let (rewritten, markers) = rewrite_param_markers(sql);

    if markers != arguments.len() {
        return Err(sqlx_core::Error::Encode(
            format!(
                "query has {markers} parameter marker(s) but {} argument(s) were provided",
                arguments.len()
            )
            .into(),
        ));
    }

    let params = arguments
        .values()
        .iter()
        .enumerate()
        .map(|(index, value)| {
            RpcParameter::new(
                Some(format!("@P{}", index + 1)),
                StatusFlags::NONE,
                value.value().clone(),
            )
        })
        .collect();

    Ok((rewritten, params))
}

/// Target for statement logging.
const LOG_TARGET: &str = "sqlx_mssql_rs::query";

/// Logs a statement when the `log_statements` setting enables it.
fn log_statement(settings: &LogSettings, sql: &str) {
    let Some(level) = settings.statements_level.to_level() else {
        return;
    };

    log::log!(target: LOG_TARGET, level, "{sql}");
}

/// Logs a statement whose execution exceeded the configured duration.
fn log_slow_statement(settings: &LogSettings, elapsed: Duration, sql: &str) {
    let Some(level) = settings.slow_statements_level.to_level() else {
        return;
    };

    if elapsed < settings.slow_statements_duration {
        return;
    }

    log::log!(target: LOG_TARGET, level, "slow statement ({elapsed:?}): {sql}");
}

/// Builds an `nvarchar(max)` RPC parameter.
fn nvarchar_parameter(name: &str, value: &str) -> RpcParameter {
    RpcParameter::new(
        Some(name.to_owned()),
        StatusFlags::NONE,
        SqlType::NVarcharMax(Some(SqlString::from_utf8_string(value.to_owned()))),
    )
}

fn text_at(values: &[ColumnValues], index: Option<usize>) -> Option<String> {
    match index.and_then(|index| values.get(index))? {
        ColumnValues::String(value) => Some(sql_string_to_utf8(value)),
        _ => None,
    }
}

fn integer_at(values: &[ColumnValues], index: Option<usize>) -> Option<i64> {
    match index.and_then(|index| values.get(index))? {
        ColumnValues::TinyInt(value) => Some(i64::from(*value)),
        ColumnValues::SmallInt(value) => Some(i64::from(*value)),
        ColumnValues::Int(value) => Some(i64::from(*value)),
        ColumnValues::BigInt(value) => Some(*value),
        _ => None,
    }
}

fn bool_at(values: &[ColumnValues], index: Option<usize>) -> Option<bool> {
    match index.and_then(|index| values.get(index))? {
        ColumnValues::Bit(value) => Some(*value),
        _ => None,
    }
}

/// Statement helpers used by migration support.
///
/// Migrations need to run ad-hoc SQL and read scalar/row results, which the
/// `Executor` path cannot express.
#[cfg(feature = "migrate")]
impl MssqlConnection {
    /// Runs a statement and returns the rows of its first row-returning result set.
    pub(crate) async fn query_rows(
        &mut self,
        sql: &str,
    ) -> Result<Vec<Vec<MssqlValue>>, sqlx_core::Error> {
        self.drain_pending().await?;

        let options = self.execute_options();
        let result = self
            .client
            .execute(sql.to_owned(), options)
            .await
            .map_err(|error| {
                sqlx_core::Error::from(database_error_with_context(error, "query failed"))
            })?;

        // `execute` stops at the first statement boundary. Only advance when
        // that boundary was not already a row-returning result set, otherwise
        // the rows just handed to us would be skipped.
        if !matches!(result, StatementResult::Rows) {
            let positioned = self.client.advance_to_rows().await.map_err(|error| {
                sqlx_core::Error::from(database_error_with_context(
                    error,
                    "failed to read the result set",
                ))
            })?;

            if !positioned {
                self.client.close_query().await.ok();
                return Ok(Vec::new());
            }
        }

        let metadata = self.client.get_metadata().clone();
        let mut rows = Vec::new();

        while let Some(values) = self.client.next_row().await.map_err(|error| {
            sqlx_core::Error::from(database_error_with_context(error, "failed to read a row"))
        })? {
            rows.push(
                values
                    .iter()
                    .enumerate()
                    .map(|(index, value)| match metadata.get(index) {
                        Some(column) => MssqlValue::from_column_value(value, column),
                        None => MssqlValue::null(MssqlTypeInfo::unknown()),
                    })
                    .collect(),
            );
        }

        self.client.close_query().await.map_err(|error| {
            sqlx_core::Error::from(database_error_with_context(
                error,
                "failed to close the result set",
            ))
        })?;

        Ok(rows)
    }

    /// Runs a statement, discarding any result sets.
    pub(crate) async fn exec_sql(&mut self, sql: &str) -> Result<(), sqlx_core::Error> {
        self.drain_pending().await?;

        let options = self.execute_options();
        let mut result = self
            .client
            .execute(sql.to_owned(), options)
            .await
            .map_err(|error| {
                sqlx_core::Error::from(database_error_with_context(error, "query failed"))
            })?;

        while !matches!(result, StatementResult::End) {
            result = self.client.advance().await.map_err(|error| {
                sqlx_core::Error::from(database_error_with_context(
                    error,
                    "failed to advance past a result set",
                ))
            })?;
        }

        self.client.close_query().await.map_err(|error| {
            sqlx_core::Error::from(database_error_with_context(
                error,
                "failed to close the result set",
            ))
        })
    }

    /// Runs a statement and returns its first column of its first row as `i64`.
    pub(crate) async fn scalar_i64(
        &mut self,
        sql: &str,
    ) -> Result<Option<i64>, sqlx_core::Error> {
        let rows = self.query_rows(sql).await?;
        Ok(rows
            .first()
            .and_then(|row| row.first())
            .and_then(MssqlValue::as_i64))
    }

    /// Reads `(version, checksum)` pairs from the migrations table.
    pub(crate) async fn list_migrations(
        &mut self,
        sql: &str,
    ) -> Result<Vec<(i64, Vec<u8>)>, sqlx_core::Error> {
        let rows = self.query_rows(sql).await?;

        Ok(rows
            .into_iter()
            .map(|row| {
                let version = row.first().and_then(MssqlValue::as_i64).unwrap_or_default();
                let checksum = row
                    .get(1)
                    .and_then(MssqlValue::as_bytes)
                    .map(|bytes| bytes.into_owned())
                    .unwrap_or_default();

                (version, checksum)
            })
            .collect())
    }

    /// Runs a statement and a follow-up bookkeeping statement, in a transaction
    /// unless the migration opted out of one.
    pub(crate) async fn run_migration_pair(
        &mut self,
        first_sql: &str,
        second_sql: &str,
        no_tx: bool,
    ) -> Result<Duration, sqlx_core::Error> {
        let started = Instant::now();

        if no_tx {
            self.exec_sql(first_sql).await?;
            self.exec_sql(second_sql).await?;
            return Ok(started.elapsed());
        }

        self.begin_transaction().await?;

        let outcome = async {
            self.exec_sql(first_sql).await?;
            self.exec_sql(second_sql).await
        }
        .await;

        match outcome {
            Ok(()) => {
                self.commit_transaction().await?;
            }
            Err(error) => {
                // The original failure is what matters; a failed rollback just
                // leaves the connection for `drain_pending` to recover.
                let _ = self.rollback_transaction().await;
                return Err(error);
            }
        }

        Ok(started.elapsed())
    }
}

impl Connection for MssqlConnection {
    type Database = Mssql;
    type Options = MssqlConnectOptions;
    async fn close(self) -> Result<(), sqlx_core::Error> {
        let MssqlConnection { client, .. } = self;
        let mut client = client;

        // Coerced to a trait object for the same reason as `connect_with`: the
        // close chain is deep and the pool closes connections when it releases
        // them.
        let close: Pin<Box<dyn Future<Output = mssql_tds::core::TdsResult<()>> + Send + '_>> =
            Box::pin(client.close_connection());
        close.await.map_err(|error| {
            sqlx_core::Error::from(database_error_with_context(
                error,
                "failed to close the connection",
            ))
        })
    }

    async fn close_hard(self) -> Result<(), sqlx_core::Error> {
        // Dropping the client closes the transport without a graceful exchange.
        Ok(())
    }

    async fn ping(&mut self) -> Result<(), sqlx_core::Error> {
        // `execute_simple` is deep and `Pool::acquire` pings on every checkout,
        // so this chain otherwise reaches more callers than any other. Coerce
        // to a trait object so the concrete future type is erased rather than
        // just moved to the heap.
        let ping: Pin<Box<dyn Future<Output = Result<(), sqlx_core::Error>> + Send + '_>> =
            Box::pin(self.execute_simple("SELECT 1"));

        // `sqlx-core` calls this on the return path without its own deadline.
        // A peer that stopped reading must not keep the pool slot checked out.
        match tokio::time::timeout(PING_TIMEOUT, ping).await {
            Ok(result) => result,
            Err(_elapsed) => Err(sqlx_core::Error::from(database_error_with_context(
                TdsError::TimeoutError(TimeoutErrorType::String(format!(
                    "ping did not complete within {}s",
                    PING_TIMEOUT.as_secs()
                ))),
                "connection ping timed out",
            ))),
        }
    }

    fn begin(
        &mut self,
    ) -> impl Future<Output = Result<Transaction<'_, Self::Database>, sqlx_core::Error>> + Send + '_
    {
        Transaction::begin(self, None)
    }

    fn shrink_buffers(&mut self) {}

    async fn flush(&mut self) -> Result<(), sqlx_core::Error> {
        Ok(())
    }

    fn should_flush(&self) -> bool {
        false
    }

    fn cached_statements_size(&self) -> usize
    where
        Self::Database: sqlx_core::database::HasStatementCache,
    {
        // Statements are described on demand; nothing is cached here.
        0
    }

    async fn clear_cached_statements(&mut self) -> Result<(), sqlx_core::Error>
    where
        Self::Database: sqlx_core::database::HasStatementCache,
    {
        Ok(())
    }
}

impl<'c> Executor<'c> for &'c mut MssqlConnection {
    type Database = Mssql;

    fn fetch_many<'e, 'q, E>(
        self,
        mut query: E,
    ) -> BoxStream<'e, Result<Either<MssqlQueryResult, MssqlRow>, sqlx_core::Error>>
    where
        'c: 'e,
        E: Execute<'q, Self::Database>,
        'q: 'e,
        E: 'q,
    {
        // `Execute::sql` consumes the query, so arguments must be taken first.
        let arguments = query.take_arguments().map_err(sqlx_core::Error::Encode);
        let sql = query.sql();

        Box::pin(
            async_stream::try_stream! {
                let arguments = arguments?;

                // Recover from a previously abandoned stream or transaction
                // before sending anything new down the connection. A dropped
                // stream is cancelled with ATTENTION under a deadline rather
                // than drained unboundedly.
                self.drain_pending().await?;

                let options = self.execute_options();
                let MssqlConnection {
                    client,
                    needs_reset,
                    log_settings,
                    ..
                } = self;

                log_statement(log_settings, sql.as_str());

                let (rewritten_sql, params) = build_request(sql.as_str(), arguments)?;
                let started = Instant::now();

                let mut result = if params.is_empty() {
                    client.execute(rewritten_sql, options).await
                } else {
                    client.execute_sp_executesql(rewritten_sql, params, options).await
                }
                .map_err(|error| {
                    sqlx_core::Error::from(database_error_with_context(error, "query failed"))
                })?;

                // From here the result set may be left half-read if the caller
                // drops the stream, so the guard records that on the way out.
                let mut guard = ResetGuard::new(needs_reset);

                loop {
                    match result {
                        StatementResult::Rows => {
                            let metadata = client.get_metadata().clone();

                            let columns: Arc<[MssqlColumn]> = metadata
                                .iter()
                                .enumerate()
                                .map(|(ordinal, column)| {
                                    MssqlColumn::new(
                                        ordinal,
                                        column.column_name.clone(),
                                        MssqlTypeInfo::from_column_metadata(column),
                                        Some(column.is_nullable()),
                                    )
                                })
                                .collect::<Vec<_>>()
                                .into();

                            while let Some(values) = client.next_row().await.map_err(|error| {
                                sqlx_core::Error::from(database_error_with_context(
                                    error,
                                    "failed to read a row",
                                ))
                            })? {
                                let row_values = values
                                    .iter()
                                    .enumerate()
                                    .map(|(index, value)| match metadata.get(index) {
                                        Some(column) => MssqlValue::from_column_value(value, column),
                                        None => MssqlValue::null(MssqlTypeInfo::unknown()),
                                    })
                                    .collect();

                                yield Either::Right(MssqlRow::new_shared(
                                    columns.clone(),
                                    row_values,
                                ));
                            }

                            // A row-returning statement reports no affected-row
                            // count: TDS tags a SELECT's DONE count as SQLSELECT,
                            // which counts matched rather than changed rows.
                            yield Either::Left(MssqlQueryResult::new(0));
                        }
                        StatementResult::NoRows { rows_affected } => {
                            yield Either::Left(MssqlQueryResult::new(rows_affected.unwrap_or(0)));
                        }
                        StatementResult::End => break,
                    }

                    result = client.advance().await.map_err(|error| {
                        sqlx_core::Error::from(database_error_with_context(
                            error,
                            "failed to advance to the next result set",
                        ))
                    })?;
                }

                log_slow_statement(log_settings, started.elapsed(), sql.as_str());
                guard.disarm();
            }
            .boxed(),
        )
    }

    fn fetch_optional<'e, 'q, E>(
        self,
        query: E,
    ) -> BoxFuture<'e, Result<Option<MssqlRow>, sqlx_core::Error>>
    where
        'c: 'e,
        E: Execute<'q, Self::Database>,
        'q: 'e,
        E: 'q,
    {
        Box::pin(async move {
            let mut stream = self.fetch_many(query);

            while let Some(item) = stream.next().await {
                if let Either::Right(row) = item? {
                    return Ok(Some(row));
                }
            }

            Ok(None)
        })
    }

    fn prepare_with<'e>(
        self,
        sql: SqlStr,
        _parameters: &[MssqlTypeInfo],
    ) -> BoxFuture<'e, Result<MssqlStatement, sqlx_core::Error>>
    where
        'c: 'e,
    {
        Box::pin(async move {
            let described = self.describe_statement(sql.as_str()).await?;

            Ok(MssqlStatement::new(
                sql,
                described.columns,
                described.parameters,
            ))
        })
    }

    #[cfg(feature = "offline")]
    fn describe<'e>(
        self,
        sql: SqlStr,
    ) -> BoxFuture<'e, Result<sqlx_core::describe::Describe<Self::Database>, sqlx_core::Error>>
    where
        'c: 'e,
    {
        Box::pin(async move {
            let described = self.describe_statement(sql.as_str()).await?;
            let nullable = described.columns.iter().map(MssqlColumn::nullable).collect();

            Ok(sqlx_core::describe::Describe {
                columns: described.columns,
                parameters: described.parameters,
                nullable,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::command_timeout_secs;

    #[test]
    fn zero_command_timeout_means_unlimited() {
        assert_eq!(command_timeout_secs(Duration::ZERO), None);
    }

    #[test]
    fn sub_second_command_timeouts_round_up() {
        assert_eq!(command_timeout_secs(Duration::from_millis(1)), Some(1));
        assert_eq!(command_timeout_secs(Duration::from_millis(1500)), Some(2));
    }
}
