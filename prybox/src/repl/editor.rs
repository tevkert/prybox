//! The line editor: `reedline` on its own thread.
//!
//! `reedline` blocks while it reads a line, and its types aren't `Send`, so the editor lives on a
//! dedicated thread and the async REPL loop talks to it through channels. While the editor reads,
//! the terminal is in raw mode and Ctrl+C is a key, not a signal. While a script runs, the
//! terminal is back in normal mode and the REPL's signal handler turns Ctrl+C into a cancel.

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock};

use nu_ansi_term::Style;

use crate::output::palette;
use reedline::{
    ColumnarMenu, Completer, CompletionResult, EditCommand, Emacs, FileBackedHistory, Highlighter, KeyCode,
    KeyModifiers, MenuBuilder, Prompt, PromptEditMode, PromptHistorySearch, PromptHistorySearchStatus, Reedline,
    ReedlineEvent, ReedlineMenu, SearchQuery, Signal, Span, StyledText, Suggestion, ValidationResult, Validator,
    default_emacs_keybindings,
};

use crate::engine::js::{self, TokenKind};
use crate::guard::Mode;
use crate::schema::TableInfo;

use super::commands::SLASH_COMMANDS;

/// What the editor read.
#[derive(Debug)]
pub(crate) enum Input {
    /// A complete input to run.
    Line(String),
    /// Ctrl+C at an empty prompt.
    Interrupted,
    /// Ctrl+C with text at the prompt, which it clears, as in Node, psql, and bash.
    Cleared,
    /// Ctrl+D, or the terminal closed.
    Eof,
    /// The terminal failed.
    Failed(String),
}

/// What the prompt shows.
#[derive(Clone, Debug)]
pub(crate) struct PromptState {
    pub mode: Mode,
    pub environment: String,
}

enum Request {
    Read {
        prompt: PromptState,
        prefill: Option<String>,
        reply: tokio::sync::oneshot::Sender<Input>,
    },
    ClearScreen,
    History {
        filter: String,
        limit: usize,
        reply: tokio::sync::oneshot::Sender<Vec<String>>,
    },
}

/// What the completer and highlighter know about the session, refreshed after each evaluation.
#[derive(Debug, Default)]
pub(crate) struct CompletionData {
    /// Every global, with the members of global objects.
    pub globals: Vec<(String, Vec<String>)>,
    pub tables: Vec<TableInfo>,
    /// Each model's name and table, such as `("User", "users")`.
    pub models: Vec<(String, String)>,
    /// Each model with a factory, and the factory's states.
    pub factories: Vec<(String, Vec<String>)>,
    pub jobs: Vec<String>,
    pub commands: Vec<String>,
}

pub(crate) type SharedCompletion = Arc<RwLock<CompletionData>>;

/// The editor thread's handle.
pub(crate) struct Editor {
    requests: std::sync::mpsc::Sender<Request>,
}

impl Editor {
    /// Start the editor thread. Returns a warning when the history file couldn't be opened, in
    /// which case history lasts only for the session.
    pub fn spawn(history: Option<PathBuf>, completion: SharedCompletion) -> std::io::Result<(Self, Option<String>)> {
        let (requests, receiver) = std::sync::mpsc::channel::<Request>();
        let (started, started_receiver) = std::sync::mpsc::channel::<Option<String>>();

        std::thread::Builder::new()
            .name("prybox-editor".into())
            .spawn(move || {
                let (mut editor, warning) = build(history, completion);
                let _ = started.send(warning);

                for request in receiver {
                    match request {
                        Request::Read { prompt, prefill, reply } => {
                            if let Some(text) = prefill {
                                editor.run_edit_commands(&[EditCommand::InsertString(text)]);
                            }
                            let input = match editor.read_line(&ReplPrompt(prompt)) {
                                Ok(Signal::Success(line)) => Input::Line(line),
                                Ok(Signal::CtrlC(buffer)) if !buffer.trim().is_empty() => Input::Cleared,
                                Ok(Signal::CtrlC(_)) => Input::Interrupted,
                                Ok(Signal::CtrlD) => Input::Eof,
                                Ok(_) => Input::Interrupted,
                                Err(error) => Input::Failed(error.to_string()),
                            };
                            let _ = reply.send(input);
                        }
                        Request::ClearScreen => {
                            let _ = editor.clear_screen();
                        }
                        Request::History { filter, limit, reply } => {
                            let entries = editor
                                .history()
                                .search(SearchQuery::all_that_contain_rev(filter))
                                .map(|items| items.into_iter().take(limit).map(|item| item.command_line).collect())
                                .unwrap_or_default();
                            let _ = reply.send(entries);
                        }
                    }
                }
            })?;

        let warning = started_receiver.recv().unwrap_or_default();
        Ok((Self { requests }, warning))
    }

