//! Cache, config, routes, artisan, crypt, hash, storage, HTTP, and `sleep`.

use std::ffi::OsString;
use std::time::Duration;

use laravel::time::SignedDuration;
use serde_json::{Map, Value as Json, json};

use super::{Args, laravel_error};
use crate::engine::HostError;
use crate::guard::{self, Effect};
use crate::session::State;

pub(super) async fn call(state: &State, name: &str, args: Args) -> Result<Json, HostError> {
    let mode = state.mode();
    match name {
        "meta.functions" => Ok(serde_json::to_value(&state.function_info)?),
        "meta.models" => Ok(models_json(state)),
        "meta.describe" => Ok(describe(state)),
        "meta.mode" => Ok(json!(state.mode())),
        "clock" => {
            // Milliseconds on a monotonic clock, for `timeit`...
            static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
            Ok(json!(
                EPOCH.get_or_init(std::time::Instant::now).elapsed().as_secs_f64() * 1000.0
            ))
        }
        "sleep" => {
            let millis: f64 = args.get_or(0, 0.0)?;
            // `sleep(Infinity)` sleeps until the timeout, as long as a Duration goes...
            tokio::time::sleep(Duration::try_from_secs_f64(millis.max(0.0) / 1000.0).unwrap_or(Duration::MAX)).await;
            Ok(Json::Null)
        }

        // -- cache ---------------------------------------------------------------------------
        "cache.get" | "cache.has" | "cache.put" | "cache.forget" => {
            let store: Option<String> = args.get_or(0, None)?;
            let key: String = args.get(1)?;
            let repository = match &store {
                Some(store) => laravel::cache::store(store).map_err(laravel_error)?,
                None => laravel::cache::store(&laravel::config().cache.default).map_err(laravel_error)?,
            };
            match name {
                // The database store deletes an expired entry as it reads it, which read-only mode
                // refuses: that entry is a miss either way...
                "cache.get" => {
                    let value: Option<Json> = expired_as_miss(state.in_transaction(repository.get(&key)).await)?;
                    Ok(value.unwrap_or(Json::Null))
                }
                "cache.has" => Ok(Json::Bool(expired_as_miss(
                    state.in_transaction(repository.has(&key)).await,
                )?)),
                "cache.put" => {
                    guard::check(mode, Effect::External, &format!("cache.put(\"{key}\")"))?;
                    let value = args.raw(2);
                    let seconds: i64 = args.get_or(3, 3600)?;
                    state
                        .in_transaction(repository.put(&key, value, SignedDuration::from_secs(seconds)))
                        .await
                        .map_err(laravel_error)?;
                    Ok(Json::Bool(true))
                }
                _ => {
                    guard::check(mode, Effect::External, &format!("cache.forget(\"{key}\")"))?;
                    Ok(Json::Bool(
                        state
                            .in_transaction(repository.forget(&key))
                            .await
                            .map_err(laravel_error)?,
                    ))
                }
            }
        }

        // -- config & routes -----------------------------------------------------------------
        "config" => {
            let key: Option<String> = args.get_or(0, None)?;
            config_value(state, key.as_deref())
        }
        "routes" => Ok(Json::Array(
            state
                .app
                .routes()
                .iter()
                .map(|route| {
                    json!({
                        "methods": route.methods,
                        "uri": route.uri,
                        "domain": route.domain,
                        "handler": route.handler,
                        "middleware": route.middleware,
                    })
                })
                .collect(),
        )),

        // -- artisan -------------------------------------------------------------------------
        "artisan" => artisan(state, args.raw(0)).await,

        // -- crypt & hash --------------------------------------------------------------------
        "crypt.encrypt" => Ok(Json::String(
            laravel::crypt::encrypt(args.raw(0)).map_err(laravel_error)?,
        )),
        "crypt.decrypt" => {
            let payload: String = args.get(0)?;
            laravel::crypt::decrypt::<Json>(&payload)
                .or_else(|_| laravel::crypt::decrypt_string(&payload).map(Json::String))
                .map_err(laravel_error)
        }
        "crypt.encryptString" => {
            let value: String = args.get(0)?;
            Ok(Json::String(
                laravel::crypt::encrypt_string(&value).map_err(laravel_error)?,
            ))
        }
        "crypt.decryptString" => {
            let payload: String = args.get(0)?;
            Ok(Json::String(
                laravel::crypt::decrypt_string(&payload).map_err(laravel_error)?,
            ))
        }
        "hash.make" => {
            let password: String = args.get(0)?;
            let hash = laravel::hash::make(&password).await.map_err(laravel_error)?;
            Ok(Json::String(hash.0))
        }
        "hash.check" => {
            let password: String = args.get(0)?;
            let hashed: String = args.get(1)?;
            Ok(Json::Bool(laravel::hash::check(&password, &hashed).await))
        }
        "hash.needsRehash" => {
            let hashed: String = args.get(0)?;
            Ok(Json::Bool(laravel::hash::needs_rehash(&hashed)))
        }

        // -- storage -------------------------------------------------------------------------
        "storage.get" | "storage.put" | "storage.exists" | "storage.delete" | "storage.files" => {
            let disk_name: Option<String> = args.get_or(0, None)?;
            let path: String = args.get(1)?;
            let disk = match &disk_name {
                Some(name) => laravel::storage::disk(name),
                None => laravel::storage::default_disk(),
            }
            .map_err(laravel_error)?;
            match name {
                "storage.get" => {
                    let bytes = disk.get(&path).await.map_err(laravel_error)?;
                    Ok(Json::String(String::from_utf8_lossy(&bytes).into_owned()))
                }
                "storage.exists" => Ok(Json::Bool(disk.exists(&path).await.map_err(laravel_error)?)),
                "storage.put" => {
                    guard::check(mode, Effect::External, &format!("storage.put(\"{path}\")"))?;
                    let contents: String = args.get(2)?;
                    disk.put(&path, contents).await.map_err(laravel_error)?;
                    Ok(Json::Bool(true))
                }
                "storage.delete" => {
                    guard::check(mode, Effect::External, &format!("storage.delete(\"{path}\")"))?;
                    disk.delete(&path).await.map_err(laravel_error)?;
                    Ok(Json::Bool(true))
                }
                _ => {
                    use futures_util::TryStreamExt as _;
                    let files: Vec<String> = disk.files(&path).try_collect().await.map_err(laravel_error)?;
                    Ok(json!(files))
                }
            }
        }

        // -- http ----------------------------------------------------------------------------
        "http.request" => http(mode, args).await,

        other => Err(HostError::new(format!("unknown prybox function `{other}`"))),
    }
}

