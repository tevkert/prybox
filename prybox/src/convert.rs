//! Converting database rows to JSON, and JSON to bound query values.

use std::borrow::Cow;
use std::str::FromStr;

use laravel::db::sqlx::{Column as _, Row as _, TypeInfo as _, ValueRef as _};
use laravel::db::{AnyRow, Driver, Value};
use laravel::numeric::Decimal;
use laravel::str::Uuid;
use laravel::time::Timestamp;
use laravel::time::civil::{Date, DateTime, Time};
use serde_json::{Map, Number, Value as Json};

/// A row as a JSON object, keyed by column name in the query's column order.
///
/// # Errors
///
/// Fails when a column can't be read.
pub fn row_to_json(row: &AnyRow) -> laravel::Result<Json> {
    let mut object = Map::new();
    for (index, name) in row.column_names().into_iter().enumerate() {
        object.insert(name.to_owned(), column_to_json(row, index)?);
    }
    Ok(Json::Object(object))
}

/// Every row as a JSON object.
///
/// # Errors
///
/// Fails when a column can't be read.
pub fn rows_to_json(rows: &[AnyRow]) -> laravel::Result<Json> {
    rows.iter().map(row_to_json).collect::<laravel::Result<Vec<_>>>().map(Json::Array)
}

/// The value's type as the driver reports it, upper-cased, and the column's declared type.
fn raw_type(row: &AnyRow, index: usize) -> laravel::Result<Option<(String, String)>> {
    macro_rules! describe {
        ($row:expr) => {{
            let raw = $row.try_get_raw(index)?;
            if raw.is_null() {
                return Ok(None);
            }
            let value_type = raw.type_info().name().to_ascii_uppercase();
            let declared = $row.columns()[index].type_info().name().to_ascii_uppercase();
            Ok(Some((value_type, declared)))
        }};
    }

    match row {
        #[cfg(feature = "database-sqlite")]
        AnyRow::Sqlite(row) => describe!(row),
        #[cfg(feature = "database-mysql")]
        AnyRow::MySql(row) => describe!(row),
        #[cfg(feature = "database-postgres")]
        AnyRow::Postgres(row) => describe!(row),
        #[allow(unreachable_patterns)]
        _ => Err(laravel::Error::msg(
            "this database driver isn't enabled in prybox: enable prybox's matching `database-*` feature",
        )),
    }
}

/// One column's value as JSON.
fn column_to_json(row: &AnyRow, index: usize) -> laravel::Result<Json> {
    let Some((value_type, declared)) = raw_type(row, index)? else {
        return Ok(Json::Null);
    };

    // SQLite reports the stored value's class (INTEGER, REAL, TEXT, BLOB), so a column declared
    // BOOLEAN reads back as 0 or 1; the declared type makes it a boolean again...
    if declared.contains("BOOL") || value_type.contains("BOOL") {
        if let Ok(value) = row.try_get::<bool>(index) {
            return Ok(Json::Bool(value));
        }
    }

    let kind = value_type.as_str();
    let decoded = if kind.contains("INT") || kind == "YEAR" {
        if kind.contains("UNSIGNED") {
            row.try_get::<u64>(index).map(Json::from)
        } else {
            row.try_get::<i64>(index).map(Json::from)
        }
    } else if matches!(kind, "REAL" | "FLOAT" | "FLOAT4" | "FLOAT8" | "DOUBLE" | "DOUBLE PRECISION") {
        row.try_get::<f64>(index).map(float)
    } else if kind.contains("NUMERIC") || kind.contains("DECIMAL") {
        row.try_get::<Decimal>(index).map(|decimal| decimal_json(&decimal.to_string()))
    } else if kind.starts_with("JSON") {
        row.try_get::<Json>(index)
    } else if kind == "UUID" {
        row.try_get::<Uuid>(index).map(|uuid| Json::String(uuid.to_string()))
    } else if kind.contains("TIME") || kind.contains("DATE") {
        Ok(temporal(row, index))
    } else if kind.contains("BLOB") || kind.contains("BINARY") || kind == "BYTEA" {
        row.try_get::<Vec<u8>>(index).map(bytes)
    } else {
        row.try_get::<String>(index).map(Json::String)
    };

    let value = decoded.unwrap_or_else(|_| fallback(row, index, kind));
    // SQLite keeps dates as text; read an instant the way a model shows it, so a row and a
    // model print the same time the same way...
    if declared.contains("TIME") || declared.contains("DATE") {
        if let Json::String(text) = &value {
            if let Ok(instant) = text.parse::<Timestamp>() {
                return Ok(Json::String(instant.to_string()));
            }
        }
    }
    Ok(value)
}

