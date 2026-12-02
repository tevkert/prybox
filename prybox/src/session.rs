//! A session: one engine wired to one application.
//!
//! The session is the boundary between the engine and the frontends. A frontend (the `reedline`
//! REPL, the headless runner, or a future `ratatui` TUI) creates a session, calls
//! [`Session::eval`], and renders the [`Output`]. It never touches QuickJS or Laravel directly.

use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use laravel::Application;
use serde_json::Value as Json;

use std::collections::BTreeMap;

use crate::builder::{FnEntry, PryboxConfig, Registration};
use crate::engine::{Engine, EvalError, EvalSettings, Host, HostError, Limits, LogLevel, Output};
use crate::expose::FunctionInfo;
use crate::guard::{self, AuditEvent, AuditPhase, Mode};
#[cfg(feature = "database")]
use crate::schema::ColumnInfo;
use crate::schema::SchemaInfo;

/// Where `console` output goes while a script runs.
pub type LogSink = Arc<dyn Fn(LogLevel, String) + Send + Sync>;

/// How to start a session.
#[derive(Clone)]
pub struct SessionOptions {
    /// The data-safety mode the session starts in.
    pub mode: Mode,
    /// Cancel each evaluation after this long.
    pub timeout: Option<Duration>,
    /// Apply the REPL's conveniences: top-level `let`/`const` may be declared again in a later
    /// turn, and a pasted line that starts with `(` or `[` starts a new statement.
    pub relax_declarations: bool,
    /// Where scripts come from, for the audit hook: `repl`, `execute`, `file`, `stdin`, `serve`, or
    /// `describe`.
    pub origin: String,
    /// Where `console.log` and friends go.
    pub log_sink: LogSink,
}

impl std::fmt::Debug for SessionOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionOptions")
            .field("mode", &self.mode)
            .field("timeout", &self.timeout)
            .field("relax_declarations", &self.relax_declarations)
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            mode: Mode::Normal,
            timeout: None,
            relax_declarations: false,
            origin: "execute".into(),
            log_sink: Arc::new(|_, _| {}),
        }
    }
}

/// The state that framework calls share.
pub(crate) struct State {
    pub app: Application,
    pub config: Arc<PryboxConfig>,
    pub schema: RwLock<SchemaInfo>,
    pub log_sink: LogSink,
    /// Every function scripts may call: `#[prybox::expose]` ones, then `.with_fn` ones, which win.
    pub functions: BTreeMap<String, FnEntry>,
    /// What scripts and `/fns` see of each function.
    pub function_info: Vec<FunctionInfo>,
    /// The jobs scripts may dispatch: those `prybox::discover!()` found, and `.with_job` ones.
    pub jobs: Vec<crate::builder::JobEntry>,
    /// The models `prybox::discover!()` registered.
    #[cfg(feature = "database")]
    pub models: Vec<crate::models::ModelOps>,
    /// Open transactions, outermost first: the session's rollback transaction in read-only and
    /// dry-run modes, then any `db.transaction(..)` the script opened.
    #[cfg(feature = "database")]
    pub transactions: tokio::sync::Mutex<Vec<laravel::db::AnyTransaction<'static>>>,
    /// How many of `transactions` the session itself opened: one per connection it covers.
    #[cfg(feature = "database")]
    pub session_transactions: std::sync::atomic::AtomicUsize,
    /// A script changed the schema, as `create table` does: read it again once the evaluation's
    /// transactions end, since a rollback may undo the change.
    #[cfg(feature = "database")]
    pub schema_changed: std::sync::atomic::AtomicBool,
    /// The connections the running dry run can roll back, by connection name.
    pub covered: guard::Covered,
    /// The schemas of named connections, introspected when a script first uses them.
    #[cfg(feature = "database")]
    pub schemas: RwLock<BTreeMap<String, SchemaInfo>>,
    /// The named connections this session has used, which later dry runs cover from the start.
    #[cfg(feature = "database")]
    pub known_connections: std::sync::Mutex<std::collections::BTreeSet<String>>,
    /// The running evaluation's timeout, which the session's transactions also give the database.
    #[cfg(feature = "database")]
    pub timeout: std::sync::Mutex<Option<Duration>>,
    /// Statements that undo what a session transaction set on its connection, such as SQLite's
    /// `PRAGMA query_only = OFF`, by the transaction's place in `transactions`. They run before it
    /// rolls back.
    #[cfg(feature = "database")]
    pub teardowns: std::sync::Mutex<Vec<(usize, String)>>,
    /// Open `chunk`/`lazy` page streams, by handle. The evaluation's end drops any left.
    #[cfg(feature = "database")]
    pub cursors: tokio::sync::Mutex<std::collections::HashMap<u64, crate::models::Pages>>,
    #[cfg(feature = "database")]
    pub next_cursor: std::sync::atomic::AtomicU64,
    /// Connections a dry run couldn't open on its own, which later dry runs don't wait for again
    /// unless the script uses them.
    #[cfg(feature = "database")]
    pub unavailable: std::sync::Mutex<std::collections::BTreeSet<String>>,
}

