//! `Prybox::configure()`: the one place an application customizes prybox.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::future::BoxFuture;
use laravel::Application;
use laravel::config::{Config, Env};
use laravel::container::Registrar;
use laravel::foundation::ServiceProvider;
use laravel::queue::Job;
use serde::de::DeserializeOwned;
use serde_json::Value as Json;

use crate::guard::{AuditEvent, Mode};

/// The entry point for configuring prybox.
///
/// ```no_run
/// use laravel::Application;
/// use prybox::Prybox;
///
/// Application::configure()
///     .with_providers(|providers| {
///         providers.add(Prybox::configure().command_name("tinker").build());
///     });
/// ```
#[derive(Debug, Clone, Copy)]
pub struct Prybox;

impl Prybox {
    /// Start configuring prybox. Call [`PryboxBuilder::build`] to get the service provider.
    #[must_use]
    pub fn configure() -> PryboxBuilder {
        PryboxBuilder {
            config: PryboxConfig::default(),
        }
    }

    /// prybox with its defaults: the `pry` command, no registered jobs or functions.
    #[must_use]
    pub fn provider() -> PryboxServiceProvider {
        Self::configure().build()
    }
}

/// How a registered job is dispatched from a script.
#[doc(hidden)]
#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchOptions {
    pub queue: Option<String>,
    pub connection: Option<String>,
    /// Seconds to wait before the job may run.
    pub delay: Option<u64>,
}

pub(crate) type JobDispatcher =
    Arc<dyn Fn(Json, Option<DispatchOptions>) -> BoxFuture<'static, laravel::Result<Json>> + Send + Sync>;

/// A job type a script may dispatch by name.
#[derive(Clone)]
pub(crate) struct JobEntry {
    /// The job's queue name, `Job::NAME`.
    pub name: &'static str,
    /// The job type's own name, such as `ReindexBook`, which scripts may use instead.
    pub short_name: String,
    pub dispatch: JobDispatcher,
}

impl fmt::Debug for JobEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobEntry")
            .field("name", &self.name)
            .field("short_name", &self.short_name)
            .finish()
    }
}

pub(crate) type CustomFn =
    Arc<dyn Fn(Application, Vec<Json>) -> BoxFuture<'static, laravel::Result<Json>> + Send + Sync>;

/// A function registered with `with_fn` or `with_read_fn`.
#[derive(Clone)]
pub(crate) struct FnEntry {
    /// Whether the function only reads, so read-only mode may run it.
    pub read_only: bool,
    pub call: CustomFn,
}

pub(crate) type ConfigValue = Arc<dyn Fn(&Config) -> Json + Send + Sync>;
pub(crate) type AuditHook = Arc<dyn Fn(&AuditEvent) + Send + Sync>;

/// The job named `name`, by its queue name or its type's short name, in any case.
pub(crate) fn find_job<'a>(jobs: &'a [JobEntry], name: &str) -> Option<&'a JobEntry> {
    jobs.iter()
        .find(|job| job.name == name || job.short_name == name)
        .or_else(|| jobs.iter().find(|job| job.short_name.eq_ignore_ascii_case(name)))
}

/// prybox's settings, as the builder left them.
#[derive(Clone)]
pub struct PryboxConfig {
    pub(crate) command_name: String,
    pub(crate) jobs: Vec<JobEntry>,
    pub(crate) functions: BTreeMap<String, FnEntry>,
    pub(crate) config_values: BTreeMap<String, ConfigValue>,
    pub(crate) audit: Option<AuditHook>,
    pub(crate) audit_log: crate::guard::AuditLog,
    pub(crate) default_timeout: Option<Duration>,
    pub(crate) default_mode: Mode,
    pub(crate) production_mode: Option<Mode>,
    pub(crate) history_file: Option<PathBuf>,
    pub(crate) memory_limit: usize,
    pub(crate) dry_run_http: Vec<String>,
}

impl Default for PryboxConfig {
    fn default() -> Self {
        Self {
            command_name: "pry".into(),
            jobs: Vec::new(),
            functions: BTreeMap::new(),
            config_values: BTreeMap::new(),
            audit: None,
            audit_log: crate::guard::AuditLog::Auto,
            default_timeout: None,
            default_mode: Mode::Normal,
            // Production starts read-only: `--write` (or `/write` in the REPL) opts in...
            production_mode: Some(Mode::ReadOnly),
            history_file: None,
            memory_limit: crate::engine::Limits::default().memory,
            dry_run_http: Vec::new(),
        }
    }
}

impl fmt::Debug for PryboxConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PryboxConfig")
            .field("command_name", &self.command_name)
            .field("jobs", &self.jobs)
            .field("functions", &self.functions.keys().collect::<Vec<_>>())
            .field("default_timeout", &self.default_timeout)
            .field("default_mode", &self.default_mode)
            .field("production_mode", &self.production_mode)
            .finish_non_exhaustive()
    }
}

