//! Running a script without a REPL: `-e CODE`, a file, or a script piped to stdin.
//!
//! The output contract, for people and for agents:
//!
//! - stdout gets the value of the script's last expression (and its `console.log` lines). With
//!   `--json`, stdout gets exactly one JSON object: `{"v": 1, "ok": true, "result": ..., "logs": [...],
//!   "mode": ..., "durationMs": ...}`.
//! - stderr gets errors. With `--json`, a failure is one JSON object on stdout too, as success is:
//!   `{"v": 1, "ok": false, "error": {"name", "message", "stack"}, ...}`.
//! - The exit code says what happened: [`EXIT_OK`], [`EXIT_ERROR`], [`EXIT_GUARD`], or
//!   [`EXIT_TIMEOUT`].

use std::io::IsTerminal as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use laravel::Application;
use laravel::console::Console;
use serde_json::{Value as Json, json};

use crate::engine::{EvalError, LogLevel};
use crate::guard::Mode;
use crate::output::{self, RenderStyle};
use crate::session::{Evaluation, Session, SessionOptions};

/// The script ran and returned.
pub const EXIT_OK: u8 = 0;
/// The script threw, or prybox couldn't run it.
pub const EXIT_ERROR: u8 = 1;
/// Read-only or dry-run mode refused something the script tried to do.
pub const EXIT_GUARD: u8 = 3;
/// The script ran past `--timeout`.
pub const EXIT_TIMEOUT: u8 = 124;
/// The script was cancelled, as by Ctrl+C.
pub const EXIT_CANCELLED: u8 = 130;

pub(crate) struct Options {
    pub mode: Mode,
    pub timeout: Option<Duration>,
    pub json: bool,
    pub origin: &'static str,
    /// Files to run before the script, as `(name, source)`.
    pub includes: Vec<(String, String)>,
    /// With `--json`, the most items of each list the result shows; 0 for all.
    pub max_rows: usize,
}

/// The version of the JSON envelope `--json` and `--serve` print, as its `v` field. It changes
/// when a field changes incompatibly; new fields don't change it.
pub const ENVELOPE: u32 = 1;

/// A failure before any script ran, such as an unreadable file, in the envelope's shape.
#[must_use]
pub fn setup_failure(message: &str) -> Json {
    json!({
        "v": ENVELOPE,
        "ok": false,
        "phase": "setup",
        "error": { "name": "SetupError", "message": message, "stack": null },
        "logs": [],
    })
}

/// How many items of each list `--json` shows unless `--max-rows` says otherwise.
pub const DEFAULT_MAX_ROWS: usize = 200;

/// Cut each list in `value` to `max` items, and record where, as `{ path, total, shown }`.
fn truncate(value: &mut Json, max: usize, path: &str, cut: &mut Vec<Json>) {
    match value {
        Json::Array(items) => {
            if items.len() > max {
                cut.push(json!({ "path": path, "total": items.len(), "shown": max }));
                items.truncate(max);
            }
            for (index, item) in items.iter_mut().enumerate() {
                truncate(item, max, &format!("{path}[{index}]"), cut);
            }
        }
        Json::Object(fields) => {
            for (name, field) in fields.iter_mut() {
                truncate(field, max, &format!("{path}.{name}"), cut);
            }
        }
        _ => {}
    }
}

/// The exit code for an evaluation's error.
#[must_use]
pub fn exit_code(error: &EvalError) -> u8 {
    match error {
        EvalError::Timeout(_) => EXIT_TIMEOUT,
        EvalError::Cancelled => EXIT_CANCELLED,
        error if matches!(error.name(), "ReadOnlyError" | "DryRunError") => EXIT_GUARD,
        _ => EXIT_ERROR,
    }
}

