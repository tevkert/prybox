//! The interactive REPL: a `reedline` frontend over a [`Session`].

mod commands;
mod editor;

use std::io::IsTerminal as _;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use crate::output::palette;
use laravel::Application;

use self::commands::{Outcome, ReplState};
use self::editor::{CompletionData, Editor, Input, PromptState, SharedCompletion};
use crate::engine::LogLevel;
use crate::guard::Mode;
use crate::output::{self, RenderStyle};
use crate::session::{Session, SessionOptions};

pub(crate) struct Options {
    pub mode: Mode,
    pub timeout: Option<Duration>,
    pub history: Option<PathBuf>,
    pub environment: String,
    /// Files to run before the first prompt, as `(name, source)`.
    pub includes: Vec<(String, String)>,
}

pub(crate) async fn run(app: &Application, options: Options) -> laravel::Result<u8> {
    let session = Session::start(
        app,
        SessionOptions {
            mode: options.mode,
            timeout: options.timeout,
            relax_declarations: true,
            origin: "repl".into(),
            log_sink: Arc::new(print_log),
        },
    )
    .await?;

    let completion: SharedCompletion = Arc::new(RwLock::new(CompletionData::default()));
    refresh_completion(&session, &completion).await;

    let (editor, warning) = Editor::spawn(history_path(options.history), Arc::clone(&completion))?;
    banner(&session, &options.environment);
    // Columns for completion, while the user types the first input...
    let shared = Arc::clone(&completion);
    session.load_schema_in_background(move |schema| {
        shared.write().unwrap_or_else(PoisonError::into_inner).tables = schema.tables
    });
    if let Some(warning) = warning {
        println!("{}", palette::paint(palette::WARNING, warning));
    }

    for (name, source) in &options.includes {
        let evaluation = session.eval(source).await;
        match &evaluation.result {
            Ok(_) => println!("{}", palette::paint(palette::MUTED, format!("Included {name}."))),
            Err(error) => {
                eprintln!("{}", palette::paint(palette::ERROR, format!("{name} failed:")));
                eprintln!(
                    "{}",
                    output::error(error, palette::enabled() && std::io::stderr().is_terminal())
                );
            }
        }
    }
    refresh_completion(&session, &completion).await;

    // While a script runs, Ctrl+C cancels it instead of ending the process. The watcher runs on
    // its own task, so it can interrupt a busy loop that never yields to the runtime...
    let cancel = session.cancel_handle();
    let watcher = tokio::spawn(async move {
        while tokio::signal::ctrl_c().await.is_ok() {
            cancel.cancel();
        }
    });

    let mut state = ReplState {
        auto_table: true,
        last_output: None,
        last_input: None,
        environment: options.environment.clone(),
    };
    let mut prefill = None;

    loop {
        let prompt = PromptState {
            mode: session.mode(),
            environment: options.environment.clone(),
        };
        match editor.read(prompt, prefill.take()).await {
            Input::Line(line) => {
                if line.trim().is_empty() {
                    continue;
                }
                let defined = |name: &str| {
                    completion
                        .read()
                        .unwrap_or_else(PoisonError::into_inner)
                        .globals
                        .iter()
                        .any(|(global, _)| global == name)
                };
                let command = commands::bare_command(&line, defined).map(str::to_owned);
                if command.is_some() || commands::is_slash_command(line.trim_start()) {
                    let command = command.unwrap_or_else(|| line.clone());
                    match commands::run(&session, &editor, &mut state, &command).await {
                        Outcome::Continue => {}
                        Outcome::Quit => break,
                        Outcome::ClearScreen => editor.clear_screen(),
                        Outcome::Prefill(text) => prefill = Some(text),
                    }
                    refresh_completion(&session, &completion).await;
                    continue;
                }

                state.last_input = Some(line.clone());
                evaluate(&session, &mut state, &line).await;
                refresh_completion(&session, &completion).await;
            }
            // Ctrl+C with text clears it; at an empty prompt it leaves, as in tinker. (While a
            // script runs, it cancels the script instead, and the session stays open.)
            Input::Cleared => continue,
            Input::Interrupted | Input::Eof => break,
            Input::Failed(error) => {
                eprintln!(
                    "{}",
                    palette::paint(palette::ERROR, format!("The terminal failed: {error}"))
                );
                watcher.abort();
                return Ok(1);
            }
        }
    }

    watcher.abort();
    Ok(0)
}

