//! The scripting engine: an embedded QuickJS runtime with top-level `await`.
//!
//! The engine knows nothing about Laravel or terminals. It evaluates JavaScript, and forwards two
//! things to a [`Host`]: calls to framework functions (as JSON), and `console` output. The
//! [`Session`](crate::Session) is the host that wires those calls to the application, and the
//! frontends (the `reedline` REPL and the headless runner) only ever talk to the session. A future
//! `--tui` frontend can reuse both unchanged.

pub mod js;

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use rquickjs::context::EvalOptions;
use rquickjs::prelude::{Async, Func};
use rquickjs::{AsyncContext, AsyncRuntime, CatchResultExt, CaughtError, Ctx, Function, Object, Promise, Value};
use serde_json::Value as Json;

const PRELUDE: &str = include_str!("prelude.js");

/// What the engine asks of its host.
pub trait Host: Send + Sync + 'static {
    /// Run the framework function `name` with JSON arguments.
    fn call(&self, name: String, args: Vec<Json>) -> BoxFuture<'static, Result<Json, HostError>>;

    /// Receive a line of `console` output.
    fn log(&self, level: LogLevel, message: String);
}

/// An error a host function returns. JavaScript sees it as a thrown `Error` whose `name` is
/// `kind`, so scripts can catch, say, `ReadOnlyError` specifically.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostError {
    /// The JavaScript error's `name`, such as `Error` or `ReadOnlyError`.
    pub kind: String,
    /// The error message.
    pub message: String,
}

impl HostError {
    /// A plain `Error`.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            kind: "Error".into(),
            message: message.into(),
        }
    }

    /// An error with its own JavaScript `name`.
    pub fn kind(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

impl From<serde_json::Error> for HostError {
    fn from(error: serde_json::Error) -> Self {
        Self::new(error.to_string())
    }
}

/// The level of a `console` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    /// `console.log`
    Log,
    /// `console.info`
    Info,
    /// `console.warn`
    Warn,
    /// `console.error`
    Error,
    /// `console.debug`
    Debug,
    /// `console.table`, whose message is `{ rows, columns }` as JSON.
    Table,
}

impl LogLevel {
    fn parse(level: &str) -> Self {
        match level {
            "info" => Self::Info,
            "warn" => Self::Warn,
            "error" => Self::Error,
            "debug" => Self::Debug,
            "table" => Self::Table,
            _ => Self::Log,
        }
    }
}

/// The value of an evaluation's last expression.
#[derive(Clone, Debug, PartialEq)]
pub enum Output {
    /// The script ended with a statement, or an expression that is `undefined`.
    Undefined,
    /// Any other value, as JSON. Functions, symbols, and cycles become descriptive strings.
    Value(Json),
    /// Rows to show as a table, from `table(rows)`.
    Table {
        /// The rows: usually objects, one per row.
        rows: Vec<Json>,
        /// The columns to show, in order, when the script named them.
        columns: Option<Vec<String>>,
    },
}

impl Output {
    /// The output as JSON: `null` for `undefined`, and the rows for a table.
    #[must_use]
    pub fn to_json(&self) -> Json {
        match self {
            Self::Undefined => Json::Null,
            Self::Value(value) => value.clone(),
            Self::Table { rows, .. } => Json::Array(rows.clone()),
        }
    }
}

/// Why an evaluation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvalError {
    /// The script threw.
    Thrown {
        /// The error's `name`, such as `TypeError`, `ReadOnlyError`, or `Error`.
        name: String,
        /// The error's message.
        message: String,
        /// The JavaScript stack trace, when the thrown value had one.
        stack: Option<String>,
    },
    /// The script ran longer than its timeout and was cancelled.
    Timeout(Duration),
    /// The user cancelled the script, such as with Ctrl+C.
    Cancelled,
    /// The engine itself failed, such as running out of memory.
    Engine(String),
}

