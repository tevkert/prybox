# laravel-rust 0.1.4 API audit

Every prybox binding is built on the `laravel-rust` APIs below. They were read from the installed `laravel-rust` 0.1.4 sources (`laravel-rust-*-0.1.4` in `~/.cargo/registry`) and checked against prybox's code. Nothing here is guessed.

Most of them are public, documented APIs. A few are internals or APIs whose output isn't a stable contract. prybox 0.1 depends on `laravel-rust` 0.1 and was tested with 0.1.0 through 0.1.6. prybox 0.2 depends on `laravel-rust` 0.2; none of the APIs below changed in 0.1.5, 0.1.6, or 0.2.0 in a way that affects prybox. CI checks prybox against the newest 0.2.x, so a release that changes one of these internals is caught early.

## Internals and non-stable APIs

These are the places a laravel-rust release could break prybox without a semver-breaking change. Check them first when widening the version range.

| prybox feature | laravel-rust API | Why it isn't stable | Where prybox uses it |
| --- | --- | --- | --- |
| Jobs, events, and notifications built from a script's fields | `queue::Queueable::__restore(Value)` | `#[doc(hidden)]`: it's how the queue worker rebuilds a job, reading each model back by its key, but it's not a documented API | `prybox/src/jobs.rs` (`restored`, which `discover!()` registers for each `#[job]`), `prybox/src/events.rs` (events and notifications that derive `Queueable`) |
| `app.get(..)` and the other requests to the app's routes | `testing::MakesHttpRequests` (`Application::request`), `testing::TestRequest` (`header`, `cookie`, `json`, `form`, `body`, `follow_redirects`, `acting_as`), `testing::TestResponse` (`status`, `headers`, `header`, `text`, `error`, `assert_body_failed`) | Public, but built for tests: its behavior follows what tests need, not a console | `prybox/src/bindings/requests.rs`, and the `acting_as` glue in `prybox/src/models.rs` and `discover!()` |
| `artisan(..)` | `testing::MakesConsoleRequests::command_args` → `TestCommandResult::{exit_code, output, error_output}` | Public, but built for tests. `Application::run_command` and `console::Invoke` are crate-private, so this is the only way to run a command in-process with captured output | `prybox/src/bindings/framework.rs` |
| `config()` | `Debug` output of `config::Config`'s sections, and of the app's own `Section` structs (read with `Config::get::<T>()`) | `Config` isn't `Serialize` and has no string-key lookup. `Debug` output isn't a contract: its shape, and the way Laravel marks secrets (`[redacted]`, `Url([redacted])`, `[0 redacted]`), may change. prybox parses it tolerantly, and an unparsable section becomes one string | `prybox/src/debug_json.rs`, `prybox/src/bindings/framework.rs` (`config_value`) |
| Dry runs refusing writes made by a request | `context::Context::current()`, `Context::is_request()` | Public and documented, but prybox relies on an implementation detail: each request runs in a context of its own, outside the session's transactions, on the same task | `prybox/src/guard.rs` (`install_database_guard`) |

The framework sections `config()` reads are named in `config_value`: `app`, `broadcasting`, `cache`, `cloud`, `cors`, `features`, `filesystems`, `hashing`, `logging`, `mail`, `queue`, `redis`, `reverb`, `server`, `session`, `slack`, `sms`, `social`, `workflow`, and `database`. A new section in `Config` needs a line there.

## Public APIs

