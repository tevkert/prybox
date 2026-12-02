//! Production safety guardrails: read-only and dry-run modes, and the audit hook.
//!
//! Four layers keep a `--read-only` session from changing data:
//!
//! 1. Every framework binding that writes (raw table writes, `db.execute`, cache writes, queue
//!    dispatch, storage writes, `artisan`, mutating `.with_fn` functions) refuses to run.
//! 2. A database guard, registered once per application with
//!    [`DatabaseManager::before_executing`](laravel::db::DatabaseManager::before_executing),
//!    rejects any write statement and any read that isn't plainly a read (such as
//!    `DELETE ... RETURNING` run through `db.query`). It only applies inside a prybox evaluation,
//!    through a task-local, so the rest of the application is unaffected.
//! 3. Where the database can, it enforces read-only itself: `SET TRANSACTION READ ONLY` on
//!    PostgreSQL, `PRAGMA query_only` on SQLite.
//! 4. Each evaluation runs inside a database transaction that always rolls back.
//!
//! `--dry-run` drops the first two layers for database writes: writes run, so the script can see
//! their effect, and the transaction rolls them back at the end. Side effects a database
//! transaction can't undo (cache, storage, HTTP writes, synchronous jobs, `artisan`) are still
//! refused.

use std::fmt;
use std::time::Duration;

use crate::engine::HostError;

/// How an evaluation may change the application's data.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Scripts may change data.
    #[default]
    Normal,
    /// Writes are refused, and the evaluation's transaction rolls back.
    ReadOnly,
    /// Database writes run inside a transaction that always rolls back. Side effects that a
    /// transaction can't undo are refused.
    DryRun,
}

impl Mode {
    /// Whether the evaluation runs in a transaction that rolls back.
    #[must_use]
    pub const fn rolls_back(self) -> bool {
        !matches!(self, Self::Normal)
    }

    /// The short label the REPL prompt shows.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::ReadOnly => "read-only",
            Self::DryRun => "dry-run",
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// What a binding is about to do, for the guard to allow or refuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Reads only.
    Read,
    /// Writes to the database. Allowed in dry-run, where the transaction rolls it back.
    DatabaseWrite,
    /// A side effect a database transaction can't undo, such as a cache write.
    External,
    /// Pushes a job onto the queue. Inside a transaction, the queue holds the job until the
    /// commit, so a dry run's rollback discards it.
    QueuePush,
}

/// Refuse `effect` in `mode`, describing `action` in the error.
///
/// # Errors
///
/// Returns a `ReadOnlyError` or `DryRunError` that the script sees as a thrown error.
pub fn check(mode: Mode, effect: Effect, action: &str) -> Result<(), HostError> {
    match (mode, effect) {
        (Mode::Normal, _) | (_, Effect::Read) | (Mode::DryRun, Effect::DatabaseWrite) => Ok(()),
        // The rollback transaction holds a queued job until the commit that never comes, so a dry
        // run may queue only with the database feature...
        (Mode::DryRun, Effect::QueuePush) if cfg!(feature = "database") => Ok(()),
        (Mode::DryRun, Effect::QueuePush) => Err(HostError::kind(
            "DryRunError",
            format!("{action} would reach the queue: this build has no database transaction to hold it, so it is not allowed in a dry run"),
        )),
        (Mode::ReadOnly, _) => Err(HostError::kind(
            "ReadOnlyError",
            format!("{action} is not allowed in read-only mode"),
        )),
        (Mode::DryRun, Effect::External) => Err(HostError::kind(
            "DryRunError",
            format!("{action} can't be rolled back, so it is not allowed in a dry run"),
        )),
    }
}

/// A set of connection names: those with a session transaction open, or those a session has met.
pub(crate) type Covered = std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>;

/// What the database guard knows about the evaluation running on a task.
#[derive(Clone)]
#[cfg_attr(not(feature = "database"), allow(dead_code))]
struct Scope {
    mode: Mode,
    /// The connections with a session transaction to roll back.
    covered: Covered,
    /// The connections the session has met, which later evaluations cover from the start.
    known: Covered,
    /// The connections that failed to open, which later evaluations try again once needed.
    unavailable: Covered,
}

tokio::task_local! {
    /// The prybox evaluation running on this task, if any.
    static SCOPE: Scope;
}

/// Run `future` with `mode` visible to the database guard, which lets read-only and dry-run
/// statements run only on `covered` connections, and adds any other it meets to `known`.
pub(crate) async fn scope<F: Future>(mode: Mode, covered: Covered, known: Covered, unavailable: Covered, future: F) -> F::Output {
    SCOPE.scope(Scope { mode, covered, known, unavailable }, future).await
}