impl EvalError {
    /// The error's name, as a script would see it.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Thrown { name, .. } => name,
            Self::Timeout(_) => "TimeoutError",
            Self::Cancelled => "CancelledError",
            Self::Engine(_) => "EngineError",
        }
    }

    /// The error's message.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Thrown { message, .. } => message.clone(),
            Self::Timeout(limit) => format!(
                "the script ran longer than its {} timeout and was cancelled",
                human(*limit)
            ),
            Self::Cancelled => "the evaluation was cancelled".into(),
            Self::Engine(message) => message.clone(),
        }
    }

    /// The JavaScript stack, without the line that repeats the message.
    #[must_use]
    pub fn stack(&self) -> Option<&str> {
        match self {
            Self::Thrown { stack: Some(stack), .. } if !stack.trim().is_empty() => Some(stack),
            _ => None,
        }
    }
}

impl fmt::Display for EvalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.name(), self.message())
    }
}

impl std::error::Error for EvalError {}

fn human(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis.is_multiple_of(1000) {
        format!("{}s", millis / 1000)
    } else {
        format!("{millis}ms")
    }
}

/// How to evaluate one input.
#[derive(Clone, Debug, Default)]
pub struct EvalSettings {
    /// Cancel the evaluation after this long, including time spent waiting on framework calls.
    pub timeout: Option<Duration>,
    /// Apply the REPL's conveniences: rewrite top-level `let` and `const` as `var`, so a turn may
    /// declare a name again, and end lines that the next line's `(`, `[`, or `` ` `` would
    /// otherwise continue (see [`js::guard_line_starts`]).
    pub relax_declarations: bool,
}

/// Cancels JavaScript that runs past its deadline or that the user cancels, even a busy loop
/// that never awaits: QuickJS polls [`Interrupt::should_interrupt`] while it runs.
/// A timeout of `seconds`: none for 0, and an error for one prybox can't wait: negative, not a
/// number, or past what the clock holds.
///
/// # Errors
///
/// Fails, saying why, for a timeout prybox can't wait.
pub(crate) fn timeout_from_seconds(seconds: f64) -> Result<Option<Duration>, String> {
    if seconds == 0.0 {
        return Ok(None);
    }
    Some(seconds)
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .filter(|timeout| Instant::now().checked_add(*timeout).is_some())
        .map(Some)
        .ok_or_else(|| format!("a timeout of {seconds} isn't a number of seconds prybox can wait; use 0 for none"))
}

struct Interrupt {
    deadline: Mutex<Option<Instant>>,
    fired: AtomicBool,
    cancelled: AtomicBool,
    running: AtomicBool,
    /// Set while an ended evaluation's leftover work is torn down, so any JavaScript that would
    /// still run stops at once.
    aborting: AtomicBool,
    notify: tokio::sync::Notify,
    /// Which evaluation is current. A framework call belongs to the evaluation that made it and
    /// gives up when this moves on, so it never runs under a later evaluation's mode.
    generation: tokio::sync::watch::Sender<u64>,
}

impl Default for Interrupt {
    fn default() -> Self {
        Self {
            deadline: Mutex::new(None),
            fired: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            running: AtomicBool::new(false),
            aborting: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
            generation: tokio::sync::watch::channel(0).0,
        }
    }
}

impl Interrupt {
    fn arm(&self, timeout: Option<Duration>) {
        *self.deadline.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            timeout.and_then(|timeout| Instant::now().checked_add(timeout));
        self.fired.store(false, Ordering::SeqCst);
        self.cancelled.store(false, Ordering::SeqCst);
        self.running.store(true, Ordering::SeqCst);
    }

    fn disarm(&self) {
        *self.deadline.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.running.store(false, Ordering::SeqCst);
    }

    fn should_interrupt(&self) -> bool {
        if self.cancelled.load(Ordering::SeqCst) || self.aborting.load(Ordering::SeqCst) {
            return true;
        }
        let deadline = *self.deadline.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let expired = deadline.is_some_and(|deadline| Instant::now() >= deadline);
        if expired {
            self.fired.store(true, Ordering::SeqCst);
        }
        expired
    }

