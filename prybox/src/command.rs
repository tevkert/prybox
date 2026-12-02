//! The `pry` console command.

use std::io::IsTerminal as _;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

use laravel::Application;
use laravel::console::clap::{self, ArgMatches, CommandFactory, FromArgMatches, Parser};
use laravel::console::{Commands, Console};

use crate::builder::Registration;
use crate::guard::Mode;

/// Open an interactive console, or run a script against the application.
#[derive(clap::Parser, Debug, Clone, Default)]
#[command(
    name = "pry",
    after_help = "Examples:\n  pry                                     interactive REPL\n  pry -e 'await db.books.count()'            run code and print the result\n  pry -e 'await db.users.first()' --json --read-only --timeout 10\n  echo 'await db.query(\"select 1\")' | pry --json\n  pry scripts/backfill.js --dry-run\n  pry -i scripts/helpers.js                load helpers, then open the REPL"
)]
pub struct PryArgs {
    /// A JavaScript file to run instead of opening the REPL.
    #[arg(value_name = "FILE")]
    pub file: Option<PathBuf>,

    /// Run FILE first, then open the REPL (or run the script) with its variables and functions.
    /// Repeat it to include several files.
    #[arg(short = 'i', long = "include", value_name = "FILE")]
    pub include: Vec<PathBuf>,

    /// Run CODE and exit, printing the value of its last expression.
    #[arg(short = 'e', long = "execute", value_name = "CODE", conflicts_with = "file")]
    pub execute: Option<String>,

    /// Print one JSON object on stdout, whether the script succeeds or fails.
    #[arg(long)]
    pub json: bool,

    /// Refuse every write, and roll back each evaluation's transaction.
    #[arg(long = "read-only", visible_alias = "ro", conflicts_with_all = ["dry_run", "write"])]
    pub read_only: bool,

    /// Run database writes in a transaction that always rolls back. Record mail, notifications,
    /// SMS, broadcasts, and HTTP requests instead of sending them, and refuse other side effects.
    #[arg(long = "dry-run", conflicts_with = "write")]
    pub dry_run: bool,

    /// Allow writes when prybox is configured to start read-only.
    #[arg(long)]
    pub write: bool,

    /// Cancel any evaluation that runs longer than SECONDS.
    #[arg(long, value_name = "SECONDS")]
    pub timeout: Option<f64>,

    /// Keep the REPL's history in PATH instead of ~/.prybox_history.
    #[arg(long, value_name = "PATH")]
    pub history: Option<PathBuf>,

    /// Print everything this app offers scripts, as JSON: models, functions, jobs, events,
    /// notifications, routes, tables, and the session's mode. An agent's first call.
    #[arg(long, conflicts_with_all = ["file", "execute", "serve"])]
    pub describe: bool,

    /// Keep one session open and run scripts sent as JSON lines on stdin, one response per line on
    /// stdout: `{"id": 1, "code": "await User.count()"}`. For tools and agents that run several
    /// scripts in a row.
    #[arg(long, conflicts_with_all = ["file", "execute"])]
    pub serve: bool,

    /// With --json, show at most N items of each list in the result, and say what was cut, so a
    /// large table doesn't flood the caller. 0 shows everything.
    #[arg(long, value_name = "N", default_value_t = crate::headless::DEFAULT_MAX_ROWS)]
    pub max_rows: usize,
}

/// The command, with a name chosen when it's registered.
#[derive(Debug, Clone, Default)]
pub struct Pry {
    args: PryArgs,
}

/// The name `register` sets before adding the command. Clap reads a command's name from its
/// type, so the configured name has to reach `CommandFactory::command` this way.
static NAME: Mutex<Option<&'static str>> = Mutex::new(None);

fn name() -> &'static str {
    NAME.lock().unwrap_or_else(PoisonError::into_inner).unwrap_or("pry")
}

/// Register the command under `name`.
pub(crate) fn register(commands: &mut Commands, command_name: &str) {
    // Two applications may register at once, as parallel tests do: hold a lock from setting the
    // name until clap has read it, so neither picks up the other's name. (`name()` takes `NAME`'s
    // own lock, so this has to be a separate one.)
    static REGISTERING: Mutex<()> = Mutex::new(());
    let _registering = REGISTERING.lock().unwrap_or_else(PoisonError::into_inner);

    let mut name = NAME.lock().unwrap_or_else(PoisonError::into_inner);
    if name.is_none_or(|current| current != command_name) {
        *name = Some(Box::leak(command_name.to_owned().into_boxed_str()));
    }
    drop(name);
    commands.add::<Pry>();
}

