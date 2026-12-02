//! `pry --serve`: one session that runs scripts sent as JSON lines.
//!
//! A tool or an agent keeps the process open and sends one request per line on stdin. Each gets
//! one response line on stdout, in the shape `--json` prints, with the request's `id`. The
//! session lives across requests, so variables, the schema, and the database connections carry
//! over, and only the first request pays for booting the app.
//!
//! ```text
//! → {"id": 1, "code": "const ann = await User.where(\"email\", \"ann@example.com\").first()"}
//! ← {"id": 1, "v": 1, "ok": true, "result": null, "logs": [], "mode": "read-only", "durationMs": 4}
//! → {"id": 2, "code": "await Book.where(\"user_id\", ann.id).count()", "timeout": 10}
//! ← {"id": 2, "v": 1, "ok": true, "result": 3, ...}
//! ```
//!
//! A request may tighten the session's mode for itself (`"mode": "read-only"`), never loosen it:
//! a server that started read-only, as production does, stays read-only whatever a client sends.
//! Each mode has a session of its own, so variables set in a read-only request carry over to the
//! next read-only one, not to the server's own mode. Its pending promises stay there too: code a
//! stricter request started never resumes under a looser one.

use std::io::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use laravel::Application;
use serde::Deserialize;
use serde_json::{Value as Json, json};

use crate::engine::LogLevel;
use crate::guard::Mode;
use crate::session::{Session, SessionOptions};

pub(crate) struct Options {
    pub mode: Mode,
    pub timeout: Option<Duration>,
    pub includes: Vec<(String, String)>,
    pub max_rows: usize,
    pub environment: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    #[serde(default)]
    id: Json,
    /// `eval` (the default when there's code), `describe`, `reset`, `ping`, or `quit`.
    #[serde(default)]
    op: Option<String>,
    #[serde(default)]
    code: Option<String>,
    /// `read-only` or `dry-run`, for this request only.
    #[serde(default)]
    mode: Option<String>,
    /// Seconds, for this request only.
    #[serde(default)]
    timeout: Option<f64>,
    #[serde(default, rename = "maxRows")]
    max_rows: Option<usize>,
}

/// How much a mode guards: a request may only ask for at least as much as the server started with.
const fn strictness(mode: Mode) -> u8 {
    match mode {
        Mode::Normal => 0,
        Mode::DryRun => 1,
        Mode::ReadOnly => 2,
    }
}

fn parse_mode(text: &str) -> Option<Mode> {
    match text {
        "normal" => Some(Mode::Normal),
        "read-only" | "readonly" | "read_only" => Some(Mode::ReadOnly),
        "dry-run" | "dryrun" | "dry_run" => Some(Mode::DryRun),
        _ => None,
    }
}

fn send(line: &Json) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{line}");
    let _ = stdout.flush();
}

fn failure(id: &Json, name: &str, message: impl Into<String>) -> Json {
    json!({ "id": id, "v": crate::headless::ENVELOPE, "ok": false, "error": { "name": name, "message": message.into(), "stack": null } })
}