    fn cancel(&self) {
        if self.running.load(Ordering::SeqCst) {
            self.cancelled.store(true, Ordering::SeqCst);
            self.notify.notify_waiters();
        }
    }
}

/// Cancels the evaluation that is running, from any thread, such as a Ctrl+C handler.
///
/// Cancelling between evaluations does nothing.
#[derive(Clone)]
pub struct CancelHandle(Arc<Interrupt>);

impl CancelHandle {
    /// Cancel the running evaluation. It fails with [`EvalError::Cancelled`].
    pub fn cancel(&self) {
        self.0.cancel();
    }
}

impl fmt::Debug for CancelHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CancelHandle")
    }
}

/// An embedded QuickJS runtime with the prybox prelude loaded.
pub struct Engine {
    runtime: AsyncRuntime,
    context: AsyncContext,
    interrupt: Arc<Interrupt>,
    host: Arc<dyn Host>,
}

impl fmt::Debug for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Engine").finish_non_exhaustive()
    }
}

/// Engine limits.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// The most memory the JavaScript heap may use, in bytes.
    pub memory: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            memory: 1024 * 1024 * 1024,
        }
    }
}

impl Engine {
    /// Start an engine whose framework calls and console output go to `host`.
    ///
    /// `features` names the optional globals to define, such as `database` and `redis`.
    ///
    /// # Errors
    ///
    /// Fails when QuickJS can't start or the prelude doesn't load.
    pub async fn new(host: Arc<dyn Host>, features: &[&str], limits: Limits) -> Result<Self, EvalError> {
        let runtime = AsyncRuntime::new().map_err(|error| EvalError::Engine(error.to_string()))?;
        runtime.set_memory_limit(limits.memory).await;

        let interrupt = Arc::new(Interrupt::default());
        let handler = Arc::clone(&interrupt);
        runtime
            .set_interrupt_handler(Some(Box::new(move || handler.should_interrupt())))
            .await;

        let context = AsyncContext::full(&runtime)
            .await
            .map_err(|error| EvalError::Engine(error.to_string()))?;
        let features = serde_json::to_string(features).unwrap_or_else(|_| "[]".into());

        let loaded: Result<(), String> = context
            .with(|ctx: Ctx<'_>| {
                let globals = ctx.globals();

                let call_host = Arc::clone(&host);
                let call_interrupt = Arc::clone(&interrupt);
                let call = Func::from(Async(move |name: String, args: String| {
                    let host = Arc::clone(&call_host);
                    let interrupt = Arc::clone(&call_interrupt);
                    async move {
                        // A call belongs to the evaluation that made it, and gives up when that one
                        // ends, rather than run in a later one...
                        if !interrupt.running.load(Ordering::SeqCst) || interrupt.aborting.load(Ordering::SeqCst) {
                            return Ok::<_, rquickjs::Error>(ABANDONED.to_owned());
                        }
                        let mut generation = interrupt.generation.subscribe();
                        let started = *generation.borrow_and_update();
                        let args = match serde_json::from_str::<Vec<Json>>(&args) {
                            Ok(args) => args,
                            Err(error) => {
                                return Ok(envelope(Err(HostError::new(format!("invalid arguments: {error}")))));
                            }
                        };
                        tokio::select! {
                            result = host.call(name, args) => Ok(envelope(result)),
                            _ = generation.wait_for(|current| *current != started) => Ok(ABANDONED.to_owned()),
                        }
                    }
                }));
                globals.set("__prybox_call", call).map_err(|error| error.to_string())?;

                let log_host = Arc::clone(&host);
                let log = Func::from(move |level: String, message: String| {
                    log_host.log(LogLevel::parse(&level), message);
                });
                globals.set("__prybox_log", log).map_err(|error| error.to_string())?;
                globals
                    .set("__prybox_features", features)
                    .map_err(|error| error.to_string())?;

                let mut options = EvalOptions::default();
                options.global = true;
                options.filename = Some("<prybox:prelude>".into());
                ctx.eval_with_options::<(), _>(PRELUDE, options)
                    .catch(&ctx)
                    .map_err(|error| format!("the prybox prelude failed to load: {error}"))?;

                // Hide the raw bridge from user code; the prelude captured it already...
                let _ = globals.remove("__prybox_call");
                let _ = globals.remove("__prybox_log");

                Ok(())
            })
            .await;
        loaded.map_err(EvalError::Engine)?;