| prybox feature | laravel-rust 0.1.4 API | Notes |
| --- | --- | --- |
| Console command | `laravel::console::Command` (`clap::Parser` + `handle`), `Commands::add::<C>()`, `#[laravel::console::command(long_running)] impl` with `&Application` + `&mut Console` | The command's name comes from `C::command()`, so `Pry` implements `CommandFactory` by hand to read the configured name |
| Package registration | `foundation::ServiceProvider::register(&mut Registrar)`: `app.instance(..)`, `app.commands()` | prybox ships `PryboxServiceProvider` |
| Output | `Console::line` (stdout), `Console::error`/`warn` (stderr), `Console::verbose`, `Console::is_interactive` | Tests capture both streams |
| Ctrl+C | `tokio::signal::ctrl_c` on a separate task | `console.trap` callbacks run on the command's own task, which a busy JS loop blocks |
| Raw fragments: `selectRaw`, `whereRaw`, `orWhereRaw`, `orderByRaw`, `havingRaw` | `db::raw!(AssertSqlSafe(sql))` | The documented form for SQL built at run time; it copies the SQL as written, without bindings |
| Raw SQL | `db::default_connection()`, `db::connection(name)` → `AnyConnection::query(AssertSqlSafe(sql)).bind(Value)`, `select`, `select_one`, `statement`, `scalar` | Placeholders are `?` (SQLite/MySQL) or `$n` (Postgres). prybox rewrites `?` to `$n` on Postgres |
| Rows to JSON | `AnyRow` (public sqlx row variants), `AnyRow::try_get::<T: Decode>`, `column_names` | Types are chosen from the value's and the column's sqlx type info |
| Fluent queries | `db::table(name)`, `filter(col(c).eq/ne/lt/le/gt/ge/like/is_in/is_null/between)`, `select`, `order_by`, `limit`, `offset`, `count`, `exists`, `insert(Vec<Values>)`, `insert_get_id`, `update(Values)`, `delete`, `increment`, `to_sql`, `into_query` | Identifiers are quoted and values bound by the builder |
| Joins, groups, aggregates | `Builder::{join, left_join, right_join, cross_join, group_by, having}` | |
| Paging | `Builder::{chunk, chunk_by_id, chunk_by_id_desc}` | `prybox/src/bindings/pages.rs` keeps each stream open under a handle |
| Models | `Model::query()`, `create()`, `update()`, `delete()`, `Builder::with_count` (`model::IntoCount`), `#[factory]` factories and their states | `discover!()` generates the glue for each `#[model]` |
| Transactions | `AnyConnection::begin()`, `AnyTransaction::scope(..)` (every query on the connection joins while the scope runs), `begin()` inside a scope creates a savepoint, `commit`, `rollback` | This powers `db.transaction`, `--dry-run`, and `--read-only` |
| Read-only guard | `DatabaseManager::before_executing(\|QueryInfo\| Result)`, `QueryInfo { connection, driver, sql, read, .. }` | The hook is global, so prybox scopes it to its own evaluations with a `tokio::task_local!` |
| Schema | `AnyConnection::schema().tables()`, `.columns(t)`, `.indexes(t)` | One inspector covers SQLite (`sqlite_master`), MySQL (`information_schema`), and Postgres (`pg_catalog`) |
| Cache | `cache::store(name)?` → `Repository::{get, put, forget, has}` with a JSON value and a `SignedDuration` TTL | |
| Queue | `queue::dispatch(job)` (`PendingDispatch::on_queue/on_connection/delay`), `queue::dispatch_sync(job)`, `Job::NAME` | `discover!()` registers each `#[job]` the crate root can name, built with `Queueable::__restore` (above). `.with_job::<J>()` registers a job built with `serde` instead, so it needs `Deserialize` |
| Events | `event::dispatch(event)` | `discover!()` finds structs that derive `Event`, and the types `#[listener]`s take |
| Notifications | `notification::to(&notifiables).send(n)` / `.queue(n)` | `discover!()` finds `impl Notification<M> for T` where `M` is a model |
| Config sections | `config::Config::get::<T>()`, `#[derive(Section)]` | Read through `Debug` (above) |
| Routes | `Application::routes().iter()` → `RouteInfo { methods, uri, domain, handler, middleware }` | |
| crypt | `crypt::{encrypt, decrypt::<T>, encrypt_string, decrypt_string}` | |
| hash | `hash::{make, check, needs_rehash}` | `PasswordHash` has no `Display`, so prybox reads its inner string |
| Storage | `storage::{disk(name), default_disk()}` → `Disk::{get, put, exists, delete, files}` | |
| HTTP | `http::client::{get, post, put, patch, delete}` → `PendingRequest::{header, json, body}` → `Response::{status, headers, text}` | |
| Redis | `redis::default_connection()` (implements `redis::aio::ConnectionLike`), `redis::client::cmd` | Behind the `redis` feature |
| Timestamps | `laravel::now()` → `ZonedDateTime`, `db::Value::Timestamp` | `create`/`insert`/`update` fill `created_at`/`updated_at` |
| Tests | `#[laravel::test(app = ..)]`, `ApplicationBuilder::{for_testing, with_envs, refresh_database}` | `refresh_database` refuses to run outside `APP_ENV=testing` |

## Known issues in the test setup

Neither affects prybox itself, only the demo app's integration tests.

- **`refresh_database` on Windows.** sqlx-sqlite 0.9.1 can't build a URL from a Windows file path: `SqliteConnectOptions::build_url` writes `sqlite://C:\...`, the URL parser reads `C:` as a host and port, and sqlx panics (`BUG: generated un-parseable URL: InvalidPort`). laravel-rust reaches it by calling `to_url_lossy()` on the test database's options (`refresh.rs`, to check for an in-memory database), so a test app that uses `refresh_database` doesn't boot on Windows. Windows CI runs the unit tests only.
- **SQLite test databases reused too soon (likely, not confirmed).** Each test leases the lowest-numbered free copy of the database and frees it when its application drops, while its connections may still be closing on their worker threads: the pool-closing task runs on the test's own runtime, which ends with the test. On small CI runners the next test sometimes leased a copy whose old connection still held its write lock, and failed to boot with "the SQLite database is locked by another connection's write". It never reproduced locally, and it isn't proven to happen without prybox, whose sessions open extra transactions. Closing each test's pools at its end (`close_databases`) made it rarer but didn't stop it: CI still failed now and then. The demo app now gives each SQLite test a new database file of its own (`examples/demo-app/src/testing.rs`), so no test reuses another's copy.
