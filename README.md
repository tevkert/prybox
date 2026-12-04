# prybox

prybox is an interactive REPL and production scripting console for [Laravel for Rust](https://github.com/laravel/rust-framework). It fills the role `php artisan tinker` plays for PHP Laravel: you run JavaScript on an embedded QuickJS engine inside your application's compiled binary, with no Rust compiler on the server. Use it at a terminal to inspect data and run app code, or run it headless from scripts and coding agents.

![A prybox session: completing a table name, a query shown as a table, a delete refused in read-only mode, and a headless run with JSON output](https://raw.githubusercontent.com/tevkert/prybox/main/docs/demo.gif)

```text
$ cargo pry
prybox 0.2.1 · Laravel for Rust 0.2.0 · local · SQLite
> const dune = await Book.where("title", "Dune").first()
> dune.pages
412
> await db.books.where("pages", ">", 300).orderBy("title").select("id", "title").get()
┌────┬─────────┐
│ id ┆ title   │
╞════╪═════════╡
│ 1  ┆ Dune    │
│ 3  ┆ Ulysses │
└────┴─────────┘
(2 rows)
> /ro
Read-only: writes are refused, and each input's transaction rolls back.
read-only > await db.books.where("id", 1).delete()
ReadOnlyError: deleting from `books` is not allowed in read-only mode
```

## Installation

Install the Cargo helper once per machine, then run the installer in your Laravel for Rust application:

```shell
cargo install cargo-prybox
cargo prybox install
cargo pry
```

`cargo prybox install` is idempotent and prints every line it adds:

- Adds `prybox` to `Cargo.toml` with the same `database-*`, `redis`, and `s3` features as your `laravel-rust` dependency. Run it again after changing database drivers or adding Redis to keep features in sync.
- Registers `prybox::Prybox::provider()` where your app calls `Application::configure()` (usually `src/app.rs`).
- Adds `prybox::discover!();` to `src/lib.rs` (or `src/main.rs` if your app has no library) so scripts can use your models, services, jobs, events, notifications, and config sections.
- Writes an agent skill to `.agents/skills/prybox/SKILL.md` and notes it in `AGENTS.md` if that file exists.

Pass `--dry-run` to preview the installer's edits, `--command-name tinker` to rename the console command, or `--path` / `--git` to depend on a checkout instead of crates.io.

### Manual installation

If you prefer to wire prybox up yourself, make the same three changes:

1. Add `prybox` to `Cargo.toml` with the feature matching your `laravel-rust` database driver (`database-sqlite`, `database-postgres`, or `database-mysql`, plus optional `redis` and `s3`):

   ```toml
   [dependencies]
   prybox = { version = "0.2", features = ["database-sqlite"] }
   ```

2. Register the service provider in `src/app.rs` (or use `Prybox::configure()....build()` to customize it; see [Configuration](docs/production.md#configuration)):

   ```rust
   Application::configure()
       .with_providers(|providers| {
           providers.add(prybox::Prybox::provider());
       })
   ```

3. Add `prybox::discover!();` to `src/lib.rs` (or `src/main.rs` for binary-only apps):

   ```rust
   prybox::discover!();
   ```

## Using prybox

### The REPL

Open an interactive session to inspect records, test queries, or call application code directly against your configured database, cache, and queue:

```shell
cargo pry                      # development: rebuilds if needed, then opens the console
cargo pry -i helpers.js        # preload helpers before the first prompt
./app pry                      # production: built into your deployed binary
```

Scripts use top-level `await`, and variables persist across turns. The line editor supports multiline statements, syntax highlighting, `Ctrl+R` history search, and tab completion for globals, tables, columns, jobs, and commands. Type `/help` for slash commands (`/tables`, `/schema`, `/models`, `/fns`, `/ro`, `/dry`, `/write`, `/vars`, `/wtf`) and the names your app exposes. See [The REPL](docs/scripting.md#the-repl-keys-and-commands) for the full list.

Each run boots your app in its own process rather than attaching to a running server, so singleton state starts fresh. In development, `cargo pry` keeps a stable link to the compiled binary and only updates it after a real rebuild, avoiding the per-run executable scan delay `cargo run -- pry` triggers on macOS and similar platforms.

### Running scripts

Run one-off expressions, JavaScript files, or piped stdin without opening an interactive prompt:

```shell
cargo pry -e 'await db.books.count()'
cargo pry scripts/backfill.js --dry-run
echo 'await db.query("select title, pages from books order by pages desc")' | cargo pry --read-only
```

The value of the last expression is printed to stdout. Pass `--timeout <seconds>` to cancel scripts that run too long, and `-i <file>` (repeatable) to load helper files first.

### Safety modes

Use `--read-only` (or `--ro`) when inspecting live data and `--dry-run` when rehearsing a write before running it for real:

| Action | normal | `--dry-run` | `--read-only` |
| --- | --- | --- | --- |
| Database reads | Allowed | Allowed | Allowed |
| Database writes | Allowed | Run, then rolled back | Refused |
| Mail, notifications, SMS, broadcasts, HTTP requests | Allowed | Recorded, not sent | `http` writes and `notify` refused |
| Cache/storage writes, `events.dispatch`, `artisan`, non-`read_only` functions | Allowed | Refused | Refused |

In a dry run, database writes execute inside a transaction that always rolls back, and outgoing mail, notifications, SMS, broadcasts, and HTTP requests are captured and reported instead of sent:

```shell
$ cargo pry -e 'await (await Book.where("title", "Dune").first()).delete(); await Book.count()' --dry-run --json
{"v":1,"ok":true,"result":2,"logs":[],"mode":"dry-run","durationMs":9,"effects":{"mail":["laravel::mail::message::Message sent via `log` to [sam@example.com]: \"Dune was removed\""]}}
```

When `APP_ENV=production`, prybox starts in `--read-only` mode by default; pass `--write` (or run `/write` in the REPL) to allow writes.

These modes guard against mistakes, not against a script written to get around them: app code prybox allows to run (such as a `GET` route handler or a `read_only` function) can still call outside services, and anyone who can run the command can pass `--write`. For a guarantee the database enforces itself, run prybox as [a read-only database user](docs/production.md#a-read-only-database-user):

```shell
DATABASE_URL='postgres://app_readonly:secret@db.internal/app' ./app pry
```

### Coding agents

Coding agents can discover what your application exposes and run headless scripts with structured output and predictable exit codes.

Start with `--describe` to dump the app's models, tables, functions, jobs, events, notifications, routes, and config sections as JSON, then run queries with `--json`:

```shell
$ cargo pry --describe
$ cargo pry -e 'await Book.where("pages", ">", 300).count()' --json --read-only --timeout 10
{"v":1,"ok":true,"result":2,"logs":[],"mode":"read-only","durationMs":2}
```

With `--json`, stdout always contains one JSON object (`ok: true` with `result`, or `ok: false` with `error`), lists are capped at 200 items by default to keep output bounded (`--max-rows`), and exit codes distinguish normal failures (`1`), bad flags (`2`), mode refusals (`3`), and timeouts (`124`).

When an agent or tool runs several scripts in a row, `--serve` keeps a single session open over newline-delimited JSON so the app boots once and variables carry over:

```text
← {"ready":true,"v":1,"prybox":"0.2.1","app":"prybox demo","environment":"local","mode":"read-only"}
→ {"id":1,"code":"const sam = await User.where(\"email\", \"sam@example.com\").first()"}
← {"id":1,"v":1,"ok":true,"result":null,"logs":[],"mode":"read-only","durationMs":2}
→ {"id":2,"code":"await Book.where(\"user_id\", sam.id).count()","timeout":10}
← {"id":2,"v":1,"ok":true,"result":2,"logs":[],"mode":"read-only","durationMs":0}
```

`cargo prybox install` writes an agent skill at `.agents/skills/prybox/SKILL.md` that teaches coding agents to start with `--describe` and query with `--json --read-only`. See [The agent skill](docs/agents.md#the-agent-skill).

## Making your code available

Because a compiled Rust binary cannot resolve arbitrary functions by name at runtime, `prybox::discover!()` registers your models, container services, jobs, events, notifications, and config sections at compile time, and `#[prybox::expose]` adds any other functions or `impl` blocks you want scripts to call.

### Models and raw tables

Every `#[model]` reachable from your crate root becomes a global named after it (`User`, `Book`). Model queries and writes run your hooks and events, hash passwords, and omit secret fields, with relations, scopes, factories, and model methods included:

```js
await User.where("email", "sam@example.com").with("books").first()
await Book.long().newest().pluck("title")                    // ["Ulysses"]
await User.whereHas("books", q => q.long()).pluck("name")    // ["Mia"]
await User.factory().admin().count(2).create()
const mia = await User.byEmail("mia@example.com")
await mia.displayName()                                      // "Mia (admin)"
```

Raw table queries live on `db` (`db.books`, `db.table("books")`, `db.query(...)`) when you need joins, aggregates, or queries that bypass models.

### Container services

`prybox::discover!()` finds `#[singleton]` and `#[bind]` services and exposes each compatible `pub fn(&self, ...)` method under a global named after the service:

```rust
#[singleton]
pub struct Catalog { /* ... */ }

impl Catalog {
    pub async fn search(&self, term: String, limit: Option<u64>) -> laravel::Result<Vec<String>> {
        // ...
    }

    #[prybox::expose(read_only)]
    pub fn searches(&self) -> u64 {
        // ...
    }
}
```

```js
await Catalog.search("u", 5)    // ["Dune", "Ulysses"]
await Catalog.searches()        // 1
```

Discovered methods count as writes unless marked `#[prybox::expose(read_only)]`. Put `#[prybox::expose]` on an `impl` block to control exactly which methods a service exposes.

### Functions with `#[prybox::expose]`

Annotate any standalone function to expose it in camelCase. Parameters that take one of your models accept either a primary key or a model record:

```rust
#[prybox::expose(read_only)]
pub async fn book_summary(id: i64, with_author: Option<bool>) -> laravel::Result<BookSummary> {
    // ...
}

#[prybox::expose(read_only)]
pub fn title_of(book: Book) -> String {
    book.title
}
```

```js
await bookSummary(1, true)             // { title: "Dune", pages: 412, author: "Sam" }
await titleOf(1)                       // "Dune"
await titleOf(await Book.find(1))      // "Dune"
```

For closures or code you cannot annotate, register functions with `.with_fn` or `.with_read_fn` on `Prybox::configure()`. See [Your code in scripts](docs/your-code.md) for jobs, events, notifications, and config sections.

## Documentation

- [Scripting API](docs/scripting.md): models, raw tables, queries, pagination, transactions, framework services, in-process requests, and REPL commands.
- [Your code in scripts](docs/your-code.md): `prybox::discover!()`, `#[prybox::expose]`, model arguments, jobs, events, notifications, and `.with_fn`.
- [Production](docs/production.md): safety modes, read-only database users, dry-run effects, timeouts, audit logging, and configuration.
- [Agents and scripts](docs/agents.md): `-e`, `--json`, exit codes, `--describe`, `--serve`, and the agent skill.
- [Differences and limitations](docs/differences.md): how prybox differs from `artisan tinker` and Eloquent, and known limitations.
- [laravel-rust 0.1.4 API audit](docs/laravel-rust-0.1.4-audit.md): the `laravel-rust` APIs prybox builds on.

## Requirements and supported databases

- **Rust:** 1.99 or later
- **Framework:** `laravel-rust` 0.2 (tested with 0.2.0). For `laravel-rust` 0.1, use prybox 0.1 (tested with 0.1.0 through 0.1.6); `cargo prybox install` picks the right one.
- **Databases:** SQLite (`database-sqlite`), PostgreSQL (`database-postgres`), MySQL and MariaDB (`database-mysql`)
- **Optional features:** `redis`, `s3`

## License

prybox is open-sourced software licensed under the [MIT license](LICENSE).