/// Which of the open transactions a call runs in: the last root transaction the session opened,
/// when it has one, since each root leads laravel to the innermost open savepoint on its own
/// connection, and roots on other connections enclose it. With none, the script's own innermost.
#[cfg(feature = "database")]
pub(crate) const fn scope_index(open: usize, own: usize) -> Option<usize> {
    if own > 0 {
        Some(own - 1)
    } else if open > 0 {
        Some(open - 1)
    } else {
        None
    }
}

impl State {
    /// The mode of the evaluation that is running.
    pub fn mode(&self) -> Mode {
        guard::current().unwrap_or(Mode::Normal)
    }

    /// Run a database future inside the open transactions, so it joins them: on each connection,
    /// the innermost open level of its session transaction, or of the script's `db.transaction`.
    ///
    /// On PostgreSQL, one failed statement aborts the whole transaction, so in a read-only or
    /// dry-run session a script that catches an error couldn't go on as it would in a normal run;
    /// the future runs inside a savepoint there, rolled back when it fails.
    #[cfg(feature = "database")]
    pub async fn in_transaction<T, F>(&self, future: F) -> laravel::Result<T>
    where
        F: Future<Output = laravel::Result<T>> + Send,
        T: Send,
    {
        let mut transactions = self.transactions.lock().await;
        let own = self.session_transactions.load(std::sync::atomic::Ordering::SeqCst);
        let Some(index) = scope_index(transactions.len(), own) else {
            drop(transactions);
            return future.await;
        };
        // The session's PostgreSQL connections, which a failed statement would leave unusable...
        let postgres: Vec<laravel::db::AnyConnection> = if own > 0 {
            let covered = self.covered.lock().unwrap_or_else(PoisonError::into_inner).clone();
            covered
                .iter()
                .filter_map(|name| laravel::db::connection(name).ok())
                .filter(|connection| matches!(connection.driver(), laravel::db::Driver::Postgres))
                .collect()
        } else {
            Vec::new()
        };
        transactions[index]
            .scope(async move |_| {
                let mut savepoints = Vec::new();
                for connection in &postgres {
                    if let Ok(savepoint) = guard::internal(connection.begin()).await {
                        savepoints.push(savepoint);
                    }
                }
                let result = future.await;
                for savepoint in savepoints.into_iter().rev() {
                    let _ = if result.is_ok() {
                        guard::internal(savepoint.commit()).await
                    } else {
                        guard::internal(savepoint.rollback()).await
                    };
                }
                result
            })
            .await
    }

    /// The connection a script names, or `None` for the default connection, under any name.
    #[cfg(feature = "database")]
    pub fn connection_key(&self, name: Option<&str>) -> Option<String> {
        let name = name?;
        (name != self.app.config().database.default).then(|| name.to_owned())
    }

    /// Run `read` on a connection's schema: the default one's, or a named one's once
    /// [`prepare_connection`](Self::prepare_connection) loaded it.
    #[cfg(feature = "database")]
    pub fn with_schema<R>(&self, connection: Option<&str>, read: impl FnOnce(&SchemaInfo) -> R) -> R {
        match self.connection_key(connection) {
            None => read(&self.schema.read().unwrap_or_else(PoisonError::into_inner)),
            Some(name) => {
                let schemas = self.schemas.read().unwrap_or_else(PoisonError::into_inner);
                match schemas.get(&name) {
                    Some(schema) => read(schema),
                    None => read(&SchemaInfo::default()),
                }
            }
        }
    }