    /// Read one input, with `prefill` already in the buffer.
    pub async fn read(&self, prompt: PromptState, prefill: Option<String>) -> Input {
        let (reply, response) = tokio::sync::oneshot::channel();
        if self.requests.send(Request::Read { prompt, prefill, reply }).is_err() {
            return Input::Eof;
        }
        response.await.unwrap_or(Input::Eof)
    }

    /// Clear the screen.
    pub fn clear_screen(&self) {
        let _ = self.requests.send(Request::ClearScreen);
    }

    /// The most recent `limit` history entries that contain `filter`, newest first.
    pub async fn history(&self, filter: &str, limit: usize) -> Vec<String> {
        let (reply, response) = tokio::sync::oneshot::channel();
        if self
            .requests
            .send(Request::History {
                filter: filter.to_owned(),
                limit,
                reply,
            })
            .is_err()
        {
            return Vec::new();
        }
        response.await.unwrap_or_default()
    }
}

fn build(history: Option<PathBuf>, completion: SharedCompletion) -> (Reedline, Option<String>) {
    let mut keybindings = default_emacs_keybindings();
    // Tab opens the completion menu, then cycles through it...
    keybindings.add_binding(
        KeyModifiers::NONE,
        KeyCode::Tab,
        ReedlineEvent::UntilFound(vec![
            ReedlineEvent::Menu("completion_menu".into()),
            ReedlineEvent::MenuNext,
        ]),
    );
    keybindings.add_binding(KeyModifiers::SHIFT, KeyCode::BackTab, ReedlineEvent::MenuPrevious);
    // Alt+Enter and Shift+Enter (on terminals that report it) insert a newline without running...
    for modifiers in [KeyModifiers::ALT, KeyModifiers::SHIFT] {
        keybindings.add_binding(
            modifiers,
            KeyCode::Enter,
            ReedlineEvent::Edit(vec![EditCommand::InsertNewline]),
        );
    }

    let menu = ColumnarMenu::default().with_name("completion_menu");

    let mut editor = Reedline::create()
        .use_bracketed_paste(true)
        .use_kitty_keyboard_enhancement(supports_kitty_keyboard())
        .with_validator(Box::new(JsValidator))
        .with_highlighter(Box::new(JsHighlighter {
            completion: Arc::clone(&completion),
        }))
        .with_completer(Box::new(JsCompleter { completion }))
        .with_menu(ReedlineMenu::EngineCompleter(Box::new(menu)))
        .with_edit_mode(Box::new(Emacs::new(keybindings)))
        .with_quick_completions(true)
        .with_partial_completions(true)
        // Lines that start with a space stay out of history, as in a shell...
        .with_history_exclusion_prefix(Some(" ".into()));

    let mut warning = None;
    if let Some(path) = history {
        match FileBackedHistory::with_file(10_000, path.clone()) {
            Ok(history) => editor = editor.with_history(Box::new(history)),
            Err(error) => {
                warning = Some(format!(
                    "history won't be saved: can't open {}: {error}",
                    path.display()
                ));
            }
        }
    }

    (editor, warning)
}

/// Whether the terminal speaks the kitty keyboard protocol, which lets it report Shift+Enter.
///
/// Asking a terminal that doesn't support it makes the editor wait up to two seconds for an
/// answer that never comes, so prybox only enables it for terminals known to support it.
/// `PRYBOX_KITTY_KEYBOARD=1` or `=0` overrides the guess.
fn supports_kitty_keyboard() -> bool {
    if let Ok(setting) = std::env::var("PRYBOX_KITTY_KEYBOARD") {
        return matches!(setting.as_str(), "1" | "true" | "yes" | "on");
    }
    let term = std::env::var("TERM").unwrap_or_default();
    let program = std::env::var("TERM_PROGRAM").unwrap_or_default().to_ascii_lowercase();
    std::env::var_os("KITTY_WINDOW_ID").is_some()
        || term == "xterm-kitty"
        || term == "xterm-ghostty"
        || term.starts_with("foot")
        || term == "alacritty"
        || matches!(program.as_str(), "wezterm" | "ghostty" | "kitty")
}

// -------------------------------------------------------------------------------------------------
// Prompt
// -------------------------------------------------------------------------------------------------

