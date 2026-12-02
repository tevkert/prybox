//! The framework functions scripts call, through the engine's JSON bridge.
//!
//! Each binding takes JSON arguments, checks the session's mode with [`guard::check`], runs
//! against the application, and returns JSON. The JavaScript API in `engine/prelude.js` wraps
//! them in friendly globals such as `db`, `cache`, and `User`.

#[cfg(feature = "database")]
pub(crate) mod db;
mod events;
pub(crate) mod framework;
#[cfg(feature = "database")]
pub(crate) mod models;
#[cfg(feature = "database")]
mod pages;
pub(crate) mod queue;
#[cfg(feature = "redis")]
mod redis;
mod requests;
#[cfg(feature = "database")]
pub(crate) mod tables;

use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde_json::Value as Json;

use crate::engine::HostError;
use crate::guard::{self, Effect};
use crate::session::State;

/// Run the binding `name`.
pub(crate) async fn dispatch(state: Arc<State>, name: String, args: Vec<Json>) -> Result<Json, HostError> {
    let args = Args(args);
    match name.as_str() {
        #[cfg(feature = "database")]
        name if name.starts_with("db.") => db::call(&state, name, args).await,
        #[cfg(feature = "database")]
        name if name.starts_with("table.") => tables::call(&state, name, args).await,
        #[cfg(feature = "database")]
        name if name.starts_with("model.") => models::call(&state, name, args).await,
        #[cfg(feature = "database")]
        name if name.starts_with("query.") => pages::call(&state, name, args).await,
        name if name.starts_with("queue.") => queue::call(&state, name, args).await,
        name if name.starts_with("event.") || name.starts_with("notification.") => {
            events::call(&state, name, args).await
        }
        #[cfg(feature = "redis")]
        name if name.starts_with("redis.") => redis::call(&state, args).await,
        "fn" => custom_function(&state, args).await,
        "app.request" => requests::call(&state, args).await,
        _ => framework::call(&state, &name, args).await,
    }
}

async fn custom_function(state: &State, args: Args) -> Result<Json, HostError> {
    let name: String = args.get(0)?;
    let arguments: Vec<Json> = args.get_or(1, Vec::new())?;
    let entry = state
        .functions
        .get(&name)
        .ok_or_else(|| HostError::new(format!("no function `{name}` is registered")))?;

    let effect = if entry.read_only {
        Effect::Read
    } else {
        Effect::External
    };
    guard::check(
        state.mode(),
        effect,
        &format!(
            "calling `{name}` (if it only reads, mark it `#[prybox::expose(read_only)]` or register it with `with_read_fn`)"
        ),
    )?;

    let call = Arc::clone(&entry.call);
    let app = state.app.clone();
    state.in_transaction(call(app, arguments)).await.map_err(laravel_error)
}

/// A binding's JSON arguments.
pub(crate) struct Args(pub Vec<Json>);

impl Args {
    /// The argument at `index`, which must be present and of type `T`.
    pub fn get<T: DeserializeOwned>(&self, index: usize) -> Result<T, HostError> {
        let value = self.0.get(index).cloned().unwrap_or(Json::Null);
        serde_json::from_value(value)
            .map_err(|error| HostError::kind("TypeError", format!("argument {}: {error}", index + 1)))
    }

    /// The argument at `index`, or `default` when it's missing or `null`.
    pub fn get_or<T: DeserializeOwned>(&self, index: usize, default: T) -> Result<T, HostError> {
        match self.0.get(index) {
            None | Some(Json::Null) => Ok(default),
            Some(_) => self.get(index),
        }
    }

    /// The raw argument at `index`.
    pub fn raw(&self, index: usize) -> Json {
        self.0.get(index).cloned().unwrap_or(Json::Null)
    }
}

/// A Laravel error as a script sees it. Database errors name the SQL, not the bound values.
pub(crate) fn laravel_error(error: laravel::Error) -> HostError {
    if let Some(violation) = error.downcast_ref::<guard::ReadOnlyViolation>() {
        return HostError::kind("ReadOnlyError", violation.to_string());
    }
    if let Some(violation) = error.downcast_ref::<guard::DryRunViolation>() {
        return HostError::kind("DryRunError", violation.to_string());
    }
    let refused = error
        .downcast_ref::<guard::TransactionControl>()
        .map(ToString::to_string)
        .or_else(|| {
            error
                .downcast_ref::<guard::MultipleStatements>()
                .map(ToString::to_string)
        });
    if let Some(message) = refused {
        let kind = if guard::current() == Some(guard::Mode::DryRun) {
            "DryRunError"
        } else {
            "ReadOnlyError"
        };
        return HostError::kind(kind, message);
    }
    HostError::new(format!("{error:#}"))
}
