//! Running a script without a REPL: `-e CODE`, a file, or a script piped to stdin.
//!
//! The output contract, for people and for agents:
//!
//! - stdout gets the value of the script's last expression (and its `console.log` lines). With
//!   `--json`, stdout gets exactly one JSON object: `{"ok": true, "result": ..., "logs": [...],
//!   "mode": ..., "durationMs": ...}`.
//! - stderr gets errors. With `--json`, a failure writes one JSON object to stderr instead:
//!   `{"ok": false, "error": {"name", "message", "stack"}, ...}`, and nothing to stdout.
//! - The exit code says what happened: [`EXIT_OK`], [`EXIT_ERROR`], [`EXIT_GUARD`], or
//!   [`EXIT_TIMEOUT`].

use std::io::IsTerminal as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use laravel::Application;
use laravel::console::Console;
use serde_json::{Value as Json, json};

use crate::engine::{EvalError, LogLevel};
use crate::guard::Mode;
use crate::output::{self, RenderStyle};
use crate::session::{Session, SessionOptions};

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
    pub proxies: bool,
    /// Files to run before the script, as `(name, source)`.
    pub includes: Vec<(String, String)>,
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

pub(crate) async fn run(app: &Application, console: &mut Console, source: &str, options: Options) -> laravel::Result<u8> {
    let logs: Arc<Mutex<Vec<(LogLevel, String)>>> = Arc::default();
    let sink = Arc::clone(&logs);

    let session = Session::start(
        app,
        SessionOptions {
            mode: options.mode,
            timeout: options.timeout,
            relax_declarations: false,
            origin: options.origin.into(),
            log_sink: Arc::new(move |level, message| sink.lock().unwrap_or_else(PoisonError::into_inner).push((level, message))),
            table_proxies: options.proxies,
        },
    )
    .await?;

    if let Some(error) = session.schema().error {
        console.verbose(format!("prybox couldn't read the database schema, so table proxies are off: {error}"));
    }

    // Included files run first; the first one that fails stops the run, as the script would...
    let mut evaluation = None;
    for (name, include) in &options.includes {
        let included = session.eval(include).await;
        if let Err(error) = &included.result {
            let mut failed = included.clone();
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
        let logs: Vec<Json> = logs.iter().map(|(level, message)| log_json(*level, message)).collect();
        let duration_ms = u64::try_from(evaluation.duration.as_millis()).unwrap_or(u64::MAX);
        return Ok(match &evaluation.result {
            Ok(output) => {
                let mut report = json!({
                    "ok": true,
                    "result": output.to_json(),
                    "logs": logs,
                    "mode": evaluation.mode,
                    "durationMs": duration_ms,
                });
                if evaluation.abandoned_transactions > 0 {
                    report["warnings"] = json!([format!(
                        "rolled back {} transaction(s) the script left open",
                        evaluation.abandoned_transactions
                    )]);
                }
                console.line(report.to_string());
                EXIT_OK
            }
            Err(error) => {
                let report = json!({
                    "ok": false,
                    "error": { "name": error.name(), "message": error.message(), "stack": error.stack() },
                    "logs": logs,
                    "mode": evaluation.mode,
                    "durationMs": duration_ms,
                });
                console.error(report.to_string());
                exit_code(error)
            }
        });
    }

    let color = std::io::stdout().is_terminal();
    let style = RenderStyle { color, auto_table: true, width: None, raw_strings: true };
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
        console.warn(format!("Rolled back {} transaction(s) the script left open.", evaluation.abandoned_transactions));
    }

    match &evaluation.result {
        Ok(result) => {
            if let Some(rendered) = output::render(result, &style) {
                console.line(rendered);
            }
            Ok(EXIT_OK)
        }
        Err(error) => {
            console.error(output::error(error, std::io::stderr().is_terminal()));
            Ok(exit_code(error))
        }
    }
}

fn log_json(level: LogLevel, message: &str) -> Json {
    if level == LogLevel::Table {
        let table: Json = serde_json::from_str(message).unwrap_or(Json::Null);
        return json!({ "level": "table", "rows": table["rows"], "columns": table["columns"] });
    }
    json!({ "level": level, "message": message })
}
