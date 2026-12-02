//! The database schema: its tables when a session starts, and each table's columns and key the
//! first time a script uses it.
//!
//! prybox reads the schema with Laravel's own inspector (`AnyConnection::schema()`), which queries
//! `sqlite_master`/`pragma_table_info` on SQLite, `information_schema` on MySQL and MariaDB, and
//! `pg_catalog` on PostgreSQL. The schema powers the table queries (`db.books`), checks column names
//! before a query runs, binds parameters with the right types, and feeds tab completion.

use serde::Serialize;

/// One column of a table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnInfo {
    /// The column's name.
    pub name: String,
    /// The database's name for the column type, such as `varchar(255)` or `integer`.
    #[serde(rename = "type")]
    pub type_name: String,
    /// Whether the column accepts NULL.
    pub nullable: bool,
    /// The column's default, as SQL.
    pub default: Option<String>,
    /// Whether the database assigns the column's value, as for an auto-incrementing key.
    pub auto_increment: bool,
    /// On SQLite, which keeps dates as text, whether this date-time column holds instants as
    /// laravel-rust writes them (`2026-12-02T19:06:49+00:00`) rather than as `2026-12-02 19:06:49`.
    /// `None` until a value shows which; always `Some(false)` on other databases.
    #[serde(skip)]
    pub holds_instants: Option<bool>,
}

/// The type [`ColumnInfo::bind_type`] gives a SQLite date-time column whose values are instants as
/// laravel-rust writes them (`2026-12-02T19:06:49+00:00`), so a script's date binds the same way.
pub(crate) const SQLITE_INSTANTS: &str = "TIMESTAMP WITH TIME ZONE";

impl ColumnInfo {
    /// The type to bind a script's value with: SQLite's date-time text in the format the column
    /// holds, and otherwise the column's own type.
    #[must_use]
    pub fn bind_type(&self) -> &str {
        if self.holds_instants == Some(true) {
            SQLITE_INSTANTS
        } else {
            &self.type_name
        }
    }
}

/// One table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TableInfo {
    /// The table's name.
    pub name: String,
    /// Where scripts find the table's query, such as `db.books`, when it was installed.
    pub proxy: Option<String>,
    /// The columns, in table order.
    pub columns: Vec<ColumnInfo>,
    /// The primary key's columns.
    pub primary_key: Vec<String>,
    /// Whether `columns` and `primary_key` were read. A session reads a table's details the first
    /// time a script uses it, so starting stays one query however many tables there are.
    #[serde(skip)]
    pub loaded: bool,
}

impl TableInfo {
    /// The column named `name`.
    #[must_use]
    pub fn column(&self, name: &str) -> Option<&ColumnInfo> {
        self.columns
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case(name))
    }

    /// The single-column primary key, defaulting to `id`.
    #[must_use]
    pub fn key(&self) -> &str {
        match self.primary_key.as_slice() {
            [key] => key,
            _ => "id",
        }
    }
}

/// The schema of one database connection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SchemaInfo {
    /// The driver, such as `SQLite`.
    pub driver: Option<String>,
    /// Every table, by name.
    pub tables: Vec<TableInfo>,
    /// Why introspection failed, when it did. The session still starts.
    pub error: Option<String>,
}

impl SchemaInfo {
    /// The table named `name`.
    #[must_use]
    pub fn table(&self, name: &str) -> Option<&TableInfo> {
        self.tables.iter().find(|table| table.name == name)
    }

    /// Every table name.
    #[must_use]
    pub fn table_names(&self) -> Vec<String> {
        self.tables.iter().map(|table| table.name.clone()).collect()
    }
}

/// Introspect a connection, the default one or the one named: its tables, by name.
///
/// A failure, such as an unreachable database, is recorded in [`SchemaInfo::error`] instead of
/// failing the session, so the console still starts for non-database work.
#[cfg(feature = "database")]
pub async fn introspect(connection: Option<&str>) -> SchemaInfo {
    match try_introspect(connection).await {
        Ok(schema) => schema,
        Err(error) => SchemaInfo {
            driver: None,
            tables: Vec::new(),
            error: Some(format!("{error:#}")),
        },
    }
}

