//! The backend of the model globals, such as `User.where("email", e).first()`.
//!
//! A model query is compiled like a table query (the same column checks, value binding, and
//! injection safety), then run through the model: reads return the model's own JSON, and writes
//! go through its create and update builders, one model at a time, so its hooks and events run
//! and `PasswordHash` columns are hashed.

use serde_json::{Map, Value as Json, json};

use super::tables::{self, Spec};
use super::{Args, laravel_error};
use crate::engine::HostError;
use crate::guard::{self, Effect};
use crate::models::ModelOps;
use crate::session::State;

pub(super) async fn call(state: &State, name: &str, args: Args) -> Result<Json, HostError> {
    let spec_json = args.raw(0);
    let model_name = spec_json["model"].as_str().unwrap_or_default().to_owned();
    let ops: ModelOps = *state
        .models
        .iter()
        .find(|model| model.name == model_name)
        .ok_or_else(|| HostError::new(format!("no model named `{model_name}`")))?;
    if name == "model.call" {
        return call_method(state, &ops, &args).await;
    }
    let loads: crate::models::Loads = serde_json::from_value(spec_json.clone()).unwrap_or_default();
    let spec: Spec = serde_json::from_value(spec_json)?;
    state.prepare_connection(ops.connection).await.map_err(laravel_error)?;
    tables::prepare(state, &spec, Some(&ops)).await;
    let compiled = tables::compile(state, spec, Some(&ops))?;
    if compiled.selected || compiled.reshaped {
        return Err(HostError::new(format!(
            "a model query returns whole models, so it can't select columns, join, or group; use .pluck(..), or the `{}` table's proxy",
            ops.table
        )));
    }
    let constrained = compiled.constrained;
    let plan = compiled.plan;
    let mode = state.mode();

    match name {
        "model.get" => Ok(Json::Array(
            state
                .in_transaction((ops.get)(plan, loads))
                .await
                .map_err(laravel_error)?,
        )),
        "model.pluck" => {
            let column: String = args.get(1)?;
            if !ops.columns.contains(&column.as_str()) {
                return Err(HostError::new(format!(
                    "`{}` has no column `{column}`. Its columns: {}",
                    ops.name,
                    ops.columns.join(", ")
                )));
            }
            if ops.secret_columns.contains(&column.as_str()) {
                return Err(HostError::new(format!(
                    "`{}.{column}` is secret, so the model won't show it",
                    ops.name
                )));
            }
            // From the models, so a value is what the model holds (a boolean, not SQLite's `1`),
            // unless the model's JSON names the column otherwise...
            let models = state
                .in_transaction((ops.get)(plan.clone(), loads))
                .await
                .map_err(laravel_error)?;
            if models.first().is_none_or(|model| model.get(&column).is_some()) {
                return Ok(Json::Array(models.iter().map(|model| model[&column].clone()).collect()));
            }
            let rows = state.in_transaction((ops.rows)(plan)).await.map_err(laravel_error)?;
            Ok(Json::Array(
                rows.as_array()
                    .into_iter()
                    .flatten()
                    .map(|row| row[&column].clone())
                    .collect(),
            ))
        }
        "model.count" => Ok(json!(
            state.in_transaction((ops.count)(plan)).await.map_err(laravel_error)?
        )),
        "model.exists" => Ok(json!(
            state.in_transaction((ops.exists)(plan)).await.map_err(laravel_error)?
        )),
        "model.create" => {
            let values: Map<String, Json> = args.get(1)?;
            guard::check(mode, Effect::DatabaseWrite, &format!("creating a `{}`", ops.name))?;
            state.in_transaction((ops.create)(values)).await.map_err(laravel_error)
        }
        "model.factory" => {
            #[derive(serde::Deserialize, Default)]
            struct Plan {
                #[serde(default)]
                count: Option<usize>,
                #[serde(default)]
                states: Vec<String>,
                #[serde(default)]
                values: Map<String, Json>,
            }
            let plan: Plan = args.get_or(1, Plan::default())?;
            guard::check(
                mode,
                Effect::DatabaseWrite,
                &format!("creating `{}` models with its factory", ops.name),
            )?;
            Ok(Json::Array(
                state
                    .in_transaction((ops.factory)(plan.count, plan.states, plan.values))
                    .await
                    .map_err(laravel_error)?,
            ))
        }
        "model.update" => {
            let values: Map<String, Json> = args.get(1)?;
            let everything: bool = args.get_or(2, false)?;
            guard::check(mode, Effect::DatabaseWrite, &format!("updating `{}` models", ops.name))?;
            require_constraint(&ops, constrained || everything, "update", "updateAll")?;
            Ok(Json::Array(
                state
                    .in_transaction((ops.update)(plan, values))
                    .await
                    .map_err(laravel_error)?,
            ))
        }
        "model.delete" => {
            let everything: bool = args.get_or(1, false)?;
            guard::check(mode, Effect::DatabaseWrite, &format!("deleting `{}` models", ops.name))?;
            require_constraint(&ops, constrained || everything, "delete", "deleteAll")?;
            Ok(json!(
                state.in_transaction((ops.delete)(plan)).await.map_err(laravel_error)?
            ))
        }
        other => Err(HostError::new(format!("unknown prybox function `{other}`"))),
    }
}