/// The mode of the prybox evaluation running on this task.
#[must_use]
pub fn current() -> Option<Mode> {
    SCOPE.try_with(|scope| scope.mode).ok()
}

/// Whether a SQL statement only reads.
///
/// The check is conservative: anything it doesn't recognize as a read counts as a write. It
/// accepts `SELECT`, `WITH` (unless the statement mentions a write keyword, such as a
/// data-modifying CTE), `EXPLAIN` without `ANALYZE`, `SHOW`, `DESCRIBE`, `VALUES`, and a `PRAGMA`
/// that reads: one that reports a setting, without an assignment, or one of SQLite's schema and
/// check pragmas. More than one statement doesn't count as a read, and neither does SQL that
/// databases may read differently, such as SQL with comments (see [`Family`]).
#[must_use]
pub fn is_read_only_sql(sql: &str) -> bool {
    [Family::Sqlite, Family::Postgres, Family::MySql]
        .into_iter()
        .all(|family| tokens(sql, family).is_ok_and(|tokens| !is_several_statements(&tokens) && reads_only(&tokens)))
}

/// Whether a token is a word, not punctuation such as `;` or `(`.
fn is_word(token: &str) -> bool {
    token.chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_' || c >= '\u{80}')
}

/// The words among `tokens`.
#[cfg(feature = "database")]
fn words(tokens: &[String]) -> Vec<&str> {
    tokens.iter().map(String::as_str).filter(|token| is_word(token)).collect()
}

/// Whether one statement's tokens only read.
fn reads_only(tokens: &[String]) -> bool {
    let tokens: Vec<&str> = tokens.iter().map(String::as_str).filter(|token| *token != ";").collect();
    let words: Vec<&str> = tokens.iter().copied().filter(|token| is_word(token)).collect();
    let Some(first) = words.first() else { return true };
    let mentions_write = || {
        words.iter().any(|word| {
            matches!(
                *word,
                "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "UPSERT" | "DROP" | "ALTER" | "CREATE" | "TRUNCATE"
                    | "GRANT" | "REVOKE" | "INTO" | "LOCK" | "COPY" | "CALL"
            )
        })
    };

    match *first {
        "SELECT" | "WITH" | "VALUES" | "TABLE" => !mentions_write(),
        "EXPLAIN" => !words.iter().any(|word| matches!(*word, "ANALYZE" | "ANALYSE")) || !mentions_write(),
        "SHOW" | "DESCRIBE" | "DESC" => true,
        "PRAGMA" => pragma_reads(&tokens),
        _ => false,
    }
}

/// Whether a SQLite `PRAGMA` only reads. A pragma with an argument, `PRAGMA name = value` or
/// `PRAGMA name(value)`, sets the value, except for the pragmas that take a table or index to
/// report on. A few without an argument act, such as `PRAGMA optimize`.
fn pragma_reads(tokens: &[&str]) -> bool {
    const REPORTS: &[&str] = &[
        "TABLE_INFO", "TABLE_XINFO", "TABLE_LIST", "INDEX_INFO", "INDEX_XINFO", "INDEX_LIST",
        "FOREIGN_KEY_LIST", "FOREIGN_KEY_CHECK", "INTEGRITY_CHECK", "QUICK_CHECK",
    ];
    const ACTS: &[&str] = &["OPTIMIZE", "WAL_CHECKPOINT", "SHRINK_MEMORY", "INCREMENTAL_VACUUM"];
    // `PRAGMA name` or `PRAGMA schema.name`, then nothing, `(..)`, or `= ..`...
    let (name, rest) = match tokens {
        [_, _, ".", name, rest @ ..] => (*name, rest),
        [_, name, rest @ ..] => (*name, rest),
        _ => return false,
    };
    if !is_word(name) {
        return false;
    }
    match rest {
        [] => !ACTS.contains(&name),
        ["(", arguments @ .., ")"] => REPORTS.contains(&name) && arguments.iter().all(|token| is_word(token)),
        _ => false,
    }
}