    /// Get a named connection ready for a script: introspect its schema the first time, and in a
    /// dry run, open a transaction on it to roll back.
    ///
    /// # Errors
    ///
    /// Fails when a dry run can't cover the connection.
    #[cfg(feature = "database")]
    pub async fn prepare_connection(&self, connection: Option<&str>) -> laravel::Result<()> {
        let Some(name) = self.connection_key(connection) else {
            return Ok(());
        };
        laravel::db::connection(&name)?;
        self.known_connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name.clone());
        let loaded = self
            .schemas
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&name);
        // Cover first, so introspecting joins the dry run's transaction rather than waiting for
        // another pooled connection...
        self.cover(&name).await?;
        if !loaded {
            let schema = self
                .in_transaction(async { Ok(crate::schema::introspect(Some(&name)).await) })
                .await?;
            self.schemas
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(name.clone(), schema);
        }
        Ok(())
    }

    /// Have the database enforce what the session promises, on a session transaction that just
    /// began at `index` in `transactions`: read-only where the database can make the transaction
    /// read-only, and the evaluation's timeout as a statement timeout, so a slow query stops on
    /// the server, not only in prybox.
    ///
    /// MySQL and MariaDB can't make a transaction read-only once it has begun, so there the
    /// guard and the rollback do that alone.
    #[cfg(feature = "database")]
    async fn harden(&self, transaction: &mut laravel::db::AnyTransaction<'static>, index: usize) {
        use laravel::db::Driver;
        use laravel::db::sqlx::AssertSqlSafe;

        let read_only = self.mode() == Mode::ReadOnly;
        let timeout = *self.timeout.lock().unwrap_or_else(PoisonError::into_inner);
        let millis = timeout.map(|timeout| timeout.as_millis().max(1));
        let mut statements: Vec<String> = Vec::new();
        let mut teardown: Vec<String> = Vec::new();

        guard::internal(async {
            match transaction.driver() {
                Driver::Postgres => {
                    if read_only {
                        statements.push("SET TRANSACTION READ ONLY".into());
                    }
                    // `SET LOCAL` ends with the transaction...
                    if let Some(millis) = millis {
                        // ...as long as the server takes, which a longer timeout would make it refuse.
                        statements.push(format!(
                            "SET LOCAL statement_timeout = {}",
                            millis.min(i32::MAX as u128)
                        ));
                    }
                }
                Driver::Sqlite => {
                    if read_only {
                        statements.push("PRAGMA query_only = ON".into());
                        teardown.push("PRAGMA query_only = OFF".into());
                    }
                }
                Driver::MySql => {
                    if let Some(millis) = millis {
                        let previous = transaction
                            .query(AssertSqlSafe("SELECT @@SESSION.max_execution_time"))
                            .scalar::<u64>()
                            .await;
                        if let Ok(previous) = previous {
                            statements.push(format!(
                                "SET SESSION max_execution_time = {}",
                                millis.min(u128::from(u32::MAX))
                            ));
                            teardown.push(format!("SET SESSION max_execution_time = {}", previous.unwrap_or(0)));
                        }
                    }
                }
                Driver::MariaDb => {
                    if let Some(timeout) = timeout {
                        let previous = transaction
                            .query(AssertSqlSafe("SELECT @@SESSION.max_statement_time"))
                            .scalar::<f64>()
                            .await;
                        if let Ok(previous) = previous {
                            statements.push(format!(
                                "SET SESSION max_statement_time = {}",
                                timeout.as_secs_f64().min(31_536_000.0)
                            ));
                            teardown.push(format!("SET SESSION max_statement_time = {}", previous.unwrap_or(0.0)));
                        }
                    }
                }
            }
            for sql in &statements {
                if let Err(error) = transaction.query(AssertSqlSafe(sql.clone())).statement().await {
                    (self.log_sink)(
                        LogLevel::Warn,
                        format!("prybox: `{sql}` failed, so the database doesn't enforce it: {error:#}"),
                    );
                }
            }
        })
        .await;
        let mut teardowns = self.teardowns.lock().unwrap_or_else(PoisonError::into_inner);
        teardowns.extend(teardown.into_iter().map(|sql| (index, sql)));
    }

    /// Read the details of each of `tables` that the session hasn't read yet: their columns and
    /// primary keys. A table that can't be read stays without details, and queries on it skip the
    /// column checks that need them.
    #[cfg(feature = "database")]
    pub async fn ensure_tables(&self, connection: Option<&str>, tables: &[String]) {
        let key = self.connection_key(connection);
        // Tables not read yet, and those with a SQLite date-time column whose format no row has
        // shown yet...
        let pending: Vec<(String, Option<Vec<ColumnInfo>>)> = self.with_schema(key.as_deref(), |schema| {
            let mut names: Vec<&String> = tables.iter().collect();
            names.sort();
            names.dedup();
            names
                .into_iter()
                .filter_map(|name| {
                    let table = schema.table(name)?;
                    if !table.loaded {
                        return Some((name.clone(), None));
                    }
                    table
                        .columns
                        .iter()
                        .any(crate::schema::needs_sample)
                        .then(|| (name.clone(), Some(table.columns.clone())))
                })
                .collect()
        });
        for (name, known) in pending {
            // Inside the session's transaction, so a single-connection database doesn't wait on it...
            let details = match known {
                None => self
                    .in_transaction(crate::schema::table_details(key.as_deref(), &name))
                    .await
                    .map(|(columns, key)| (columns, Some(key))),
                Some(mut columns) => {
                    let connection = key.clone();
                    let table = name.clone();
                    self.in_transaction(async move {
                        crate::schema::sample_instants(connection.as_deref(), &table, &mut columns).await;
                        Ok(columns)
                    })
                    .await
                    .map(|columns| (columns, None))
                }
            };
            let Ok((columns, primary_key)) = details else { continue };
            let update = |schema: &mut SchemaInfo| {
                if let Some(table) = schema.tables.iter_mut().find(|table| table.name == name) {
                    table.columns.clone_from(&columns);
                    if let Some(primary_key) = &primary_key {
                        table.primary_key.clone_from(primary_key);
                    }
                    table.loaded = true;
                }
            };
            match &key {
                None => update(&mut self.schema.write().unwrap_or_else(PoisonError::into_inner)),
                Some(name) => {
                    if let Some(schema) = self
                        .schemas
                        .write()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get_mut(name)
                    {
                        update(schema);
                    }
                }
            }
        }
    }

    /// Read every table's details on the default connection, for the REPL's completion.
    #[cfg(feature = "database")]
    pub async fn ensure_all_tables(&self) {
        let names = self.schema.read().unwrap_or_else(PoisonError::into_inner).table_names();
        self.ensure_tables(None, &names).await;
    }

    /// Forget a connection's schema after a script changed it, as `create table` does: a named
    /// connection's is read again when next used, and the default one's tables are read again now,
    /// each table's columns when next used, so the rest of the script sees the change. Once the
    /// evaluation's transactions end, the session reads the schema again, as committed or rolled
    /// back.
    #[cfg(feature = "database")]
    pub async fn forget_schema(&self, connection: Option<&str>) {
        self.schema_changed.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(name) = self.connection_key(connection) {
            self.schemas
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&name);
            return;
        }
        let Ok(fresh) = self
            .in_transaction(async { Ok(crate::schema::introspect(None).await) })
            .await
        else {
            return;
        };
        if fresh.error.is_some() {
            return;
        }
        let mut schema = self.schema.write().unwrap_or_else(PoisonError::into_inner);
        let tables = fresh
            .tables
            .into_iter()
            .map(|mut table| {
                table.proxy = schema.table(&table.name).and_then(|old| old.proxy.clone());
                table
            })
            .collect();
        schema.tables = tables;
    }

    /// In a dry run or a read-only one, open a transaction on connection `name` that the
    /// evaluation's end rolls back, hardened as the default connection's is.
    ///
    /// The transaction begins inside the innermost open one, so Laravel's queries on any covered
    /// connection join their own: each root transaction remembers the one it began in.
    #[cfg(feature = "database")]
    pub async fn cover(&self, name: &str) -> laravel::Result<()> {
        if !self.mode().rolls_back() {
            return Ok(());
        }
        let connection = laravel::db::connection(name)?;
        let key = connection.name().to_owned();
        if self
            .covered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&key)
        {
            return Ok(());
        }
        let mut transactions = self.transactions.lock().await;
        let own = self.session_transactions.load(std::sync::atomic::Ordering::SeqCst);
        if transactions.len() > own {
            // Too late for a session transaction there: the run still reads it, the guard refuses
            // a dry run's writes to it, and later runs cover it from the start...
            self.known_connections
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key);
            return Ok(());
        }
        self.covered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone());
        let begun = match transactions.last_mut() {
            Some(outer) => outer.scope(async |_| connection.begin().await).await,
            None => connection.begin().await,
        };
        match begun {
            Ok(mut transaction) => {
                let index = transactions.len();
                self.harden(&mut transaction, index).await;
                transactions.push(transaction);
                self.session_transactions
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.unavailable
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&key);
                Ok(())
            }
            Err(error) => {
                self.covered.lock().unwrap_or_else(PoisonError::into_inner).remove(&key);
                Err(error)
            }
        }
    }

    /// Without a database, there's no transaction to join.
    #[cfg(not(feature = "database"))]
    pub async fn in_transaction<T, F>(&self, future: F) -> laravel::Result<T>
    where
        F: Future<Output = laravel::Result<T>> + Send,
    {
        future.await
    }
}

