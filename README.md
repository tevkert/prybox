# prybox

An interactive REPL and production scripting console for [Laravel for Rust](https://github.com/laravel/rust-framework) (`laravel-rust` 0.1.4+). Think `artisan tinker`, built for a compiled single binary: it runs inside your app's binary, needs no Rust compiler on the server, and has guardrails for production.

- **Scripts in JavaScript.** prybox embeds QuickJS through `rquickjs`. You get top-level `await`, and variables persist across REPL turns.
- **A real line editor.** Built on `reedline`: bracketed paste, true multiline editing, Enter that knows when a statement is incomplete, syntax highlighting, tab completion of tables and columns, and Ctrl+R history search. It runs inline, so your terminal's scrollback and native text selection keep working.
- **Agent- and script-friendly.** `-e`, piped stdin, `--describe`, one versioned JSON envelope on stdout, exit codes that mean something, and `--serve` for many scripts in one session.
- **Production guardrails.** `--read-only`, `--dry-run`, `--timeout`, and an audit hook.

## Install

```shell
cargo install cargo-prybox      # once per machine: installs `cargo prybox` and `cargo pry`
cargo prybox install            # in your app's directory
cargo pry                       # open the console
```

`cargo prybox install` does all the setup, prints every line it adds, and changes nothing when run again:

- It adds the `prybox` dependency, with the same database, redis, and s3 features as your `laravel-rust` dependency. Run it again after changing driver or adding Redis to bring prybox's features back in line.
- It registers prybox's service provider where your app calls `Application::configure()` (usually `src/app.rs`).
- It adds `prybox::models!();` to `src/models/mod.rs` (see [Your models and functions](#your-models-and-functions)), and `prybox::jobs!();` to `src/jobs/mod.rs` (see [Jobs](#jobs)).
- It writes an agent skill, `.agents/skills/prybox/SKILL.md`, next to the skills Laravel for Rust apps already ship, and points `AGENTS.md` at it. Coding agents then know to query the app with `cargo pry -e '…' --json --read-only`. Useful flags:

- `--dry-run` previews the changes.
- `--command-name tinker` names the command.
- `--path` or `--git` points at a prybox checkout.

To install by hand instead, make the same two edits:

```toml
# Cargo.toml
prybox = { version = "0.1", features = ["database-postgres"] }   # match your laravel-rust driver
```

```rust
// src/app.rs
.with_providers(|providers| { providers.add(prybox::Prybox::provider()); })
```

```shell
cargo pry                # development: builds if the code changed, then opens the console
./app pry                # production: the same binary you deploy
```

`cargo pry` passes everything after it to the console, as in `cargo pry -e 'await db.users.count()' --json`. It starts in a fraction of a second. `cargo run -- pry` and `laravel pry` work too, but recent Cargo versions write a fresh copy of the binary on every build. On macOS (and wherever an on-access scanner runs) each fresh copy is scanned before it starts, which adds about two seconds to every run. `cargo pry` runs a stable link to the binary that changes only when the build does, so the scan happens once per real rebuild.

Cargo features follow `laravel-rust`'s: `database-sqlite`, `database-mysql`, `database-postgres`, `redis`, `s3`. Enable the database feature that matches your app's driver.

## Interactive use

```text
$ laravel pry
prybox 0.1.0 · Laravel for Rust 0.1.4 · env local · db SQLite, 4 tables · mode normal
Tables: Books, Users
pry> const dune = await db.books.where("title", "Dune").first()
pry> dune.pages
412
pry> await db.books.where("pages", ">", 300).orderBy("title").select("id", "title").get()
┌────┬─────────┐
│ id ┆ title   │
╞════╪═════════╡
│ 1  ┆ Dune    │
│ 3  ┆ Ulysses │
└────┴─────────┘
(2 rows)
pry> /ro
Read-only: writes are refused, and each input's transaction rolls back.
pry(read-only)> await db.books.where("id", 1).delete()
ReadOnlyError: deleting from `books` is not allowed in read-only mode
```

| Key | Does |
| --- | --- |
| Enter | Runs a complete statement. Inside an unclosed `{`, `(`, `[`, string, or template literal, it adds a line |
| Alt+Enter, Shift+Enter | Add a line |
| Tab | Completes globals, table proxies, query methods, column names inside `.where("`, table names in `db.table("`, jobs, and commands |
| Ctrl+R | Searches history, kept in `~/.prybox_history` (or `./.prybox_history` if that file exists) |
| Ctrl+C | Cancels a running script, even a busy loop. At the prompt it leaves, as in tinker |
| Ctrl+D | Exits |

Slash commands:

- **The app:** `/help`, `/tables`, `/schema <table>`, `/jobs`, `/routes`.
- **Modes:** `/ro` (toggle read-only), `/dry` (toggle dry-run), `/timeout <s>`.
- **Inspecting:** `/models` and `/fns` (what scripts can use from your app), `/vars` (your variables, like PsySH's `ls`), `/wtf` (the last error with its full stack), `/history [text]` (recent inputs, optionally filtered), `/timeit [-n N] <code>`.
- **Editing and output:** `/table` (toggle auto-tables), `/copy` (copies the last result via OSC 52 and the system clipboard), `/edit` (writes the next input in `$EDITOR`).
- **Session:** `/reload` (re-reads the schema), `/clear`, `/quit`.

Bare `clear`, `exit`, and `help` work too. `_` holds the last result and `_e` the last error, as in PsySH.

`cargo pry -i helpers.js` (or `--include`, repeatable) runs a file before the first prompt, so its functions and variables are ready, like `php artisan tinker helpers.php`. With `-e` or a script file, included files run first.

## Your models and functions

Scripts reach your app's own code through its models, its functions, and its container services. None of this costs anything at runtime unless `pry` runs: it only registers static data.

**Models.** `cargo prybox install` adds one line to `src/models/mod.rs`:

```rust
prybox::models!();
```

At compile time it reads your `#[model]` structs and gives scripts a global per model, which goes through the model's own code:

```js
const ann = await User.create({ name: "Ann", email: "ann@example.com", password: "s3cret" })  // hashed, hooks run
await User.where("email", "ann@example.com").with("books").first()   // relations by name
await ann.update({ password: "n3w" })     // .update / .delete / .refresh / .load on any record
await Book.where("pages", ">", 300).update({ reindex_count: 0 })     // one model at a time, hooks and events for each
```

Factories defined next to a model (`#[factory(User)] pub struct UserFactory;`) come along too, with their state methods:

```js
await User.factory().admin().create({ name: "Root" })      // the definition, then states, then your overrides
await Book.factory().long().published().count(10).create()  // parents in the definition are created too
```

States that take arguments can't be chained from scripts; pass the values to `create({..})` instead.

A record also has the model's own methods. Each `pub fn` taking `&self` or `&mut self` in the model's `impl` becomes a method of its records. Associated functions are exposed when marked:

```rust
impl User {
    #[prybox::expose(read_only)]
    pub fn display_name(&self) -> String { /* ... */ }

    pub async fn promote(&mut self) -> laravel::Result<()> { self.update().is_admin(true).await?; Ok(()) }

    #[prybox::expose(read_only)]
    pub async fn by_email(email: String) -> laravel::Result<Option<User>> { /* ... */ }
}
```

```js
const ann = await User.byEmail("ann@example.com")   // an associated function, on the model
await ann.displayName()
await ann.promote()                                  // a &mut self method: `ann` shows the change
```

Each call loads the row by its key and runs your method. The rules match `discover!()`:
- methods count as writes until marked `read_only`;
- methods scripts can't call are left out, and marking one makes the reason a compile error;
- `/models` and `prybox.models()` list what each model has.

Model queries also filter by relations and by the model's scopes. A scope is a public associated function in an `impl` of the model: one returning a `Condition` filters like a `where`, one taking and returning a `Builder<Self>` can also order or limit:

```rust
impl Book {
    pub fn long() -> Condition { Book::pages.gt(500) }
    pub fn newest(query: Builder<Book>) -> Builder<Book> { query.order_by(Book::id.desc()) }
}
```

```js
await Book.long().newest().limit(5).get()                       // scopes are methods; .scope("long") works too
await User.whereHas("books", q => q.long()).pluck("name")       // or .has("books"), .whereDoesntHave(..)
await Book.whereHas("user", q => q.whereHas("books", b => b.where("pages", ">", 700))).count()
```

Model reads return the model's own JSON, so fields it keeps secret (such as a `PasswordHash`) never show. The table proxies (`Users`, `Books`) remain the raw path, but they refuse to write a column a model keeps secret, because it would be stored as plain text.

**Functions.** Mark any function in your app, and scripts can call it by name (`reparse_book` becomes `reparseBook`):

```rust
/// Parse a book's text again.
#[prybox::expose]
pub async fn reparse_book(id: i64) -> laravel::Result<Book> { /* ... */ }

#[prybox::expose(read_only)]          // allowed in --read-only and --dry-run sessions
pub async fn book_summary(id: i64, with_author: Option<bool>) -> laravel::Result<BookSummary> { /* ... */ }
```

- Parameters arrive typed, through `serde`. `Option` parameters may be left out.
- A parameter whose type is one of your models (`book: Book`, `user: Option<User>`) takes its key or a record: `titleOf(42)` or `titleOf(dune)`. prybox loads the row through the model. This works for exposed functions, service methods, and model methods alike.
- `&Application` and `Inject<T>` parameters are filled in for you.
- The result can be any `Serialize` value.
- `/fns` lists every function with its parameters and doc comment.

**Services.** `cargo prybox install` adds one line to `src/lib.rs`:

```rust
prybox::discover!();
```

At compile time it finds every service the container builds (`#[singleton]` and `#[bind]` structs, and factory functions by the type they return). Each `pub fn` taking `&self` in the service's own `impl` becomes a method on a global named after the type. A call resolves the service from the container, as `Inject<Catalog>` would, so a `#[singleton]` is the app's one shared instance:

```rust
#[singleton]
pub struct Catalog { searches: AtomicU64 }

impl Catalog {
    /// Titles containing `term`.
    pub async fn search(&self, term: String, limit: Option<u64>) -> laravel::Result<Vec<String>> { /* ... */ }

    #[prybox::expose(read_only)]       // optional, per method: read_only, name = "..", or skip
    pub fn searches(&self) -> u64 { /* ... */ }
}
```

```js
await Catalog.search("dune", 5)      // also fns.Catalog.search(..); /fns lists them all
```

- **Discovered methods count as writes.** `--read-only` and `--dry-run` refuse them until you mark the ones that only read `#[prybox::expose(read_only)]`.
- **Some methods are left out quietly, so they never break your build:**
  - methods taking `&mut self` or `self`;
  - generic methods;
  - `pub(crate)` methods;
  - methods with a parameter serde can't obviously read. Obvious ones are primitives, `String`, JSON, `Option`/`Vec`/maps of those, your own types that derive `Deserialize`, and your models.
  
  Marking such a method `#[prybox::expose]` makes it a compile error that explains what to change.
- **Results and errors are checked when the method runs.** A result that isn't `Serialize`, or an error that only implements `Display`, is reported at runtime rather than failing the build.
- **Associated functions** without `self` are exposed only when marked.
- **Reachability.** The macro reaches services that `src/lib.rs` can name: through `pub` modules, or a `pub use` re-export.

Put the attribute on the `impl` block itself to choose exactly what a service exposes. That also works for services in modules `src/lib.rs` can't reach, and for services a provider registers in code:

```rust
#[prybox::expose]                      // or #[prybox::expose(read_only)] for every method
impl Library {
    pub async fn lend(&self, book_id: i64) -> laravel::Result<String> { /* ... */ }
}
```

An annotated `impl` replaces discovery for that service. A method that can't be exposed fails the build, unless it's marked `#[prybox::expose(skip)]`. Trait impls aren't exposed; put the attribute on the concrete type's own `impl`.
- `.with_fn("name", |app, args| ...)` in the configuration still works for closures and code you can't annotate; it wins over an exposed function of the same name.

**Events and notifications.** `discover!()` also finds the app's events (structs that derive `Event`, and the types your `#[listener]`s take) and notifications (`impl Notification<User> for InvoicePaid`). Scripts send them by name, through Laravel's own dispatcher and channels:

```js
await events.dispatch("BookPublished", { book: dune })          // every listener runs
await user.notify("InvoicePaid", { invoice: 42 })                // or notify([a, b], "InvoicePaid", ..)
await notify(user, "InvoicePaid", { invoice: 42 }, { queue: true })   // queued delivery jobs
await events.list()   notifications.list()
```

- **How they're built:** from the fields you pass. A type that derives `Queueable` is built the way the queue worker builds it, so a model field takes a key or a record. Any other type goes through `serde`. A type that has neither says so when you try.
- **Guards:** dispatching an event, or sending a notification now, can do anything, so `--read-only` and `--dry-run` refuse them. Queueing a notification is allowed in a dry run, but its jobs wait for a commit the dry run never makes.

## Scripting API

```js
// One fluent query proxy per table (`books` → Books), discovered from the schema at startup.
await db.books.find(1)
await db.books.where("pages", ">", 300).whereNull("published_at").orderBy("title", "desc").limit(10).get()
await db.books.whereIn("id", [1, 2]).select("id", "title").first()
await db.books.where("pages", ">", 300).orWhere("title", "Dune").get()     // and binds tighter than or, as in SQL
await db.books.where("pages", ">", 300).where(q => q.whereNull("isbn").orWhere("title", "Dune")).get()   // a group
// Every where has an or twin: orWhereIn, orWhereNull, orWhereBetween, orWhereLike, ...
await db.books.count()   .exists()   .pluck("title")   .sum("pages")   .toSql()
await db.books.create({ user_id: 1, title: "Dune" })   // returns the stored row, timestamps filled in
await db.books.where("id", 1).update({ title: "Dune" })   .delete()   .increment("pages", 5)
await db.books.updateAll({ ... })   .deleteAll()     // explicit, because update()/delete() need a where
db.table("books")                                  // the same query, by table name

// Joins, groups, and aggregates, on the query builder's own join / group_by / having
await db.books.join("users as u", "u.id", "books.user_id")          // also leftJoin, rightJoin, crossJoin
  .groupBy("u.name")
  .select("u.name as author", db.count("books.id").as("books"), db.sum("pages").as("pages"))
  .having("books", ">", 1)                                        // or having(db.count(), ">", 1), orHaving
  .orderBy("books", "desc").get()
await db.books.select("user_id").distinct().count()
// Raw fragments, as written (no bindings; use db.query for SQL with values): selectRaw, whereRaw,
// orWhereRaw, orderByRaw, havingRaw
await User.withCount("books").get()                // each user gets books_count, through with_count

// Large tables, in pages: the query builder's own chunk / chunkById, for tables and models alike
await Order.where("status", "pending").chunkById(500, async (orders, page) => {
  for (const order of orders) await order.update({ status: "expired" })   // safe to change the rows
})                                                 // return false from the callback to stop
for await (const book of Book.where("pages", ">", 300).lazyById()) { ... }   // one at a time; break works
// also chunkByIdDesc / lazyByIdDesc (newest first), and chunk / lazy (limit + offset; need an orderBy)

await db.query("select * from books where id = ?", [1])   // also db.first, db.scalar
await db.execute("update books set pages = 0 where id = ?", [1])
await db.transaction(async () => { ... })         // throw to roll back; nests as savepoints

const reporting = db.connection("reporting")      // another configured connection: the same API
await reporting.table("events").where("name", "signup").count()   // its own table proxies
await reporting.query("select ...")   reporting.execute(..)   reporting.transaction(..)   reporting.tables()
await db.connections()                             // { default, connections: [names] }

// The app's own routes, in-process: middleware, guards, and handlers run, without a server
const res = await app.get("/api/orders", { as: user })    // `as`: a record, or the user model's key
res.status   res.ok   res.body   res.headers   res.error   res.redirect   // body is parsed when it's JSON
await app.post("/api/orders", { sku: "x" }, { as: user })   // also put, patch, delete, request(method, ..)
// options: headers, cookies, form, body, followRedirects

await config("database.default")   config("database.connections")   config("mail")   config()   // every section, secrets hidden

await cache.get("key")   cache.put("key", value, ttlSeconds)   cache.forget("key")   cache.has("key")
await queue.dispatch("ReindexBook", { book_id: 1 }, { queue: "low", delay: 60 })   queue.dispatchSync(...)
await artisan("route:list")        // { exitCode, output, errorOutput }
await config("app.env")   routes()   crypt.encrypt(v)   crypt.decrypt(p)   hash.make(pw)   hash.check(pw, h)
await storage.get("a.txt")   storage.disk("s3").put("a.txt", "hi")   http.get(url)   http.post(url, body)
await redis.command("GET", "key")                 // with the `redis` feature
table(rows)   console.log(...)   console.table(rows)   dump(value)   sleep(ms)
await timeit(() => db.books.count(), 10)          // { runs, avgMs, minMs, maxMs, result }
_   _e                                         // the last result, the last error
db.books.count()                                  // a promise left as the last value is awaited for you
await prybox.models()   prybox.functions()   prybox.tables()   prybox.mode()   // what the app offers
```

Every value is bound as a query parameter, and every column name is checked against the introspected schema and quoted by Laravel's query builder. So neither values nor identifiers can inject SQL.

## Production and agents

```shell
./app pry -e 'await db.users.where("email", "taylor@example.com").first()' --json --read-only --timeout 10
echo 'await db.query("select count(*) as n from jobs")' | ./app pry --json --read-only
./app pry scripts/backfill.js --dry-run          # see what it would change, then roll it back
```

With `--json`, stdout gets exactly one object, success or failure. `v` is the envelope's version, which changes only when a field changes incompatibly:

```json
{"v":1,"ok":true,"result":{"id":1,"email":"taylor@example.com"},"logs":[],"mode":"read-only","durationMs":3}
{"v":1,"ok":false,"error":{"name":"ReadOnlyError","message":"updating `users` is not allowed in read-only mode","stack":null},"logs":[],"mode":"read-only","durationMs":1}
```

A failure before the script runs, such as a file that can't be read, has `"phase": "setup"` and the error name `SetupError`.

**Discover the app in one call.** `./app pry --describe` (or `await prybox.describe()`) prints everything scripts can reach, as JSON:
- the app, its environment, and the session's mode;
- connections and tables;
- models, with their columns, relations, scopes, methods, and factory states;
- functions and service methods, with typed parameters;
- jobs, events, notifications, routes, and config sections;
- a summary of the scripting API.

It's an agent's natural first call. In the REPL, `/help` lists the same names.

| Exit code | Meaning |
| --- | --- |
| 0 | The script ran |
| 1 | The script threw, or prybox couldn't run it |
| 2 | Nothing to run, or bad flags |
| 3 | Read-only or dry-run mode refused something the script did |
| 124 | `--timeout` cancelled the script |

**In production, prybox starts read-only.** When `APP_ENV` is `production`, a session refuses writes unless you pass `--write` (or type `/write` in the REPL), so a script or an agent pointed at production can't change data by accident. Choose another start with `.production_mode(..)`.

**Long results are cut.** With `--json`, each list in the result shows at most 200 items, and the report says what it cut, so a large table doesn't flood an agent's context:

```json
{"ok":true,"result":[...],"truncated":[{"path":"result","total":48210,"shown":200}],"hint":"lists were cut to 200 items; narrow the query ..."}
```

Narrow the query (`where`, `limit`, `pluck`, `count`), page through it with `chunkById`, or pass `--max-rows N` (0 shows everything).

**Large integers stay exact.** JavaScript numbers hold integers exactly up to 2^53, so a 64-bit ID beyond that reaches scripts as a string of its digits, such as `"9007199254740993"`, and works anywhere an ID goes: `where`, `find`, a model argument, a job's field.

### One session, many scripts: `--serve`

A tool or agent that runs several scripts in a row can keep one session open instead of starting a process per script. `pry --serve` reads one JSON request per line on stdin, and writes one response per line on stdout, in the `--json` shape plus the request's `id`. Variables, the schema, and database connections carry over, so only the first request pays for booting the app.

```shell
ssh prod 'cd /app && ./app pry --serve'          # read-only, as production starts
```

```text
← {"ready":true,"protocol":1,"prybox":"0.1.0","app":"shop","environment":"production","mode":"read-only"}
→ {"id":1,"code":"const ann = await User.where(\"email\", \"ann@example.com\").first()"}
← {"id":1,"ok":true,"result":null,"logs":[],"mode":"read-only","durationMs":4}
→ {"id":2,"code":"await Order.where(\"user_id\", ann.id).count()","timeout":10}
← {"id":2,"ok":true,"result":3,"logs":[],"mode":"read-only","durationMs":2}
```

- **A request** takes `code`, and optionally `timeout` (seconds), `maxRows`, and `mode`.
- **Other ops:** `{"op": "reset"}` starts a fresh session, without variables. `{"op": "ping"}` checks that the server is alive. `{"op": "quit"}`, or the end of stdin, stops it.
- **The mode can only tighten.** A request's `mode` can make the session stricter for itself (`"read-only"`, `"dry-run"`), never looser. A server that started read-only, as production does, stays read-only whatever a client sends. Start it with `--write` to allow writes.
- **One request at a time.** Each runs in its own transaction, as `-e` does, so nothing stays open on the database between requests.
- **Audit:** every script is recorded with the origin `serve`.

### Modes

| | normal | `--dry-run` | `--read-only` |
| --- | --- | --- | --- |
| Database reads | ✓ | ✓ | ✓ |
| Database writes | ✓ | run, then **rolled back** | **refused** |
| `queue.dispatch` | ✓ | discarded by the rollback | refused |
| Cache, storage, HTTP writes, `queue.dispatchSync`, `artisan`, `with_fn` functions | ✓ | refused | refused |
| `events.dispatch`, `notify` (sent now) | ✓ | refused | refused |
| `notify(.., { queue: true })` | ✓ | discarded by the rollback | refused |
| `app.get(..)` to your routes | ✓ | runs; database writes **refused** | runs; database writes **refused** |
| `app.post(..)` and other methods | ✓ | refused | refused |

Both modes cover every database connection:
- **Read-only:** the database guard runs for all of them.
- **Dry-run:** it opens a rollback transaction on several kinds of connection, each inside the last, so Laravel's queries join the right one:
  - the default connection;
  - each model's `#[model(connection = "..")]`;
  - the connections the script names (`db.connection("reporting")`);
  - the connections the session used before.
  
  A dry-run write on any other connection is refused, never kept. That only happens when app code writes to a connection the session has never seen. Using that connection before any `db.transaction(..)` covers it.

Read-only mode has four layers:

1. **Bindings** that write refuse to run.
2. **A database guard** (`DatabaseManager::before_executing`, scoped to prybox evaluations) rejects any statement that isn't plainly a read, so `db.query("delete ... returning *")` is caught too.
3. **The database itself** enforces it where it can. PostgreSQL makes the transaction read-only (`SET TRANSACTION READ ONLY`), and SQLite turns on `PRAGMA query_only`. MySQL and MariaDB can't change a transaction that has begun, so there the other layers do the work.
4. **Every evaluation runs in a transaction that always rolls back.** A script that catches a refusal and carries on still leaves no trace.

In both modes, a statement that would end the session's transaction (`COMMIT`, `ROLLBACK`, `BEGIN`, `SAVEPOINT`) is refused. Use `db.transaction(..)` instead. On MySQL and MariaDB, a dry run also refuses DDL (`CREATE`, `ALTER`, `DROP`, `TRUNCATE`, ...), because those databases commit the transaction before running it.

**Timeouts reach the server.** In read-only and dry-run sessions, `--timeout` also becomes the database's own statement limit: `statement_timeout` on PostgreSQL, `max_execution_time` on MySQL (which limits `SELECT`s), and `max_statement_time` on MariaDB. A slow query then stops on the server, not just in prybox. In normal mode there's no session transaction to scope the limit to, so only the script stops.

**Starting is one query.** A session reads the database's table names when it starts. It reads a table's columns and key the first time a script uses that table, including tables a query joins or follows with `whereHas`. So startup stays fast against a large remote database. The REPL reads the rest in the background, for completion.

### Bugs in app code

A panic in app code a script calls (an exposed function, a model hook, a job) becomes a `PanicError` the script can catch, naming the file and line. The session keeps going, with its variables intact, and `--json` output stays exactly one JSON object.

### Audit log

In production, prybox appends each evaluation (its code, mode, user, origin, duration, and outcome) as one JSON line to `storage/logs/prybox.log`, with nothing printed to the terminal. Other environments record nothing. Choose differently with `.audit_log(..)`:

- `AuditLog::File(path)` writes to a file of your choice, in every environment.
- `AuditLog::Tracing` sends events through your app's log channels, with the target `prybox::audit`. They reach Laravel Cloud's Logs page, but with the default stderr channel they also print beside the REPL.
- `AuditLog::Off` disables the log.

`.on_audit(..)` hooks run in addition.

### Configuration

```rust
use prybox::{AuditLog, Mode, Prybox};

providers.add(
    Prybox::configure()
        .command_name("tinker")                       // `./app tinker`
        .production_mode(Mode::DryRun)                // read-only by default; `--write` opts in
        .default_timeout(Duration::from_secs(60))
        .with_job::<ReindexBook>()                    // only for jobs outside `prybox::jobs!()`
        .with_fn("reparseBook", |app, args| async move { Ok(json!({ "ok": true })) })
        .with_read_fn("bookStats", |app, args| async move { Ok(json!({})) }) // allowed in read-only
        .with_config_value("services.stripe.mode", |config| json!("live"))
        .audit_log(AuditLog::Tracing)                 // default: a JSON-lines file in production
        .on_audit(|event| { /* send it anywhere else */ })
        .build(),
);
```

### Jobs

`cargo prybox install` adds `prybox::jobs!();` to `src/jobs/mod.rs`. Every `#[job]` there can then be dispatched by its type name, with no registration and no `Deserialize` derive:

```js
await queue.dispatch("RetitleBook", { book: 5, title: "Dune" })        // a model field takes the model's key
await queue.dispatchSync("ReindexBook", { book_id: 5 })                // runs now, in this process
```

A job is built the way the queue worker builds it: from its fields by name, with each model loaded back by its key. A job outside `src/jobs` needs its own `prybox::jobs!()` in its module (the installer points those out), or `.with_job::<MyJob>()` in the configuration, which needs `Deserialize`.

## Limitations

- **Jobs:** `prybox::jobs!()` builds jobs with `Queueable::__restore`, the method laravel-rust's own queue worker uses. It's public but marked doc-hidden in 0.1.4, so a future laravel-rust release could change it.
- **Your code in general:** a compiled Rust app can't call arbitrary functions by name, so scripts reach your models (through `models!()`), your container services' public methods (through `discover!()`), and the functions you mark `#[prybox::expose]` or register with `.with_fn`. Tinker can call anything because PHP resolves names at runtime.
- **`models!()`:**
  - It reads models declared in the module it's placed in and its public submodules.
  - It can't see a model generated by another macro or defined in another crate.
  - Model queries can't `.select(..)` columns (a model needs every column), and `#[embed]` fields can't be set from scripts.
  - In `--dry-run`, model writes roll back, but a hook's own side effects outside the database (and `at_dispatch` listeners) still happen.
- **`#[prybox::expose]`:** parameters must be owned values (`String`, not `&str`), and exposed methods take `&self` (services are shared, so `&mut self` can't be called).
- **`config()`:** Laravel's configuration is typed, not a string-keyed map, so prybox reads each framework section's `Debug` output, which is where Laravel hides secrets (the app key, connection URLs, credentials) as `[redacted]`. Your own sections (structs that derive `Section`, found by `discover!()`) need `Debug`; prybox hides their fields whose names look secret (`api_key`, `password`, `*_token`, ...) and credentials in URLs. Values print as their `Debug` shows them: durations as `"30s"`, enum variants by name. Add computed values with `with_config_value`.
- **`artisan()`:** commands run in their own application context, outside the session's transaction, so read-only and dry-run sessions refuse them.
- **Requests to your routes:** each request runs in a context of its own, as in production, so it doesn't join the session's transactions. Read-only and dry-run sessions therefore refuse a handler's database writes rather than roll them back. On a database with a single connection, such as in-memory SQLite, a read-only or dry-run session's transaction holds that connection, so the request waits for it.
- **Other connections:** table proxies (`Books`) and `db.tables()` describe the default connection. Reach the others with `db.connection(name)`; models on another connection work as usual. A `whereHas` can't cross connections.
- **Concurrency:** database calls in one script run one at a time (`Promise.all` works, but it doesn't run queries in parallel).
- **History search:** Ctrl+R uses reedline's incremental substring search, not fuzzy matching.
- **Floating promises:** a promise that rejects without being awaited is ignored, as in a script that exits early.

[`docs/laravel-rust-0.1.4-audit.md`](docs/laravel-rust-0.1.4-audit.md) lists the `laravel-rust` APIs each binding is built on.

## Architecture

```text
engine/   QuickJS runtime, top-level await, timeouts, a JSON bridge to a Host. Knows nothing of Laravel.
session   The Host: bindings, schema introspection, modes, transactions, audit. One per REPL/script.
repl/     reedline frontend (editor thread, validator, highlighter, completer, slash commands)
headless  -e / file / stdin runner with --json
```

The frontends only talk to `prybox::Session`, so a `ratatui` `--tui` frontend can reuse the engine and session unchanged.

## Development

```shell
cargo test --workspace        # unit tests plus the integration suite in examples/demo-app (SQLite)
cd examples/demo-app && cargo run -- migrate && cargo run -- pry
```

The integration suite also runs against PostgreSQL, MySQL, and MariaDB: start one, and point the demo's default connection at it.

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

## License

MIT
