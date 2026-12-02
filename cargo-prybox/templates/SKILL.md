---
name: prybox
description: Query and inspect this Laravel for Rust app's real data and code from the command line with prybox (`cargo pry -e '<js>' --json --read-only`). Use it to look at database rows, check the schema, verify what a change did, call the app's exposed functions, or reproduce a bug against real data, instead of writing throwaway Rust or raw SQL.
---

# prybox: query the running app

prybox is this app's console, like `php artisan tinker`. Scripts are JavaScript with top-level
`await`, run against the real app: its database, models, cache, queue, and the functions the app
exposes. The value of the last expression is the result.

## How to run it

```shell
cargo pry -e '<code>' --json --read-only --timeout 30
```

- Always pass `--read-only` unless the user asked you to change data. It refuses every write and
  rolls each run back. Use `--dry-run` to preview a write: database writes run, then roll back.
- `--json` prints exactly one JSON object on stdout, `{"ok": true, "result": ..., "logs": [...]}`.
  A failure prints `{"ok": false, "error": {"name", "message", "stack"}}` on stderr instead.
- Exit codes: 0 ran, 1 the script threw, 2 bad flags, 3 read-only or dry-run refused a write, 124 timed out.
- With `--json`, each list in the result shows at most 200 items; a `truncated` field says what was cut.
  Narrow the query (`where`, `limit`, `pluck`, `count`) rather than raising `--max-rows`.
- Integers past 2^53, such as large IDs, come as strings of digits; pass them back as they are.
- In production, prybox starts read-only; only the user can decide to add `--write`.
- For many scripts in a row, `--serve` keeps one session open: one JSON request per line on stdin
  (`{"id": 1, "code": "..."}`), one response per line on stdout. Variables carry over.
- Quote the code with single quotes in the shell and use double quotes inside it.
- `cargo pry` builds the app if its code changed. Without it, use `cargo run -q -- {{COMMAND}} -e ...`.
- In production the console is part of the deployed binary: `./{{BINARY}} {{COMMAND}} -e '...' --json --read-only`.
  Only run anything against production when the user explicitly asks, and never without `--read-only`
  unless they explicitly asked for a change there.

## Discover what's available

```js
await prybox.models()      // models: name, table, columns, relations
await prybox.functions()   // the app's functions scripts may call, with their parameters;
                           // "Billing.refund" is a service method: await Billing.refund(42)
await prybox.tables()      // every table
await db.columns("users")  // one table's columns and types
await db.connections()     // other configured connections; query one with db.connection("name").table("t")...
```

## Common queries

```js
await User.where("email", "ann@example.com").with("books").first()   // through the real model
await Book.where("pages", ">", 300).orderBy("pages", "desc").limit(5).get()
await Book.count()
await User.factory().count(3).create()                                // the model's factory, with its states
await User.whereHas("books", q => q.where("pages", ">", 500)).count()  // also has, whereDoesntHave, orWhere, where(q => ...)
await Book.long().count()                                              // the model's scopes are methods (see /models)
await (await User.find(1)).displayName()                               // records have the model's own methods
// Functions and methods that take a model accept its key or a record: titleOf(42), titleOf(book)
await events.list()   await notifications.list()   // then events.dispatch("Name", { .. }), notify(user, "Name", { .. })
await app.get("/api/orders/5", { as: user })   // the app's own routes, in-process: { status, body, headers, error }
await Order.where("status", "pending").chunkById(500, async (orders) => { ... })   // big tables in pages; or for await (.. of X.lazyById())
await Books.whereNull("published_at").pluck("title")                  // the raw table proxy
await Books.join("users", "users.id", "books.user_id").groupBy("users.name").select("users.name", db.count().as("n")).get()
await User.withCount("books").get()                                    // books_count on each user
await db.query("select status, count(*) as n from orders group by status")
await queue.jobs()                                                     // the app's jobs
await queue.dispatchSync("SomeJob", { model_field: 5, other: "x" })   // model fields take the key; not in --read-only
await cache.get("some:key")
await config("app.env")   // any section or key, as in config("database.connections"); secrets show as [redacted]
```

- Models (`User`, `Book`) go through the app's model code: their JSON hides secret fields, and
  writes run hooks and events and hash passwords. Table proxies (`Users`, `Books`) query the table
  directly and won't write secret columns such as passwords.
- Model queries can't `.select(...)` columns; use `.pluck("column")` or the table proxy.
- `update()` and `delete()` refuse to run without a `.where(...)`; `updateAll`/`deleteAll` confirm.
- Values are always bound as parameters, and column names are checked against the schema.