/// `config(key)`: the application's configuration, as a tree such as `config("database.default")`
/// or `config("cache")` reads.
///
/// Each framework section comes from its `Debug` output, where Laravel hides secrets (the app
/// key, connection URLs, credentials) as `[redacted]`. The app's own sections, which
/// `prybox::discover!()` finds, hide fields whose names look secret, as `api_key` does. Values
/// added with `with_config_value` sit at their dotted keys.
fn config_value(state: &State, key: Option<&str>) -> Result<Json, HostError> {
    let config = state.app.config();
    let mut tree = Map::new();

    let framework = |debug: String| {
        let mut json = crate::debug_json::parse(&debug).unwrap_or(Json::String(debug));
        crate::debug_json::scrub_urls(&mut json);
        json
    };
    macro_rules! sections {
        ($($field:ident),* $(,)?) => {
            $( tree.insert(stringify!($field).to_owned(), framework(format!("{:?}", config.$field))); )*
        };
    }
    sections!(
        app,
        broadcasting,
        cache,
        cloud,
        cors,
        features,
        filesystems,
        hashing,
        logging,
        mail,
        queue,
        redis,
        reverb,
        server,
        session,
        slack,
        sms,
        social,
        workflow,
    );
    #[cfg(feature = "database")]
    sections!(database);
    // The environment's name, as `APP_ENV` gives it, rather than its variant's...
    if let Some(Json::Object(app)) = tree.get_mut("app") {
        app.insert("env".to_owned(), json!(config.app.env.as_str()));
    }

    for section in crate::events::config_sections() {
        if let Some(debug) = (section.read)(&config) {
            // The app's own section hides secrets by its fields' names, so one prybox can't read
            // field by field is hidden whole rather than shown as written...
            let json = match crate::debug_json::parse(&debug) {
                Some(mut json) => {
                    crate::debug_json::redact(&mut json);
                    json
                }
                None => Json::String(
                    "[hidden: prybox couldn't read this section's fields, so it can't tell which are secret]".into(),
                ),
            };
            tree.insert(section.name.to_owned(), json);
        }
    }
    for (name, value) in &state.config.config_values {
        insert_path(&mut tree, name, value(&config));
    }

    let Some(key) = key else { return Ok(Json::Object(tree)) };
    let mut node = &Json::Object(tree);
    let mut walked = Vec::new();
    for part in key.split('.') {
        match node.get(part) {
            Some(next) => {
                node = next;
                walked.push(part);
            }
            None => {
                let here = if walked.is_empty() {
                    "the configuration".to_owned()
                } else {
                    format!("`{}`", walked.join("."))
                };
                let keys: Vec<&String> = node
                    .as_object()
                    .map(|fields| fields.keys().collect())
                    .unwrap_or_default();
                return Err(HostError::new(format!(
                    "config(\"{key}\"): {here} has no `{part}`{}",
                    if keys.is_empty() {
                        String::new()
                    } else {
                        format!(
                            ". It has: {}",
                            keys.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(", ")
                        )
                    }
                )));
            }
        }
    }
    Ok(node.clone())
}