struct ReplPrompt(PromptState);

impl Prompt for ReplPrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        // A bare `>` like tinker's, with a tag only when the mode needs remembering...
        match self.0.mode {
            Mode::Normal => Cow::Borrowed(""),
            Mode::ReadOnly => Cow::Owned(format!("{} ", palette::paint(palette::SAFE, "read-only"))),
            Mode::DryRun => Cow::Owned(format!("{} ", palette::paint(palette::WARNING, "dry-run"))),
        }
    }

    fn render_prompt_right(&self) -> Cow<'_, str> {
        if self.0.environment == "production" {
            Cow::Owned(palette::paint(palette::ERROR, "production").to_string())
        } else {
            Cow::Borrowed("")
        }
    }

    fn render_prompt_indicator(&self, _mode: PromptEditMode) -> Cow<'_, str> {
        // The terminal's own text color, so the prompt stands out on any theme...
        Cow::Borrowed("> ")
    }

    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Owned(format!("{} ", palette::paint(palette::MUTED, "...")))
    }

    fn render_prompt_history_search_indicator(&self, search: PromptHistorySearch) -> Cow<'_, str> {
        let prefix = match search.status {
            PromptHistorySearchStatus::Passing => "",
            PromptHistorySearchStatus::Failing => "failing ",
        };
        Cow::Owned(format!("({prefix}search: {}) ", search.term))
    }

    fn get_prompt_color(&self) -> reedline::Color {
        reedline::Color::Default
    }

    fn get_indicator_color(&self) -> reedline::Color {
        reedline::Color::Default
    }
}

// -------------------------------------------------------------------------------------------------
// Validator: Enter runs complete input, and inserts a newline otherwise
// -------------------------------------------------------------------------------------------------

struct JsValidator;