pub(crate) async fn run(
    app: &Application,
    console: &mut Console,
    source: &str,
    options: Options,
) -> laravel::Result<u8> {
    let logs: Arc<Mutex<Vec<(LogLevel, String)>>> = Arc::default();
    let sink = Arc::clone(&logs);

    let session = Session::start(
        app,
        SessionOptions {
            mode: options.mode,
            timeout: options.timeout,
            relax_declarations: false,
            origin: options.origin.into(),
            log_sink: Arc::new(move |level, message| {
                sink.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((level, message))
            }),
        },
    )
    .await?;

    // Ctrl+C cancels the script, so it still ends with its envelope and exit code 130; a second
    // one leaves at once...
    // The watcher runs on its own task, as the REPL's does, so it interrupts a busy loop too...
    // Once the run is over, such as while the database pool shuts down, Ctrl+C leaves at once:
    // listening for it replaced the default, so the watcher stays to the end...
    let cancel = session.cancel_handle();
    let finished = Arc::new(AtomicBool::new(false));
    let over = Arc::clone(&finished);
    tokio::spawn(async move {
        // Without a signal handler, there is nothing to listen for...
        if tokio::signal::ctrl_c().await.is_err() {
            return;
        }
        if !over.load(Ordering::SeqCst) {
            cancel.cancel();
            if tokio::signal::ctrl_c().await.is_err() {
                return;
            }
        }
        std::process::exit(i32::from(EXIT_CANCELLED));
    });
    let _finished = SetOnDrop(finished);

    if let Some(error) = session.schema().error {
        console.verbose(format!(
            "prybox couldn't read the database schema, so `db.<table>` queries are off: {error}"
        ));
    }

    // Included files run first; the first one that fails stops the run, as the script would...
    let mut evaluation = None;
    for (name, include) in &options.includes {
        let included = session.eval(include).await;
        if let Err(error) = &included.result {
            let mut failed = included.clone();
            // A timeout or a cancellation stays one, so it keeps its exit code...
            if !matches!(error, crate::engine::EvalError::Thrown { .. }) {
                evaluation = Some(failed);
                break;
            }
            failed.result = Err(crate::engine::EvalError::Thrown {
                name: error.name().to_owned(),
                message: format!("{} (in included file {name})", error.message()),
                stack: error.stack().map(str::to_owned),
            });
            evaluation = Some(failed);
            break;
        }
    }
    let evaluation = match evaluation {
        Some(failed) => failed,
        None => session.eval(source).await,
    };
    let logs = std::mem::take(&mut *logs.lock().unwrap_or_else(PoisonError::into_inner));

    if options.json {
        let report = report(&evaluation, &logs, options.max_rows);
        // One object on stdout either way: the exit code and `ok` say how it went...
        console.line(report.to_string());
        return Ok(match &evaluation.result {
            Ok(_) => EXIT_OK,
            Err(error) => exit_code(error),
        });
    }

    // Colors only for a person at a terminal, and never with NO_COLOR set (no-color.org)...
    let no_color = std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
    let color = !no_color && console.is_interactive() && std::io::stdout().is_terminal();
    let style = RenderStyle {
        color,
        auto_table: true,
        width: None,
        raw_strings: true,
    };
    for (level, message) in logs {
        match level {
            LogLevel::Warn => console.warn(message),
            LogLevel::Error => console.error(message),
            LogLevel::Table => {
                let table: Json = serde_json::from_str(&message).unwrap_or(Json::Null);
                let rows = table["rows"].as_array().cloned().unwrap_or_default();
                let columns: Option<Vec<String>> = table["columns"]
                    .as_array()
                    .map(|columns| columns.iter().filter_map(|c| c.as_str().map(str::to_owned)).collect());
                console.line(output::table(&rows, columns.as_deref(), &style));
            }
            LogLevel::Log | LogLevel::Info | LogLevel::Debug => console.line(message),
        }
    }

    if evaluation.abandoned_transactions > 0 {
        console.warn(format!(
            "Rolled back {} transaction(s) the script left open.",
            evaluation.abandoned_transactions
        ));
    }
    if let Some(effects) = evaluation.effects.as_ref().filter(|effects| !effects.is_empty()) {
        console.warn("The dry run recorded these instead of sending them:");
        for line in effects.lines() {
            console.warn(format!("  {line}"));
        }
    }

    match &evaluation.result {
        Ok(result) => {
            if let Some(rendered) = output::render(result, &style) {
                console.line(rendered);
            }
            Ok(EXIT_OK)
        }
        Err(error) => {
            console.error(output::error(
                error,
                !no_color && console.is_interactive() && std::io::stderr().is_terminal(),
            ));
            Ok(exit_code(error))
        }
    }
}

/// Stops a task when dropped, on every way out of a function.
/// Sets its flag when the run it guards ends, however it ends.
struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// An evaluation as one JSON object, the shape `--json` and `--serve` print:
/// `{"ok": true, "result": .., "logs": [..], "mode": .., "durationMs": ..}`, or with `"ok": false`
/// an `"error"` instead of the result. Lists in the result show at most `max_rows` items (0 for all).
pub(crate) fn report(evaluation: &Evaluation, logs: &[(LogLevel, String)], max_rows: usize) -> Json {
    let logs: Vec<Json> = logs.iter().map(|(level, message)| log_json(*level, message)).collect();
    let duration_ms = u64::try_from(evaluation.duration.as_millis()).unwrap_or(u64::MAX);
    let mut report = json!({ "v": ENVELOPE });
    let body = match &evaluation.result {
        Ok(output) => {
            let mut result = output.to_json();
            let mut cut = Vec::new();
            if max_rows > 0 {
                truncate(&mut result, max_rows, "result", &mut cut);
            }
            let mut report = json!({ "ok": true, "result": result });
            if !cut.is_empty() {
                report["truncated"] = json!(cut);
                report["hint"] = json!(format!(
                    "lists were cut to {max_rows} items; narrow the query (where, limit, pluck, count), page with chunkById, or pass --max-rows"
                ));
            }
            report
        }
        Err(error) => json!({
            "ok": false,
            "error": { "name": error.name(), "message": error.message(), "stack": error.stack() },
        }),
    };
    if let (Json::Object(report), Json::Object(body)) = (&mut report, body) {
        report.extend(body);
    }
    report["logs"] = json!(logs);
    report["mode"] = json!(evaluation.mode);
    report["durationMs"] = json!(duration_ms);
    if evaluation.abandoned_transactions > 0 {
        report["warnings"] = json!([format!(
            "rolled back {} transaction(s) the script left open",
            evaluation.abandoned_transactions
        )]);
    }
    if let Some(effects) = evaluation.effects.as_ref().filter(|effects| !effects.is_empty()) {
        report["effects"] = json!(effects);
    }
    report
}

fn log_json(level: LogLevel, message: &str) -> Json {
    if level == LogLevel::Table {
        let table: Json = serde_json::from_str(message).unwrap_or(Json::Null);
        return json!({ "level": "table", "rows": table["rows"], "columns": table["columns"] });
    }
    json!({ "level": level, "message": message })
}