/// The databases whose SQL the guard reads, by how they quote.
///
/// The guard reads SQL only where every database reads it the same way. Comments, backslash
/// escapes, and dollar-quoted strings are read differently from one database, or one server
/// setting, to the next: PostgreSQL ends a `--` comment at a carriage return, MySQL runs the code
/// in `/*! .. */`, a backslash escapes a quote in MySQL but not in SQLite. A statement a check
/// reads one way and the database another could hide a `COMMIT` or a write, so a guarded session
/// refuses such SQL rather than guess. What's left, words, numbers, and strings and quoted names
/// closed by their own quote (doubled to escape it), every database reads alike.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    /// SQLite: `"names"`, `` `names` ``, and `[names]`, and parameters such as `?1` and `:name`.
    Sqlite,
    /// PostgreSQL: `"names"`, and parameters such as `$1`.
    Postgres,
    /// MySQL and MariaDB: `` `names` `` and `"strings"` (or names, with `ANSI_QUOTES`).
    MySql,
}

#[cfg(feature = "database")]
const fn family(driver: &laravel::db::Driver) -> Family {
    match driver {
        laravel::db::Driver::Postgres => Family::Postgres,
        laravel::db::Driver::Sqlite => Family::Sqlite,
        laravel::db::Driver::MySql | laravel::db::Driver::MariaDb => Family::MySql,
    }
}

/// Whether the tokens hold more than one statement: a word after a `;`.
fn is_several_statements(tokens: &[String]) -> bool {
    tokens.iter().position(|token| token == ";").is_some_and(|end| tokens[end..].iter().any(|token| is_word(token)))
}

/// The SQL's words, upper-cased, and its `;`, `.`, `(`, `)`, and `=`, outside strings and quoted
/// names, or what in it databases read differently (see [`Family`]).
fn tokens(sql: &str, family: Family) -> Result<Vec<String>, &'static str> {
    let chars: Vec<char> = sql.chars().collect();
    let at = |index: usize| chars.get(index).copied();
    let identifier = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut tokens = Vec::new();
    let mut word = String::new();
    let flush = |word: &mut String, tokens: &mut Vec<String>| {
        if !word.is_empty() {
            tokens.push(word.to_uppercase());
            word.clear();
        }
    };

    let mut i = 0;
    while let Some(c) = at(i) {
        i += 1;
        match c {
            '\\' => return Err("a backslash"),
            '\0' => return Err("a NUL character"),
            // SQLite reads U+FEFF as a space, the others as part of a name...
            c if !c.is_ascii() => return Err("a character outside ASCII outside quotes"),
            '-' if at(i) == Some('-') => return Err("a comment"),
            '/' if at(i) == Some('*') => return Err("a comment"),
            '#' => return Err("a `#`"),
            '`' if family == Family::Postgres => return Err("a backtick"),
            '\'' | '"' | '`' => {
                flush(&mut word, &mut tokens);
                // A backslash escapes the next character in MySQL (unless `NO_BACKSLASH_ESCAPES`)
                // and PostgreSQL's `E'..'`, and is itself elsewhere. The two readings end a quote
                // at the same place unless an odd run of backslashes stands before a quote...
                let mut backslashes = 0;
                loop {
                    match at(i) {
                        None => return Err("an unclosed quote"),
                        Some('\0') => return Err("a NUL character"),
                        Some(next) if next == c => {
                            if family != Family::Sqlite && backslashes % 2 == 1 {
                                return Err("a backslash before a quote");
                            }
                            backslashes = 0;
                            i += 1;
                            if at(i) == Some(c) {
                                i += 1;
                            } else {
                                break;
                            }
                        }
                        Some(next) => {
                            backslashes = if next == '\\' { backslashes + 1 } else { 0 };
                            i += 1;
                        }
                    }
                }
            }
            '[' if family == Family::Sqlite => {
                flush(&mut word, &mut tokens);
                match chars[i..].iter().position(|c| *c == ']') {
                    Some(end) => i += end + 1,
                    None => return Err("an unclosed bracket"),
                }
            }
            // SQLite reads `$name`, `:name`, and `@name` as a parameter whose name may hold `$` and
            // `::`, and, with `(` after it, runs to a space or `)`: a quote in there is the name's...
            '$' | ':' | '@'
                if family == Family::Sqlite
                    && (c != '$' || word.is_empty())
                    && at(i).is_some_and(|c| identifier(c) || c == '$' || c == ':') =>
            {
                let mut length = 0;
                loop {
                    match (at(i), at(i + 1)) {
                        (Some(c), _) if identifier(c) || c == '$' => {
                            length += 1;
                            i += 1;
                        }
                        (Some(':'), Some(':')) => i += 2,
                        (Some('('), _) if length > 0 => return Err("a SQLite parameter followed by parentheses"),
                        _ => break,
                    }
                }
                flush(&mut word, &mut tokens);
            }
            // Only a numbered parameter, such as PostgreSQL's `$1`: a `$` elsewhere may open a
            // dollar-quoted string...
            '$' => {
                let digits = chars[i..].iter().take_while(|c| c.is_ascii_digit()).count();
                let follows = at(i + digits).is_some_and(|c| identifier(c) || c == '$' || c == '(');
                if digits == 0 || follows || !word.is_empty() {
                    return Err("a `$` other than a numbered parameter such as $1");
                }
                flush(&mut word, &mut tokens);
                i += digits;
            }
            c if identifier(c) => word.push(c),
            ';' | '.' | '(' | ')' | '=' => {
                flush(&mut word, &mut tokens);
                tokens.push(c.into());
            }
            _ => flush(&mut word, &mut tokens),
        }
    }
    flush(&mut word, &mut tokens);
    Ok(tokens)
}