impl CommandFactory for Pry {
    fn command() -> clap::Command {
        PryArgs::command().name(name())
    }

    fn command_for_update() -> clap::Command {
        PryArgs::command_for_update().name(name())
    }
}

impl FromArgMatches for Pry {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        PryArgs::from_arg_matches(matches).map(|args| Self { args })
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        self.args.update_from_arg_matches(matches)
    }
}

impl Parser for Pry {}

#[laravel::console::command(long_running)]
impl Pry {
    async fn handle(self, app: &Application, console: &mut Console) -> laravel::Result<u8> {
        let (json, serve) = (self.args.json || self.args.describe, self.args.serve);
        match run(self.args, app, console).await {
            // A machine reader still gets one line on stdout for a failure before the script runs:
            // the --serve ready line, or the --json envelope...
            Err(error) if serve => {
                console.line(serde_json::json!({ "ready": false, "v": crate::headless::ENVELOPE, "error": format!("{error:#}") }).to_string());
                Ok(crate::headless::EXIT_ERROR)
            }
            Err(error) if json => {
                console.line(crate::headless::setup_failure(&format!("{error:#}")).to_string());
                Ok(crate::headless::EXIT_ERROR)
            }
            result => result,
        }
    }
}

/// What the command was asked to run.
pub(crate) enum Script {
    Code { source: String, origin: &'static str },
    Interactive,
}

async fn run(args: PryArgs, app: &Application, console: &mut Console) -> laravel::Result<u8> {
    let registration = laravel::resolve::<Registration>().await?;
    let config = &registration.config;

    let environment = app.config().app.env.as_str().to_owned();
    let mode = if args.read_only {
        Mode::ReadOnly
    } else if args.dry_run {
        Mode::DryRun
    } else if args.write {
        Mode::Normal
    } else {
        config.starting_mode(&environment)
    };
    let timeout = match args.timeout {
        Some(seconds) => crate::engine::timeout_from_seconds(seconds)
            .map_err(|error| laravel::Error::msg(format!("--timeout: {error}")))?,
        None => config.default_timeout,
    };

    if args.serve {
        let mut includes = Vec::with_capacity(args.include.len());
        for path in &args.include {
            let source = std::fs::read_to_string(path)
                .map_err(|error| laravel::Error::msg(format!("can't read `{}`: {error}", path.display())))?;
            includes.push((path.display().to_string(), source));
        }
        let options = crate::serve::Options {
            mode,
            timeout,
            includes,
            max_rows: args.max_rows,
            environment,
        };
        return crate::serve::run(app, options).await;
    }

    let script = if args.describe {
        Script::Code {
            source: "await prybox.describe()".into(),
            origin: "describe",
        }
    } else if let Some(code) = &args.execute {
        Script::Code {
            source: code.clone(),
            origin: "execute",
        }
    } else if let Some(file) = &args.file {
        let source = std::fs::read_to_string(file)
            .map_err(|error| laravel::Error::msg(format!("can't read `{}`: {error}", file.display())))?;
        Script::Code { source, origin: "file" }
    } else if std::io::stdin().is_terminal() && console.is_interactive() && !args.json {
        Script::Interactive
    } else if std::io::stdin().is_terminal() {
        let message = "Nothing to run: pass code with -e, a file, or pipe a script to stdin.";
        if args.json {
            console.line(crate::headless::setup_failure(message).to_string());
        } else {
            console.error(message);
        }
        return Ok(2);
    } else {
        let mut source = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut source)?;
        Script::Code {
            source,
            origin: "stdin",
        }
    };

    let mut includes = Vec::with_capacity(args.include.len());
    for path in &args.include {
        let source = std::fs::read_to_string(path)
            .map_err(|error| laravel::Error::msg(format!("can't read `{}`: {error}", path.display())))?;
        includes.push((path.display().to_string(), source));
    }

    match script {
        Script::Code { source, origin } => {
            let options = crate::headless::Options {
                mode,
                timeout,
                json: args.json || args.describe,
                origin,
                includes,
                max_rows: if args.describe { 0 } else { args.max_rows },
            };
            crate::headless::run(app, console, &source, options).await
        }
        Script::Interactive => {
            let history = args.history.or_else(|| config.history_file.clone());
            let options = crate::repl::Options {
                mode,
                timeout,
                history,
                environment,
                includes,
            };
            crate::repl::run(app, options).await
        }
    }
}