struct SessionHost(Arc<State>);

impl Host for SessionHost {
    fn call(&self, name: String, args: Vec<Json>) -> BoxFuture<'static, Result<Json, HostError>> {
        let call =
            crate::panic_guard::Guarded::new(Box::pin(crate::bindings::dispatch(Arc::clone(&self.0), name, args)));
        Box::pin(async move {
            // JavaScript numbers round integers past 2^53, such as large IDs...
            call.await.map(|mut value| {
                crate::exact::exact_integers(&mut value);
                value
            })
        })
    }

    fn log(&self, level: LogLevel, message: String) {
        (self.0.log_sink)(level, message);
    }
}

/// The functions scripts may call, what scripts see of them, and the exposed names that a
/// `.with_fn` of the same name replaced.
fn functions(config: &PryboxConfig) -> (BTreeMap<String, FnEntry>, Vec<FunctionInfo>, Vec<String>) {
    let mut functions = BTreeMap::new();
    let mut info: BTreeMap<String, FunctionInfo> = BTreeMap::new();
    for exposed in crate::expose::registered() {
        let call = exposed.call;
        let entry = FnEntry {
            read_only: exposed.read_only,
            call: Arc::new(move |app, args| call(app, args)),
        };
        functions.insert(exposed.name.to_owned(), entry);
        info.insert(
            exposed.name.to_owned(),
            FunctionInfo {
                name: exposed.name.to_owned(),
                params: exposed
                    .params
                    .iter()
                    .map(|(name, ty)| ((*name).to_owned(), (*ty).to_owned()))
                    .collect(),
                doc: exposed.doc.to_owned(),
                read_only: exposed.read_only,
                source: "expose",
            },
        );
    }

    let mut shadowed = Vec::new();
    for (name, entry) in &config.functions {
        if functions.insert(name.clone(), entry.clone()).is_some() {
            shadowed.push(name.clone());
        }
        info.insert(
            name.clone(),
            FunctionInfo {
                name: name.clone(),
                params: Vec::new(),
                doc: String::new(),
                read_only: entry.read_only,
                source: "with_fn",
            },
        );
    }

    (functions, info.into_values().collect(), shadowed)
}

/// An evaluation's result, and how long it took.
#[derive(Clone, Debug)]
pub struct Evaluation {
    /// The value of the script's last expression, or the error it threw.
    pub result: Result<Output, EvalError>,
    /// How long the evaluation took.
    pub duration: Duration,
    /// The mode it ran in.
    pub mode: Mode,
    /// Database transactions the script left open, which the session rolled back.
    pub abandoned_transactions: usize,
    /// In a dry run, the email, notifications, text messages, broadcasts, and HTTP requests it
    /// recorded instead of sending.
    pub effects: Option<crate::Effects>,
}

