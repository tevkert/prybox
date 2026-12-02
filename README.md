# prybox

An interactive REPL and production scripting console for [Laravel for Rust](https://github.com/laravel/rust-framework). Think `artisan tinker`, built for a compiled single binary: it runs inside your app's binary, needs no Rust compiler on the server, and has guardrails for production.

- **Scripts in JavaScript.** prybox embeds QuickJS through `rquickjs`. You get top-level `await`, and variables persist across REPL turns.
- **A real line editor.** Built on `reedline`: bracketed paste, true multiline editing, Enter that knows when a statement is incomplete, syntax highlighting, tab completion of tables and columns, and Ctrl+R history search. It runs inline, so your terminal's scrollback and native text selection keep working.
- **Your app's own code.** Models, jobs, services, events, and notifications are found at compile time, and scripts call them by name.
- **Agent- and script-friendly.** `-e`, piped stdin, `--describe`, one versioned JSON envelope on stdout, exit codes that mean something, and `--serve` for many scripts in one session.
- **Production guardrails.** `--read-only` (the default in production), `--dry-run`, `--timeout`, and an audit log.

## Install

```shell
cargo install cargo-prybox      # once per machine: installs `cargo prybox` and `cargo pry`
cargo prybox install            # in your app's directory
cargo pry                       # open the console
```

`cargo prybox install` does all the setup, prints every line it adds, and changes nothing when run again:

- It adds the `prybox` dependency, with the same database, redis, and s3 features as your `laravel-rust` dependency. Run it again after changing driver or adding Redis to bring prybox's features back in line.
- It registers prybox's service provider where your app calls `Application::configure()` (usually `src/app.rs`).
- It adds `prybox::discover!();` to `src/lib.rs` (or `src/main.rs` for an app without a library), which lets scripts use your models, jobs, services, events, notifications, and config sections.
- It writes an agent skill, `.agents/skills/prybox/SKILL.md`, and points `AGENTS.md` at it. See [Agents](docs/agents.md#the-agent-skill).

`--dry-run` previews the changes, `--command-name tinker` names the command, and `--path` or `--git` points at a prybox checkout.

To install by hand instead, make the same three edits:

1. Add the dependency, with your app's database driver:

   ```toml
   # Cargo.toml
   prybox = { version = "0.1", features = ["database-sqlite"] }   # match your laravel-rust driver
   ```

   Cargo features follow `laravel-rust`'s: `database-sqlite`, `database-mysql`, `database-postgres`, `redis`, `s3`.

2. Add the provider in `src/app.rs`:

   ```rust
   .with_providers(|providers| { providers.add(prybox::Prybox::provider()); })
   ```

   To configure prybox, add `Prybox::configure()....build()` instead. See [Configuration](docs/production.md#configuration).

3. Add one line to `src/lib.rs`:

   ```rust
   prybox::discover!();
   ```

### Compatibility

prybox 0.1.0 depends on `laravel-rust >=0.1.4, <0.1.5`, and is tested with laravel-rust 0.1.4. It uses a few laravel-rust internals, listed in [the audit](docs/laravel-rust-0.1.4-audit.md), so each prybox release widens the range only after testing the next laravel-rust release.

## Quickstart

```shell
cargo pry                # development: builds if the code changed, then opens the console
./app pry                # production: the same binary you deploy
```

```text
$ cargo pry
prybox 0.1.0 · Laravel for Rust 0.1.4 · local · SQLite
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

The prompt is `> `, with the mode in front when it isn't normal. In production, the banner also warns: `This is production.` Type `/help` for the commands and the names your app offers. See [The REPL](docs/scripting.md#the-repl-keys-and-commands) for keys and slash commands.

One-liners:

```shell
cargo pry -e 'await db.users.count()'
cargo pry -e 'await User.where("email", "ann@example.com").first()' --json --read-only
cargo pry scripts/backfill.js --dry-run          # see what it would change, then roll it back
```

**Each run is its own process.** prybox boots your app in a process of its own, for the REPL and the CLI alike, against the app's real database, cache, and queue. It isn't attached to a running server, so a singleton's state starts fresh.

`cargo pry` passes everything after it to the console, and starts in a fraction of a second. `cargo run -- pry` works too, but recent Cargo versions write a fresh copy of the binary on every build. On macOS (and wherever an on-access scanner runs) each fresh copy is scanned before it starts, which adds about two seconds to every run. `cargo pry` runs a stable link to the binary that changes only when the build does, so the scan happens once per real rebuild.

## A short tour

**Models** are globals that go through your model's own code: hooks and events run, passwords are hashed, and secret fields never show.

```js
const ann = await User.create({ name: "Ann", email: "ann@example.com", password: "s3cret" })
await User.where("email", "ann@example.com").with("books").first()
await User.whereHas("books", q => q.long()).pluck("name")      // relations, and the model's scopes
await User.factory().admin().count(3).create()                   // factories, with their states
await ann.update({ password: "n3w" })
```

**Raw tables** live on `db`, without the model: `db.books`, `db.users`, or `db.table("books")`. Other connections work the same way, as in `db.connection("reporting").events`.

```js
await db.books.join("users", "users.id", "books.user_id").groupBy("users.name")
  .select("users.name", db.count().as("books")).get()
await db.query("select status, count(*) as n from orders group by status")
await db.transaction(async () => { ... })                        // throw to roll back
```

**Your app's own code.** `prybox::discover!()` finds your container services, jobs, events, and notifications, and `#[prybox::expose]` marks any function:

```js
await Catalog.search("dune", 5)                                  // a #[singleton]'s method
await reparseBook(42)                                            // #[prybox::expose] pub async fn reparse_book
await queue.dispatch("ReindexBook", { book_id: 42 })
await app.get("/api/orders", { as: ann })                        // your routes, in-process
```

**Agents** start with `--describe`, which prints everything scripts can reach as JSON, then run scripts with `--json`:

```shell
./app pry --describe
./app pry -e 'await Order.where("status", "failed").count()' --json --read-only --timeout 10
{"v":1,"ok":true,"result":3,"logs":[],"mode":"read-only","durationMs":2}
```

## Modes

| | normal | `--dry-run` | `--read-only` |
| --- | --- | --- | --- |
| Database reads | ✓ | ✓ | ✓ |
| Database writes | ✓ | run, then **rolled back** | **refused** |
| `http` requests, `notify`, and mail, notifications, and HTTP from app code | ✓ | **recorded**, not sent | `http` writes and `notify` refused |
| Cache and storage writes, events, `artisan`, your functions not marked `read_only` | ✓ | refused | refused |

In production, prybox starts read-only; pass `--write` to allow writes. The modes guard against mistakes, not against a script written to get around them, and read-only is about the database: code prybox lets run, such as a `GET` route handler, could still send mail or call an HTTP API. For a guarantee the database enforces, run prybox as [a read-only database user](docs/production.md#a-read-only-database-user), which takes only an environment variable. See [Production](docs/production.md) for exactly what each mode guarantees.

## Documentation

- [Scripting API](docs/scripting.md): models, raw tables, queries, paging, connections, transactions, the framework's services, requests to your routes, and the REPL.
- [Your code in scripts](docs/your-code.md): `prybox::discover!()`, `#[prybox::expose]`, models as arguments, and `.with_fn`.
- [Production](docs/production.md): modes and what they guarantee, timeouts, the audit log, and configuration.
- [Agents and scripts](docs/agents.md): `-e`, `--json`, exit codes, `--describe`, `--serve`, and the agent skill.
- [Differences and limitations](docs/differences.md): from tinker, from Eloquent, and what prybox can't do.
- [laravel-rust API audit](docs/laravel-rust-0.1.4-audit.md): the `laravel-rust` APIs prybox is built on.

## Development

```shell
cargo test --workspace        # unit tests plus the integration suite in examples/demo-app (SQLite)
cd examples/demo-app && cargo run -- migrate && cargo run -- pry
```

[CI](.github/workflows/ci.yml) runs the tests on Linux, macOS, and Windows, checks the feature combinations, and runs the integration suite against PostgreSQL, MySQL, and MariaDB.

To run the integration suite against one of those databases locally, start it, and point the demo's default connection at it:

```shell
docker run -d --rm --name prybox-pg -e POSTGRES_PASSWORD=prybox -e POSTGRES_DB=prybox -p 55432:5432 postgres:16-alpine
DB_CONNECTION=pgsql DATABASE_URL=postgres://postgres:prybox@127.0.0.1:55432/prybox \
  cargo test -p demo-app --features postgres --test prybox

docker run -d --rm --name prybox-mysql -e MYSQL_ROOT_PASSWORD=prybox -e MYSQL_DATABASE=prybox -p 53306:3306 mysql:8.4
DB_CONNECTION=mysql DATABASE_URL=mysql://root:prybox@127.0.0.1:53306/prybox \
  cargo test -p demo-app --features mysql --test prybox

docker run -d --rm --name prybox-mariadb -e MARIADB_ROOT_PASSWORD=prybox -e MARIADB_DATABASE=prybox -p 53307:3306 mariadb:11
DB_CONNECTION=mariadb DATABASE_URL=mariadb://root:prybox@127.0.0.1:53307/prybox \
  cargo test -p demo-app --features mysql --test prybox
```

The code is layered so each part can be reused on its own:

```text
engine/   QuickJS runtime, top-level await, timeouts, a JSON bridge to a Host. Knows nothing of Laravel.
session   The Host: bindings, schema introspection, modes, transactions, audit. One per REPL/script.
repl/     reedline frontend (editor thread, validator, highlighter, completer, slash commands)
headless  -e / file / stdin runner with --json
serve     --serve: one session, many scripts, as JSON lines
```

The frontends only talk to `prybox::Session`, so a `ratatui` `--tui` frontend can reuse the engine and session unchanged.

## License

MIT
