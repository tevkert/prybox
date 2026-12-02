//! `db.query(..)`, `db.execute(..)`, `db.scalar(..)`, `db.transaction(..)`, and introspection.

use laravel::db::sqlx::AssertSqlSafe;
use laravel::db::{self, AnyQuery, Driver};
use serde_json::{Value as Json, json};

use super::{Args, laravel_error};
use crate::convert;
use crate::engine::HostError;
use crate::guard::{self, Effect};
use crate::session::State;

pub(crate) async fn call(state: &State, name: &str, args: Args) -> Result<Json, HostError> {
    // Every call names its connection first: `null` for the default one...
    let requested: Option<String> = args.get(0)?;
    let named = state.connection_key(requested.as_deref());
    let args = Args(args.0.into_iter().skip(1).collect());
    if name != "db.connections" {
        state
            .prepare_connection(named.as_deref())
            .await
            .map_err(laravel_error)?;
    }
    let connection = || match &named {
        Some(name) => db::connection(name).map_err(laravel_error),
        None => db::default_connection().map_err(laravel_error),
    };

    match name {
        "db.query" | "db.first" | "db.scalar" | "db.execute" => {
            let sql: String = args.get(0)?;
            let params: Vec<Json> = match args.raw(1) {
                Json::Null => Vec::new(),
                Json::Array(params) => params,
                other => vec![other],
            };

            if name == "db.execute" {
                guard::check(state.mode(), Effect::DatabaseWrite, "db.execute()")?;
            }

            let connection = connection()?;
            let query = prepare(&connection, &sql, &params)?;

            match name {
                "db.query" => {
                    let rows = state.in_transaction(query.select()).await.map_err(laravel_error)?;
                    convert::rows_to_json(&rows).map_err(laravel_error)
                }
                "db.first" => {
                    let row = state.in_transaction(query.select_one()).await.map_err(laravel_error)?;
                    row.map_or(Ok(Json::Null), |row| convert::row_to_json(&row).map_err(laravel_error))
                }
                "db.scalar" => {
                    let row = state.in_transaction(query.select_one()).await.map_err(laravel_error)?;
                    match row {
                        None => Ok(Json::Null),
                        Some(row) => {
                            let object = convert::row_to_json(&row).map_err(laravel_error)?;
                            Ok(object
                                .as_object()
                                .and_then(|o| o.values().next().cloned())
                                .unwrap_or(Json::Null))
                        }
                    }
                }
                _ => {
                    let result = state.in_transaction(query.statement()).await.map_err(laravel_error)?;
                    // It may have changed the schema, as `create table` does...
                    state.forget_schema(named.as_deref()).await;
                    Ok(json!({
                        "rowsAffected": result.rows_affected(),
                        "lastInsertId": result.last_insert_id().ok().flatten(),
                    }))
                }
            }
        }

        "db.begin" => {
            let connection = connection()?;
            let mut transactions = state.transactions.lock().await;
            let own = state.session_transactions.load(std::sync::atomic::Ordering::SeqCst);
            // Beginning inside an open transaction's scope creates a savepoint, on the level that
            // connection's queries run in...
            let transaction = match crate::session::scope_index(transactions.len(), own) {
                Some(index) => transactions[index].scope(async |_| connection.begin().await).await,
                None => connection.begin().await,
            }
            .map_err(laravel_error)?;
            transactions.push(transaction);
            Ok(json!(transactions.len()))
        }
        "db.commit" | "db.rollback" => {
            let mut transactions = state.transactions.lock().await;
            let own = state.session_transactions.load(std::sync::atomic::Ordering::SeqCst);
            if transactions.len() <= own {
                return Err(HostError::new("there's no open db.transaction() to finish"));
            }
            let transaction = transactions.pop().expect("checked above");
            if name == "db.commit" {
                transaction.commit().await.map_err(laravel_error)?;
            } else {
                transaction.rollback().await.map_err(laravel_error)?;
            }
            Ok(Json::Null)
        }

        "db.tables" => state.with_schema(named.as_deref(), |schema| match (&schema.error, &named) {
            (Some(error), Some(name)) => Err(HostError::new(format!(
                "can't read the `{name}` connection's schema: {error}"
            ))),
            _ => Ok(json!(schema.table_names())),
        }),
        "db.columns" => {
            let table: String = args.get(0)?;
            state
                .ensure_tables(named.as_deref(), std::slice::from_ref(&table))
                .await;
            state.with_schema(named.as_deref(), |schema| {
                let info = schema
                    .table(&table)
                    .ok_or_else(|| HostError::new(format!("no table named `{table}`")))?;
                Ok(serde_json::to_value(&info.columns)?)
            })
        }
        "db.driver" => Ok(json!(connection()?.driver().to_string())),
        "db.connections" => {
            let config = state.app.config();
            Ok(
                json!({ "default": config.database.default, "connections": config.database.connections.keys().collect::<Vec<_>>() }),
            )
        }

        other => Err(HostError::new(format!("unknown prybox function `{other}`"))),
    }
}