fn require_constraint(ops: &ModelOps, constrained: bool, method: &str, alternative: &str) -> Result<(), HostError> {
    if constrained {
        return Ok(());
    }
    Err(HostError::new(format!(
        "refusing to {method} every `{}` without a where clause. Add .where(...), or call .{alternative}(...) to confirm",
        ops.name
    )))
}

/// The model that keeps `column` of `table` on `connection` secret, such as a `PasswordHash`, if
/// any. Names match as the database matches them, ignoring case.
pub(crate) fn secret_owner<'s>(
    state: &'s State,
    connection: Option<&str>,
    table: &str,
    column: &str,
) -> Option<&'s ModelOps> {
    let bare = column.rsplit('.').next().unwrap_or(column).trim();
    let connection = state.connection_key(connection);
    state.models.iter().find(|model| {
        model.table == table
            && state.connection_key(model.connection) == connection
            && model
                .secret_columns
                .iter()
                .any(|secret| secret.eq_ignore_ascii_case(bare))
    })
}

/// Refuse a table write to a column that a model keeps secret, such as a `PasswordHash`: through
/// the table, the value would be stored as given, unhashed.
pub(crate) fn check_secret_columns<'a>(
    state: &State,
    connection: Option<&str>,
    table: &str,
    columns: impl IntoIterator<Item = &'a String>,
) -> Result<(), HostError> {
    for column in columns {
        if let Some(model) = secret_owner(state, connection, table, column) {
            return Err(HostError::new(format!(
                "`{table}.{column}` is a secret column of the `{}` model (hashed or encrypted), so the raw table won't write it as plain text; use {}.create(..) or a {} record's .update(..)",
                model.name, model.name, model.name
            )));
        }
    }
    Ok(())
}

/// `user.fullName()` or `User.byEmail(..)`: one of the model's own methods, through the guards.
async fn call_method(state: &State, ops: &ModelOps, args: &Args) -> Result<Json, HostError> {
    let key = match args.raw(1) {
        Json::Null => None,
        key => Some(key),
    };
    let method: String = args.get(2)?;
    let arguments: Vec<Json> = args.get_or(3, Vec::new())?;
    let info = ops
        .methods
        .iter()
        .find(|info| info.name == method && info.on_record == key.is_some())
        .ok_or_else(|| HostError::new(format!("`{}` has no method `{method}` scripts can call", ops.name)))?;
    let effect = if info.read_only { Effect::Read } else { Effect::External };
    let action = format!(
        "calling `{}.{method}` (if it only reads, mark it `#[prybox::expose(read_only)]`)",
        if key.is_some() { "record" } else { ops.name }
    );
    guard::check(state.mode(), effect, &action)?;
    state.prepare_connection(ops.connection).await.map_err(laravel_error)?;
    let (value, record) = state
        .in_transaction((ops.call)(state.app.clone(), key, method, arguments))
        .await
        .map_err(laravel_error)?;
    Ok(json!({ "value": value, "record": record }))
}