        Ok(Self {
            runtime,
            context,
            interrupt,
            host,
        })
    }

    /// Evaluate `source` as a script with top-level `await`, and return its last expression's
    /// value.
    ///
    /// Top-level declarations persist into later evaluations, as in a REPL.
    ///
    /// # Errors
    ///
    /// Returns the error the script threw, [`EvalError::Timeout`] when it runs past
    /// `settings.timeout`, or an engine failure.
    pub async fn eval(&self, source: &str, settings: &EvalSettings) -> Result<Output, EvalError> {
        let source = if settings.relax_declarations {
            js::relax_top_level_declarations(&js::guard_line_starts(source))
        } else {
            source.to_owned()
        };

        // Listen for a cancel before arming, so one that comes at once isn't missed...
        let cancelled = self.interrupt.notify.notified();
        tokio::pin!(cancelled);
        cancelled.as_mut().enable();
        self.interrupt.arm(settings.timeout);

        // The script, then whatever it started without awaiting, which finishes now, under this
        // evaluation's mode and within its time, as Node would before exiting...
        let deadline = settings.timeout.map(|limit| tokio::time::Instant::now() + limit);
        let stopped = |stop: Stop| match (stop, settings.timeout) {
            (Stop::Deadline, Some(limit)) => EvalError::Timeout(limit),
            _ => EvalError::Cancelled,
        };
        // A script that threw has failed: what it left running is abandoned, not waited for...
        let (result, settled) = match within(deadline, cancelled.as_mut(), self.evaluate(source)).await {
            Ok(Ok(output)) => (Ok(output), within(deadline, cancelled.as_mut(), self.settle()).await),
            Ok(Err(error)) => (Err(error), Ok(())),
            Err(stop) => (Err(stopped(stop)), Ok(())),
        };
        let timed_out = self.interrupt.fired.load(Ordering::SeqCst);
        let was_cancelled = self.interrupt.cancelled.load(Ordering::SeqCst);
        self.abandon_leftovers().await;
        self.interrupt.disarm();

        match (result, settings.timeout) {
            (Err(EvalError::Thrown { .. }), _) if was_cancelled => Err(EvalError::Cancelled),
            (Err(EvalError::Thrown { .. }), Some(limit)) if timed_out => Err(EvalError::Timeout(limit)),
            // The script's own value was ready; only what it didn't await was cut short, as a
            // losing `sleep` in a `Promise.race` would be. The value stands...
            (Ok(output), _) if settled.is_err() || timed_out || was_cancelled => {
                let why = if was_cancelled || settled == Err(Stop::Cancelled) {
                    "cancelled"
                } else {
                    "stopped by the timeout"
                };
                self.host.log(
                    LogLevel::Warn,
                    format!("work the script didn't await was {why}; the result is the script's own"),
                );
                Ok(output)
            }
            (result, _) => result,
        }
    }

    /// End what a timed-out or cancelled evaluation left running: its framework calls give up,
    /// releasing whatever they held, such as a session transaction's lock, and their promises
    /// never settle, so no continuation of the script runs later.
    async fn abandon_leftovers(&self) {
        self.interrupt.aborting.store(true, Ordering::SeqCst);
        self.interrupt
            .generation
            .send_modify(|generation| *generation = generation.wrapping_add(1));
        if tokio::time::timeout(Duration::from_secs(5), self.settle())
            .await
            .is_err()
        {
            tracing::warn!("prybox: an evaluation's leftover work didn't stop within 5s");
        }
        self.interrupt.aborting.store(false, Ordering::SeqCst);
    }

    /// Run the runtime's pending work until none is left. A job that throws, such as a promise
    /// that rejects with no one awaiting it, is passed over, as the docs say.
    ///
    /// The runtime runs jobs back to back without yielding, so after one that threw, such as
    /// one the timeout or Ctrl+C interrupted, this yields: the deadline and the cancel get seen,
    /// even when an endless chain of promises keeps queueing jobs.
    async fn settle(&self) {
        while self.runtime.idle().await.is_err() {
            tokio::task::yield_now().await;
        }
    }

    /// A handle that cancels the running evaluation from another thread.
    #[must_use]
    pub fn cancel_handle(&self) -> CancelHandle {
        CancelHandle(Arc::clone(&self.interrupt))
    }

    async fn evaluate(&self, source: String) -> Result<Output, EvalError> {
        let result = self
            .context
            .async_with(async |ctx: Ctx<'_>| {
                let mut options = EvalOptions::default();
                options.global = true;
                options.strict = false;
                options.promise = true;
                options.filename = Some("<prybox>".into());

                let prybox: Object = ctx.globals().get("__prybox").catch(&ctx).map_err(caught)?;
                let promise: Promise = ctx
                    .eval_with_options(source, options)
                    .catch(&ctx)
                    .map_err(|error| remember_error(&prybox, error))?;
                let completion: Object = promise
                    .into_future::<Object>()
                    .await
                    .catch(&ctx)
                    .map_err(|error| remember_error(&prybox, error))?;
                let mut value: Value = completion.get("value").catch(&ctx).map_err(caught)?;
                // A promise left as the last value is awaited, so `db.books.count()` shows the count
                // even without `await`...
                if let Some(promise) = value.as_promise().cloned() {
                    value = promise
                        .into_future::<Value>()
                        .await
                        .catch(&ctx)
                        .map_err(|error| remember_error(&prybox, error))?;
                }
                if value.is_undefined() {
                    return Ok(Output::Undefined);
                }

                // ...and the value as `_`...
                if let Ok(remember) = prybox.get::<_, Function>("remember") {
                    let _ = remember.call::<_, ()>((value.clone(),));
                }
                let serialize: Function = prybox.get("serialize").catch(&ctx).map_err(caught)?;
                let json: String = serialize.call((value,)).catch(&ctx).map_err(caught)?;
                parse_output(&json)
            })
            .await;
        match result {
            Ok(result) => result,
            // A queued job, such as a `queueMicrotask` callback, threw: report what it threw...
            Err(job_error) => {
                self.context
                    .with(|ctx: Ctx<'_>| {
                        let fallback = || EvalError::Thrown {
                            name: "UnhandledRejection".into(),
                            message: job_error.to_string(),
                            stack: None,
                        };
                        let Ok(thrown) = job_error.into_value(&ctx) else {
                            return Err(fallback());
                        };
                        let error = match thrown.clone().into_exception() {
                            Some(exception) => CaughtError::Exception(exception),
                            None => CaughtError::Value(thrown),
                        };
                        match ctx.globals().get::<_, Object>("__prybox") {
                            Ok(prybox) => Err(remember_error(&prybox, error)),
                            Err(_) => Err(caught(error)),
                        }
                    })
                    .await
            }
        }
    }

    /// Call one of the prelude's internal functions with a JSON string, and return its result.
    pub(crate) async fn internal(&self, function: &str, argument: String) -> Result<Option<String>, EvalError> {
        let function = function.to_owned();
        self.context
            .with(|ctx: Ctx<'_>| {
                let prybox: Object = ctx.globals().get("__prybox").catch(&ctx).map_err(caught)?;
                let callable: Function = prybox.get(function.as_str()).catch(&ctx).map_err(caught)?;
                let result: Option<String> = callable.call((argument,)).catch(&ctx).map_err(caught)?;
                Ok(result)
            })
            .await
    }

    /// Run the garbage collector.
    pub async fn collect_garbage(&self) {
        self.runtime.run_gc().await;
    }
}

