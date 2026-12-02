# laravel-rust 0.1.4 API audit

Every prybox binding is built on the APIs below. They were read from the installed `laravel-rust`
0.1.4 sources (`laravel-rust-*-0.1.4` in `~/.cargo/registry`) and its bundled `docs/`. Nothing here
is guessed.

| prybox feature | laravel-rust 0.1.4 API | Notes |
| --- | --- | --- |
| Console command | `laravel::console::Command` (`clap::Parser` + `handle`), `Commands::add::<C>()`, `#[laravel::console::command(long_running)] impl` with `&Application` + `&mut Console` | The command's name comes from `C::command()`, so `Pry` implements `CommandFactory` by hand to read the configured name |
| Package registration | `foundation::ServiceProvider::register(&mut Registrar)`: `app.instance(..)`, `app.commands()` | prybox ships `PryboxServiceProvider` |
| Output | `Console::line` (stdout), `Console::error`/`warn` (stderr), `Console::is_interactive` | Tests capture both streams |
| Ctrl+C | `tokio::signal::ctrl_c` on a separate task | `console.trap` callbacks run on the command's own task, which a busy JS loop blocks |
| Raw SQL | `db::default_connection()?.query(AssertSqlSafe(sql)).bind(Value)`, `select`, `select_one`, `statement` | Placeholders are `?` (SQLite/MySQL) or `$n` (Postgres). prybox rewrites `?` to `$n` on Postgres |
| Rows to JSON | `AnyRow` (public sqlx row variants), `AnyRow::try_get::<T: Decode>`, `column_names` | Types are chosen from the value's and the column's sqlx type info |
| Fluent queries | `db::table(name)`, `filter(col(c).eq/ne/lt/le/gt/ge/like/is_in/is_null/between)`, `select`, `order_by`, `limit`, `offset`, `count`, `exists`, `insert(Vec<Values>)`, `insert_get_id`, `update(Values)`, `delete`, `increment`, `to_sql`, `into_query` | Identifiers are quoted and values bound by the builder |
| Transactions | `AnyConnection::begin()`, `AnyTransaction::scope(..)` (every query on the connection joins while the scope runs), `begin()` inside a scope creates a savepoint, `commit`, `rollback` | This powers `db.transaction`, `--dry-run`, and `--read-only` |
| Read-only guard | `DatabaseManager::before_executing(|QueryInfo| Result)`, `QueryInfo { sql, read, .. }` | The hook is global, so prybox scopes it to its own evaluations with a `tokio::task_local!` |
| Schema | `AnyConnection::schema().tables()`, `.columns(t)`, `.indexes(t)` | One inspector covers SQLite (`sqlite_master`), MySQL (`information_schema`), and Postgres (`pg_catalog`) |
| Cache | `cache::store(name)?` → `Repository::{get, put, forget, has}` with a JSON value and a `SignedDuration` TTL | |
| Queue | `queue::dispatch(job)` (`PendingDispatch::on_queue/on_connection/delay`), `queue::dispatch_sync(job)`, `Job::NAME` | **Limitation:** `queue::__Registration` is `#[doc(hidden)]` with private `name`/`run` fields, and `Queueable::__restore` is doc-hidden. There's no public way to build a job by name from JSON, hence `with_job::<J: Job + DeserializeOwned>()` |
| artisan | `laravel::testing::MakesConsoleRequests::command_args` → `TestCommandResult::{exit_code, output, error_output}` | `Application::run_command` and `console::Invoke` are crate-private. The public test runner runs the command in-process with a captured console, in its own context |
| config | `Application::config()` → typed sections (`app`, `database`, `cache`, `queue`, `filesystems`, `mail`, `hashing`) | **Limitation:** `Config` isn't `Serialize` and has no string-key lookup, so prybox exposes curated, secret-free keys plus `with_config_value` |
| Routes | `Application::routes().iter()` → `RouteInfo { methods, uri, domain, handler, middleware }` | |
| crypt | `crypt::{encrypt, decrypt::<T>, encrypt_string, decrypt_string}` | |
| hash | `hash::{make, check, needs_rehash}` | `PasswordHash` has no `Display`, so prybox reads its inner string |
| Storage | `storage::{disk(name), default_disk()}` → `Disk::{get, put, exists, delete, files}` | |
| HTTP | `http::client::{get, post, put, patch, delete}` → `PendingRequest::{header, json, body}` → `Response::{status, headers, text}` | |
| Redis | `redis::default_connection()` (implements `redis::aio::ConnectionLike`), `redis::client::cmd` | Behind the `redis` feature |
| Timestamps | `laravel::now()` → `ZonedDateTime`, `db::Value::Timestamp` | `create`/`insert`/`update` fill `created_at`/`updated_at` |
| Tests | `#[laravel::test(app = ..)]`, `ApplicationBuilder::{for_testing, with_envs, refresh_database}` | `refresh_database` refuses to run outside `APP_ENV=testing` |
