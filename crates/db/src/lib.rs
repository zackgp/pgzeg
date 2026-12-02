//! PostgreSQL access for pgzed, independent of the UI.
//!
//! GPUI drives its own executor, while `tokio-postgres` needs a Tokio reactor.
//! Every async method here runs its work on a process-wide Tokio runtime and
//! returns a future that only awaits the `JoinHandle`, so callers can await it
//! from any executor, including GPUI's `cx.spawn`.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context as _, Result};
use tokio::runtime::Runtime;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, Config, NoTls, SimpleQueryMessage};

/// Bounds how long an unreachable host can stall a connect attempt.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .thread_name("pgzed-db")
        .enable_all()
        .build()
        .expect("failed to start the database runtime")
});

async fn on_runtime<T, F>(work: F) -> Result<T>
where
    F: Future<Output = Result<T>> + Send + 'static,
    T: Send + 'static,
{
    RUNTIME
        .spawn(work)
        .await
        .context("database task panicked")?
}

/// A live connection. Cheap to clone; clones share one session.
#[derive(Clone)]
pub struct Connection {
    client: Arc<Client>,
}

/// Everything needed to open a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectOptions {
    /// Host name, IP address, or a Unix socket directory such as `/tmp`.
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Empty means no password is sent.
    pub password: String,
    /// `None` uses the server default: a database named after the user.
    pub database: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    pub schema: String,
    pub name: String,
    pub is_view: bool,
}

impl TableRef {
    /// `"schema"."name"`, safe to splice into SQL.
    pub fn qualified_name(&self) -> String {
        format!("{}.{}", quote_ident(&self.schema), quote_ident(&self.name))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnInfo {
    pub name: String,
    /// SQL type as `format_type` prints it, e.g. `character varying(40)`;
    /// already quoted where needed, so it can be spliced into a cast.
    pub data_type: String,
}

/// The last result set of a query, every value in PostgreSQL text format.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub rows_affected: Option<u64>,
}

impl Connection {
    pub async fn connect(options: &ConnectOptions) -> Result<Self> {
        let mut config = Config::new();
        config
            .host(&options.host)
            .port(options.port)
            .user(&options.user)
            .connect_timeout(CONNECT_TIMEOUT);
        if !options.password.is_empty() {
            config.password(&options.password);
        }
        if let Some(database) = &options.database {
            config.dbname(database);
        }
        on_runtime(async move {
            let (client, connection) = config.connect(NoTls).await?;
            tokio::spawn(connection);
            Ok(Self {
                client: Arc::new(client),
            })
        })
        .await
    }

    /// User schemas the current role may use, sorted by name. System schemas
    /// (`pg_*`, `information_schema`) are left out.
    pub async fn schemas(&self) -> Result<Vec<String>> {
        let client = self.client.clone();
        on_runtime(async move {
            let rows = client
                .query(
                    "SELECT nspname::text FROM pg_catalog.pg_namespace \
                     WHERE nspname <> 'information_schema' \
                       AND nspname NOT LIKE 'pg\\_%' \
                       AND has_schema_privilege(oid, 'USAGE') \
                     ORDER BY 1",
                    &[],
                )
                .await?;
            Ok(rows.iter().map(|row| row.get(0)).collect())
        })
        .await
    }

    /// Tables and views in `schema`, sorted by name.
    pub async fn tables(&self, schema: &str) -> Result<Vec<TableRef>> {
        let client = self.client.clone();
        let schema = schema.to_owned();
        on_runtime(async move {
            let rows = client
                .query(
                    "SELECT table_name::text, table_type = 'VIEW' \
                     FROM information_schema.tables \
                     WHERE table_schema = $1 \
                     ORDER BY 1",
                    &[&schema],
                )
                .await?;
            Ok(rows
                .iter()
                .map(|row| TableRef {
                    schema: schema.clone(),
                    name: row.get(0),
                    is_view: row.get(1),
                })
                .collect())
        })
        .await
    }

    /// Runs `sql` through the simple query protocol, so any statement works and
    /// values come back as text regardless of type.
    pub async fn query(&self, sql: impl Into<String>) -> Result<QueryResult> {
        let client = self.client.clone();
        let sql = sql.into();
        on_runtime(async move {
            let mut result = QueryResult::default();
            for message in client.simple_query(&sql).await? {
                match message {
                    SimpleQueryMessage::RowDescription(columns) => {
                        result = QueryResult {
                            columns: columns.iter().map(|c| c.name().to_owned()).collect(),
                            ..QueryResult::default()
                        };
                    }
                    SimpleQueryMessage::Row(row) => result.rows.push(
                        (0..row.len())
                            .map(|i| row.get(i).map(str::to_owned))
                            .collect(),
                    ),
                    SimpleQueryMessage::CommandComplete(n) => result.rows_affected = Some(n),
                    _ => {}
                }
            }
            Ok(result)
        })
        .await
    }

