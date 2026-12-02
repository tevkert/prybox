//! The REPL's slash commands, such as `/tables` and `/ro`.

use std::io::Write as _;

use crate::output::palette;
use serde_json::{Value as Json, json};

use crate::guard::Mode;
use crate::output::{self, RenderStyle};
use crate::session::Session;

/// Every slash command, with its help.
pub(crate) const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/help", "show commands and the scripting API"),
    ("/tables", "list the database's tables, as db.<table> queries"),
    ("/schema", "show a table's columns: /schema books"),
    ("/models", "list the models scripts can use, such as User"),
    ("/fns", "list the functions scripts can call, with their parameters"),
    ("/jobs", "list the jobs registered for queue.dispatch"),
    ("/routes", "list the application's routes"),
    ("/ro", "toggle read-only mode (writes refused, transaction rolled back)"),
    ("/dry", "toggle dry-run mode (writes rolled back after each input)"),
    ("/write", "allow writes, even in production"),
    (
        "/timeout",
        "show or set the evaluation timeout: /timeout 30, /timeout off",
    ),
    ("/table", "toggle showing arrays of rows as tables"),
    ("/copy", "copy the last result to the clipboard"),
    ("/edit", "write the next input in $EDITOR"),
    ("/vars", "list the variables you've defined"),
    ("/wtf", "show the last error with its full stack"),
    (
        "/history",
        "show recent inputs, or those containing text: /history books",
    ),
    (
        "/timeit",
        "time an input: /timeit await db.books.count(), /timeit -n 10 ...",
    ),
    ("/reload", "read the database schema again"),
    ("/clear", "clear the screen"),
    ("/quit", "leave prybox (also /exit, Ctrl+C, Ctrl+D)"),
];

/// Whether `input` is a slash command, rather than JavaScript that starts with a regex, as
/// `/hello world/.test(s)` does: a word that isn't a command, with a `/` later on the line, is a
/// regex.
pub(crate) fn is_slash_command(input: &str) -> bool {
    if input.contains('\n') {
        return false;
    }
    if input.trim_end() == "/?" {
        return true;
    }
    let Some(rest) = input.strip_prefix('/') else {
        return false;
    };
    let name: String = rest.chars().take_while(char::is_ascii_alphabetic).collect();
    if name.is_empty() || !rest[name.len()..].chars().next().is_none_or(char::is_whitespace) {
        return false;
    }
    let known = SLASH_COMMANDS
        .iter()
        .chain(ALIASES)
        .any(|(command, _)| command[1..] == name);
    known || !rest[name.len()..].contains('/')
}

/// Other names the commands answer to.
const ALIASES: &[(&str, &str)] = &[
    ("/h", ""),
    ("/q", ""),
    ("/exit", ""),
    ("/cls", ""),
    ("/readonly", ""),
    ("/dryrun", ""),
    ("/ls", ""),
];

/// A bare word that means a command, such as `clear` or `exit`, as its slash command.
///
/// `defined` says whether the script defined a global with that name, which wins.
pub(crate) fn bare_command(input: &str, defined: impl Fn(&str) -> bool) -> Option<&'static str> {
    let command = match input.trim().trim_end_matches(';') {
        "clear" | "cls" => "/clear",
        "exit" | "quit" => "/quit",
        "help" => "/help",
        _ => return None,
    };
    (!defined(input.trim().trim_end_matches(';'))).then_some(command)
}

/// What the REPL does after a slash command.
pub(crate) enum Outcome {
    Continue,
    Quit,
    ClearScreen,
    /// Put this text in the next prompt's buffer.
    Prefill(String),
}

/// The REPL's own settings that slash commands change.
pub(crate) struct ReplState {
    pub auto_table: bool,
    pub last_output: Option<String>,
    pub last_input: Option<String>,
    pub environment: String,
}