fn float(value: f64) -> Json {
    Number::from_f64(value).map_or_else(|| Json::String(value.to_string()), Json::Number)
}

/// A decimal as a JSON number when a double holds it exactly enough, and as a string otherwise.
fn decimal_json(text: &str) -> Json {
    let digits = text.chars().filter(char::is_ascii_digit).count();
    match text.parse::<f64>() {
        Ok(value) if digits <= 15 => float(value),
        _ => Json::String(text.to_owned()),
    }
}

fn temporal(row: &AnyRow, index: usize) -> Json {
    if let Ok(value) = row.try_get::<Timestamp>(index) {
        return Json::String(value.to_string());
    }
    if let Ok(value) = row.try_get::<DateTime>(index) {
        return Json::String(value.to_string());
    }
    if let Ok(value) = row.try_get::<Date>(index) {
        return Json::String(value.to_string());
    }
    if let Ok(value) = row.try_get::<Time>(index) {
        return Json::String(value.to_string());
    }
    row.try_get::<String>(index).map_or(Json::Null, Json::String)
}

fn bytes(value: Vec<u8>) -> Json {
    match String::from_utf8(value) {
        Ok(text) => Json::String(text),
        Err(error) => {
            let hex: String = error.as_bytes().iter().map(|byte| format!("{byte:02x}")).collect();
            Json::String(format!("0x{hex}"))
        }
    }
}

fn fallback(row: &AnyRow, index: usize, kind: &str) -> Json {
    if let Ok(value) = row.try_get::<String>(index) {
        return Json::String(value);
    }
    if let Ok(value) = row.try_get::<i64>(index) {
        return Json::from(value);
    }
    if let Ok(value) = row.try_get::<f64>(index) {
        return float(value);
    }
    if let Ok(value) = row.try_get::<Vec<u8>>(index) {
        return bytes(value);
    }
    Json::String(format!("<unsupported {kind}>"))
}

/// A bound value as JSON, as `toSql()` shows a query's bindings.
#[must_use]
pub fn value_json(value: &Value<'_>) -> Json {
    match value {
        Value::Boolean(value) => Json::from(*value),
        Value::SmallInteger(value) => Json::from(*value),
        Value::Integer(value) => Json::from(*value),
        Value::BigInteger(value) => Json::from(*value),
        Value::UnsignedInteger(value) => Json::from(*value),
        Value::Real(value) => value.map_or(Json::Null, |n| float(f64::from(n))),
        Value::Double(value) => value.map_or(Json::Null, float),
        Value::Text(value) => value.as_ref().map_or(Json::Null, |text| Json::String(text.to_string())),
        Value::Binary(value) => value.as_ref().map_or(Json::Null, |bytes| self::bytes(bytes.to_vec())),
        Value::Date(value) => value.map_or(Json::Null, |v| Json::String(v.to_string())),
        Value::Time(value) => value.map_or(Json::Null, |v| Json::String(v.to_string())),
        Value::DateTime(value) => value.map_or(Json::Null, |v| Json::String(v.to_string())),
        Value::Timestamp(value) => value.map_or(Json::Null, |v| Json::String(v.to_string())),
        Value::Decimal(value) => value.as_ref().map_or(Json::Null, |v| Json::String(v.to_string())),
        Value::Uuid(value) => value.map_or(Json::Null, |v| Json::String(v.to_string())),
        Value::Ulid(value) => value.map_or(Json::Null, |v| Json::String(v.to_string())),
        other => Json::String(format!("{other:?}")),
    }
}

