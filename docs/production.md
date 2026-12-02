# Production

prybox is part of the binary you deploy, so `./app pry` works on the server with no Rust compiler. Like any run of prybox, it boots the app in its own process, against the app's real database, cache, and queue. It isn't attached to the running server: a singleton's state starts fresh, and nothing the server holds in memory is visible.

This page covers what keeps a session from doing damage, and how to configure it.

**What the modes promise.** Read-only and dry-run protect against mistakes: a script, a person, or an agent running a write they didn't mean to. They aren't a sandbox against a script written to get around them. Anyone who can run `./app pry` can also pass `--write`, and runs with the app's own database credentials. For a guarantee the database itself enforces, connect prybox as [a read-only database user](#a-read-only-database-user).

- [Modes](#modes)
- [A read-only database user](#a-read-only-database-user)
- [What read-only doesn't cover](#what-read-only-doesnt-cover)
- [Production starts read-only](#production-starts-read-only)
- [How read-only is enforced](#how-read-only-is-enforced)
- [Transaction control and DDL](#transaction-control-and-ddl)
- [Timeouts reach the server](#timeouts-reach-the-server)
- [Connections a mode covers](#connections-a-mode-covers)
- [Starting is one query](#starting-is-one-query)
- [Audit log](#audit-log)
- [Configuration](#configuration)
- [Bugs in app code](#bugs-in-app-code)

## Modes

A session runs in one of three modes. Choose one with `--read-only` (or `--ro`), `--dry-run`, or `--write`, or in the REPL with `/ro`, `/dry`, and `/write`.

- **normal:** scripts may change anything.
- **`--dry-run`:** database writes run, so the script sees their effect, and then roll back. Email, notifications, text messages, broadcasts, and HTTP requests are recorded and reported instead of sent, from the script and from app code it runs. Other side effects a database transaction can't undo are refused.
- **`--read-only`:** database writes are refused, and so are prybox's own write operations. Each input runs in a transaction that rolls back.

| | normal | `--dry-run` | `--read-only` |
| --- | --- | --- | --- |
| Database reads | ✓ | ✓ | ✓ |
| Database writes (models, `db.<table>`, `db.execute`) | ✓ | run, then **rolled back** | **refused** |
| `queue.dispatch` | ✓ | discarded by the rollback | refused |
| `http` requests, `notify` (sent now), and email, notifications, text messages, broadcasts, and HTTP requests from app code | ✓ | **recorded**, not sent ([below](#what-a-dry-run-records)) | `http` writes and `notify` refused |
| Cache and storage writes, `queue.dispatchSync`, `artisan` | ✓ | refused | refused |
| `events.dispatch` | ✓ | refused | refused |
| `notify(.., { queue: true })` | ✓ | discarded by the rollback | refused |
| Your functions and methods, unless marked `read_only` | ✓ | refused | refused |
| Functions and methods marked `read_only`, `.with_read_fn` | ✓ | ✓ (database writes rolled back) | ✓ (database writes refused) |
| `app.get(..)` to your routes | ✓ | runs; database writes **refused** | runs; database writes **refused** |
| `app.post(..)` and other methods | ✓ | refused | refused |
| `cache.get(..)`, redis reads | ✓ | ✓ | ✓ |
| `http.get(..)` | ✓ | recorded, answered with an empty `200` unless [let through](#what-a-dry-run-records) | ✓ (a real request) |

With `--json`, a refusal is a `ReadOnlyError` or a `DryRunError`, and the exit code is 3. See [Agents](agents.md#exit-codes).

## What read-only doesn't cover

Read-only is about the database. It refuses database writes and prybox's own write operations (cache, storage, queue, `http` writes, `artisan`, events, notifications), and rolls back each input's transaction.

It can't stop app code from calling outside services. Code prybox lets run in read-only can still send mail, call HTTP APIs, or write files:

- a `GET` route handler run with `app.get(..)`;
- a function or method marked `#[prybox::expose(read_only)]`, or registered with `.with_read_fn`;
- `http.get(..)` itself, which sends a real request.

The database guard still refuses that code's database writes. Mark a function `read_only` only when everything it does is safe to repeat.

Nor can it see inside database functions. On PostgreSQL the read-only transaction stops the ones that write, but a function that acts outside the transaction, such as `dblink_exec(..)` or a file export, still acts. On MySQL and MariaDB, which can't make the transaction read-only, a stored function's writes are rolled back but its other effects aren't. A [read-only database user](#a-read-only-database-user) closes that gap.

A dry run narrows that gap, but doesn't close it: it [records](#what-a-dry-run-records) email, notifications, text messages, broadcasts, and HTTP requests instead of sending them, but app code's other effects outside the database, such as a hook's storage or cache writes, still happen.

## A read-only database user

The modes are checks prybox makes. For production, add one the database makes: run prybox as a database user that can only read. Then the database refuses every write, whatever a script sends, and nothing in prybox has to be right for that to hold.

Nothing in prybox needs configuring. Laravel reads the process's environment before `.env`, so set the connection's variables on the command line, and only that run of prybox uses them; the app's server keeps its own user:

```sh
DATABASE_URL='postgres://app_readonly:secret@db.internal/app' ./app pry
DATABASE_URL='mysql://app_readonly:secret@db.internal/app' ./app pry --serve
```

- Set every variable that names a connection: `DATABASE_URL`, and with a read/write split `DB_WRITE_URL` and `DB_READ_HOSTS`. Your app's other connections read their own variables (the demo's `reporting` connection reads `REPORTING_DATABASE_URL`).
- A tool that runs prybox on the server for you, such as an approval-gated wrapper an agent uses, should set these itself, so the agent never runs prybox with the app's own user.
- `--write` and `--dry-run` then fail at the first write, with the database's own permission error. Keep the app's user for the rare session that should write.

Creating the user:

```sql
-- PostgreSQL
CREATE ROLE app_readonly LOGIN PASSWORD 'secret';
GRANT CONNECT ON DATABASE app TO app_readonly;
GRANT USAGE ON SCHEMA public TO app_readonly;
GRANT SELECT ON ALL TABLES IN SCHEMA public TO app_readonly;
ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT ON TABLES TO app_readonly;

-- MySQL and MariaDB
CREATE USER 'app_readonly'@'%' IDENTIFIED BY 'secret';
GRANT SELECT, SHOW VIEW ON app.* TO 'app_readonly'@'%';
```

SQLite has no users. Open the file read-only instead: `DATABASE_URL='sqlite://storage/app.sqlite?mode=ro'`.

## What a dry run records

For each dry-run evaluation, prybox puts laravel-rust's own fakes in place of mail, notifications, SMS, broadcasting, and the HTTP client, and takes them away afterwards. Whatever the script, a model hook, or a listener sends goes to them instead of out, and the output reports it:

```json
{"v":1,"ok":true,"result":"done","logs":[],"mode":"dry-run","durationMs":9,
 "effects":{"mail":["laravel::mail::message::Message sent via `log` to [ann@example.com]: \"Dune was removed\""],
            "notifications":["app::notifications::ReadingReminder sent by mail to [ann@example.com]: \"Still reading Dune?\""],
            "http":[{"method":"POST","url":"https://hooks.example.com/books"}]}}
```

Without `--json`, the same lines go to stderr; in the REPL, they follow the result. `effects` is left out when nothing was recorded.

- **HTTP requests** get an empty `200` response, GETs too, so app code that reads an outside API sees no data during a dry run. Let specific URLs through with `.dry_run_http(["api.example.com/*"])`, for APIs that only read.
- **Queued email and notifications** aren't listed: like queued jobs, they wait for a commit the dry run never makes, so nothing is queued.
- **Storage, cache, and redis** aren't faked: a script's writes there are refused, but app code's still happen.

## Production starts read-only

When `APP_ENV` is `production`, a session refuses writes unless you pass `--write` (or type `/write` in the REPL). A script or an agent pointed at production can't change data by accident.

- In the REPL, the banner says `This is production.`, and the prompt shows `production` on the right.
- Choose another start with `.production_mode(..)`, such as `Mode::DryRun` or `Mode::Normal`. `.default_mode(..)` sets the start for other environments.
- `--serve` follows the same rule, and a request can't loosen it. See [`--serve`](agents.md#one-session-many-scripts---serve).

## How read-only is enforced

Read-only mode has four layers:

1. **Bindings** that write refuse to run.
2. **A database guard** (`DatabaseManager::before_executing`, scoped to prybox evaluations) rejects any statement that isn't plainly a read, so `db.query("delete ... returning *")` is caught too. It only applies inside a prybox evaluation, so the rest of the app is unaffected.
3. **The database itself** enforces it where it can, on every connection the session opens a transaction on. PostgreSQL makes the transaction read-only (`SET TRANSACTION READ ONLY`), and SQLite turns on `PRAGMA query_only`. MySQL and MariaDB can't change a transaction that has begun, so there the other layers do the work.
4. **Every evaluation runs in a transaction that always rolls back.** A script that catches a refusal and carries on still leaves no trace.

## Transaction control and DDL

In read-only and dry-run sessions, a statement that would end the session's transaction (`BEGIN`, `START`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`, `RELEASE`, `END`, `ABORT`, `XA`, `PREPARE TRANSACTION`) is refused. Use `db.transaction(..)` instead.

On MySQL and MariaDB, a dry run runs only data reads and writes: `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `REPLACE`, `WITH`, `VALUES`, `TABLE`, `EXPLAIN`, `SHOW`, and `DESCRIBE`. Those databases commit the transaction before DDL and many other statements, keep settings (`SET`, even `SET autocommit = 1`, which commits) and `USE` outside it, and run stored procedures (`CALL`) that may `COMMIT`, so anything else is refused.

A dry run also refuses statements whose effect outlives a rollback: SQLite's `PRAGMA` settings, `ATTACH`, `DETACH`, and `VACUUM`; PostgreSQL's `COPY`; and MySQL's `INTO OUTFILE`. Read-only mode counts a `PRAGMA` as a read only when it reports: `PRAGMA name` without an argument, or one of the schema and check pragmas such as `table_info(..)`.

The guard reads one statement at a time, so in both modes it refuses SQL holding more than one (`select 1; commit`). Send each statement on its own. It reads SQL the plain way, skipping strings, quoted names, and comments, to catch mistakes; SQL written to read one way to prybox and another to the database (backslash escapes, dollar quotes) can get past it, which is what [a read-only database user](#a-read-only-database-user) is for.

**What a rollback can't undo.** A dry run rolls back rows, not everything a write touches. On PostgreSQL, an insert still advances the table's sequence, so the next real ID skips the ones the dry run used. On MySQL, the same goes for `AUTO_INCREMENT` counters, and a table on a non-transactional engine such as MyISAM keeps the write. Run a dry run against such tables on a copy of the database.

## Timeouts reach the server

`--timeout <seconds>` cancels a script that runs too long, with exit code 124; `--timeout 0` turns it off. `.default_timeout(..)` sets one for every session.

In read-only and dry-run sessions, the timeout also becomes the database's own statement limit:

- `statement_timeout` on PostgreSQL;
- `max_execution_time` on MySQL, which limits `SELECT`s;
- `max_statement_time` on MariaDB.

A slow query then stops on the server, not just in prybox. In normal mode there's no session transaction to scope the limit to, so only the script stops.

## Connections a mode covers

Both modes cover every database connection.

Read-only and dry-run sessions open a rollback transaction, hardened as above, on several kinds of connection, each inside the last, so Laravel's queries join the right one:
- the default connection;
- each model's `#[model(connection = "..")]`;
- the connections the script names (`db.connection("reporting")`);
- the connections the session used before.

The database guard runs on every connection. A dry-run write on a connection without a session transaction is refused, never kept. That only happens when app code writes to a connection the session has never seen, or a script names one first inside `db.transaction(..)`. Using that connection before any `db.transaction(..)` covers it, and later runs in the session cover it from the start. Both modes still read such a connection, without the database's own read-only setting there; the guard refuses its writes.

Requests to your routes run in a context of their own, outside the session's transactions. So read-only and dry-run sessions refuse a handler's database writes rather than roll them back. On a database with a single connection, such as in-memory SQLite, a read-only or dry-run session's transaction holds that connection, so the request waits for it.

## Starting is one query

A session reads the database's table names when it starts. It reads a table's columns and key the first time a script uses that table, including tables a query joins or follows with `whereHas`. So startup stays fast against a large remote database. The REPL reads the rest in the background, for completion.

If the schema can't be read, the session still starts, without `db.<table>` queries, and says why.

## Audit log

In production, prybox appends each evaluation (its code, mode, user, origin, duration, and outcome) as one JSON line to `storage/logs/prybox.log`, with nothing printed to the terminal. Other environments record nothing. Choose differently with `.audit_log(..)`:

- `AuditLog::File(path)` writes to a file of your choice, in every environment. A relative path is relative to the app's directory.
- `AuditLog::Tracing` sends events through your app's log channels, with the target `prybox::audit`. They reach Laravel Cloud's Logs page, but with the default stderr channel they also print beside the REPL.
- `AuditLog::Off` disables the log.

`.on_audit(..)` hooks run in addition. The origin says where a script came from: `repl`, `execute` (`-e`), `file`, `stdin`, `describe`, or `serve`.

## Configuration

`prybox::Prybox::provider()` registers prybox with its defaults. To configure it, build the provider instead:

```rust
use std::time::Duration;

use prybox::{AuditLog, Mode, Prybox};
use serde_json::json;

providers.add(
    Prybox::configure()
        .command_name("tinker")                       // `./app tinker`
        .production_mode(Mode::DryRun)                // read-only by default; `--write` opts in
        .default_mode(Mode::Normal)                   // other environments
        .default_timeout(Duration::from_secs(60))
        .with_job::<ReindexBook>()                    // only for a job discover!() can't name; needs Deserialize
        .with_fn("reparseBook", |app, args| async move { Ok(json!({ "ok": true })) })
        .with_read_fn("bookStats", |app, args| async move { Ok(json!({})) }) // allowed in read-only
        .with_config_value("services.stripe.mode", |config| json!("live"))
        .audit_log(AuditLog::Tracing)                 // default: a JSON-lines file in production
        .on_audit(|event| { /* send it anywhere else */ })
        .history_file("/var/app/.prybox_history")     // the REPL's history
        .memory_limit(512 * 1024 * 1024)              // the JavaScript heap, 1 GiB by default
        .dry_run_http(["internal-api.example.com/*"]) // URLs a dry run's HTTP requests still reach
        .build(),
);
```

See [Your code in scripts](your-code.md) for `with_fn`, `with_job`, and `with_config_value`.

## Bugs in app code

A panic in app code a script calls (an exposed function, a model hook, a job) becomes a `PanicError` the script can catch, naming the file and line. The session keeps going, with its variables intact, and `--json` output stays exactly one JSON object.