impl PryboxConfig {
    /// The console command's name, `pry` unless configured.
    #[must_use]
    pub fn command_name(&self) -> &str {
        &self.command_name
    }

    /// The registered job, by its queue name or its type's short name.
    #[cfg(test)]
    pub(crate) fn job(&self, name: &str) -> Option<&JobEntry> {
        find_job(&self.jobs, name)
    }

    /// The mode a session starts in for an application environment such as `production`.
    #[must_use]
    pub fn starting_mode(&self, environment: &str) -> Mode {
        match self.production_mode {
            Some(mode) if environment == "production" => mode,
            _ => self.default_mode,
        }
    }
}

/// Builds prybox's [`PryboxServiceProvider`].
#[derive(Debug, Clone)]
#[must_use]
pub struct PryboxBuilder {
    config: PryboxConfig,
}

impl PryboxBuilder {
    /// Name the console command, `pry` by default, such as `tinker`.
    pub fn command_name(mut self, name: impl Into<String>) -> Self {
        self.config.command_name = name.into();
        self
    }

    /// Let scripts dispatch `J` by name, as in `queue.dispatch("ReindexBook", { book_id: 1 })`.
    ///
    /// You rarely need this: `prybox::discover!()` (which `cargo prybox install` adds) finds every
    /// `#[job]` the crate root can name. Use `with_job` for one it can't, such as a job in another
    /// crate. It's built from the script's JSON with `serde`, so it must implement
    /// `Deserialize`. A job registered here replaces a discovered job of the same name.
    pub fn with_job<J>(mut self) -> Self
    where
        J: Job + DeserializeOwned,
    {
        let short_name = std::any::type_name::<J>()
            .rsplit("::")
            .next()
            .unwrap_or(J::NAME)
            .to_owned();
        let dispatch: JobDispatcher =
            Arc::new(|payload, options| Box::pin(crate::bindings::queue::dispatch::<J>(payload, options)));
        self.config.jobs.retain(|job| job.name != J::NAME);
        self.config.jobs.push(JobEntry {
            name: J::NAME,
            short_name,
            dispatch,
        });
        self
    }

