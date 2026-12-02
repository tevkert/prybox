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
    /// Sends email, a notification, or an HTTP request, which a dry run records instead.
    Recorded,
}

/// Refuse `effect` in `mode`, describing `action` in the error.
///
/// # Errors
///
/// Returns a `ReadOnlyError` or `DryRunError` that the script sees as a thrown error.
pub fn check(mode: Mode, effect: Effect, action: &str) -> Result<(), HostError> {
    match (mode, effect) {
        (Mode::Normal, _) | (_, Effect::Read) | (Mode::DryRun, Effect::DatabaseWrite | Effect::Recorded) => Ok(()),
        // The rollback transaction holds a queued job until the commit that never comes, so a dry
        // run may queue only with the database feature...
        (Mode::DryRun, Effect::QueuePush) if cfg!(feature = "database") => Ok(()),
        (Mode::DryRun, Effect::QueuePush) => Err(HostError::kind(
            "DryRunError",
            format!(
                "{action} would reach the queue: this build has no database transaction to hold it, so it is not allowed in a dry run"
            ),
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

/// The connections a dry run rolls back: those with a session transaction open, by name.
pub(crate) type Covered = std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>;

/// What the database guard knows about the evaluation running on a task.
#[derive(Clone)]
struct Scope {
    mode: Mode,
    #[cfg_attr(not(feature = "database"), allow(dead_code))]
    covered: Covered,
}

tokio::task_local! {
    /// The prybox evaluation running on this task, if any.
    static SCOPE: Scope;
}

/// Run `future` with `mode` visible to the database guard, which lets a dry run write only on
/// `covered` connections.
pub(crate) async fn scope<F: Future>(mode: Mode, covered: Covered, future: F) -> F::Output {
    SCOPE.scope(Scope { mode, covered }, future).await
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
/// check pragmas. More than one statement doesn't count as a read.
///
/// It reads SQL the plain way: strings, quoted names, and `--` and `/* */` comments skipped. It
/// guards against mistakes, not against SQL written to read one way here and another in the
/// database, such as with backslash escapes or dollar quotes; a read-only database user does that.
#[must_use]
pub fn is_read_only_sql(sql: &str) -> bool {
    let tokens = tokens(sql);
    !is_several_statements(&tokens) && reads_only(&tokens)
}

/// Whether a token is a word, not punctuation such as `;` or `(`.
fn is_word(token: &str) -> bool {
    token
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_' || c >= '\u{80}')
}

/// The words among `tokens`.
#[cfg(feature = "database")]
fn words(tokens: &[String]) -> Vec<&str> {
    tokens
        .iter()
        .map(String::as_str)
        .filter(|token| is_word(token))
        .collect()
}

/// Whether one statement's tokens only read.
fn reads_only(tokens: &[String]) -> bool {
    let tokens: Vec<&str> = tokens
        .iter()
        .map(String::as_str)
        .filter(|token| *token != ";")
        .collect();
    let words: Vec<&str> = tokens.iter().copied().filter(|token| is_word(token)).collect();
    let Some(first) = words.first() else { return true };
    let mentions_write = || {
        words.iter().any(|word| {
            matches!(
                *word,
                "INSERT"
                    | "UPDATE"
                    | "DELETE"
                    | "MERGE"
                    | "UPSERT"
                    | "DROP"
                    | "ALTER"
                    | "CREATE"
                    | "TRUNCATE"
                    | "GRANT"
                    | "REVOKE"
                    | "INTO"
                    | "LOCK"
                    | "COPY"
                    | "CALL"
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
        "TABLE_INFO",
        "TABLE_XINFO",
        "TABLE_LIST",
        "INDEX_INFO",
        "INDEX_XINFO",
        "INDEX_LIST",
        "FOREIGN_KEY_LIST",
        "FOREIGN_KEY_CHECK",
        "INTEGRITY_CHECK",
        "QUICK_CHECK",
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

/// Whether the tokens hold more than one statement: a word after a `;`.
fn is_several_statements(tokens: &[String]) -> bool {
    tokens
        .iter()
        .position(|token| token == ";")
        .is_some_and(|end| tokens[end..].iter().any(|token| is_word(token)))
}

/// The SQL's words, upper-cased, and its `;`, `.`, `(`, `)`, and `=`, outside strings, quoted
/// names, and comments.
fn tokens(sql: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = sql.chars().peekable();
    let mut word = String::new();
    let flush = |word: &mut String, tokens: &mut Vec<String>| {
        if !word.is_empty() {
            tokens.push(word.to_uppercase());
            word.clear();
        }
    };

    while let Some(c) = chars.next() {
        match c {
            // A doubled quote inside reads as closing and opening again, which skips the same...
            '\'' | '"' | '`' => {
                flush(&mut word, &mut tokens);
                for next in chars.by_ref() {
                    if next == c {
                        break;
                    }
                }
            }
            '-' if chars.peek() == Some(&'-') => {
                flush(&mut word, &mut tokens);
                for next in chars.by_ref() {
                    if next == '\n' {
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                flush(&mut word, &mut tokens);
                chars.next();
                let mut previous = ' ';
                for next in chars.by_ref() {
                    if previous == '*' && next == '/' {
                        break;
                    }
                    previous = next;
                }
            }
            c if c.is_alphanumeric() || c == '_' => word.push(c),
            ';' | '.' | '(' | ')' | '=' => {
                flush(&mut word, &mut tokens);
                tokens.push(c.into());
            }
            _ => flush(&mut word, &mut tokens),
        }
    }
    flush(&mut word, &mut tokens);
    tokens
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
        [first, ..] => matches!(
            *first,
            "BEGIN" | "START" | "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" | "END" | "ABORT" | "XA"
        ),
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
        "SELECT"
            | "INSERT"
            | "UPDATE"
            | "DELETE"
            | "REPLACE"
            | "WITH"
            | "VALUES"
            | "TABLE"
            | "EXPLAIN"
            | "SHOW"
            | "DESCRIBE"
            | "DESC"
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
        let Ok(scope) = SCOPE.try_with(Clone::clone) else {
            return Ok(());
        };
        if scope.mode == Mode::Normal || INTERNAL.try_with(|()| ()).is_ok() {
            return Ok(());
        }
        let tokens = tokens(&query.sql);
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
        if query.read && reads_only(&tokens) {
            return Ok(());
        }
        if scope.mode == Mode::ReadOnly {
            return Err(ReadOnlyViolation(query.sql.clone()).into());
        }
        let refused = |reason| DryRunViolation {
            connection: query.connection.clone(),
            reason,
        };
        let mysql = matches!(query.driver, laravel::db::Driver::MySql | laravel::db::Driver::MariaDb);
        if mysql && !rolls_back_on_mysql(first) {
            return Err(refused(DryRunRefusal::NotTransactional(first.to_owned())).into());
        }
        if survives_rollback(&words, mysql) {
            return Err(refused(DryRunRefusal::SurvivesRollback(first.to_owned())).into());
        }
        // A request to the app's own routes runs in a context of its own, outside the session's
        // transactions, so nothing would roll its writes back...
        if laravel::context::Context::current().is_some_and(|context| context.is_request()) {
            return Err(refused(DryRunRefusal::InRequest).into());
        }
        // A dry run writes only where a session transaction will roll the write back...
        let covered = scope
            .covered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&query.connection);
        if covered {
            Ok(())
        } else {
            Err(refused(DryRunRefusal::Uncovered).into())
        }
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
                "the dry run refused a write on the `{c}` connection, which it has no transaction on to roll back; \
                 use db.connection(\"{c}\") before any db.transaction(), and later runs cover it from the start",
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
        write!(
            f,
            "`{sql}` would end the session's transaction; use db.transaction(async () => ..) instead"
        )
    }
}

impl std::error::Error for TransactionControl {}

/// SQL holding more than one statement, which read-only and dry-run sessions refuse: the guard
/// checks one statement at a time.
#[derive(Debug)]
pub struct MultipleStatements(pub String);

impl fmt::Display for MultipleStatements {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sql: String = self.0.chars().take(80).collect();
        write!(
            f,
            "`{sql}` holds more than one statement; send each statement on its own"
        )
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
    /// Where it came from: `repl`, `execute` (`-e`), `file`, `stdin`, `serve`, or `describe`.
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
pub(crate) fn record(
    log: &AuditLog,
    auto_file: Option<&std::path::Path>,
    base: &std::path::Path,
    event: &AuditEvent,
) -> Result<(), String> {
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
        assert!(is_read_only_sql("  -- comment\n select 1"));
        assert!(is_read_only_sql("/* hi */ SELECT 1"));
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
        assert!(!is_read_only_sql(
            "WITH d AS (DELETE FROM books RETURNING *) SELECT * FROM d"
        ));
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
        let lines: Vec<serde_json::Value> = std::fs::read_to_string(&file)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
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

    fn several(sql: &str) -> bool {
        is_several_statements(&tokens(sql))
    }

    #[test]
    fn reads_one_statement_at_a_time() {
        assert!(!several("select 1;"));
        assert!(!several(
            "select ';' as a, 'it''s', \"a\"\"b\" from t where x = ? -- ; commit"
        ));
        assert!(several("select 1; commit"));
        assert!(!is_read_only_sql("select 1; select 2"));
    }

    #[test]
    #[cfg(feature = "database")]
    fn classifies_what_ends_or_outlives_the_transaction() {
        let words_of = |sql: &str| tokens(sql);
        assert!(controls_transactions(&words(&words_of("PREPARE TRANSACTION 'x'"))));
        assert!(controls_transactions(&words(&words_of("xa start 'x'"))));
        assert!(!is_read_only_sql("EXPLAIN ANALYSE DELETE FROM books"));
        assert!(survives_rollback(&words(&words_of("set autocommit = 1")), true));
        assert!(!survives_rollback(
            &words(&words_of("set local statement_timeout = 5")),
            false
        ));
        assert!(survives_rollback(
            &words(&words_of("select * from t into outfile 'x'")),
            true
        ));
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
        assert_eq!(
            check(Mode::ReadOnly, Effect::DatabaseWrite, "x").unwrap_err().kind,
            "ReadOnlyError"
        );
        assert!(check(Mode::DryRun, Effect::DatabaseWrite, "x").is_ok());
        assert_eq!(
            check(Mode::DryRun, Effect::QueuePush, "x").is_ok(),
            cfg!(feature = "database")
        );
        assert_eq!(
            check(Mode::DryRun, Effect::External, "x").unwrap_err().kind,
            "DryRunError"
        );
    }
}