/// A raw query with `params` bound in order.
///
/// Scripts may write `?` placeholders on every driver. On PostgreSQL, which numbers its
/// placeholders, prybox rewrites `?` to `$1`, `$2`, ... when the count matches `params`.
fn prepare(connection: &db::AnyConnection, sql: &str, params: &[Json]) -> Result<AnyQuery<'static>, HostError> {
    let sql = if connection.driver() == Driver::Postgres {
        number_placeholders(sql, params.len())
    } else {
        sql.to_owned()
    };

    let mut query = connection.query(AssertSqlSafe(sql));
    for param in params {
        query = query.bind(convert::bind(param));
    }
    Ok(query)
}

/// Rewrite `?` placeholders outside strings and comments as `$1`, `$2`, ..., when there are
/// exactly `count` of them and the SQL doesn't number its own.
pub(crate) fn number_placeholders(sql: &str, count: usize) -> String {
    if count == 0 {
        return sql.to_owned();
    }

    let mut positions = Vec::new();
    let mut numbered = false;
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            quote @ (b'\'' | b'"') => {
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i < bytes.len() && !(bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/')) {
                    i += 1;
                }
                i += 1;
            }
            b'$' if bytes.get(i + 1).is_some_and(u8::is_ascii_digit) => numbered = true,
            b'?' => positions.push(i),
            _ => {}
        }
        i += 1;
    }

    if numbered || positions.len() != count {
        return sql.to_owned();
    }

    let mut out = String::with_capacity(sql.len() + count * 2);
    let mut copied = 0;
    for (n, position) in positions.into_iter().enumerate() {
        out.push_str(&sql[copied..position]);
        out.push_str(&format!("${}", n + 1));
        copied = position + 1;
    }
    out.push_str(&sql[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::number_placeholders;

    #[test]
    fn numbers_question_marks_for_postgres() {
        assert_eq!(
            number_placeholders("select * from t where a = ? and b = ?", 2),
            "select * from t where a = $1 and b = $2"
        );
        assert_eq!(
            number_placeholders("select '?' from t where a = ?", 1),
            "select '?' from t where a = $1"
        );
        assert_eq!(
            number_placeholders("select * from t where a = $1", 1),
            "select * from t where a = $1"
        );
        // A JSON `?` operator next to placeholders: counts don't match, so leave the SQL alone...
        assert_eq!(
            number_placeholders("select data ? 'k' from t where a = ?", 1),
            "select data ? 'k' from t where a = ?"
        );
        assert_eq!(
            number_placeholders("select * from items where price = '$10' and id = ?", 1),
            "select * from items where price = '$10' and id = $1"
        );
        assert_eq!(
            number_placeholders("select /* why? */ * from t where a = ?", 1),
            "select /* why? */ * from t where a = $1"
        );
    }
}