/// Bind a JSON value for a raw query, without knowing the column it goes to.
#[must_use]
pub fn bind(value: &Json) -> Value<'static> {
    match value {
        Json::Null => Value::Text(None),
        Json::Bool(value) => Value::Boolean(Some(*value)),
        Json::Number(number) => number_value(number),
        Json::String(text) => Value::Text(Some(Cow::Owned(text.clone()))),
        Json::Array(_) | Json::Object(_) => Value::json(value),
    }
}

fn number_value(number: &Number) -> Value<'static> {
    if let Some(value) = number.as_i64() {
        Value::BigInteger(Some(value))
    } else if let Some(value) = number.as_u64() {
        Value::UnsignedInteger(Some(value))
    } else {
        Value::Double(number.as_f64())
    }
}

/// Bind a JSON value for a column of type `column_type`, as introspection reported it.
///
/// PostgreSQL won't assign a text parameter to a `timestamp`, `uuid`, `jsonb`, or `numeric`
/// column, so on PostgreSQL strings are parsed into the column's type. Other drivers convert
/// text themselves, so their strings bind as text. NULL always binds with the column's type.
#[must_use]
pub fn bind_for_column(value: &Json, column_type: Option<&str>, driver: Driver) -> Value<'static> {
    let Some(column_type) = column_type.map(str::to_ascii_uppercase) else {
        return bind(value);
    };
    let kind = column_type.as_str();

    match value {
        Json::Null => typed_null(kind),
        Json::Bool(value) => Value::Boolean(Some(*value)),
        Json::Number(number) if kind.contains("BOOL") => Value::Boolean(Some(number.as_f64() != Some(0.0))),
        Json::Number(number) if is_decimal(kind) && driver == Driver::Postgres => {
            Decimal::from_str(&number.to_string()).map_or_else(|_| number_value(number), |d| Value::Decimal(Some(Cow::Owned(d))))
        }
        Json::Number(number) => number_value(number),
        // An integer too large for JavaScript arrives as its digits...
        Json::String(text) if kind.contains("INT") || kind.contains("SERIAL") => {
            text.parse::<i64>().map_or_else(|_| bind(value), |n| Value::BigInteger(Some(n)))
        }
        Json::String(text) if driver == Driver::Postgres => parse_for_postgres(text, kind),
        Json::String(text) => Value::Text(Some(Cow::Owned(text.clone()))),
        Json::Array(_) | Json::Object(_) => Value::json(value),
    }
}

fn is_decimal(kind: &str) -> bool {
    kind.contains("NUMERIC") || kind.contains("DECIMAL")
}

fn typed_null(kind: &str) -> Value<'static> {
    if kind.contains("BOOL") {
        Value::Boolean(None)
    } else if kind.contains("INT") || kind.contains("SERIAL") {
        Value::BigInteger(None)
    } else if kind.contains("REAL") || kind.contains("FLOAT") || kind.contains("DOUBLE") {
        Value::Double(None)
    } else if is_decimal(kind) {
        Value::Decimal(None)
    } else if kind.starts_with("JSON") {
        Value::Json(None)
    } else if kind == "UUID" {
        Value::Uuid(None)
    } else if kind.contains("TIMESTAMPTZ") || kind.contains("WITH TIME ZONE") {
        Value::Timestamp(None)
    } else if kind.contains("TIMESTAMP") || kind.contains("DATETIME") {
        Value::DateTime(None)
    } else if kind == "DATE" {
        Value::Date(None)
    } else if kind.starts_with("TIME") {
        Value::Time(None)
    } else if kind.contains("BLOB") || kind.contains("BINARY") || kind == "BYTEA" {
        Value::Binary(None)
    } else {
        Value::Text(None)
    }
}