impl Validator for JsValidator {
    fn validate(&self, line: &str) -> ValidationResult {
        let trimmed = line.trim_start();
        if super::commands::is_slash_command(trimmed) || js::is_complete(line) {
            ValidationResult::Complete
        } else {
            ValidationResult::Incomplete
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Highlighter
// -------------------------------------------------------------------------------------------------

struct JsHighlighter {
    completion: SharedCompletion,
}

impl Highlighter for JsHighlighter {
    fn highlight(&self, line: &str, _cursor: usize) -> StyledText {
        let mut styled = StyledText::new();
        // NO_COLOR: the input as typed...
        if !palette::enabled() {
            styled.push((nu_ansi_term::Style::new(), line.to_owned()));
            return styled;
        }
        if super::commands::is_slash_command(line.trim_start()) {
            styled.push((palette::ACCENT.normal(), line.to_owned()));
            return styled;
        }

        let data = self.completion.read().unwrap_or_else(PoisonError::into_inner);
        let lexed = js::tokenize(line);
        for token in &lexed.tokens {
            let text = &line[token.start..token.end];
            let style = match token.kind {
                TokenKind::Keyword => palette::KEYWORD.normal(),
                TokenKind::Literal => palette::LITERAL.normal(),
                TokenKind::Number => palette::NUMBER.normal(),
                TokenKind::String => palette::STRING.normal(),
                TokenKind::Comment => palette::MUTED.italic(),
                TokenKind::Regex => palette::STRING.normal(),
                TokenKind::Ident if is_framework_global(&data, text) => palette::ACCENT.normal(),
                TokenKind::Ident | TokenKind::Punct | TokenKind::Whitespace => Style::new(),
            };
            styled.push((style, text.to_owned()));
        }
        // The lexer covers the whole input, but keep any tail it skipped...
        let covered = lexed.tokens.last().map_or(0, |token| token.end);
        if covered < line.len() {
            styled.push((Style::new(), line[covered..].to_owned()));
        }
        styled
    }
}

const FRAMEWORK_GLOBALS: &[&str] = &[
    "db",
    "cache",
    "config",
    "routes",
    "artisan",
    "crypt",
    "hash",
    "storage",
    "http",
    "queue",
    "redis",
    "fns",
    "table",
    "dump",
    "sleep",
    "console",
    "app",
    "events",
    "notify",
    "notifications",
    "prybox",
    "timeit",
];

fn is_framework_global(data: &CompletionData, name: &str) -> bool {
    FRAMEWORK_GLOBALS.contains(&name) || data.models.iter().any(|(model, _)| model == name)
}

// -------------------------------------------------------------------------------------------------
// Completer
// -------------------------------------------------------------------------------------------------

const KEYWORDS: &[&str] = &[
    "await",
    "const",
    "let",
    "var",
    "function",
    "async",
    "return",
    "if",
    "else",
    "for",
    "of",
    "in",
    "while",
    "new",
    "typeof",
    "true",
    "false",
    "null",
    "undefined",
    "try",
    "catch",
    "throw",
];

struct JsCompleter {
    completion: SharedCompletion,
}

impl JsCompleter {
    fn suggest(&self, line: &str, pos: usize) -> Vec<Suggestion> {
        let data = self.completion.read().unwrap_or_else(PoisonError::into_inner);
        let pos = pos.min(line.len());
        let before = &line[..pos];

        if let Some(suggestions) = slash_completions(&data, before, pos) {
            return suggestions;
        }
        if let Some(suggestions) = string_completions(&data, before, pos) {
            return suggestions;
        }
        member_completions(&data, before, pos)
    }
}

impl Completer for JsCompleter {
    fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
        CompletionResult::fresh(self.suggest(line, pos))
    }
}

fn suggestion(
    value: impl Into<String>,
    description: Option<String>,
    start: usize,
    end: usize,
    space: bool,
) -> Suggestion {
    Suggestion {
        value: value.into(),
        description,
        span: Span { start, end },
        append_whitespace: space,
        ..Suggestion::default()
    }
}

fn slash_completions(data: &CompletionData, before: &str, pos: usize) -> Option<Vec<Suggestion>> {
    let trimmed = before.trim_start();
    if !trimmed.starts_with('/') || trimmed.contains('\n') {
        return None;
    }
    let offset = before.len() - trimmed.len();
    match trimmed.split_once(' ') {
        None => Some(
            SLASH_COMMANDS
                .iter()
                .filter(|(name, _)| name.starts_with(trimmed))
                .map(|(name, help)| suggestion(*name, Some((*help).to_owned()), offset, pos, true))
                .collect(),
        ),
        Some(("/schema", partial)) => {
            let start = pos - partial.len();
            Some(
                data.tables
                    .iter()
                    .filter(|table| table.name.starts_with(partial))
                    .map(|table| {
                        suggestion(
                            table.name.clone(),
                            Some(format!("{} columns", table.columns.len())),
                            start,
                            pos,
                            false,
                        )
                    })
                    .collect(),
            )
        }
        Some(_) => Some(Vec::new()),
    }
}

/// Inside a string literal: table names for `db.table("`, columns for `db.books.where("`, job
/// names for `queue.dispatch("`, and command names for `artisan("`.
fn string_completions(data: &CompletionData, before: &str, pos: usize) -> Option<Vec<Suggestion>> {
    let lexed = js::tokenize(before);
    let last = lexed.tokens.last()?;
    if last.kind != TokenKind::String || !lexed.unterminated {
        return None;
    }
    // A quoted string's text starts after its quote; a template literal's text after `` ` `` or
    // `}` is a token of its own...
    let quote_len = usize::from(matches!(before.as_bytes().get(last.start), Some(b'\'' | b'"' | b'`')));
    let start = (last.start + quote_len).min(pos);
    let partial = &before[start..pos];

    // The callee: the identifier chain before the `(` that opens this argument...
    let head = before[..last.start].trim_end();
    let head = head.strip_suffix('(').unwrap_or(head).trim_end();
    let callee = js::chain_before(head, head.len());

    let matching = |items: &mut dyn Iterator<Item = (String, Option<String>)>| -> Vec<Suggestion> {
        items
            .filter(|(value, _)| value.starts_with(partial))
            .map(|(value, description)| suggestion(value, description, start, pos, false))
            .collect()
    };

    if callee.ends_with("db.table") || callee.ends_with("db.columns") {
        return Some(matching(
            &mut data.tables.iter().map(|t| (t.name.clone(), Some("table".to_owned()))),
        ));
    }
    if callee.ends_with("queue.dispatch") || callee.ends_with("queue.dispatchSync") {
        return Some(matching(
            &mut data.jobs.iter().map(|job| (job.clone(), Some("job".to_owned()))),
        ));
    }
    if callee.ends_with("artisan") {
        return Some(matching(
            &mut data
                .commands
                .iter()
                .map(|command| (command.clone(), Some("command".to_owned()))),
        ));
    }

    // Columns of the table this query chain started from...
    let table = query_table(data, before)?;
    Some(matching(
        &mut table
            .columns
            .iter()
            .map(|column| (column.name.clone(), Some(column.type_name.clone()))),
    ))
}

/// The table of the query chain the cursor is in: the last `db.books`, `db.table("books")`, or
/// model on the line.
fn query_table<'a>(data: &'a CompletionData, before: &str) -> Option<&'a TableInfo> {
    let lexed = js::tokenize(before);
    let mut found = None;
    let tokens: Vec<_> = lexed
        .tokens
        .iter()
        .filter(|t| t.kind != TokenKind::Whitespace)
        .collect();
    for (index, token) in tokens.iter().enumerate() {
        let text = &before[token.start..token.end];
        if token.kind == TokenKind::Ident {
            // `db.books`: an identifier after `db.`...
            let after_db = index >= 2
                && &before[tokens[index - 1].start..tokens[index - 1].end] == "."
                && &before[tokens[index - 2].start..tokens[index - 2].end] == "db";
            if after_db {
                if let Some(table) = data.tables.iter().find(|table| table.name == text) {
                    found = Some(table);
                }
            }
            if let Some((_, table_name)) = data.models.iter().find(|(model, _)| model == text) {
                if let Some(table) = data.tables.iter().find(|table| &table.name == table_name) {
                    found = Some(table);
                }
            }
            if text == "table" {
                if let Some(string) = tokens.get(index + 2).filter(|t| t.kind == TokenKind::String) {
                    let name = before[string.start..string.end].trim_matches(|c| c == '"' || c == '\'' || c == '`');
                    if let Some(table) = data.tables.iter().find(|table| table.name == name) {
                        found = Some(table);
                    }
                }
            }
        }
    }
    found
}