/// A scripting session for one application.
pub struct Session {
    engine: Engine,
    state: Arc<State>,
    mode: Mutex<Mode>,
    settings: Mutex<EvalSettings>,
    origin: String,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("mode", &self.mode())
            .finish_non_exhaustive()
    }
}

impl Session {
    /// Start a session for `app`, with the prybox configuration its service provider registered.
    ///
    /// Call it inside the application's context: a console command, or [`Application::scope`].
    ///
    /// # Errors
    ///
    /// Fails when prybox's provider isn't registered, or the engine can't start.
    pub async fn start(app: &Application, options: SessionOptions) -> laravel::Result<Self> {
        let registration = laravel::resolve::<Registration>().await.map_err(|_| {
            laravel::Error::msg("prybox isn't registered: add `prybox::Prybox::provider()` with `with_providers`")
        })?;

        #[cfg(feature = "database")]
        if registration.guard_installed.set(()).is_ok() {
            let manager = laravel::resolve::<laravel::db::DatabaseManager>().await?;
            guard::install_database_guard(&manager);
        }

        let config = Arc::clone(&registration.config);
        let (functions, function_info, shadowed) = functions(&config);
        for name in shadowed {
            (options.log_sink)(
                LogLevel::Warn,
                format!(
                    "prybox: `{name}` is both `#[prybox::expose]`d and registered with `.with_fn`; the `.with_fn` one wins"
                ),
            );
        }

        #[cfg(feature = "database")]
        let schema = crate::schema::introspect(None).await;
        #[cfg(not(feature = "database"))]
        let schema = SchemaInfo::default();

        let state = Arc::new(State {
            app: app.clone(),
            config: Arc::clone(&config),
            schema: RwLock::new(schema),
            log_sink: options.log_sink.clone(),
            functions,
            function_info,
            jobs: crate::jobs::merged(&config.jobs),
            #[cfg(feature = "database")]
            models: crate::models::registered(),
            #[cfg(feature = "database")]
            transactions: tokio::sync::Mutex::new(Vec::new()),
            #[cfg(feature = "database")]
            session_transactions: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(feature = "database")]
            schema_changed: std::sync::atomic::AtomicBool::new(false),
            covered: guard::Covered::default(),
            #[cfg(feature = "database")]
            schemas: RwLock::new(BTreeMap::new()),
            #[cfg(feature = "database")]
            known_connections: std::sync::Mutex::new(std::collections::BTreeSet::new()),
            #[cfg(feature = "database")]
            unavailable: std::sync::Mutex::new(std::collections::BTreeSet::new()),
            #[cfg(feature = "database")]
            timeout: std::sync::Mutex::new(None),
            #[cfg(feature = "database")]
            teardowns: std::sync::Mutex::new(Vec::new()),
            #[cfg(feature = "database")]
            cursors: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            #[cfg(feature = "database")]
            next_cursor: std::sync::atomic::AtomicU64::new(1),
        });

        let mut features = Vec::new();
        if cfg!(feature = "database") {
            features.push("database");
        }
        if cfg!(feature = "redis") {
            features.push("redis");
        }

        let host: Arc<dyn Host> = Arc::new(SessionHost(Arc::clone(&state)));
        let engine = Engine::new(
            host,
            &features,
            Limits {
                memory: config.memory_limit,
            },
        )
        .await
        .map_err(|error| laravel::Error::msg(error.to_string()))?;

        let session = Self {
            engine,
            state,
            mode: Mutex::new(options.mode),
            settings: Mutex::new(EvalSettings {
                timeout: options.timeout,
                relax_declarations: options.relax_declarations,
            }),
            origin: options.origin,
        };

        session.install_globals().await?;