/// What stopped an evaluation before its work was done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    Deadline,
    Cancelled,
}

/// Run `work` until it ends, the deadline passes, or a cancel comes.
async fn within<T>(
    deadline: Option<tokio::time::Instant>,
    cancelled: std::pin::Pin<&mut tokio::sync::futures::Notified<'_>>,
    work: impl std::future::Future<Output = T>,
) -> Result<T, Stop> {
    let bounded = async {
        match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, work)
                .await
                .map_err(|_| Stop::Deadline),
            None => Ok(work.await),
        }
    };
    tokio::select! {
        result = bounded => result,
        () = cancelled => Err(Stop::Cancelled),
    }
}

/// The answer to a framework call whose evaluation ended first: the prelude leaves its promise
/// pending for good.
const ABANDONED: &str = r#"{"abandoned":true}"#;

fn envelope(result: Result<Json, HostError>) -> String {
    match result {
        Ok(value) => serde_json::json!({ "ok": true, "value": value }),
        Err(error) => serde_json::json!({ "ok": false, "error": { "kind": error.kind, "message": error.message } }),
    }
    .to_string()
}

fn parse_output(json: &str) -> Result<Output, EvalError> {
    let mut tree: Json = serde_json::from_str(json).map_err(|error| EvalError::Engine(error.to_string()))?;
    match tree.get("$prybox").and_then(Json::as_str) {
        Some("table") => {
            let rows = match tree["rows"].take() {
                Json::Array(rows) => rows,
                other => vec![other],
            };
            let columns = tree["columns"]
                .as_array()
                .map(|columns| columns.iter().filter_map(|c| c.as_str().map(str::to_owned)).collect());
            Ok(Output::Table { rows, columns })
        }
        _ => Ok(Output::Value(tree["value"].take())),
    }
}