fn parse_for_postgres(text: &str, kind: &str) -> Value<'static> {
    let parsed = if kind == "UUID" {
        Uuid::parse_str(text).ok().map(|uuid| Value::Uuid(Some(uuid)))
    } else if kind.starts_with("JSON") {
        Some(serde_json::from_str::<Json>(text).map_or_else(|_| Value::json(text), |json| Value::json(json)))
    } else if is_decimal(kind) {
        Decimal::from_str(text).ok().map(|decimal| Value::Decimal(Some(Cow::Owned(decimal))))
    } else if kind.contains("TIMESTAMPTZ") || kind.contains("WITH TIME ZONE") {
        parse_timestamp(text).map(|timestamp| Value::Timestamp(Some(timestamp)))
    } else if kind.contains("TIMESTAMP") {
        parse_datetime(text).map(|datetime| Value::DateTime(Some(datetime)))
    } else if kind == "DATE" {
        Date::from_str(text).ok().map(|date| Value::Date(Some(date)))
    } else if kind.starts_with("TIME") {
        Time::from_str(text).ok().map(|time| Value::Time(Some(time)))
    } else {
        None
    };

    parsed.unwrap_or_else(|| Value::Text(Some(Cow::Owned(text.to_owned()))))
}

/// An instant from RFC 3339 text, or from a date-time without an offset taken as UTC.
fn parse_timestamp(text: &str) -> Option<Timestamp> {
    Timestamp::from_str(text).ok().or_else(|| {
        parse_datetime(text)
            .and_then(|datetime| datetime.to_zoned_datetime(laravel::time::tz::TimeZone::UTC).ok())
            .map(|zoned| zoned.timestamp())
    })
}

/// A civil date-time, accepting `YYYY-MM-DD HH:MM:SS`, `YYYY-MM-DDTHH:MM:SS`, and a bare date.
fn parse_datetime(text: &str) -> Option<DateTime> {
    DateTime::from_str(text)
        .ok()
        .or_else(|| DateTime::from_str(&text.replacen(' ', "T", 1)).ok())
        .or_else(|| Timestamp::from_str(text).ok().map(|ts| ts.to_zoned_datetime(laravel::time::tz::TimeZone::UTC).datetime()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binds_untyped_values() {
        assert_eq!(bind(&Json::from(3)), Value::BigInteger(Some(3)));
        assert_eq!(bind(&Json::from(1.5)), Value::Double(Some(1.5)));
        assert_eq!(bind(&Json::Null), Value::Text(None));
        assert_eq!(bind(&Json::from("a")), Value::Text(Some(Cow::Owned("a".into()))));
    }

    #[test]
    fn binds_typed_nulls() {
        assert_eq!(bind_for_column(&Json::Null, Some("integer"), Driver::Sqlite), Value::BigInteger(None));
        assert_eq!(bind_for_column(&Json::Null, Some("timestamptz"), Driver::Postgres), Value::Timestamp(None));
        assert_eq!(bind_for_column(&Json::Null, Some("boolean"), Driver::Postgres), Value::Boolean(None));
    }

    #[test]
    fn parses_strings_for_postgres_columns() {
        let id = "67e55044-10b1-426f-9247-bb680e5fe0c8";
        assert!(matches!(bind_for_column(&Json::from(id), Some("uuid"), Driver::Postgres), Value::Uuid(Some(_))));
        assert!(matches!(bind_for_column(&Json::from(id), Some("uuid"), Driver::Sqlite), Value::Text(Some(_))));
        assert!(matches!(
            bind_for_column(&Json::from("2026-01-02 03:04:05"), Some("timestamptz"), Driver::Postgres),
            Value::Timestamp(Some(_))
        ));
        assert!(matches!(
            bind_for_column(&Json::from("2026-01-02T03:04:05Z"), Some("timestamp"), Driver::Postgres),
            Value::DateTime(Some(_))
        ));
        assert!(matches!(bind_for_column(&Json::from(1), Some("boolean"), Driver::Sqlite), Value::Boolean(Some(true))));
    }

    #[test]
    fn decimals_become_numbers_when_exact_enough() {
        assert_eq!(decimal_json("12.50"), Json::from(12.5));
        assert_eq!(decimal_json("12345678901234567890.1"), Json::from("12345678901234567890.1"));
    }
}