    /// Add a function scripts may call as `name(...)` (and as `fns.name(...)`), backed by async
    /// Rust.
    ///
    /// The function receives the application and the script's arguments as JSON, and returns
    /// JSON. Read-only and dry-run sessions refuse to call it, because prybox can't know what it
    /// changes; register functions that only read with [`with_read_fn`](Self::with_read_fn).
    ///
    /// ```no_run
    /// # use prybox::Prybox;
    /// Prybox::configure().with_fn("reparseBook", |app, args| async move {
    ///     let id = args.first().and_then(|id| id.as_i64()).unwrap_or_default();
    ///     // ... call your own services ...
    ///     Ok(serde_json::json!({ "reparsed": id }))
    /// });
    /// ```
    pub fn with_fn<F, Fut>(self, name: impl Into<String>, function: F) -> Self
    where
        F: Fn(Application, Vec<Json>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = laravel::Result<Json>> + Send + 'static,
    {
        self.function(name.into(), false, function)
    }

    /// Like [`with_fn`](Self::with_fn), for a function that only reads, so read-only and dry-run
    /// sessions may call it. In those sessions it runs inside the session's rolled-back
    /// transaction, like any other query.
    pub fn with_read_fn<F, Fut>(self, name: impl Into<String>, function: F) -> Self
    where
        F: Fn(Application, Vec<Json>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = laravel::Result<Json>> + Send + 'static,
    {
        self.function(name.into(), true, function)
    }

    fn function<F, Fut>(mut self, name: String, read_only: bool, function: F) -> Self
    where
        F: Fn(Application, Vec<Json>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = laravel::Result<Json>> + Send + 'static,
    {
        let call: CustomFn = Arc::new(move |app, args| Box::pin(function(app, args)));
        self.config.functions.insert(name, FnEntry { read_only, call });
        self
    }

    /// Expose a value under `config("key")`, computed from the application's configuration.
    ///
    /// `config()` already shows every framework section and the app's own `Section`s, with
    /// secrets hidden. Use this for a value worth computing, or for a section without `Debug`.
    pub fn with_config_value<F>(mut self, key: impl Into<String>, value: F) -> Self
    where
        F: Fn(&Config) -> Json + Send + Sync + 'static,
    {
        self.config.config_values.insert(key.into(), Arc::new(value));
        self
    }

    /// Call `hook` before and after every evaluation, such as to write an audit log of what ran
    /// against production.
    pub fn on_audit<F>(mut self, hook: F) -> Self
    where
        F: Fn(&AuditEvent) + Send + Sync + 'static,
    {
        self.config.audit = Some(Arc::new(hook));
        self
    }

    /// Where prybox records each evaluation (its code, mode, user, and outcome), besides any
    /// [`on_audit`](Self::on_audit) hook. By default ([`AuditLog::Auto`](crate::AuditLog::Auto)),
    /// production sessions append to `storage/logs/prybox.log`, and other environments record
    /// nothing.
    pub fn audit_log(mut self, log: crate::guard::AuditLog) -> Self {
        self.config.audit_log = log;
        self
    }

    /// Cancel any evaluation that runs longer than `timeout`, unless `--timeout` says otherwise.
    pub fn default_timeout(mut self, timeout: Duration) -> Self {
        self.config.default_timeout = Some(timeout);
        self
    }

    /// The mode sessions start in, unless a flag chooses another. `Mode::Normal` by default.
    ///
    /// With a read-only default, `--write` opts a session into writes.
    pub fn default_mode(mut self, mode: Mode) -> Self {
        self.config.default_mode = mode;
        self
    }

    /// The mode sessions start in when `APP_ENV` is `production`: `Mode::ReadOnly` unless you
    /// choose another. A read-only start takes `--write` to allow writes, so a script or an agent
    /// pointed at production can't change data by accident.
    pub fn production_mode(mut self, mode: Mode) -> Self {
        self.config.production_mode = Some(mode);
        self
    }

    /// URLs a dry run's HTTP requests may still reach, such as a read-only internal API, as
    /// patterns like `api.example.com/*`. A dry run records every other request and answers it
    /// with an empty `200`.
    pub fn dry_run_http<S: Into<String>>(mut self, patterns: impl IntoIterator<Item = S>) -> Self {
        self.config.dry_run_http.extend(patterns.into_iter().map(Into::into));
        self
    }

    /// Where the REPL keeps its history, `~/.prybox_history` by default.
    pub fn history_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.config.history_file = Some(path.into());
        self
    }

    /// The most memory a session's JavaScript heap may use, 1 GiB by default.
    pub fn memory_limit(mut self, bytes: usize) -> Self {
        self.config.memory_limit = bytes;
        self
    }

    /// Finish configuring, and return the service provider to add with `with_providers`.
    pub fn build(self) -> PryboxServiceProvider {
        PryboxServiceProvider {
            config: Arc::new(self.config),
        }
    }
}

/// prybox's service provider. It registers the console command.
#[derive(Debug, Clone)]
pub struct PryboxServiceProvider {
    config: Arc<PryboxConfig>,
}

/// The configuration the provider registered, which the command resolves from the container.
#[derive(Debug)]
pub struct Registration {
    pub(crate) config: Arc<PryboxConfig>,
    /// Set once the read-only database guard is installed on this application.
    #[cfg_attr(not(feature = "database"), allow(dead_code))]
    pub(crate) guard_installed: OnceLock<()>,
}

impl Registration {
    /// The configuration.
    #[must_use]
    pub fn config(&self) -> &Arc<PryboxConfig> {
        &self.config
    }
}

impl ServiceProvider for PryboxServiceProvider {
    fn config(&self, _config: &mut Config, _env: &Env) {}

    fn register(&self, app: &mut Registrar) {
        app.instance(Registration {
            config: Arc::clone(&self.config),
            guard_installed: OnceLock::new(),
        });
        crate::command::register(app.commands(), &self.config.command_name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_can_start_in_its_own_mode() {
        let config = Prybox::configure().production_mode(Mode::ReadOnly).build().config;
        assert_eq!(config.starting_mode("production"), Mode::ReadOnly);
        assert_eq!(config.starting_mode("local"), Mode::Normal);

        let config = Prybox::configure().default_mode(Mode::DryRun).build().config;
        assert_eq!(config.starting_mode("local"), Mode::DryRun);
        assert_eq!(
            config.starting_mode("production"),
            Mode::ReadOnly,
            "production starts read-only unless it's told otherwise"
        );

        let config = Prybox::configure().production_mode(Mode::Normal).build().config;
        assert_eq!(config.starting_mode("production"), Mode::Normal);
    }

    #[test]
    fn jobs_are_found_by_queue_name_or_type_name() {
        let config = PryboxConfig {
            jobs: vec![JobEntry {
                name: "reindex-book",
                short_name: "ReindexBook".into(),
                dispatch: Arc::new(|_, _| Box::pin(async { Ok(Json::Null) })),
            }],
            ..PryboxConfig::default()
        };
        assert!(config.job("reindex-book").is_some());
        assert!(config.job("ReindexBook").is_some());
        assert!(config.job("reindexbook").is_some());
        assert!(config.job("Other").is_none());
    }
}