/// After `User.factory()` (and any states), the factory's states and its own methods.
fn factory_completions(data: &CompletionData, before: &str, pos: usize) -> Option<Vec<Suggestion>> {
    let partial: String = before
        .chars()
        .rev()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let head = before[..pos - partial.len()].strip_suffix('.')?;
    let at = head.rfind(".factory()")?;
    // Only state calls, which take no arguments, and `.count(n)` or `.state(..)`, between
    // `.factory()` and the cursor...
    let chained = |call: &str| {
        call.is_empty()
            || call.ends_with("()")
            || ((call.starts_with("count(") || call.starts_with("state(")) && call.ends_with(')'))
    };
    if !head[at + ".factory()".len()..].split('.').all(chained) {
        return None;
    }
    let model = js::chain_before(head, at);
    let states = &data.factories.iter().find(|(name, _)| name == model)?.1;
    let start = pos - partial.len();
    Some(
        states
            .iter()
            .map(String::as_str)
            .chain(["count", "create", "state"])
            .filter(|name| name.starts_with(&partial))
            .map(|name| suggestion(name, None, start, pos, false))
            .collect(),
    )
}

fn member_completions(data: &CompletionData, before: &str, pos: usize) -> Vec<Suggestion> {
    if let Some(suggestions) = factory_completions(data, before, pos) {
        return suggestions;
    }
    let chain = js::chain_before(before, pos);
    let (object, partial) = match chain.rsplit_once('.') {
        Some((object, partial)) => (Some(object), partial),
        None => (None, chain),
    };
    let start = pos - partial.len();

    match object {
        None => {
            let mut suggestions: Vec<Suggestion> = data
                .globals
                .iter()
                .filter(|(name, _)| name.starts_with(partial) && !partial.is_empty())
                .map(|(name, _)| {
                    let description = data
                        .models
                        .iter()
                        .find(|(model, _)| model == name)
                        .map(|(_, table)| format!("model, table {table}"));
                    suggestion(name.clone(), description, start, pos, false)
                })
                .collect();
            suggestions.extend(
                KEYWORDS
                    .iter()
                    .filter(|k| k.starts_with(partial) && !partial.is_empty())
                    .map(|k| suggestion(*k, None, start, pos, true)),
            );
            // Models and prybox's globals first, then the script's own names and builtins...
            suggestions.sort_by_key(|s| {
                let rank = if s.description.is_some() {
                    0
                } else if FRAMEWORK_GLOBALS.contains(&s.value.as_str()) {
                    1
                } else if s.value.starts_with(|c: char| c.is_ascii_lowercase()) {
                    2
                } else {
                    3
                };
                (rank, s.value.clone())
            });
            suggestions
        }
        Some(object) => {
            // `db.books.where(...).` ends the chain at `)`: offer query methods when a query is in play...
            let root = object.split('.').next().unwrap_or(object);
            let members: Vec<String> = if root.is_empty() {
                if query_table(data, before).is_some() {
                    query_methods(data)
                } else {
                    Vec::new()
                }
            } else if object.contains('.') && query_table(data, before).is_some() {
                query_methods(data)
            } else if root == "db" && object != "db" {
                Vec::new()
            } else {
                data.globals
                    .iter()
                    .find(|(name, _)| name == root)
                    .map(|(_, members)| members.clone())
                    .unwrap_or_default()
            };
            members
                .into_iter()
                .filter(|member| member.starts_with(partial))
                .map(|member| suggestion(member, None, start, pos, false))
                .collect()
        }
    }
}