tokio::task_local! {
    /// Set while prybox itself runs a statement on a session transaction, such as
    /// `SET TRANSACTION READ ONLY`, which the guard would otherwise refuse.
    static INTERNAL: ();
}

/// Run `future` as prybox's own database work, which the guard lets through.
#[cfg(feature = "database")]
pub(crate) async fn internal<F: Future>(future: F) -> F::Output {
    INTERNAL.scope((), future).await
}

#[cfg(feature = "database")]
/// The statements that end or replace a transaction, which only prybox may run while it holds a
/// session transaction.
fn controls_transactions(words: &[&str]) -> bool {
    match words {
        ["PREPARE", "TRANSACTION", ..] => true,
        [first, ..] => matches!(*first, "BEGIN" | "START" | "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" | "END" | "ABORT" | "XA"),
        [] => false,
    }
}

#[cfg(feature = "database")]
/// The statements a MySQL or MariaDB rollback undoes. Those servers commit the transaction
/// before DDL and many other statements, keep settings and `USE` outside it, and run stored
/// procedures that may `COMMIT`, so a dry run there runs only data reads and writes.
fn rolls_back_on_mysql(first: &str) -> bool {
    matches!(
        first,
        "SELECT" | "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "WITH" | "VALUES" | "TABLE" | "EXPLAIN" | "SHOW"
            | "DESCRIBE" | "DESC"
    )
}

#[cfg(feature = "database")]
/// The statements whose effect a rollback doesn't undo: SQLite's settings and attached files,
/// files a statement writes (PostgreSQL's `COPY .. TO`, MySQL's `INTO OUTFILE`), and MySQL's
/// settings, which aren't transactional and stay on the connection after it.
fn survives_rollback(words: &[&str], mysql: bool) -> bool {
    match words.first().copied().unwrap_or("") {
        "PRAGMA" | "ATTACH" | "DETACH" | "VACUUM" | "COPY" => true,
        "SET" => mysql,
        _ => words.iter().any(|word| matches!(*word, "OUTFILE" | "DUMPFILE")),
    }
}

/// Register the database guard on the application's database manager.
#[cfg(feature = "database")]
pub(crate) fn install_database_guard(manager: &laravel::db::DatabaseManager) {
    manager.before_executing(|query| {
        let Ok(scope) = SCOPE.try_with(Clone::clone) else { return Ok(()) };
        if scope.mode == Mode::Normal || INTERNAL.try_with(|()| ()).is_ok() {
            return Ok(());
        }
        let tokens = tokens(&query.sql, family(&query.driver))
            .map_err(|reason| UnclearSql { sql: query.sql.clone(), reason })?;
        // The guard reads one statement: a `COMMIT` after a `SELECT` would end the session's
        // transaction unseen...
        if is_several_statements(&tokens) {
            return Err(MultipleStatements(query.sql.clone()).into());
        }
        let words = words(&tokens);
        let first = words.first().copied().unwrap_or("");
        // A `COMMIT` would end the session's transaction, and keep what it should roll back...
        if controls_transactions(&words) {
            return Err(TransactionControl(query.sql.clone()).into());
        }
        // Every statement runs in a session transaction, hardened and rolled back: a read too,
        // since a function it calls may write. A connection without one is covered from the next
        // evaluation...
        let in_request = laravel::context::Context::current().is_some_and(|context| context.is_request());
        let covered = scope.covered.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&query.connection);
        if !covered && !in_request {
            scope.known.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(query.connection.clone());
            scope.unavailable.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&query.connection);
            return Err(match scope.mode {
                Mode::ReadOnly => UncoveredConnection(query.connection.clone()).into(),
                _ => DryRunViolation { connection: query.connection.clone(), reason: DryRunRefusal::Uncovered }.into(),
            });
        }
        if query.read && reads_only(&tokens) {
            return Ok(());
        }
        if scope.mode == Mode::ReadOnly {
            return Err(ReadOnlyViolation(query.sql.clone()).into());
        }
        let refused = |reason| DryRunViolation { connection: query.connection.clone(), reason };
        let mysql = matches!(query.driver, laravel::db::Driver::MySql | laravel::db::Driver::MariaDb);
        if mysql && !rolls_back_on_mysql(first) {
            return Err(refused(DryRunRefusal::NotTransactional(first.to_owned())).into());
        }
        if survives_rollback(&words, mysql) {
            return Err(refused(DryRunRefusal::SurvivesRollback(first.to_owned())).into());
        }
        // A request to the app's own routes runs in a context of its own, outside the session's
        // transactions, so nothing would roll its writes back...
        if in_request {
            return Err(refused(DryRunRefusal::InRequest).into());
        }
        Ok(())
    });
}