    /// Primary key columns of `table` in key order; empty for views and
    /// tables without a primary key.
    pub async fn primary_key(&self, table: &TableRef) -> Result<Vec<String>> {
        let client = self.client.clone();
        let name = table.qualified_name();
        on_runtime(async move {
            let rows = client
                .query(
                    "SELECT a.attname::text \
                     FROM pg_catalog.pg_index i \
                     JOIN pg_catalog.pg_attribute a \
                       ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) \
                     WHERE i.indrelid = $1::text::regclass AND i.indisprimary \
                     ORDER BY array_position(i.indkey::int2[], a.attnum)",
                    &[&name],
                )
                .await?;
            Ok(rows.iter().map(|row| row.get(0)).collect())
        })
        .await
    }

    pub async fn count_rows(&self, table: &TableRef) -> Result<u64> {
        let client = self.client.clone();
        let sql = format!("SELECT count(*) FROM {}", table.qualified_name());
        on_runtime(async move {
            let count: i64 = client.query_one(&sql, &[]).await?.get(0);
            Ok(count.try_into()?)
        })
        .await
    }

    /// One page of `table`. Ordering by `order_by` (normally the primary key)
    /// keeps pages stable; without it PostgreSQL guarantees no order.
    pub async fn table_page(
        &self,
        table: &TableRef,
        order_by: &[String],
        offset: u64,
        limit: u64,
    ) -> Result<QueryResult> {
        let mut sql = format!("SELECT * FROM {}", table.qualified_name());
        for (i, column) in order_by.iter().enumerate() {
            sql.push_str(if i == 0 { " ORDER BY " } else { ", " });
            sql.push_str(&quote_ident(column));
        }
        sql.push_str(&format!(" LIMIT {limit} OFFSET {offset}"));
        self.query(sql).await
    }

    /// Columns of `table` in definition order, which is also `SELECT *` order.
    pub async fn columns(&self, table: &TableRef) -> Result<Vec<ColumnInfo>> {
        let client = self.client.clone();
        let name = table.qualified_name();
        on_runtime(async move {
            let rows = client
                .query(
                    "SELECT attname::text, format_type(atttypid, atttypmod) \
                     FROM pg_catalog.pg_attribute \
                     WHERE attrelid = $1::text::regclass AND attnum > 0 AND NOT attisdropped \
                     ORDER BY attnum",
                    &[&name],
                )
                .await?;
            Ok(rows
                .iter()
                .map(|row| ColumnInfo {
                    name: row.get(0),
                    data_type: row.get(1),
                })
                .collect())
        })
        .await
    }

    /// Sets `changes` (column index, new value; `None` is NULL) on the row
    /// whose `key` columns hold the given values, then returns that row with
    /// every column as text. `Ok(None)` when no row matched the key.
    ///
    /// Values travel as text parameters cast to each column's type, so they
    /// are parsed exactly as PostgreSQL parses literals and never spliced
    /// into the SQL.
    pub async fn update_row(
        &self,
        table: &TableRef,
        columns: &[ColumnInfo],
        key: &[(usize, String)],
        changes: &[(usize, Option<String>)],
    ) -> Result<Option<Vec<Option<String>>>> {
        let cast = |ix: usize, param: usize| {
            let column = &columns[ix];
            format!(
                "{} = ${param}::text::{}",
                quote_ident(&column.name),
                column.data_type
            )
        };
        let set: Vec<String> = changes
            .iter()
            .enumerate()
            .map(|(i, (ix, _))| cast(*ix, i + 1))
            .collect();
        let filter: Vec<String> = key
            .iter()
            .enumerate()
            .map(|(i, (ix, _))| cast(*ix, changes.len() + i + 1))
            .collect();
        let returning: Vec<String> = columns
            .iter()
            .map(|column| format!("{}::text", quote_ident(&column.name)))
            .collect();
        let sql = format!(
            "UPDATE {} SET {} WHERE {} RETURNING {}",
            table.qualified_name(),
            set.join(", "),
            filter.join(" AND "),
            returning.join(", ")
        );
        let values: Vec<Option<String>> = changes
            .iter()
            .map(|(_, value)| value.clone())
            .chain(key.iter().map(|(_, value)| Some(value.clone())))
            .collect();
        let client = self.client.clone();
        let width = columns.len();
        on_runtime(async move {
            let params: Vec<&(dyn ToSql + Sync)> =
                values.iter().map(|v| v as &(dyn ToSql + Sync)).collect();
            let row = client.query_opt(&sql, &params).await?;
            Ok(row.map(|row| (0..width).map(|i| row.get(i)).collect()))
        })
        .await
    }
}

pub fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_ident_escapes_embedded_quotes() {
        assert_eq!(quote_ident(r#"we"ird"#), r#""we""ird""#);
    }
}