pub(crate) async fn run(app: &Application, options: Options) -> laravel::Result<u8> {
    let logs: Arc<Mutex<Vec<(LogLevel, String)>>> = Arc::default();
    let boot = |mode: Mode| {
        let sink = Arc::clone(&logs);
        Session::start(
            app,
            SessionOptions {
                mode,
                timeout: options.timeout,
                relax_declarations: true,
                origin: "serve".into(),
                log_sink: Arc::new(move |level, message| {
                    sink.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push((level, message))
                }),
            },
        )
    };
    // A session in `mode`, with the --include files run...
    let (boot, includes) = (&boot, &options.includes);
    let start = |mode: Mode| async move {
        let session = boot(mode).await.map_err(|error| format!("{error:#}"))?;
        include(&session, includes).await?;
        Ok::<_, String>(session)
    };
    // The server's own mode's session, then the stricter modes', started when a request asks...
    let mut sessions: [Option<Session>; 3] = [None, None, None];
    let base = usize::from(strictness(options.mode));
    match start(options.mode).await {
        Ok(session) => sessions[base] = Some(session),
        Err(message) => {
            send(&json!({ "ready": false, "v": crate::headless::ENVELOPE, "error": message }));
            return Ok(1);
        }
    }
    logs.lock().unwrap_or_else(PoisonError::into_inner).clear();

    send(&json!({
        "ready": true,
        "v": crate::headless::ENVELOPE,
        "prybox": env!("CARGO_PKG_VERSION"),
        "app": app.config().app.name,
        "environment": options.environment,
        "mode": options.mode,
    }));

    // Lines arrive on a thread, so a request waits without blocking the runtime...
    let (lines, mut incoming) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            let Ok(line) = line else { break };
            if lines.send(line).is_err() {
                break;
            }
        }
    });

    while let Some(line) = incoming.recv().await {
        if line.trim().is_empty() {
            continue;
        }
        // The id first, so an answer to a malformed request still says which one it was...
        let value: Json = serde_json::from_str(&line).unwrap_or(Json::Null);
        let request: Request = match serde_json::from_value(value.clone()) {
            Ok(request) => request,
            Err(error) => {
                let id = value.get("id").cloned().unwrap_or(Json::Null);
                send(&failure(
                    &id,
                    "ProtocolError",
                    format!("a request is one JSON object per line: {error}"),
                ));
                continue;
            }
        };
        let id = request.id.clone();
        let op = request
            .op
            .as_deref()
            .unwrap_or(if request.code.is_some() { "eval" } else { "" });
        // The session a request runs in, started now if a reset failed or the mode is new...
        let mode = match (op, request.mode.as_deref().map(|text| (text, parse_mode(text)))) {
            ("eval", Some((text, None))) => {
                send(&failure(
                    &id,
                    "ProtocolError",
                    format!("unknown mode `{text}`: use read-only or dry-run"),
                ));
                continue;
            }
            ("eval", Some((_, Some(mode)))) if strictness(mode) < strictness(options.mode) => {
                send(&failure(
                    &id,
                    "ReadOnlyError",
                    format!(
                        "this server started in {} mode, and a request can't loosen it; start it with --write to allow writes",
                        options.mode.label()
                    ),
                ));
                continue;
            }
            ("eval", Some((_, Some(mode)))) => mode,
            _ => options.mode,
        };
        let slot = usize::from(strictness(mode));
        if matches!(op, "eval" | "describe") && sessions[slot].is_none() {
            let started = start(mode).await;
            // What the --include files logged isn't the request's...
            logs.lock().unwrap_or_else(PoisonError::into_inner).clear();
            match started {
                Ok(session) => sessions[slot] = Some(session),
                Err(message) => {
                    send(&failure(&id, "Error", message));
                    continue;
                }
            }
        }
        let session = sessions[slot].as_ref();
        match (op, session) {
            // Read straight from the session, not through the script's scope, where it would
            // overwrite `_` and run in a transaction...
            ("describe", Some(session)) => {
                send(
                    &json!({ "id": id, "v": crate::headless::ENVELOPE, "ok": true, "result": session.describe(), "logs": [], "mode": mode }),
                );
            }
            ("ping", _) => send(&json!({ "id": id, "v": crate::headless::ENVELOPE, "ok": true, "result": "pong" })),
            ("quit" | "exit", _) => {
                send(&json!({ "id": id, "v": crate::headless::ENVELOPE, "ok": true, "result": null }));
                break;
            }
            // Fresh sessions: no variables, the schema read again...
            ("reset", _) => {
                sessions = [None, None, None];
                let started = start(options.mode).await;
                logs.lock().unwrap_or_else(PoisonError::into_inner).clear();
                send(&match started {
                    Ok(fresh) => {
                        sessions[base] = Some(fresh);
                        json!({ "id": id, "v": crate::headless::ENVELOPE, "ok": true, "result": null })
                    }
                    Err(message) => failure(&id, "Error", message),
                });
            }
            ("eval", Some(session)) => {
                let Some(code) = request.code else {
                    send(&failure(&id, "ProtocolError", "an eval request needs `code`"));
                    continue;
                };
                let timeout = match request.timeout.map(crate::engine::timeout_from_seconds) {
                    Some(Ok(timeout)) => timeout,
                    Some(Err(error)) => {
                        send(&failure(&id, "ProtocolError", format!("`timeout`: {error}")));
                        continue;
                    }
                    None => options.timeout,
                };
                session.set_timeout(timeout);
                let evaluation = session.eval(&code).await;
                session.set_timeout(options.timeout);

                let logs = std::mem::take(&mut *logs.lock().unwrap_or_else(PoisonError::into_inner));
                let report = crate::headless::report(&evaluation, &logs, request.max_rows.unwrap_or(options.max_rows));
                // The id first, so a reader sees at once which request a line answers...
                let mut answer = serde_json::Map::new();
                answer.insert("id".into(), id);
                if let Json::Object(fields) = report {
                    answer.extend(fields);
                }
                send(&Json::Object(answer));
            }
            (other, _) => send(&failure(
                &id,
                "ProtocolError",
                format!("unknown op `{other}`: use eval, describe, reset, ping, or quit"),
            )),
        }
    }
    Ok(0)
}

/// Run the `--include` files in `session`, stopping at the first that fails.
async fn include(session: &Session, includes: &[(String, String)]) -> Result<(), String> {
    for (name, source) in includes {
        if let Err(error) = session.eval(source).await.result {
            return Err(format!("{name} failed: {}", error.message()));
        }
    }
    Ok(())
}
