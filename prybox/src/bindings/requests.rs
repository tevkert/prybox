//! `app.get("/api/books", { as: user })`: requests to the application's own routes, in-process.
//!
//! Requests go through Laravel's test client (`MakesHttpRequests`), which hands them to the
//! application's router without opening a socket: middleware, guards, and handlers all run, in
//! this task. Laravel runs each request in a context of its own, outside the session's database
//! transactions, so read-only and dry-run sessions refuse a request's writes rather than roll them
//! back. `as` signs the request in as a model's record, as `acting_as` does in a test.

use std::collections::BTreeMap;

use laravel::http::Method;
use laravel::testing::MakesHttpRequests as _;
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};

use super::Args;
#[cfg(feature = "database")]
use super::laravel_error;
use crate::engine::HostError;
use crate::guard::{self, Effect};
use crate::session::State;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Options {
    json: Option<Json>,
    form: Option<Json>,
    body: Option<String>,
    headers: BTreeMap<String, String>,
    cookies: BTreeMap<String, String>,
    follow: bool,
    /// `{ model, key }`, or `{ key }` for the app's one model that can sign in.
    user: Option<User>,
}

#[derive(Deserialize)]
#[cfg_attr(not(feature = "database"), allow(dead_code))]
struct User {
    model: Option<String>,
    key: Json,
}

pub(crate) async fn call(state: &State, args: Args) -> Result<Json, HostError> {
    let method: String = args.get(0)?;
    let uri: String = args.get(1)?;
    let options: Options = args.get_or(2, Options::default())?;
    let method = Method::from_bytes(method.to_uppercase().as_bytes())
        .map_err(|_| HostError::kind("TypeError", format!("`{method}` isn't an HTTP method")))?;

    // Reading routes is allowed in read-only and dry-run sessions, as HTTP means GET to be safe;
    // the database guard still refuses a handler's writes...
    let effect = if matches!(method, Method::GET | Method::HEAD | Method::OPTIONS) {
        Effect::Read
    } else {
        Effect::External
    };
    guard::check(state.mode(), effect, &format!("a {method} request to {uri}"))?;

    // The test request panics on a URI it can't parse; a script gets a TypeError instead...
    let mut built = None;
    if !crate::panic_guard::passes(|| built = Some(state.app.request(method.clone(), &uri))) {
        return Err(HostError::kind(
            "TypeError",
            format!("`{uri}` isn't a valid URI; encode spaces and other special characters, as in encodeURIComponent"),
        ));
    }
    let mut request = built.expect("built when it passed");
    if let Some(form) = &options.form {
        let flat = form
            .as_object()
            .is_some_and(|fields| fields.values().all(|value| !value.is_object() && !value.is_array()));
        if !flat {
            return Err(HostError::kind(
                "TypeError",
                "a form is an object of plain values, such as { name: \"Ada\", age: 36 }",
            ));
        }
    }
    for (name, value) in &options.cookies {
        request = request.cookie(name, value);
    }
    request = match (options.json, options.form, options.body) {
        (Some(json), _, _) => request.json(json),
        (None, Some(form), _) => request.form(form),
        (None, None, Some(body)) => request.body(body),
        (None, None, None) => request,
    };
    // After the body, whose own `Content-Type` and `Accept` a script's headers replace...
    for (name, value) in &options.headers {
        if laravel::http::header::HeaderName::from_bytes(name.as_bytes()).is_err()
            || laravel::http::HeaderValue::from_str(value).is_err()
        {
            return Err(HostError::kind("TypeError", format!("the header `{name}` isn't valid")));
        }
        request = request.header(name, value);
    }
    if options.follow {
        request = request.follow_redirects();
    }
    if let Some(user) = options.user {
        request = acting_as(state, request, user).await?;
    }

    // The request runs in a context of its own, outside the session's transactions: Laravel gives
    // each request a fresh one. The guards still see it, and refuse what a mode doesn't allow...
    let response = request.await;
    // A body that failed part way would panic when the response drops, unless acknowledged...
    let body_failed = crate::panic_guard::passes(|| {
        response.assert_body_failed();
    });

    let mut headers = Map::new();
    for (name, value) in response.headers() {
        let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
        match headers.get_mut(name.as_str()) {
            Some(Json::String(existing)) => {
                existing.push_str(", ");
                existing.push_str(&value);
            }
            _ => {
                headers.insert(name.as_str().to_owned(), Json::String(value));
            }
        }
    }
    let text = response.text();
    let is_json = response
        .header("content-type")
        .is_some_and(|kind| kind.contains("json"));
    let body = if is_json {
        serde_json::from_str(&text).unwrap_or(Json::String(text))
    } else {
        Json::String(text)
    };
    let status = response.status();

    Ok(json!({
        "status": status.as_u16(),
        "ok": status.is_success(),
        "headers": headers,
        "body": body,
        "error": response.error().map(|error| format!("{error:#}")),
        "redirect": response.header("location"),
        "bodyFailed": body_failed,
    }))
}

/// Sign `request` in as a user: a record of the model named, or of the app's one model that
/// can sign in.
#[cfg(feature = "database")]
async fn acting_as(
    state: &State,
    request: laravel::testing::TestRequest,
    user: User,
) -> Result<laravel::testing::TestRequest, HostError> {
    let ops = match &user.model {
        Some(name) => state
            .models
            .iter()
            .find(|ops| ops.name == name)
            .ok_or_else(|| HostError::new(format!("no model named `{name}`")))?,
        None => {
            let users: Vec<_> = state.models.iter().filter(|ops| (ops.authenticatable)()).collect();
            match users.as_slice() {
                [ops] => *ops,
                [] => {
                    return Err(HostError::new(
                        "no model can sign in: none implements `Authenticatable`",
                    ));
                }
                _ => {
                    let names: Vec<&str> = users.iter().map(|ops| ops.name).collect();
                    return Err(HostError::new(format!(
                        "several models can sign in ({}); pass a record as `as` to say which",
                        names.join(", ")
                    )));
                }
            }
        }
    };
    state.prepare_connection(ops.connection).await.map_err(laravel_error)?;
    state
        .in_transaction((ops.acting_as)(request, user.key))
        .await
        .map_err(laravel_error)
}

#[cfg(not(feature = "database"))]
async fn acting_as(
    _state: &State,
    _request: laravel::testing::TestRequest,
    _user: User,
) -> Result<laravel::testing::TestRequest, HostError> {
    Err(HostError::new(
        "signing a request in needs a database feature, for the user's model",
    ))
}