        Ok(session)
    }

    async fn install_globals(&self) -> laravel::Result<()> {
        let functions: Vec<&String> = self.state.functions.keys().collect();
        self.engine
            .internal("installFunctions", serde_json::to_string(&functions)?)
            .await
            .map_err(|error| laravel::Error::msg(error.to_string()))?;

        // Models first, then each table's query on `db`, such as `db.users`...
        #[cfg(feature = "database")]
        {
            let models: Vec<Json> = self
                .state
                .models
                .iter()
                .map(|model| {
                    serde_json::json!({
                        "name": model.name,
                        "table": model.table,
                        "key": model.key,
                        "recordKey": model.record_key,
                        "relations": model.relations,
                        "columns": model.columns,
                        "secretColumns": model.secret_columns,
                        "hasFactory": model.has_factory,
                        "factoryStates": model.factory_states,
                        "conditionScopes": model.condition_scopes,
                        "builderScopes": model.builder_scopes,
                        "methods": model.methods.iter().map(|method| serde_json::json!({
                            "name": method.name,
                            "onRecord": method.on_record,
                        })).collect::<Vec<_>>(),
                        "related": model.relations.iter().filter_map(|relation| {
                            let table = (model.relation)(relation)?.table;
                            let related = self.state.models.iter().find(|other| other.table == table)?;
                            Some((relation.to_string(), serde_json::json!(related.name)))
                        }).collect::<serde_json::Map<_, _>>(),
                    })
                })
                .collect();
            self.engine
                .internal("installModels", serde_json::to_string(&models)?)
                .await
                .map_err(|error| laravel::Error::msg(error.to_string()))?;
        }

        {
            let names = self.schema().table_names();
            let installed = self
                .engine
                .internal("installTables", serde_json::to_string(&names)?)
                .await
                .map_err(|error| laravel::Error::msg(error.to_string()))?
                .unwrap_or_default();
            let installed: Vec<(String, String)> = serde_json::from_str(&installed).unwrap_or_default();

            let mut schema = self.state.schema.write().unwrap_or_else(PoisonError::into_inner);
            for (proxy, table) in installed {
                if let Some(info) = schema.tables.iter_mut().find(|info| info.name == table) {
                    info.proxy = Some(proxy);
                }
            }
        }

        Ok(())
    }

    /// Evaluate `source`, with the session's mode, timeout, transaction, and audit hook.
    pub async fn eval(&self, source: &str) -> Evaluation {
        let mode = self.mode();
        let settings = self.settings.lock().unwrap_or_else(PoisonError::into_inner).clone();
        self.audit(AuditPhase::Started, source, mode, None, None);
        let started = Instant::now();

        #[cfg(feature = "database")]
        {
            *self.state.timeout.lock().unwrap_or_else(PoisonError::into_inner) = settings.timeout;
        }
        let (result, abandoned_transactions, effects) = guard::scope(mode, Arc::clone(&self.state.covered), async {
            #[cfg(feature = "database")]
            if mode.rolls_back() {
                if let Err(error) = self.begin_session_transaction(source).await {
                    return (
                        Err(EvalError::Thrown {
                            name: "DatabaseError".into(),
                            message: error,
                            stack: None,
                        }),
                        0,
                        None,
                    );
                }
            }

            // A dry run records what would leave the building instead of sending it...
            let recorder = (mode == Mode::DryRun)
                .then(|| crate::effects::Recorder::start(&self.state.config.dry_run_http))
                .flatten();
            let result = self.engine.eval(source, &settings).await;
            let abandoned = self.finish_transactions().await;
            // The schema as the database has it now, committed or rolled back, with a `db.<table>`
            // for each new table...
            #[cfg(feature = "database")]
            if self
                .state
                .schema_changed
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                if let Err(error) = self.reload_schema().await {
                    (self.state.log_sink)(
                        LogLevel::Warn,
                        format!("prybox couldn't read the schema again: {error:#}"),
                    );
                }
            }
            (result, abandoned, recorder.map(crate::effects::Recorder::finish))
        })
        .await;

        let duration = started.elapsed();
        let error = result.as_ref().err().map(ToString::to_string);
        self.audit(AuditPhase::Finished, source, mode, Some(duration), error);

        Evaluation {
            result,
            duration,
            mode,
            abandoned_transactions,
            effects,
        }
    }

    /// Open the transactions that read-only and dry-run evaluations roll back, each hardened: on
    /// the default connection, and also on every connection the script may use that the session
    /// knows of: the models', the ones it used before, and the ones the script names.
    #[cfg(feature = "database")]
    async fn begin_session_transaction(&self, source: &str) -> Result<(), String> {
        let connection = laravel::db::default_connection().map_err(|error| format!("{error:#}"))?;
        let name = connection.name().to_owned();
        let mut transaction = connection.begin().await.map_err(|error| format!("{error:#}"))?;
        self.state
            .covered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name.clone());
        self.state.harden(&mut transaction, 0).await;
        self.state.transactions.lock().await.push(transaction);
        self.state
            .session_transactions
            .store(1, std::sync::atomic::Ordering::SeqCst);

        {
            let mut names: std::collections::BTreeSet<String> = self
                .state
                .models
                .iter()
                .filter_map(|model| model.connection.map(str::to_owned))
                .collect();
            names.extend(
                self.state
                    .known_connections
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .cloned(),
            );
            let named = named_connections(source);
            names.extend(named.iter().cloned());
            for name in names {
                if self.state.connection_key(Some(&name)).is_none() {
                    continue;
                }
                let unavailable = || self.state.unavailable.lock().unwrap_or_else(PoisonError::into_inner);
                if unavailable().contains(&name) && !named.contains(&name) {
                    continue;
                }
                // A connection that can't open now is left uncovered: the guard refuses writes to it...
                if self.state.cover(&name).await.is_err() {
                    unavailable().insert(name);
                } else {
                    unavailable().remove(&name);
                }
            }
        }
        Ok(())
    }

    /// Roll back every transaction still open: the session's own, and any the script abandoned,
    /// such as when it timed out inside `db.transaction`. Returns how many the script abandoned.
    async fn finish_transactions(&self) -> usize {
        #[cfg(feature = "database")]
        {
            // Pages left open by a script that stopped early, threw, or timed out...
            self.state.cursors.lock().await.clear();
            let mut transactions = self.state.transactions.lock().await;
            let own = self
                .state
                .session_transactions
                .swap(0, std::sync::atomic::Ordering::SeqCst);
            self.state
                .covered
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            let abandoned = transactions.len().saturating_sub(own);
            let mut teardowns =
                std::mem::take(&mut *self.state.teardowns.lock().unwrap_or_else(PoisonError::into_inner));
            while let Some(mut transaction) = transactions.pop() {
                let index = transactions.len();
                for (_, sql) in teardowns.iter().filter(|(at, _)| *at == index) {
                    let undone = guard::internal(
                        transaction
                            .query(laravel::db::sqlx::AssertSqlSafe(sql.clone()))
                            .statement(),
                    )
                    .await;
                    // A statement a timeout or Ctrl+C cancelled leaves its connection broken,
                    // which laravel then discards, settings and all: nothing to report...
                    match undone {
                        Err(error) if !format!("{error:#}").to_ascii_lowercase().contains("cancel") => {
                            (self.state.log_sink)(LogLevel::Error, format!("prybox: `{sql}` failed: {error:#}"));
                        }
                        _ => {}
                    }
                }
                teardowns.retain(|(at, _)| *at != index);
                if let Err(error) = transaction.rollback().await {
                    (self.state.log_sink)(LogLevel::Error, format!("prybox: rolling back failed: {error:#}"));
                }
            }
            abandoned
        }
        #[cfg(not(feature = "database"))]
        0
    }

    fn audit(&self, phase: AuditPhase, source: &str, mode: Mode, duration: Option<Duration>, error: Option<String>) {
        let config = &self.state.config;
        if config.audit.is_none() && config.audit_log == crate::guard::AuditLog::Off {
            return;
        }
        let app = self.state.app.config();
        let environment = app.app.env.as_str().to_owned();
        let event = AuditEvent {
            phase,
            source: source.to_owned(),
            mode,
            origin: self.origin.clone(),
            user: std::env::var("USER").or_else(|_| std::env::var("USERNAME")).ok(),
            duration,
            duration_ms: duration.map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)),
            error,
            at: laravel::time::Timestamp::now().to_string(),
            environment,
        };

        if let Some(hook) = &config.audit {
            hook(&event);
        }
        let base = &app.app.base_path;
        let auto_file = (event.environment == "production").then(|| base.join("storage/logs/prybox.log"));
        if let Err(problem) = crate::guard::record(&config.audit_log, auto_file.as_deref(), base, &event) {
            (self.state.log_sink)(LogLevel::Warn, format!("prybox: the audit log failed: {problem}"));
        }
    }

    /// A handle that cancels the running evaluation from another thread, such as on Ctrl+C.
    #[must_use]
    pub fn cancel_handle(&self) -> crate::engine::CancelHandle {
        self.engine.cancel_handle()
    }

    /// The mode the next evaluation runs in.
    #[must_use]
    pub fn mode(&self) -> Mode {
        *self.mode.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Change the mode for later evaluations.
    pub fn set_mode(&self, mode: Mode) {
        *self.mode.lock().unwrap_or_else(PoisonError::into_inner) = mode;
    }

    /// The timeout for later evaluations.
    #[must_use]
    pub fn timeout(&self) -> Option<Duration> {
        self.settings.lock().unwrap_or_else(PoisonError::into_inner).timeout
    }

    /// Change the timeout for later evaluations.
    pub fn set_timeout(&self, timeout: Option<Duration>) {
        self.settings.lock().unwrap_or_else(PoisonError::into_inner).timeout = timeout;
    }

    /// Every function scripts may call, with its parameters and docs.
    #[must_use]
    pub fn functions(&self) -> &[FunctionInfo] {
        &self.state.function_info
    }

    /// The models scripts may use, as `(name, table, relations)`.
    #[must_use]
    pub fn models(&self) -> Vec<(String, String, Vec<String>)> {
        #[cfg(feature = "database")]
        {
            self.state
                .models
                .iter()
                .map(|model| {
                    (
                        model.name.to_owned(),
                        model.table.to_owned(),
                        model.relations.iter().map(|r| (*r).to_owned()).collect(),
                    )
                })
                .collect()
        }
        #[cfg(not(feature = "database"))]
        Vec::new()
    }

    /// The jobs scripts may dispatch, as `(type name, queue name)`.
    #[must_use]
    pub fn jobs(&self) -> Vec<(String, String)> {
        self.state
            .jobs
            .iter()
            .map(|job| (job.short_name.clone(), job.name.to_owned()))
            .collect()
    }

    /// Each model with a factory, and the factory's states.
    #[must_use]
    pub fn factories(&self) -> Vec<(String, Vec<String>)> {
        #[cfg(feature = "database")]
        {
            self.state
                .models
                .iter()
                .filter(|model| model.has_factory)
                .map(|model| {
                    (
                        model.name.to_owned(),
                        model.factory_states.iter().map(|s| (*s).to_owned()).collect(),
                    )
                })
                .collect()
        }
        #[cfg(not(feature = "database"))]
        Vec::new()
    }

    /// Each model with methods scripts may call, and their names: `record.name()` or `Model.name()`.
    #[must_use]
    pub fn model_methods(&self) -> Vec<(String, Vec<String>)> {
        #[cfg(feature = "database")]
        {
            self.state
                .models
                .iter()
                .filter(|model| !model.methods.is_empty())
                .map(|model| {
                    let names = model
                        .methods
                        .iter()
                        .map(|method| {
                            if method.on_record {
                                format!(".{}()", method.name)
                            } else {
                                format!("{}.{}()", model.name, method.name)
                            }
                        })
                        .collect();
                    (model.name.to_owned(), names)
                })
                .collect()
        }
        #[cfg(not(feature = "database"))]
        Vec::new()
    }

    /// Each model with scopes, and their names: condition scopes, then builder scopes.
    #[must_use]
    pub fn scopes(&self) -> Vec<(String, Vec<String>)> {
        #[cfg(feature = "database")]
        {
            self.state
                .models
                .iter()
                .filter(|model| !model.condition_scopes.is_empty() || !model.builder_scopes.is_empty())
                .map(|model| {
                    (
                        model.name.to_owned(),
                        model
                            .condition_scopes
                            .iter()
                            .chain(model.builder_scopes)
                            .map(|s| (*s).to_owned())
                            .collect(),
                    )
                })
                .collect()
        }
        #[cfg(not(feature = "database"))]
        Vec::new()
    }

    /// Read every table's columns and key, which a session otherwise reads as scripts use each
    /// table, such as for the REPL's completion and `/tables`.
    pub async fn load_schema(&self) {
        #[cfg(feature = "database")]
        self.state.ensure_all_tables().await;
    }

    /// Read every table's details in the background, in the application's context, then hand
    /// the schema to `loaded`, as the REPL's completion takes it.
    pub fn load_schema_in_background(&self, loaded: impl FnOnce(SchemaInfo) + Send + 'static) {
        #[cfg(feature = "database")]
        {
            let state = Arc::clone(&self.state);
            drop(laravel::task::spawn(async move {
                state.ensure_all_tables().await;
                loaded(state.schema.read().unwrap_or_else(PoisonError::into_inner).clone());
            }));
        }
        #[cfg(not(feature = "database"))]
        drop(loaded);
    }

    /// The schema the session introspected.
    #[must_use]
    pub fn schema(&self) -> SchemaInfo {
        self.state.schema.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Introspect the database again, such as after running a migration, and define proxies for
    /// new tables.
    ///
    /// # Errors
    ///
    /// Fails when the engine can't define the proxies.
    pub async fn reload_schema(&self) -> laravel::Result<()> {
        #[cfg(feature = "database")]
        {
            let schema = crate::schema::introspect(None).await;
            *self.state.schema.write().unwrap_or_else(PoisonError::into_inner) = schema;
            self.state
                .schemas
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
        }
        self.install_globals().await
    }

    /// What `prybox.describe()` returns: the app, the mode, and what scripts can reach.
    #[must_use]
    pub fn describe(&self) -> Json {
        crate::bindings::framework::describe(&self.state)
    }

    /// The prybox configuration.
    #[must_use]
    pub fn config(&self) -> &PryboxConfig {
        &self.state.config
    }

    /// The application.
    #[must_use]
    pub fn app(&self) -> &Application {
        &self.state.app
    }

    /// The variables the script defined, as `(name, type, preview)`.
    pub async fn user_variables(&self) -> Vec<(String, String, String)> {
        let Ok(Some(json)) = self.engine.internal("userVariables", String::new()).await else {
            return Vec::new();
        };
        let variables: Vec<Json> = serde_json::from_str(&json).unwrap_or_default();
        variables
            .iter()
            .map(|variable| {
                let field = |key: &str| variable[key].as_str().unwrap_or_default().to_owned();
                (field("name"), field("type"), field("value"))
            })
            .collect()
    }

    /// The last error the script threw, with its full stack, as `(name, message, stack)`.
    pub async fn last_error(&self) -> Option<(String, String, String)> {
        let json = self.engine.internal("lastError", String::new()).await.ok()??;
        let error: Json = serde_json::from_str(&json).ok()?;
        let field = |key: &str| error[key].as_str().unwrap_or_default().to_owned();
        Some((field("name"), field("message"), field("stack")))
    }

    /// Every global name, with the members of global objects, for tab completion.
    pub async fn completion_index(&self) -> Vec<(String, Vec<String>)> {
        let Ok(Some(json)) = self.engine.internal("completionIndex", String::new()).await else {
            return Vec::new();
        };
        let index: serde_json::Map<String, Json> = serde_json::from_str(&json).unwrap_or_default();
        index
            .into_iter()
            .map(|(name, members)| {
                let members = members
                    .as_array()
                    .map(|members| members.iter().filter_map(|m| m.as_str().map(str::to_owned)).collect())
                    .unwrap_or_default();
                (name, members)
            })
            .collect()
    }
}

/// The connection names a script spells out, as in `db.connection("reporting")`, so a dry run can
/// open their transactions before the script runs.
#[cfg(feature = "database")]
fn named_connections(source: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = source;
    while let Some(at) = rest.find("connection(") {
        rest = &rest[at + "connection(".len()..];
        let trimmed = rest.trim_start();
        let Some(quote) = trimmed.chars().next().filter(|c| matches!(c, '"' | '\'' | '`')) else {
            continue;
        };
        if let Some(end) = trimmed[1..].find(quote) {
            let name = &trimmed[1..=end];
            if !name.is_empty() && !name.contains("${") {
                names.push(name.to_owned());
            }
        }
    }
    names
}