async fn evaluate(session: &Session, state: &mut ReplState, source: &str) {
    let evaluation = session.eval(source).await;
    let style = RenderStyle {
        color: palette::enabled() && std::io::stdout().is_terminal(),
        auto_table: state.auto_table,
        width: None,
        raw_strings: false,
    };

    match &evaluation.result {
        Ok(result) => {
            if let Some(rendered) = output::render(result, &style) {
                println!("{rendered}");
                state.last_output = output::render(result, &RenderStyle { color: false, ..style });
            }
        }
        Err(error) => {
            eprintln!(
                "{}",
                output::error(error, palette::enabled() && std::io::stderr().is_terminal())
            );
            if error.name() == "SyntaxError" && source.contains("await") && !source.trim_start().starts_with("await") {
                // QuickJS reports top-level await in a few positions (such as inside a non-async
                // arrow function) as a syntax error; point at the likely fix...
                eprintln!(
                    "{}",
                    palette::paint(
                        palette::MUTED,
                        "Hint: `await` works at the top level, and inside `async` functions."
                    )
                );
            }
        }
    }

    if evaluation.abandoned_transactions > 0 {
        eprintln!(
            "{}",
            palette::paint(
                palette::WARNING,
                format!(
                    "Rolled back {} transaction(s) the input left open.",
                    evaluation.abandoned_transactions
                )
            )
        );
    }
    if let Some(effects) = evaluation.effects.as_ref().filter(|effects| !effects.is_empty()) {
        eprintln!(
            "{}",
            palette::paint(palette::WARNING, "The dry run recorded these instead of sending them:")
        );
        for line in effects.lines() {
            eprintln!("{}", palette::paint(palette::MUTED, format!("  {line}")));
        }
    }
    if evaluation.duration >= Duration::from_millis(250) {
        println!(
            "{}",
            palette::paint(palette::MUTED, format!("({:.2}s)", evaluation.duration.as_secs_f64()))
        );
    }
}

fn print_log(level: LogLevel, message: String) {
    let color = palette::enabled() && std::io::stdout().is_terminal();
    match level {
        LogLevel::Log | LogLevel::Info => println!("{message}"),
        LogLevel::Debug => println!(
            "{}",
            if color {
                palette::paint(palette::MUTED, message).to_string()
            } else {
                message
            }
        ),
        LogLevel::Warn => eprintln!(
            "{}",
            if color {
                palette::paint(palette::WARNING, message).to_string()
            } else {
                message
            }
        ),
        LogLevel::Error => eprintln!(
            "{}",
            if color {
                palette::paint(palette::ERROR, message).to_string()
            } else {
                message
            }
        ),
        LogLevel::Table => {
            let table: serde_json::Value = serde_json::from_str(&message).unwrap_or_default();
            let rows = table["rows"].as_array().cloned().unwrap_or_default();
            let columns: Option<Vec<String>> = table["columns"]
                .as_array()
                .map(|columns| columns.iter().filter_map(|c| c.as_str().map(str::to_owned)).collect());
            let style = RenderStyle {
                color,
                ..RenderStyle::default()
            };
            println!("{}", output::table(&rows, columns.as_deref(), &style));
        }
    }
}

async fn refresh_completion(session: &Session, completion: &SharedCompletion) {
    let globals = session.completion_index().await;
    let schema = session.schema();
    let jobs = session.jobs().into_iter().map(|(short_name, _)| short_name).collect();
    let commands = laravel::console::commands()
        .get_subcommands()
        .filter(|command| !command.is_hide_set())
        .map(|command| command.get_name().to_owned())
        .collect();

    let mut data = completion.write().unwrap_or_else(PoisonError::into_inner);
    data.globals = globals;
    data.tables = schema.tables;
    data.models = session
        .models()
        .into_iter()
        .map(|(name, table, _)| (name, table))
        .collect();
    data.factories = session.factories();
    data.jobs = jobs;
    data.commands = commands;
}

/// The history file: the `--history` flag or `history_file` setting, then `.prybox_history` in
/// the working directory when it exists, then `~/.prybox_history`.
fn history_path(configured: Option<PathBuf>) -> Option<PathBuf> {
    if configured.is_some() {
        return configured;
    }
    let local = PathBuf::from(".prybox_history");
    if local.exists() {
        return Some(local);
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|home| PathBuf::from(home).join(".prybox_history"))
}

fn banner(session: &Session, environment: &str) {
    let schema = session.schema();
    let mut parts = vec![
        format!("prybox {}", env!("CARGO_PKG_VERSION")),
        format!("Laravel for Rust {}", laravel::VERSION),
        environment.to_owned(),
    ];
    if let Some(driver) = &schema.driver {
        parts.push(driver.clone());
    }
    println!("{}", palette::paint(palette::MUTED, parts.join(" · ")));

    // Only what needs attention gets its own line...
    if environment == "production" {
        println!("{}", palette::paint(palette::ERROR, "This is production."));
    }
    match session.mode() {
        Mode::ReadOnly => println!("{}", palette::paint(palette::SAFE, "Read-only: writes are refused.")),
        Mode::DryRun => println!(
            "{}",
            palette::paint(palette::WARNING, "Dry run: database writes roll back after each input.")
        ),
        Mode::Normal => {}
    }
    if let Some(error) = &schema.error {
        println!(
            "{}",
            palette::paint(
                palette::WARNING,
                format!("Couldn't read the database schema, so `db.<table>` queries are off: {error}")
            )
        );
    }
}