/// A dry-run statement the dry run couldn't roll back.
#[derive(Debug)]
pub struct DryRunViolation {
    /// The connection the statement was for.
    pub connection: String,
    /// Why the rollback wouldn't undo it.
    pub reason: DryRunRefusal,
}

/// Why a dry run refused a statement.
#[derive(Debug)]
#[non_exhaustive]
pub enum DryRunRefusal {
    /// The connection has no session transaction.
    Uncovered,
    /// A request to the app's routes made the write, outside the session's transactions.
    InRequest,
    /// On MySQL and MariaDB, a statement other than a data read or write, such as `ALTER`, which
    /// those servers commit the transaction before running.
    NotTransactional(String),
    /// The statement's effect outlives a rollback, such as a SQLite `PRAGMA` setting.
    SurvivesRollback(String),
}

impl fmt::Display for DryRunViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.reason {
            DryRunRefusal::NotTransactional(statement) => write!(
                f,
                "the dry run refused a {statement} statement: MySQL and MariaDB commit the transaction before many \
                 statements, so a dry run there runs only data reads and writes (SELECT, INSERT, UPDATE, DELETE, REPLACE)"
            ),
            DryRunRefusal::SurvivesRollback(statement) => write!(
                f,
                "the dry run refused a {statement} statement: its effect outlives the rollback that ends the dry run"
            ),
            DryRunRefusal::InRequest => write!(
                f,
                "the dry run refused a write by a request to the app's routes: requests run outside the dry run's \
                 transaction, so it couldn't roll the write back"
            ),
            DryRunRefusal::Uncovered => write!(
                f,
                "the dry run refused a statement on the `{c}` connection, which it has no transaction on to roll back; \
                 later runs open one from the start, or use db.connection(\"{c}\") before any db.transaction()",
                c = self.connection
            ),
        }
    }
}

impl std::error::Error for DryRunViolation {}

/// A write that the read-only guard refused.
#[derive(Debug)]
pub struct ReadOnlyViolation(pub String);

impl fmt::Display for ReadOnlyViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sql: String = self.0.chars().take(120).collect();
        write!(f, "read-only mode refused a statement that may write: {sql}")
    }
}

impl std::error::Error for ReadOnlyViolation {}

/// A statement that would end or replace the session's transaction, which read-only and dry-run
/// sessions hold to roll everything back.
#[derive(Debug)]
pub struct TransactionControl(pub String);

impl fmt::Display for TransactionControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sql: String = self.0.chars().take(60).collect();
        write!(f, "`{sql}` would end the session's transaction; use db.transaction(async () => ..) instead")
    }
}

impl std::error::Error for TransactionControl {}

/// A read-only statement on a connection without a session transaction, which would leave it
/// without the database's own read-only enforcement and the rollback.
#[derive(Debug)]
pub struct UncoveredConnection(pub String);

impl fmt::Display for UncoveredConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "read-only mode refused a statement on the `{c}` connection, which it has no read-only transaction on; \
             later runs open one from the start, or use db.connection(\"{c}\") before any db.transaction()",
            c = self.0
        )
    }
}

impl std::error::Error for UncoveredConnection {}

/// SQL that databases may read differently, which read-only and dry-run sessions refuse: a check
/// that read it one way while the database read it another could miss a `COMMIT` or a write.
#[derive(Debug)]
pub struct UnclearSql {
    /// The SQL.
    pub sql: String,
    /// What in it, such as `a comment` or `a backslash`.
    pub reason: &'static str,
}