/// Put `value` at a dotted key, such as `demo.greeting`, making the objects on the way.
fn insert_path(tree: &mut Map<String, Json>, key: &str, value: Json) {
    match key.split_once('.') {
        None => {
            tree.insert(key.to_owned(), value);
        }
        Some((first, rest)) => {
            let child = tree.entry(first.to_owned()).or_insert_with(|| Json::Object(Map::new()));
            if !child.is_object() {
                *child = Json::Object(Map::new());
            }
            if let Json::Object(child) = child {
                insert_path(child, rest, value);
            }
        }
    }
}

/// `artisan(command)`: run another console command in-process and capture its output.
async fn artisan(state: &State, command: Json) -> Result<Json, HostError> {
    use laravel::testing::MakesConsoleRequests as _;

    let arguments: Vec<String> = match command {
        Json::String(line) => split_command_line(&line)?,
        Json::Array(parts) => parts
            .into_iter()
            .map(|part| part.as_str().map_or_else(|| part.to_string(), str::to_owned))
            .collect(),
        _ => {
            return Err(HostError::kind(
                "TypeError",
                "artisan() takes a command line or an array of arguments",
            ));
        }
    };
    let Some(name) = arguments.first() else {
        return Err(HostError::kind("TypeError", "artisan() needs a command name"));
    };
    if name == &state.config.command_name || name == "serve" {
        return Err(HostError::new(format!(
            "artisan(\"{name}\") can't run from inside prybox"
        )));
    }

    // The command runs in its own application context, outside this session's transaction...
    guard::check(state.mode(), Effect::External, &format!("artisan(\"{name}\")"))?;

    let result = state.app.command_args(arguments.iter().map(OsString::from)).await;
    Ok(json!({
        "exitCode": result.exit_code(),
        "output": result.output(),
        "errorOutput": result.error_output(),
    }))
}

/// Split a command line the way a shell would, without running one.
fn split_command_line(line: &str) -> Result<Vec<String>, HostError> {
    let mut arguments = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    let mut chars = line.chars();

    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') | (None, '\\') => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            (Some(_), c) => current.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                started = true;
            }
            (None, c) if c.is_whitespace() => {
                if started || !current.is_empty() {
                    arguments.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            (None, c) => current.push(c),
        }
    }
    if quote.is_some() {
        return Err(HostError::kind("SyntaxError", format!("unmatched quote in `{line}`")));
    }
    if started || !current.is_empty() {
        arguments.push(current);
    }
    Ok(arguments)
}

async fn http(mode: guard::Mode, args: Args) -> Result<Json, HostError> {
    use laravel::http::client;

    let method: String = args.get(0)?;
    let url: String = args.get(1)?;
    let body = args.raw(2);
    let headers: Map<String, Json> = args.get_or(3, Map::new())?;

    if method != "GET" {
        guard::check(
            mode,
            Effect::Recorded,
            &format!("http.{}(\"{url}\")", method.to_lowercase()),
        )?;
    }

    let mut request = match method.as_str() {
        "GET" => client::get(&url),
        "POST" => client::post(&url),
        "PUT" => client::put(&url),
        "PATCH" => client::patch(&url),
        "DELETE" => client::delete(&url),
        other => return Err(HostError::new(format!("unsupported HTTP method `{other}`"))),
    };
    if !body.is_null() {
        request = match body {
            Json::String(text) => request.body(text.into_bytes(), "text/plain; charset=utf-8"),
            other => request.json(other),
        };
    }
    // After the body, whose own `Content-Type` a script's header replaces...
    for (name, value) in &headers {
        let value = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
        request = request.header(name, value);
    }

    let response = request.await.map_err(|error| HostError::new(format!("{error:#}")))?;
    let text = response.text().into_owned();
    let body = serde_json::from_str::<Json>(&text).unwrap_or(Json::String(text));
    let headers: Map<String, Json> = response
        .headers()
        .iter()
        .map(|(name, value)| (name.to_string(), json!(value.to_str().unwrap_or_default())))
        .collect();

    Ok(json!({
        "status": response.status().as_u16(),
        "ok": response.status().is_success(),
        "headers": headers,
        "body": body,
    }))
}

#[cfg(test)]
mod tests {
    use super::split_command_line;

