# Scripting API

Scripts are JavaScript, run by QuickJS. Top-level `await` works, and in the REPL variables persist from one input to the next. The value of the last expression is the result, and a promise left as the last value is awaited for you.

This page is the reference. For how scripts reach your app's own code, see [Your code in scripts](your-code.md). For what each mode allows, see [Production](production.md).

- [Globals at a glance](#globals-at-a-glance)
- [Models](#models)
- [Raw tables](#raw-tables)
- [Conditions](#conditions)
- [Joins, groups, and aggregates](#joins-groups-and-aggregates)
- [Raw fragments and raw SQL](#raw-fragments-and-raw-sql)
- [Large tables, in pages](#large-tables-in-pages)
- [Transactions](#transactions)
- [Named connections](#named-connections)
- [The framework: cache, queue, storage, http, and more](#the-framework)
- [Requests to your routes](#requests-to-your-routes)
- [Events and notifications](#events-and-notifications)
- [Utilities](#utilities)
- [The REPL: keys and commands](#the-repl-keys-and-commands)

## Globals at a glance

| Global | What it is |
| --- | --- |
| `User`, `Book`, ... | One per model in your app. Your services (`Billing`) are capitalized globals too; tables are on `db` |
| `db` | Raw tables (`db.books`), raw SQL, transactions, and other connections |
| `app` | Requests to your app's own routes, in-process |
| `cache`, `queue`, `storage`, `http`, `crypt`, `hash`, `redis` | The framework's services (`redis` only with the `redis` feature) |
| `config()`, `routes()`, `artisan()` | Configuration, the route list, and other console commands |
| `events`, `notify`, `notifications` | Your app's events and notifications |
| `fns`, and each function by name | Functions and service methods your app exposes ([Your code](your-code.md)) |
| `prybox` | What the app offers scripts: `describe()`, `models()`, `functions()`, `tables()`, `mode()` |
| `table`, `console`, `dump`, `sleep`, `timeit`, `_`, `_e` | [Utilities](#utilities) |

Every value is bound as a query parameter, and every column name is checked against the introspected schema and quoted by Laravel's query builder. So neither values nor identifiers can inject SQL.

## Models

A model global goes through the model's own code: reads return the model's JSON, so fields it keeps secret (such as a `PasswordHash`) never show, and writes run its hooks and events and hash its passwords. Prefer the model to the raw table.

```js
const ann = await User.create({ name: "Ann", email: "ann@example.com", password: "s3cret" })  // hashed, hooks run
await User.where("email", "ann@example.com").with("books").first()   // relations by name
await User.find(1)
await Book.where("pages", ">", 300).orderBy("title").limit(5).get()
await Book.count()   Book.exists()   Book.pluck("title")   Book.sum("pages")
```

**Records.** A model query returns records. Each has `.update({..})`, `.delete()`, `.refresh()`, `.load("relation")`, `.notify(..)`, and the model's own methods ([Your code](your-code.md#model-methods)):

```js
await ann.update({ password: "n3w" })
await ann.load("books")
await ann.displayName()
```

**Writes on a query** run through the model, one record at a time, so hooks and events run for each:

```js
await Book.where("pages", ">", 300).update({ reindex_count: 0 })   // returns how many it updated
await Book.where("id", 9).delete()
await Book.updateAll({ .. })   Book.deleteAll()                    // explicit, because update()/delete() need a where
```

**Relations.** Queries filter by relations, as Eloquent's do:

```js
await User.whereHas("books", q => q.where("pages", ">", 500)).pluck("name")
await User.has("books").count()                // also doesntHave, whereDoesntHave, orWhereHas, orWhereDoesntHave
await Book.whereHas("user", q => q.whereHas("books", b => b.where("pages", ">", 700))).count()
```

**Scopes** are methods on the model and on its queries. `.scope("long")` and `.orScope("long")` work too:

```js
await Book.long().newest().limit(5).get()
await User.whereHas("books", q => q.long()).pluck("name")
```

**Counting relations.** `withCount` adds a `<relation>_count` field to each record, through the query builder's `with_count`:

```js
await User.withCount("books").get()            // each user gets books_count
```

**Factories** come with their states. The definition runs first, then the states, then your values:

```js
await User.factory().admin().create({ name: "Root" })
await Book.factory().long().published().count(10).create()   // parents in the definition are created too
```

A model query can't `.select(..)` columns, join, or group, because it returns whole models. Use `.pluck("column")`, or the raw table. Models don't have `increment`; use `.update({..})`.

## Raw tables

Raw tables live on `db`, one per table, read from the schema when the session starts: `db.books`, `db.users`. They skip the model: no hooks, no casts, and rows come back exactly as stored.

```js
await db.books.find(1)
await db.books.where("pages", ">", 300).whereNull("published_at").orderBy("title", "desc").limit(10).get()
await db.books.whereIn("id", [1, 2]).select("id", "title").first()
await db.books.count()   .exists()   .pluck("title")   .sum("pages")   .toSql()
await db.books.create({ user_id: 1, title: "Dune" })   // returns the stored row, created_at/updated_at filled in
await db.books.insert([{ .. }, { .. }])
await db.books.where("id", 1).update({ title: "Dune" })   .delete()   .increment("pages", 5)   .decrement(..)
await db.books.updateAll({ .. })   .deleteAll()            // explicit, because update()/delete() need a where
db.table("books")                                         // the same query, by table name
```

- **Names `db` already uses.** A table named like one of `db`'s own methods, such as `query` or `count`, isn't on `db`. Reach it with `db.table("query")`. A table name that isn't a JavaScript identifier is `db["order-items"]` or `db.table("order-items")`.
- **Secret columns.** A raw table refuses to write a column a model keeps secret (a hashed password, an encrypted field), because it would be stored as plain text. Use the model.
- **Reads:** `get()` (or `all()`), `first()`, `find(key)`, `findOrFail(key)`, `value(column)`, `pluck(column)`, `count()`, `exists()`, `doesntExist()`, `sum`, `avg`, `min`, `max`.
- **Order and limits:** `orderBy(column, "desc")`, `orderByDesc`, `latest()`, `oldest()`, `limit` (or `take`), `offset` (or `skip`).
- **`toSql()`** returns `{ sql, bindings }` without running anything.
- **Timestamps.** `create` and `insert` fill `created_at` and `updated_at`, and `update` sets `updated_at`, when the table has those columns and they aren't numbers, as a model would. Laravel's `DB::table` doesn't; pass the column yourself to choose its value.
- **`create`** finds the stored row again by its key. When the database generates a key that isn't a number, such as a UUID default, it can't, and returns the values you passed.
- **Aggregates** run as Laravel's do: on a query with `limit`, `offset`, or `distinct`, `sum`, `avg`, `min`, and `max` read the rows the query returns, and on a grouped query they're refused (select the aggregate and `get()` each group instead). A `sum` of no rows is `0`.

## Conditions

These work on raw tables and on model queries alike.

```js
await db.books.where("pages", ">", 300).orWhere("title", "Dune").get()     // and binds tighter than or, as in SQL
await db.books.where("pages", ">", 300).where(q => q.whereNull("isbn").orWhere("title", "Dune")).get()   // a group
```

- `where(column, value)` and `where(column, operator, value)`, with the operators `=`, `!=`, `<>`, `<`, `<=`, `>`, `>=`, `like`, and `not like`. On PostgreSQL, laravel-rust makes `like` case-insensitive (`ilike`), as MySQL's usual collations are; Laravel's own `like` there is case-sensitive.
- A `where` with nothing in it, such as `where({})`, adds no condition, so `update()` and `delete()` still refuse to run without one.
- `whereNot`, `whereLike`, `whereIn`, `whereNotIn`, `whereNull`, `whereNotNull`, `whereBetween(column, [low, high])`.
- Every `where` has an `or` twin: `orWhereIn`, `orWhereNull`, `orWhereBetween`, `orWhereLike`, and so on.
- A callback makes a group, as in `where(q => ...)`.

## Joins, groups, and aggregates

These run on the query builder's own `join`, `group_by`, and `having`. They work on raw tables (model queries return whole models).

```js
await db.books.join("users as u", "u.id", "books.user_id")          // also leftJoin, rightJoin, crossJoin
  .groupBy("u.name")
  .select("u.name as author", db.count("books.id").as("books"), db.sum("pages").as("pages"))
  .having("books", ">", 1)                                        // or having(db.count(), ">", 1), orHaving
  .orderBy("books", "desc").get()
await db.books.select("user_id").distinct().count()
```

- `join(table, first, second)` or `join(table, first, operator, second)`.
- The aggregates for `select` and `having` are `db.count(column)`, `db.countDistinct(column)`, `db.sum`, `db.avg`, `db.min`, and `db.max`, each with `.as(alias)`.
- `addSelect(..)` adds to the selection.

## Raw fragments and raw SQL

**Fragments.** `selectRaw`, `whereRaw`, `orWhereRaw`, `orderByRaw`, and `havingRaw` put SQL into a query as written. They take no bindings, so use them for expressions, not for values. `orderByRaw("pages desc, title")` keeps the directions it's written with:

```js
await db.books.selectRaw("count(*) as n").whereRaw("pages > 300").first()
```

**Raw SQL**, with `?` placeholders. prybox rewrites them to `$1`, `$2`, ... on PostgreSQL.

```js
await db.query("select * from books where id = ?", [1])   // rows; db.select is the same
await db.first("select title from books where id = ?", [2])
await db.scalar("select count(*) from books")
await db.execute("update books set pages = 0 where id = ?", [1])   // a write: refused in read-only
```

Raw SQL binds a string as text and a number as a number, without knowing the column. MySQL and SQLite convert them; PostgreSQL doesn't, so cast there: `where at > ?::timestamptz`, `where id = ?::uuid`. The query builder (`db.books.where(..)`) knows each column's type and binds for it.

**Values from the database.** Rows come back as JSON: integers too large for JavaScript as strings of digits, exact decimals as numbers when a double holds them and as strings otherwise, dates as ISO text (an instant ends in `Z`). Booleans follow each driver: a MySQL `tinyint(1)` reads as `true`/`false`, the same column on SQLite as `1`/`0`, unless it's declared `boolean`. PostgreSQL arrays, `inet`, `interval`, `money`, ranges, and geometric types read as `"<unsupported …>"`; select them as text (`tags::text`), and write them with raw SQL and a cast.

**Dates on SQLite.** SQLite keeps dates as text, and laravel-rust writes an instant as `2026-12-02T19:06:49.473504+00:00`. For a column that holds instants like that, prybox binds a date string the same way, so `where("created_at", ">=", "2026-12-02 00:00:00")` compares as a time. A column that holds `2026-12-02 19:06:49`, as SQL's `CURRENT_TIMESTAMP` writes it, compares as written.

**Schema.** `db.tables()` (also `prybox.tables()`), `db.columns("books")`, and `db.driver()`.

## Large tables, in pages

The query builder's own `chunk` and `chunkById` page through a table, for raw tables and models alike:

```js
await Order.where("status", "pending").chunkById(500, async (orders, page) => {
  for (const order of orders) await order.update({ status: "expired" })   // safe to change the rows
})                                                 // return false from the callback to stop
for await (const book of Book.where("pages", ">", 300).lazyById()) { ... }   // one at a time; break works
```

- `chunkById` and `lazyById` page after the last key, so they stay correct when the loop changes or deletes rows.
- `chunkByIdDesc` and `lazyByIdDesc` go newest first.
- `chunk` and `lazy` page by limit and offset, so they need an `orderBy`.
- `lazy` and `lazyById` take an optional page size, 1000 by default.

## Transactions

```js
await db.transaction(async () => { ... })         // throw to roll back; nests as savepoints
```

In read-only and dry-run sessions, every input already runs inside a transaction that rolls back. `db.transaction` nests inside it.

## Named connections

`db` is the default connection. `db.connection(name)` gives another configured connection the same API, with its tables on it:

```js
const reporting = db.connection("reporting")
await reporting.events.where("name", "signup").count()        // its `events` table
await reporting.table("events").count()                       // the same
await reporting.query("select ...")   reporting.execute(..)   reporting.transaction(..)   reporting.tables()
await db.connections()                                        // { default, connections: [names] }
```

Models on another connection (`#[model(connection = "..")]`) work as usual. A `whereHas` can't cross connections.

## The framework

```js
await cache.get("key")   cache.get("key", fallback)   cache.put("key", value, ttlSeconds)   cache.forget("key")   cache.has("key")
// ttlSeconds defaults to 3600: laravel-rust's cache has no "forever"
cache.store("redis").get("key")                    // another store

await queue.dispatch("ReindexBook", { book_id: 1 }, { queue: "low", delay: 60 })
await queue.dispatchSync("ReindexBook", { book_id: 1 })   // runs now, in this process
await queue.jobs()                                  // the jobs scripts can dispatch

await storage.get("a.txt")   storage.put("a.txt", "hi")   storage.exists(..)   storage.delete(..)   storage.files("dir")
storage.disk("s3").put("a.txt", "hi")              // another disk

await http.get(url, { headers: { .. } })   http.post(url, body)   http.put(..)   http.patch(..)   http.delete(url)
// { status, ok, headers, body }; body is parsed when it's JSON

await crypt.encrypt(value)   crypt.decrypt(payload)   crypt.encryptString(..)   crypt.decryptString(..)
await hash.make(password)   hash.check(password, hashed)   hash.needsRehash(hashed)

await redis.command("GET", "key")   redis.get("key")   redis.set("key", "v", ttlSeconds)   redis.del("key")   redis.exists("key")
```

- **Jobs** are dispatched by their type name (`ReindexBook`) or their queue name. A model field takes the model's key or a record. See [Jobs](your-code.md#jobs).
- **`redis`** exists only with prybox's `redis` feature. Read commands (`GET`, `HGETALL`, `SCAN`, ...) run in every mode; others are writes.
- `redis` writes, `cache` and `storage` writes, and `queue.dispatchSync` can't be rolled back, so read-only and dry-run sessions refuse them. `http` writes are refused in read-only; a dry run records every `http` request instead of sending it, and answers with an empty `200`. See [Modes](production.md#modes).

**Configuration.** `config(key)` reads the app's configuration as a tree, with secrets hidden:

```js
await config("app.env")   config("database.default")   config("database.connections")   config("mail")
await config()                                     // every section
```

It covers every framework section and your app's own sections (see [Config sections](your-code.md#config-sections)), plus values added with `.with_config_value(..)`. A key that doesn't exist fails with the keys that do. See [Limitations](differences.md#limitations) for how values print.

**Routes and commands.**

```js
await routes()                                     // [{ methods, uri, domain, handler, middleware }]
await artisan("route:list")                        // { exitCode, output, errorOutput }; or artisan(["route:list", "--json"])
```

`artisan(..)` runs another console command in-process, in its own application context, outside the session's transaction. So read-only and dry-run sessions refuse it.

## Requests to your routes

`app.get(..)` sends a request to your app's own routes, in-process: middleware, guards, and handlers run, without a server or a socket.

```js
const res = await app.get("/api/orders", { as: user })    // `as`: a record, or the user model's key
res.status   res.ok   res.body   res.headers   res.error   res.redirect   // body is parsed when it's JSON
await app.post("/api/orders", { sku: "x" }, { as: user })   // also put, patch, delete, request(method, ..)
```

- **Options:** `as`, `headers`, `cookies`, `form`, `body`, and `followRedirects`. For `post`, `put`, and `patch`, the second argument is the JSON body.
- **Modes:** `GET`, `HEAD`, and `OPTIONS` requests run in read-only and dry-run sessions, and the database guard refuses a handler's writes. Other methods are refused. A handler can still reach outside services; see [What read-only doesn't cover](production.md#what-read-only-doesnt-cover).
- **Its own context.** Each request runs in a context of its own, as in production, so it doesn't join the session's transactions.

## Events and notifications

Scripts send your app's events and notifications by name, through Laravel's own dispatcher and channels. `prybox::discover!()` finds them ([Your code](your-code.md#events-and-notifications)).

```js
await events.dispatch("BookPublished", { book: dune })          // every listener runs
await user.notify("InvoicePaid", { invoice: 42 })                // or notify([a, b], "InvoicePaid", ..)
await notify(user, "InvoicePaid", { invoice: 42 }, { queue: true })   // queued delivery jobs
await events.list()   notifications.list()
```

A model field takes a key or a record, and so do the recipients.

Dispatching an event can do anything, so read-only and dry-run sessions refuse it. Sending a notification now is refused in read-only; a dry run records it instead of sending it ([What a dry run records](production.md#what-a-dry-run-records)). Queueing a notification is allowed in a dry run, but its jobs wait for a commit the dry run never makes.

## Utilities

```js
table(rows)   console.log(...)   console.table(rows)   dump(value)   sleep(ms)
await timeit(() => db.books.count(), 10)          // { runs, avgMs, minMs, maxMs, totalMs, result }
_   _e                                            // the last result, the last error, as in PsySH
await prybox.describe()                           // everything scripts can reach, as JSON
await prybox.models()   prybox.functions()   prybox.tables()   prybox.mode()
```

`console.warn`, `console.error`, `console.info`, and `console.debug` work too. With `--json`, everything a script logs goes in the envelope's `logs`.

## The REPL: keys and commands

```text
$ cargo pry
prybox 0.2.0 · Laravel for Rust 0.2.0 · local · SQLite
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

The prompt is `> `. When the mode isn't normal, it starts with the mode: `read-only > ` or `dry-run > `. In production, the banner says so on a line of its own, and the prompt shows `production` on the right.

| Key | Does |
| --- | --- |
| Enter | Runs a complete statement. Inside an unclosed `{`, `(`, `[`, template literal, or block comment, it adds a line; a `'` or `"` string left open runs, so the error shows |
| Alt+Enter, Shift+Enter | Add a line (Shift+Enter on terminals that report it) |
| Tab | Completes globals, `db.` tables, query methods, column names inside `.where("`, table names in `db.table("`, jobs in `queue.dispatch("`, commands in `artisan("`, and slash commands |
| Ctrl+R | Searches history, kept in `~/.prybox_history` (or `./.prybox_history` if that file exists) |
| Ctrl+C | Cancels a running script, even a busy loop. At the prompt it clears what you typed, and at an empty prompt it leaves, as in tinker |
| Ctrl+D | Exits |

A line that starts with a space stays out of history, as in a shell.

Slash commands:

- **The app:** `/help` (commands, the scripting API, and your app's own models, functions, jobs, events, and notifications), `/tables`, `/schema <table>`, `/jobs`, `/routes`.
- **Modes:** `/ro` (toggle read-only), `/dry` (toggle dry-run), `/write` (allow writes, even in production), `/timeout <s>` (or `/timeout off`).
- **Inspecting:** `/models` and `/fns` (what scripts can use from your app), `/vars` (your variables, like PsySH's `ls`), `/wtf` (the last error with its full stack), `/history [text]` (recent inputs, optionally filtered), `/timeit [-n N] <code>`.
- **Editing and output:** `/table` (toggle auto-tables), `/copy` (copies the last result via OSC 52 and the system clipboard), `/edit` (writes the next input in `$EDITOR`).
- **Session:** `/reload` (re-reads the schema), `/clear`, `/quit`.

Bare `clear`, `exit`, and `help` work too.

`cargo pry -i helpers.js` (or `--include`, repeatable) runs a file before the first prompt, so its functions and variables are ready, like `php artisan tinker helpers.php`. With `-e` or a script file, included files run first.