#[cfg(feature = "database")]
fn connect(connection: Option<&str>) -> laravel::Result<laravel::db::AnyConnection> {
    match connection {
        Some(name) => laravel::db::connection(name),
        None => laravel::db::default_connection(),
    }
}

#[cfg(feature = "database")]
async fn try_introspect(connection: Option<&str>) -> laravel::Result<SchemaInfo> {
    let connection = connect(connection)?;
    let mut tables: Vec<TableInfo> = connection
        .schema()
        .tables()
        .await?
        .into_iter()
        .map(|table| TableInfo {
            name: table.name,
            proxy: None,
            columns: Vec::new(),
            primary_key: Vec::new(),
            loaded: false,
        })
        .collect();
    tables.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(SchemaInfo {
        driver: Some(connection.driver().to_string()),
        tables,
        error: None,
    })
}

/// One table's columns and primary key.
///
/// # Errors
///
/// Fails when the database can't be read.
#[cfg(feature = "database")]
pub async fn table_details(connection: Option<&str>, table: &str) -> laravel::Result<(Vec<ColumnInfo>, Vec<String>)> {
    let connection_name = connection;
    let connection = connect(connection)?;
    let sqlite = connection.driver() == laravel::db::Driver::Sqlite;
    let columns = connection
        .schema()
        .columns(table.to_owned())
        .await?
        .into_iter()
        .map(|column| {
            let kind = column.type_name.to_ascii_uppercase();
            let is_date_time = kind.contains("DATETIME") || kind.contains("TIMESTAMP");
            ColumnInfo {
                name: column.name,
                type_name: column.type_name,
                nullable: column.nullable,
                default: column.default,
                auto_increment: column.auto_increment,
                // Only SQLite keeps dates as text, in either format...
                holds_instants: (!(sqlite && is_date_time)).then_some(false),
            }
        })
        .collect::<Vec<_>>();
    let mut columns = columns;
    sample_instants(connection_name, table, &mut columns).await;
    let primary_key = connection
        .schema()
        .indexes(table.to_owned())
        .await?
        .into_iter()
        .find(|index| index.primary)
        .map(|index| index.columns)
        .unwrap_or_default();
    Ok((columns, primary_key))
}

/// Whether a column needs [`sample_instants`]: a SQLite date-time column whose format isn't
/// known yet.
#[must_use]
pub fn needs_sample(column: &ColumnInfo) -> bool {
    column.holds_instants.is_none()
}

/// Learn, from the newest row, whether each SQLite date-time column not known yet holds instants
/// as laravel-rust's models write them (`2026-12-02T19:06:49+00:00`), or civil date-times such
/// as SQL's `CURRENT_TIMESTAMP` writes. A column that row leaves NULL stays unknown, to be read
/// again next time; a script's text binds as written meanwhile, except text with an offset.
#[cfg(feature = "database")]
pub async fn sample_instants(connection: Option<&str>, table: &str, columns: &mut [ColumnInfo]) {
    use laravel::db::sqlx::AssertSqlSafe;

    let quote = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
    let unknown: Vec<usize> = (0..columns.len())
        .filter(|&index| needs_sample(&columns[index]))
        .collect();
    if unknown.is_empty() {
        return;
    }
    let Ok(connection) = connect(connection) else { return };
    let names: Vec<String> = unknown.iter().map(|&index| quote(&columns[index].name)).collect();
    // By rowid, so it reads one row rather than scanning a column that is mostly NULL...
    let sql = format!(
        "select {} from {} order by rowid desc limit 1",
        names.join(", "),
        quote(table)
    );
    let Ok(Some(row)) = connection.query(AssertSqlSafe(sql)).select_one().await else {
        return;
    };
    for (position, &index) in unknown.iter().enumerate() {
        if let Ok(Some(text)) = row.try_get::<Option<String>>(position) {
            columns[index].holds_instants =
                Some(text.contains('T') && text.parse::<laravel::time::Timestamp>().is_ok());
        }
    }
}