    #[test]
    fn splits_like_a_shell() {
        assert_eq!(split_command_line("route:list").unwrap(), ["route:list"]);
        assert_eq!(
            split_command_line("greet 'Sam Rivera' --loud").unwrap(),
            ["greet", "Sam Rivera", "--loud"]
        );
        assert_eq!(split_command_line(r#"a "b \"c\"" ''"#).unwrap(), ["a", "b \"c\"", ""]);
        assert!(split_command_line("a 'b").is_err());
    }
}

/// Each model, as `prybox.models()` shows it.
fn models_json(state: &State) -> Json {
    #[cfg(feature = "database")]
    {
        Json::Array(
            state
                .models
                .iter()
                .map(|model| {
                    json!({
                        "name": model.name,
                        "table": model.table,
                        "connection": model.connection,
                        "key": model.key,
                        "columns": model.columns,
                        "relations": model.relations,
                        "secretColumns": model.secret_columns,
                        "factory": model.has_factory.then_some(model.factory_states),
                        "scopes": model.condition_scopes.iter().chain(model.builder_scopes).collect::<Vec<_>>(),
                        "methods": model.methods.iter().map(|method| json!({
                            "name": method.name,
                            "on": if method.on_record { "record" } else { "model" },
                            "params": method.params.iter().map(|(name, ty)| json!({ "name": name, "type": crate::expose::short_type(ty) })).collect::<Vec<_>>(),
                            "readOnly": method.read_only,
                            "doc": method.doc,
                        })).collect::<Vec<_>>(),
                    })
                })
                .collect(),
        )
    }
    #[cfg(not(feature = "database"))]
    {
        let _ = state;
        json!([])
    }
}

/// Everything a script can reach in this app, in one object, for `prybox.describe()`,
/// `--describe`, and an agent's first look: so it needn't make a call per kind of thing.
/// A cache read that read-only mode stopped from deleting an expired entry, as a miss.
fn expired_as_miss<T: Default>(read: laravel::Result<T>) -> Result<T, HostError> {
    match read {
        Err(error) if error.downcast_ref::<guard::ReadOnlyViolation>().is_some() => Ok(T::default()),
        read => read.map_err(laravel_error),
    }
}

pub(crate) fn describe(state: &State) -> Json {
    let config = state.app.config();
    #[cfg(feature = "database")]
    let (tables, connections) = (
        state.with_schema(None, |schema| json!(schema.table_names())),
        json!({ "default": config.database.default, "names": config.database.connections.keys().collect::<Vec<_>>() }),
    );
    #[cfg(not(feature = "database"))]
    let (tables, connections) = (json!([]), json!(null));

    let config_sections = match config_value(state, None) {
        Ok(Json::Object(sections)) => json!(sections.keys().collect::<Vec<_>>()),
        _ => json!([]),
    };
    json!({
        "v": crate::headless::ENVELOPE,
        "prybox": env!("CARGO_PKG_VERSION"),
        "app": { "name": config.app.name, "environment": config.app.env.as_str() },
        "mode": state.mode(),
        "connections": connections,
        "tables": tables,
        "models": models_json(state),
        "functions": serde_json::to_value(&state.function_info).unwrap_or_default(),
        "jobs": state.jobs.iter().map(|job| json!({ "name": job.name, "type": job.short_name })).collect::<Vec<_>>(),
        "events": crate::events::events().iter().map(|event| event.name).collect::<Vec<_>>(),
        "notifications": crate::events::notifications()
            .iter()
            .map(|notification| json!({ "name": notification.name, "notifiable": notification.notifiable }))
            .collect::<Vec<_>>(),
        "routes": state.app.routes().iter().map(|route| json!({ "methods": route.methods, "uri": route.uri })).collect::<Vec<_>>(),
        "config": config_sections,
        "api": API_SUMMARY,
    })
}

/// The scripting API at a glance, for `describe()`. The README has the rest.
const API_SUMMARY: &[&str] = &[
    "Models: Model.where(col, op, value).orWhere(..).whereHas(rel, q => ..).with(rel).withCount(rel).orderBy(col).limit(n).get() / first() / find(key) / count() / pluck(col) / sum(col)",
    "Records: record.update({..}), record.delete(), record.refresh(), record.load(rel), and the model's own methods",
    "Writes through models: Model.create({..}), Model.factory().state().count(n).create({..}), query.update({..}) / delete() (updateAll / deleteAll for no where)",
    "Tables: db.books, or db.table(name), with joins, groupBy, having, select(col, db.count(col).as(name)), and raw fragments",
    "Large tables: query.chunkById(500, async rows => ..), for await (const row of query.lazyById()) ..",
    "SQL: db.query(sql, params), db.first, db.scalar, db.execute; db.transaction(async () => ..); db.connection(name) for another connection",
    "App code: functions and Service.method(..) from prybox.functions(); events.dispatch(name, fields); notify(records, name, fields, { queue })",
    "Queue: queue.dispatch(job, fields, { queue, delay }), queue.dispatchSync(job, fields)",
    "Requests: app.get(uri, { as: user }), app.post(uri, json, { as })",
    "Other: config(key), cache.get/put/forget, storage.get/put, http.get/post, artisan(command), crypt, hash",
];