/// The stack frames from the user's own code, with the input named `<input>`. Frames inside the
/// prelude and the engine are noise to the user, so they're left out.
fn user_frames(stack: &str) -> Option<String> {
    let frames: Vec<String> = stack
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("<prybox>"))
        .map(|line| line.replace("<prybox>", "<input>"))
        .collect();
    (!frames.is_empty()).then(|| frames.join("\n"))
}

/// Keep the thrown value as `_e`, as PsySH does, then turn it into an [`EvalError`].
fn remember_error<'js>(prybox: &Object<'js>, error: CaughtError<'js>) -> EvalError {
    let thrown = match &error {
        CaughtError::Exception(exception) => Some(exception.clone().into_value()),
        CaughtError::Value(value) => Some(value.clone()),
        CaughtError::Error(_) => None,
    };
    if let (Some(thrown), Ok(remember)) = (thrown, prybox.get::<_, Function>("rememberError")) {
        let _ = remember.call::<_, ()>((thrown,));
    }
    caught(error)
}

/// Turn a caught JavaScript error into an owned [`EvalError`].
fn caught(error: CaughtError<'_>) -> EvalError {
    match error {
        CaughtError::Exception(exception) => {
            let name = exception
                .as_object()
                .get::<_, Option<String>>("name")
                .ok()
                .flatten()
                .unwrap_or_else(|| "Error".into());
            EvalError::Thrown {
                name,
                message: exception.message().unwrap_or_default(),
                stack: exception.stack().and_then(|stack| user_frames(&stack)),
            }
        }
        CaughtError::Value(value) => {
            let message = value
                .as_string()
                .and_then(|string| string.to_string().ok())
                .or_else(|| {
                    value
                        .ctx()
                        .json_stringify(value.clone())
                        .ok()
                        .flatten()
                        .and_then(|s| s.to_string().ok())
                })
                .unwrap_or_else(|| format!("{:?}", value.type_of()));
            EvalError::Thrown {
                name: "Uncaught".into(),
                message,
                stack: None,
            }
        }
        CaughtError::Error(error) => EvalError::Engine(error.to_string()),
    }
}