pub(crate) async fn run(
    session: &Session,
    editor: &super::editor::Editor,
    state: &mut ReplState,
    input: &str,
) -> Outcome {
    let input = input.trim();
    let (name, argument) = input
        .split_once(char::is_whitespace)
        .map_or((input, ""), |(n, a)| (n, a.trim()));
    let style = RenderStyle {
        color: palette::enabled(),
        auto_table: true,
        width: None,
        raw_strings: false,
    };

    match name {
        "/help" | "/h" | "/?" => println!("{}{}", help(), app_help(session)),
        "/quit" | "/exit" | "/q" => return Outcome::Quit,
        "/clear" | "/cls" => return Outcome::ClearScreen,

        "/tables" => {
            session.load_schema().await;
            let schema = session.schema();
            if let Some(error) = &schema.error {
                println!(
                    "{}",
                    palette::paint(palette::WARNING, format!("The schema couldn't be read: {error}"))
                );
            }
            let rows: Vec<Json> = schema
                .tables
                .iter()
                .map(|table| {
                    json!({
                        "table": table.name,
                        "proxy": table.proxy,
                        "columns": table.columns.len(),
                        "primary key": table.primary_key.join(", "),
                    })
                })
                .collect();
            if rows.is_empty() {
                println!("No tables.");
            } else {
                println!("{}", output::table(&rows, None, &style));
            }
        }

        "/schema" => {
            if argument.is_empty() {
                println!("Usage: /schema <table>");
                return Outcome::Continue;
            }
            session.load_schema().await;
            let schema = session.schema();
            match schema.table(argument) {
                None => println!(
                    "{}",
                    palette::paint(palette::ERROR, format!("No table named `{argument}`."))
                ),
                Some(table) => {
                    let rows: Vec<Json> = table
                        .columns
                        .iter()
                        .map(|column| {
                            json!({
                                "column": column.name,
                                "type": column.type_name,
                                "nullable": column.nullable,
                                "default": column.default,
                                "key": if table.primary_key.contains(&column.name) { "PK" } else { "" },
                                "auto": column.auto_increment,
                            })
                        })
                        .collect();
                    let title = match &table.proxy {
                        Some(query) => format!("{} ({query})", table.name),
                        None => table.name.clone(),
                    };
                    println!("{}", palette::paint(palette::KEY, title));
                    println!("{}", output::table(&rows, None, &style));
                }
            }
        }

        "/models" => {
            let models = session.models();
            if models.is_empty() {
                println!(
                    "No models. Add `prybox::discover!();` to src/lib.rs or src/main.rs (`cargo prybox install` does it for you)."
                );
            } else {
                let factories = session.factories();
                let scopes = session.scopes();
                let methods = session.model_methods();
                let rows: Vec<Json> = models
                    .into_iter()
                    .map(|(name, table, relations)| {
                        let factory = factories.iter().find(|(model, _)| *model == name).map_or_else(
                            || "-".to_owned(),
                            |(_, states)| if states.is_empty() { "yes".to_owned() } else { format!("states: {}", states.join(", ")) },
                        );
                        let scopes = scopes.iter().find(|(model, _)| *model == name).map_or_else(|| "-".to_owned(), |(_, names)| names.join(", "));
                        let methods = methods.iter().find(|(model, _)| *model == name).map_or_else(|| "-".to_owned(), |(_, names)| names.join(", "));
                        json!({ "model": name, "table": table, "relations": relations.join(", "), "scopes": scopes, "methods": methods, "factory": factory })
                    })
                    .collect();
                println!("{}", output::table(&rows, None, &style));
                println!(
                    "{}",
                    palette::paint(
                        palette::MUTED,
                        "Writes go through the model: hooks and events run, and passwords are hashed."
                    )
                );
            }
        }

        "/fns" => {
            let functions = session.functions();
            if functions.is_empty() {
                println!("No functions. Mark one `#[prybox::expose]`, or register it with `.with_fn(..)`.");
            } else {
                let rows: Vec<Json> = functions
                    .iter()
                    .map(|function| {
                        let params = if function.source == "with_fn" {
                            "(...)".to_owned()
                        } else {
                            let list: Vec<String> = function
                                .params
                                .iter()
                                .map(|(name, ty)| format!("{name}: {ty}"))
                                .collect();
                            format!("({})", list.join(", "))
                        };
                        json!({
                            "function": format!("{}{params}", function.name),
                            "reads only": function.read_only,
                            "description": function.doc,
                        })
                    })
                    .collect();
                println!("{}", output::table(&rows, None, &style));
            }
        }

        "/jobs" => {
            let jobs = session.jobs();
            if jobs.is_empty() {
                println!(
                    "No jobs. Add `prybox::discover!();` to src/lib.rs or src/main.rs (`cargo prybox install` does it for you)."
                );
            } else {
                let rows: Vec<Json> = jobs
                    .iter()
                    .map(|(job, name)| json!({ "job": job, "queue name": name }))
                    .collect();
                println!("{}", output::table(&rows, None, &style));
                println!(
                    "Dispatch with queue.dispatch(\"{}\", {{ ... }}) or queue.dispatchSync(...); give model fields as keys.",
                    jobs[0].0
                );
            }
        }

        "/routes" => {
            let rows: Vec<Json> = session
                .app()
                .routes()
                .iter()
                .map(|route| json!({ "methods": route.methods.join("|"), "uri": route.uri, "handler": route.handler }))
                .collect();
            if rows.is_empty() {
                println!("No routes.");
            } else {
                println!("{}", output::table(&rows, None, &style));
            }
        }

        // Leaving a mode returns to normal, except in production, where writes take `/write`...
        "/ro" | "/readonly" | "/dry" | "/dryrun" => {
            let toggled = if matches!(name, "/ro" | "/readonly") {
                Mode::ReadOnly
            } else {
                Mode::DryRun
            };
            let mode = match (session.mode() == toggled, state.environment == "production") {
                (false, _) => toggled,
                (true, false) => Mode::Normal,
                (true, true) if toggled == Mode::DryRun => Mode::ReadOnly,
                (true, true) => {
                    println!(
                        "{}",
                        palette::paint(palette::WARNING, "This is production: allow writes with /write.")
                    );
                    return Outcome::Continue;
                }
            };
            session.set_mode(mode);
            announce_mode(mode, &state.environment);
        }
        "/write" => {
            session.set_mode(Mode::Normal);
            announce_mode(Mode::Normal, &state.environment);
        }

        "/timeout" => match argument {
            "" => match session.timeout() {
                Some(timeout) => println!("Evaluations time out after {:?}.", timeout),
                None => println!("Evaluations have no timeout."),
            },
            "off" | "none" | "0" => {
                session.set_timeout(None);
                println!("Evaluations have no timeout.");
            }
            seconds => match seconds
                .trim_end_matches('s')
                .parse::<f64>()
                .map(|seconds| (seconds, crate::engine::timeout_from_seconds(seconds)))
            {
                Ok((seconds, Ok(Some(timeout)))) => {
                    session.set_timeout(Some(timeout));
                    println!("Evaluations time out after {seconds}s.");
                }
                _ => println!("Usage: /timeout <seconds> or /timeout off"),
            },
        },

        "/table" => {
            state.auto_table = !state.auto_table;
            println!(
                "Arrays of rows show as {}.",
                if state.auto_table { "tables" } else { "JSON" }
            );
        }

        "/copy" => match &state.last_output {
            None => println!("Nothing to copy yet."),
            Some(text) => {
                let how = copy_to_clipboard(text);
                println!("Copied {} characters{how}.", text.chars().count());
            }
        },

        "/edit" => {
            let initial = if argument.is_empty() {
                state.last_input.clone().unwrap_or_default()
            } else {
                argument.to_owned()
            };
            match edit(&initial).await {
                Ok(text) if text.trim().is_empty() => println!("Nothing to run."),
                Ok(text) => {
                    println!(
                        "{}",
                        palette::paint(palette::MUTED, "Review the script, then press Enter to run it.")
                    );
                    return Outcome::Prefill(text.trim_end().to_owned());
                }
                Err(error) => println!("{}", palette::paint(palette::ERROR, error)),
            }
        }

        "/vars" | "/ls" => {
            let variables = session.user_variables().await;
            if variables.is_empty() {
                println!(
                    "{}",
                    palette::paint(
                        palette::MUTED,
                        "No variables yet. `_` holds the last result and `_e` the last error."
                    )
                );
            } else {
                let rows: Vec<Json> = variables
                    .into_iter()
                    .map(|(name, kind, value)| json!({ "name": name, "type": kind, "value": value }))
                    .collect();
                println!("{}", output::table(&rows, None, &style));
            }
        }

        "/wtf" => match session.last_error().await {
            None => println!("{}", palette::paint(palette::MUTED, "No error yet.")),
            Some((name, message, stack)) => {
                println!("{}", palette::paint(palette::ERROR, format!("{name}: {message}")));
                for frame in stack.lines().map(str::trim).filter(|frame| !frame.is_empty()) {
                    println!("{}", palette::paint(palette::MUTED, format!("    {frame}")));
                }
            }
        },

        "/history" => {
            let mut entries = editor.history(argument, 20).await;
            entries.reverse();
            if entries.is_empty() {
                println!("{}", palette::paint(palette::MUTED, "Nothing in the history matches."));
            }
            for entry in entries {
                let mut lines = entry.lines();
                println!("  {}", lines.next().unwrap_or_default());
                for line in lines {
                    println!("  {}", palette::paint(palette::MUTED, line));
                }
            }
        }

        "/timeit" => {
            let (runs, code) = parse_timeit(argument);
            if code.is_empty() {
                println!("Usage: /timeit [-n RUNS] <code>, such as /timeit -n 10 await db.books.count()");
                return Outcome::Continue;
            }
            let mut times = Vec::with_capacity(runs);
            let mut last = None;
            for _ in 0..runs {
                let evaluation = session.eval(code).await;
                times.push(evaluation.duration.as_secs_f64() * 1000.0);
                match evaluation.result {
                    Ok(output) => last = Some(output),
                    Err(error) => {
                        eprintln!("{}", output::error(&error, true));
                        return Outcome::Continue;
                    }
                }
            }
            if let Some(rendered) = last.as_ref().and_then(|output| output::render(output, &style)) {
                println!("{rendered}");
            }
            let total: f64 = times.iter().sum();
            let min = times.iter().copied().fold(f64::INFINITY, f64::min);
            let max = times.iter().copied().fold(0.0, f64::max);
            let summary = if runs == 1 {
                format!("took {total:.3} ms")
            } else {
                format!(
                    "{runs} runs: avg {:.3} ms, min {min:.3} ms, max {max:.3} ms",
                    total / runs as f64
                )
            };
            println!("{}", palette::paint(palette::MUTED, summary));
        }

        "/reload" => match session.reload_schema().await {
            Ok(()) => {
                // Their columns too, for completion...
                session.load_schema().await;
                println!("Read {} tables.", session.schema().tables.len());
            }
            Err(error) => println!("{}", palette::paint(palette::ERROR, format!("{error:#}"))),
        },

        other => {
            println!(
                "{}",
                palette::paint(
                    palette::ERROR,
                    format!("Unknown command `{other}`. Type /help for the list.")
                )
            );
        }
    }

    Outcome::Continue
}

