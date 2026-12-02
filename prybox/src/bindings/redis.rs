//! `redis.command(..)`: raw Redis commands on the default connection.

use laravel::redis::client::{self, Value};
use serde_json::{Map, Value as Json};

use super::{Args, laravel_error};
use crate::engine::HostError;
use crate::guard::{self, Effect};
use crate::session::State;

/// Commands that only read, which read-only and dry-run sessions may run.
const READ_COMMANDS: &[&str] = &[
    "GET",
    "MGET",
    "EXISTS",
    "TTL",
    "PTTL",
    "TYPE",
    "STRLEN",
    "GETRANGE",
    "KEYS",
    "SCAN",
    "HGET",
    "HMGET",
    "HGETALL",
    "HKEYS",
    "HVALS",
    "HLEN",
    "HEXISTS",
    "HSCAN",
    "LRANGE",
    "LLEN",
    "LINDEX",
    "SMEMBERS",
    "SISMEMBER",
    "SCARD",
    "SSCAN",
    "ZRANGE",
    "ZRANGEBYSCORE",
    "ZREVRANGE",
    "ZSCORE",
    "ZCARD",
    "ZCOUNT",
    "ZRANK",
    "ZSCAN",
    "PING",
    "INFO",
    "DBSIZE",
    "TIME",
    "MEMORY",
    "OBJECT",
    "XRANGE",
    "XLEN",
    "XINFO",
    "PFCOUNT",
    "BITCOUNT",
    "GETBIT",
];

pub(super) async fn call(state: &State, args: Args) -> Result<Json, HostError> {
    let command: String = args.get(0)?;
    let arguments: Vec<String> = args.get_or(1, Vec::new())?;
    let name = command.to_ascii_uppercase();

    let effect = if READ_COMMANDS.contains(&name.as_str()) {
        Effect::Read
    } else {
        Effect::External
    };
    guard::check(state.mode(), effect, &format!("redis {name}"))?;

    let mut connection = laravel::redis::default_connection().map_err(laravel_error)?;
    let mut cmd = client::cmd(&name);
    for argument in &arguments {
        cmd.arg(argument);
    }
    let value: Value = cmd
        .query_async(&mut connection)
        .await
        .map_err(|error| HostError::new(error.to_string()))?;
    Ok(to_json(value))
}

fn to_json(value: Value) -> Json {
    match value {
        Value::Nil => Json::Null,
        Value::Int(n) => Json::from(n),
        Value::BulkString(bytes) => Json::String(String::from_utf8_lossy(&bytes).into_owned()),
        Value::SimpleString(text) => Json::String(text),
        Value::Okay => Json::String("OK".into()),
        Value::Array(items) | Value::Set(items) => Json::Array(items.into_iter().map(to_json).collect()),
        Value::Map(pairs) => {
            let mut object = Map::new();
            for (key, value) in pairs {
                let key = match to_json(key) {
                    Json::String(key) => key,
                    other => other.to_string(),
                };
                object.insert(key, to_json(value));
            }
            Json::Object(object)
        }
        Value::Double(n) => serde_json::Number::from_f64(n).map_or(Json::Null, Json::Number),
        Value::Boolean(b) => Json::Bool(b),
        other => Json::String(format!("{other:?}")),
    }
}