/// A table query's methods, which the completion index lists under `@query`.
fn query_methods(data: &CompletionData) -> Vec<String> {
    data.globals
        .iter()
        .find(|(name, _)| name == "@query")
        .map(|(_, members)| members.clone())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::ColumnInfo;

    fn data() -> CompletionData {
        let column = |name: &str, kind: &str| ColumnInfo {
            name: name.into(),
            type_name: kind.into(),
            nullable: false,
            default: None,
            auto_increment: false,
            holds_instants: Some(false),
        };
        CompletionData {
            globals: vec![
                (
                    "db".into(),
                    vec!["query".into(), "table".into(), "transaction".into(), "books".into()],
                ),
                (
                    "@query".into(),
                    vec!["where".into(), "whereIn".into(), "first".into(), "get".into()],
                ),
                ("cache".into(), vec!["get".into(), "put".into()]),
            ],
            tables: vec![TableInfo {
                name: "books".into(),
                proxy: Some("db.books".into()),
                columns: vec![column("id", "integer"), column("title", "varchar")],
                primary_key: vec!["id".into()],
                loaded: true,
            }],
            models: vec![("Book".into(), "books".into())],
            factories: vec![("Book".into(), vec!["long".into(), "published".into()])],
            jobs: vec!["ReindexBook".into()],
            commands: vec!["books:stats".into(), "migrate".into()],
        }
    }

    fn values(suggestions: &[Suggestion]) -> Vec<&str> {
        suggestions.iter().map(|s| s.value.as_str()).collect()
    }

    #[test]
    fn completes_globals_and_members() {
        let data = data();
        assert_eq!(values(&member_completions(&data, "db.q", 4)), ["query"]);
        assert_eq!(values(&member_completions(&data, "db.bo", 5)), ["books"]);
        assert_eq!(
            values(&member_completions(&data, "await db.books.wh", 17)),
            ["where", "whereIn"]
        );
        assert_eq!(
            values(&member_completions(&data, "db.books.where('id', 1).fi", 26)),
            ["first"]
        );
        assert_eq!(
            values(&member_completions(&data, "Book.factory().", 15)),
            ["long", "published", "count", "create", "state"]
        );
        assert_eq!(
            values(&member_completions(&data, "Book.factory().long().p", 23)),
            ["published"]
        );
        assert_eq!(
            values(&member_completions(&data, "Book.factory().count(10).cr", 27)),
            ["create"]
        );
    }

    #[test]
    fn completes_inside_strings() {
        let data = data();
        assert_eq!(
            values(&string_completions(&data, "db.books.where(\"ti", 18).unwrap()),
            ["title"]
        );
        assert_eq!(
            values(&string_completions(&data, "db.table('b", 11).unwrap()),
            ["books"]
        );
        assert_eq!(
            values(&string_completions(&data, "queue.dispatch(\"Re", 18).unwrap()),
            ["ReindexBook"]
        );
        assert_eq!(
            values(&string_completions(&data, "artisan(\"bo", 11).unwrap()),
            ["books:stats"]
        );
        assert_eq!(
            values(&string_completions(&data, "db.table('books').where('ti", 27).unwrap()),
            ["title"]
        );
        assert_eq!(
            values(&string_completions(&data, "Book.where('ti", 14).unwrap()),
            ["title"]
        );
        // Template literal text starts after the backtick, whatever its first character...
        assert_eq!(
            values(&string_completions(&data, "db.books.where(`ti", 18).unwrap()),
            ["title"]
        );
        assert!(string_completions(&data, "`é", "`é".len()).is_none_or(|found| found.is_empty()));
    }

    #[test]
    fn completes_slash_commands() {
        let data = data();
        assert!(values(&slash_completions(&data, "/sc", 3).unwrap()).contains(&"/schema"));
        assert_eq!(values(&slash_completions(&data, "/schema bo", 10).unwrap()), ["books"]);
    }
}