impl fmt::Display for UnclearSql {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sql: String = self.sql.chars().take(80).collect();
        write!(
            f,
            "`{sql}` holds {}, which databases read differently, so read-only and dry-run sessions refuse it; \
             leave out comments, backslash escapes, and dollar-quoted strings, and pass values as bindings",
            self.reason
        )
    }
}

impl std::error::Error for UnclearSql {}

/// SQL holding more than one statement, which read-only and dry-run sessions refuse: the guard
/// checks one statement at a time.
#[derive(Debug)]
pub struct MultipleStatements(pub String);

impl fmt::Display for MultipleStatements {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sql: String = self.0.chars().take(80).collect();
        write!(f, "`{sql}` holds more than one statement; send each statement on its own")
    }
}

impl std::error::Error for MultipleStatements {}

/// One evaluation, as the audit hook sees it.
#[derive(Clone, Debug, serde::Serialize)]
pub struct AuditEvent {
    /// Whether the evaluation is starting or has finished.
    pub phase: AuditPhase,
    /// The script as the user wrote it.
    pub source: String,
    /// The mode it ran in.
    pub mode: Mode,
    /// Where it came from: `repl`, `execute` (`-e`), `stdin`, or `file`.
    pub origin: String,
    /// The OS user running prybox, from `$USER` or `$USERNAME`.
    pub user: Option<String>,
    /// How long the evaluation took, once it finished.
    #[serde(skip)]
    pub duration: Option<Duration>,
    /// The same, in milliseconds, for the audit log.
    pub duration_ms: Option<u64>,
    /// The error, if the evaluation failed.
    pub error: Option<String>,
    /// When it happened, in UTC.
    pub at: String,
    /// The application's environment, such as `production`.
    pub environment: String,
}

/// Where prybox records what ran, besides any `.on_audit(..)` hook.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AuditLog {
    /// In production, append to `storage/logs/prybox.log` in the application's directory; nowhere
    /// elsewhere. The default.
    #[default]
    Auto,
    /// Append one JSON object per line to this file, in every environment. A relative path is
    /// relative to the application's directory.
    File(std::path::PathBuf),
    /// Send each event through the application's own log channels, with the `prybox::audit`
    /// target, in every environment. On a terminal the default channel is stderr, so the lines
    /// appear next to the REPL; send them to a file channel or a log service instead.
    Tracing,
    /// Don't record evaluations.
    Off,
}

/// Write an audit event where `log` says, which `auto_file` resolves for [`AuditLog::Auto`].
pub(crate) fn record(log: &AuditLog, auto_file: Option<&std::path::Path>, base: &std::path::Path, event: &AuditEvent) -> Result<(), String> {
    let file = match log {
        AuditLog::Off => return Ok(()),
        AuditLog::Tracing => {
            let error = event.error.as_deref().unwrap_or_default();
            match event.phase {
                AuditPhase::Started => tracing::info!(
                    target: "prybox::audit",
                    phase = "started", mode = %event.mode, origin = %event.origin, user = ?event.user, source = %event.source,
                    "prybox evaluation started"
                ),
                AuditPhase::Finished => tracing::info!(
                    target: "prybox::audit",
                    phase = "finished", mode = %event.mode, origin = %event.origin, user = ?event.user,
                    duration_ms = ?event.duration_ms, error, source = %event.source,
                    "prybox evaluation finished"
                ),
            }
            return Ok(());
        }
        AuditLog::File(path) if path.is_relative() => base.join(path),
        AuditLog::File(path) => path.clone(),
        AuditLog::Auto => match auto_file {
            Some(path) => path.to_path_buf(),
            None => return Ok(()),
        },
    };

    if let Some(directory) = file.parent() {
        std::fs::create_dir_all(directory).map_err(|error| format!("can't create {}: {error}", directory.display()))?;
    }
    let line = serde_json::to_string(event).map_err(|error| error.to_string())?;
    let mut writer = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .map_err(|error| format!("can't open the audit log {}: {error}", file.display()))?;
    std::io::Write::write_all(&mut writer, format!("{line}\n").as_bytes())
        .map_err(|error| format!("can't write the audit log {}: {error}", file.display()))
}