/// `-n RUNS` or `--num=RUNS` before the code, defaulting to one run.
fn parse_timeit(argument: &str) -> (usize, &str) {
    let argument = argument.trim();
    let runs_and_rest = argument.strip_prefix("-n").map(str::trim_start).or_else(|| {
        argument
            .strip_prefix("--num=")
            .or_else(|| argument.strip_prefix("--num"))
            .map(str::trim_start)
    });
    if let Some(rest) = runs_and_rest {
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(runs) = digits.parse::<usize>() {
            return (runs.clamp(1, 100_000), rest[digits.len()..].trim());
        }
    }
    (1, argument)
}

fn announce_mode(mode: Mode, environment: &str) {
    match mode {
        Mode::ReadOnly => println!(
            "{}",
            palette::paint(
                palette::SAFE,
                "Read-only: writes are refused, and each input's transaction rolls back."
            )
        ),
        Mode::DryRun => println!(
            "{}",
            palette::paint(palette::WARNING, "Dry run: database writes roll back after each input.")
        ),
        Mode::Normal if environment == "production" => {
            println!(
                "{}",
                palette::paint(palette::ERROR, "Writes are enabled against PRODUCTION.")
            );
        }
        Mode::Normal => println!("Writes are enabled."),
    }
}

/// Copy with OSC 52, which most terminals support, even over SSH, and with the system clipboard
/// command when there is one.
fn copy_to_clipboard(text: &str) -> &'static str {
    let encoded = base64(text.as_bytes());
    print!("\u{1b}]52;c;{encoded}\u{7}");
    let _ = std::io::stdout().flush();

    let commands: &[(&str, &[&str])] = &[
        ("pbcopy", &[]),
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    for (program, args) in commands {
        let child = std::process::Command::new(program)
            .args(*args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if let Ok(mut child) = child {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if child.wait().is_ok_and(|status| status.success()) {
                return " to the clipboard";
            }
        }
    }
    " (through the terminal)"
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Open `$VISUAL` or `$EDITOR` (or `vi`) on a temporary script, and return what was saved.
async fn edit(initial: &str) -> Result<String, String> {
    let path = std::env::temp_dir().join(format!("prybox-{}.js", std::process::id()));
    std::fs::write(&path, initial).map_err(|error| format!("can't write {}: {error}", path.display()))?;
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".into());

    let script_path = path.clone();
    let status = tokio::task::spawn_blocking(move || {
        let mut parts = editor.split_whitespace();
        let program = parts.next().unwrap_or("vi").to_owned();
        std::process::Command::new(program)
            .args(parts)
            .arg(&script_path)
            .status()
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| format!("can't start the editor: {error}"))?;

    let text = std::fs::read_to_string(&path).map_err(|error| error.to_string());
    let _ = std::fs::remove_file(&path);
    if !status.success() {
        return Err(format!("the editor exited with {status}"));
    }
    text
}

/// What this app offers scripts, from the session: its models, functions, jobs, events, and
/// notifications, so `/help` shows the real names rather than the demo's.
fn app_help(session: &Session) -> String {
    let heading = |text: &str| palette::paint(palette::KEY, text.to_owned()).to_string();
    let list = |names: Vec<String>| {
        let shown: Vec<String> = names.iter().take(12).cloned().collect();
        let more = names.len().saturating_sub(shown.len());
        let mut text = shown.join(", ");
        if more > 0 {
            text.push_str(&format!(", and {more} more"));
        }
        text
    };
    let mut lines = Vec::new();
    let models: Vec<String> = session.models().into_iter().map(|(name, _, _)| name).collect();
    if !models.is_empty() {
        lines.push(format!("  models         {}   (/models)", list(models)));
    }
    let functions: Vec<String> = session
        .functions()
        .iter()
        .map(|function| function.name.clone())
        .collect();
    if !functions.is_empty() {
        lines.push(format!("  functions      {}   (/fns)", list(functions)));
    }
    let jobs: Vec<String> = session.jobs().into_iter().map(|(short_name, _)| short_name).collect();
    if !jobs.is_empty() {
        lines.push(format!(
            "  jobs           {}   queue.dispatch(\"Name\", {{ .. }})",
            list(jobs)
        ));
    }
    let events: Vec<String> = crate::events::events()
        .iter()
        .map(|event| event.name.to_owned())
        .collect();
    if !events.is_empty() {
        lines.push(format!(
            "  events         {}   events.dispatch(\"Name\", {{ .. }})",
            list(events)
        ));
    }
    let notifications: Vec<String> = crate::events::notifications()
        .iter()
        .map(|n| n.name.to_owned())
        .collect();
    if !notifications.is_empty() {
        lines.push(format!(
            "  notifications  {}   notify(user, \"Name\", {{ .. }})",
            list(notifications)
        ));
    }
    if lines.is_empty() {
        return String::new();
    }
    format!(
        "{}\n{}\n  Everything at once, as JSON: await prybox.describe()\n",
        heading("In this app"),
        lines.join("\n")
    )
}

fn help() -> String {
    let heading = |text: &str| palette::paint(palette::KEY, text.to_owned()).to_string();
    let mut out = String::new();
    out.push_str(&heading("Commands"));
    out.push('\n');
    for (name, description) in SLASH_COMMANDS {
        out.push_str(&format!(
            "  {} {description}\n",
            palette::paint(palette::ACCENT, format!("{name:<10}"))
        ));
    }
    out.push('\n');
    out.push_str(&heading("Scripting (JavaScript with top-level await)"));
    out.push_str(
        r#"
  await User.where("email", e).with("books").first()   User.whereHas("books", q => ..).count()
  await user.update({ .. })   user.someMethod()   User.factory().count(3).create()
  await db.books.where("pages", ">", 300).orderBy("title").limit(5).get()   (the raw table, without the model)
  await db.books.find(1)        .first()  .count()  .exists()  .pluck("title")  .sum("pages")
  await db.books.whereIn("id", [1, 2]).whereNull("published_at").select("id", "title").get()
  await db.books.create({ title: "Dune", user_id: 1 })    .insert([...])
  await db.books.where("id", 1).update({ title: "Dune" })   .delete()   .increment("pages")
  await db.query("select * from books where id = ?", [1])    db.scalar(..)   db.execute(..)
  await db.transaction(async () => { ... })
  await cache.get("key")   cache.put("key", value, ttlSeconds)   cache.forget("key")
  await queue.dispatch("ReindexBook", { book_id: 1 })   queue.dispatchSync(..)
  await artisan("route:list")   config("app.env")   routes()
  await crypt.encrypt(value)   hash.make("secret")   storage.get("file.txt")   http.get(url)
  table(rows)   console.log(..)   dump(value)   timeit(() => db.books.count(), 10)
  _ is the last result, _e the last error.

  Enter runs a complete statement; inside an open bracket or template literal it adds a line.
  Bare `clear`, `exit`, and `help` work too.
  Alt+Enter adds a line. Tab completes. Ctrl+R searches history. Ctrl+C cancels a running script, or leaves at the prompt.
"#,
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_slash_commands() {
        assert!(is_slash_command("/help"));
        assert!(is_slash_command("/schema books"));
        assert!(!is_slash_command("/abc/.test('abc')"));
        assert!(!is_slash_command("1 / 2"));
        assert!(!is_slash_command("/"));
        assert!(is_slash_command("/?"));
        assert!(!is_slash_command("/hello world/.test('hello world')"));
        assert!(is_slash_command("/history a/b"));
        assert!(is_slash_command("/nope"));
    }

    #[test]
    fn bare_words_are_commands_unless_defined() {
        assert_eq!(bare_command("clear", |_| false), Some("/clear"));
        assert_eq!(bare_command(" exit; ", |_| false), Some("/quit"));
        assert_eq!(bare_command("clear", |name| name == "clear"), None);
        assert_eq!(bare_command("clear()", |_| false), None);
    }

    #[test]
    fn parses_timeit_runs() {
        assert_eq!(parse_timeit("await db.books.count()"), (1, "await db.books.count()"));
        assert_eq!(parse_timeit("-n 10 await x()"), (10, "await x()"));
        assert_eq!(parse_timeit("--num=5 1+1"), (5, "1+1"));
        assert_eq!(parse_timeit("-n10 f()"), (10, "f()"));
        assert_eq!(parse_timeit("-x"), (1, "-x"));
    }

    #[test]
    fn encodes_base64() {
        assert_eq!(base64(b"hello"), "aGVsbG8=");
        assert_eq!(base64(b"hi!"), "aGkh");
        assert_eq!(base64(b""), "");
    }
}