/// When the audit hook runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AuditPhase {
    /// Before the evaluation runs, so a script that crashes the process is still recorded.
    Started,
    /// After the evaluation, with its outcome.
    Finished,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_are_recognized() {
        assert!(is_read_only_sql("SELECT * FROM books"));
        assert!(is_read_only_sql("  SELECT 'DELETE FROM x'"));
        // Databases read comments differently, so they don't count as reads...
        assert!(!is_read_only_sql("  -- comment\n select 1"));
        assert!(!is_read_only_sql("/* hi */ SELECT 1"));
        assert!(is_read_only_sql("WITH a AS (SELECT 1) SELECT * FROM a"));
        assert!(is_read_only_sql("EXPLAIN SELECT 1"));
        assert!(is_read_only_sql("PRAGMA table_info(books)"));
        assert!(is_read_only_sql("SHOW TABLES"));
        assert!(is_read_only_sql("SELECT REPLACE(title, 'a', 'b') FROM books"));
    }

    #[test]
    fn writes_are_refused() {
        assert!(!is_read_only_sql("DELETE FROM books"));
        assert!(!is_read_only_sql("insert into books (title) values ('x')"));
        assert!(!is_read_only_sql("WITH d AS (DELETE FROM books RETURNING *) SELECT * FROM d"));
        assert!(!is_read_only_sql("EXPLAIN ANALYZE DELETE FROM books"));
        assert!(!is_read_only_sql("PRAGMA user_version = 3"));
        assert!(!is_read_only_sql("SELECT * INTO backup FROM books"));
        assert!(!is_read_only_sql("VACUUM"));
        assert!(!is_read_only_sql("UPDATE books SET title = 'x'"));
    }

    fn event(phase: AuditPhase) -> AuditEvent {
        AuditEvent {
            phase,
            source: "await db.users.count()".into(),
            mode: Mode::ReadOnly,
            origin: "execute".into(),
            user: Some("deploy".into()),
            duration: None,
            duration_ms: Some(3),
            error: None,
            at: "2026-12-02T10:00:00Z".into(),
            environment: "production".into(),
        }
    }

    #[test]
    fn auto_audits_to_a_file_only_when_given_one() {
        let directory = std::env::temp_dir().join(format!("prybox-audit-{}", std::process::id()));
        let file = directory.join("logs/prybox.log");
        record(&AuditLog::Auto, Some(&file), &directory, &event(AuditPhase::Started)).unwrap();
        record(&AuditLog::Auto, Some(&file), &directory, &event(AuditPhase::Finished)).unwrap();
        let lines: Vec<serde_json::Value> =
            std::fs::read_to_string(&file).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["phase"], "finished");
        assert_eq!(lines[1]["mode"], "read-only");
        assert_eq!(lines[1]["duration_ms"], 3);
        assert_eq!(lines[1]["environment"], "production");

        // Outside production, `Auto` gets no file and writes nothing...
        let other = directory.join("other.log");
        record(&AuditLog::Auto, None, &directory, &event(AuditPhase::Started)).unwrap();
        record(&AuditLog::Off, Some(&other), &directory, &event(AuditPhase::Started)).unwrap();
        assert!(!other.exists());
        std::fs::remove_dir_all(&directory).unwrap();
    }

    const FAMILIES: [Family; 3] = [Family::Sqlite, Family::Postgres, Family::MySql];

    fn several(sql: &str, family: Family) -> bool {
        is_several_statements(&tokens(sql, family).unwrap())
    }

    #[test]
    fn reads_one_statement_at_a_time() {
        for family in FAMILIES {
            assert!(!several("select 1;", family));
            assert!(!several("select ';' as a, 'it''s', \"a\"\"b\" from t where x = ?", family));
            assert!(several("select 1; commit", family));
        }
        assert!(!is_read_only_sql("select 1; select 2"));
    }

    #[test]
    fn refuses_sql_databases_read_differently() {
        let unclear = |sql: &str, family: Family| tokens(sql, family).is_err();
        for family in FAMILIES {
            // Comments: PostgreSQL ends `--` at a carriage return, MySQL runs `/*! .. */`...
            assert!(unclear("--x\rCOMMIT", family));
            assert!(unclear("/*!99999 ' */ COMMIT -- '", family));
            assert!(unclear("select 1 # '\n; commit", family));
            // Backslashes: an escape in MySQL, a character in SQLite and PostgreSQL...
            assert!(unclear("select '\\'; commit; --'", family));
            assert!(unclear("SELECT '\\'', \"\\\" AS x; COMMIT", family));
            // Dollar quotes, and `$` in names...
            assert!(unclear("select $$'$$; commit", family));
            assert!(unclear("select 1 as x$$$; commit", family));
            assert!(unclear("select 'open", family));
        }
        // SQLite's `$name(..)`, `@name(..)`, and `:name(..)` parameters run to a space or `)`...
        assert!(unclear("select $1(');commit;--')", Family::Sqlite));
        assert!(unclear("select @a(');commit;--')", Family::Sqlite));
        assert!(unclear("select :a(');commit;--')", Family::Sqlite));
        // A backtick is an operator character in PostgreSQL...
        assert!(unclear("select 1 ` 'x", Family::Postgres));
        // SQLite parameter names may hold `::` and `$` before the parentheses...
        assert!(unclear("select $1::(');commit;--')", Family::Sqlite));
        assert!(unclear("select :a::b$c(');commit;--')", Family::Sqlite));
        assert!(unclear("select @a::(')", Family::Sqlite));
        assert!(unclear("select a:b(');commit;--')", Family::Sqlite));
        // ...and SQLite reads U+FEFF as a space.
        assert!(unclear("\u{feff}COMMIT", Family::Sqlite));
        assert!(unclear("select 1 as caf\u{e9}", Family::Postgres));
        // A backslash is fine where both readings end the quote at the same place...
        assert!(!unclear("select 'a\\b', 'c\\\\' from t where x like 'd\\_%'", Family::MySql));
        assert!(unclear("select 'a\\''; commit; --'", Family::MySql));
        assert!(unclear("select '\\', 1", Family::Postgres));
        // ...and SQLite never escapes with one, as Laravel's `like .. escape '\'` relies on.
        assert!(!unclear("select * from t where x like ? escape '\\' and y = 'caf\u{e9}'", Family::Sqlite));
        // ...while what the app and prybox send reads the same everywhere.
        assert!(!unclear("select \"id\", 'a' from \"books\" where \"id\" = $1 and x::text = $2", Family::Postgres));
        assert!(!unclear("select `id` from `books` where `id` = ? and @x = 1", Family::MySql));
        assert!(!unclear("select [id] from books where id = ?1 and x = :name", Family::Sqlite));
    }

    #[test]
    #[cfg(feature = "database")]
    fn classifies_what_ends_or_outlives_the_transaction() {
        let words_of = |sql: &str| tokens(sql, Family::Postgres).unwrap();
        assert!(controls_transactions(&words(&words_of("PREPARE TRANSACTION 'x'"))));
        assert!(controls_transactions(&words(&words_of("xa start 'x'"))));
        assert!(!is_read_only_sql("EXPLAIN ANALYSE DELETE FROM books"));
        assert!(survives_rollback(&words(&words_of("set autocommit = 1")), true));
        assert!(!survives_rollback(&words(&words_of("set local statement_timeout = 5")), false));
        assert!(survives_rollback(&words(&words_of("select * from t into outfile 'x'")), true));
        for first in ["CALL", "CREATE", "USE", "SHUTDOWN", "KILL", "HANDLER", "DO"] {
            assert!(!rolls_back_on_mysql(first), "{first}");
        }
    }

    #[test]
    fn only_reading_pragmas_are_reads() {
        assert!(is_read_only_sql("PRAGMA query_only"));
        assert!(is_read_only_sql("pragma main.table_info(books)"));
        assert!(is_read_only_sql("PRAGMA index_list('books')"));
        assert!(!is_read_only_sql("PRAGMA query_only(0)"));
        assert!(!is_read_only_sql("PRAGMA main.user_version(7)"));
        assert!(!is_read_only_sql("PRAGMA optimize"));
        assert!(!is_read_only_sql("PRAGMA wal_checkpoint(TRUNCATE)"));
        // The name is the token after PRAGMA, whatever a comment holds...
        assert!(!is_read_only_sql("PRAGMA query_only /*.*/ (table_info)"));
        assert!(!is_read_only_sql("PRAGMA \"query_only\"(0)"));
        assert!(!is_read_only_sql("PRAGMA table_info(books) = 1"));
        assert!(is_read_only_sql("PRAGMA table_info('a=b')"));
    }

    #[test]
    fn modes_allow_the_right_effects() {
        assert!(check(Mode::Normal, Effect::External, "x").is_ok());
        assert!(check(Mode::ReadOnly, Effect::Read, "x").is_ok());
        assert_eq!(check(Mode::ReadOnly, Effect::DatabaseWrite, "x").unwrap_err().kind, "ReadOnlyError");
        assert!(check(Mode::DryRun, Effect::DatabaseWrite, "x").is_ok());
        assert_eq!(check(Mode::DryRun, Effect::QueuePush, "x").is_ok(), cfg!(feature = "database"));
        assert_eq!(check(Mode::DryRun, Effect::External, "x").unwrap_err().kind, "DryRunError");
    }
}
