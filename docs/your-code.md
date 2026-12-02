# Your code in scripts

A compiled Rust app can't call its functions by name the way PHP can, so prybox has to be told what scripts may reach. One macro does most of it, and one attribute does the rest:

- **`prybox::discover!()`** finds your models, jobs, container services, events, notifications, and config sections.
- **`#[prybox::expose]`** marks a function, a method, or an `impl` block for scripts.
- **`.with_fn(..)`** registers a closure, for code you can't annotate.

None of this costs anything at runtime unless `pry` runs: it only registers static data.

`--describe`, `prybox.describe()`, and `/help` in the REPL list everything your app offers scripts. `/models` and `/fns` show the details.

- [`prybox::discover!()`](#pryboxdiscover)
- [Models](#models)
- [Jobs](#jobs)
- [Container services](#container-services)
- [Events and notifications](#events-and-notifications)
- [Config sections](#config-sections)
- [`#[prybox::expose]` on functions](#pryboxexpose-on-functions)
- [`#[prybox::expose]` on `impl` blocks](#pryboxexpose-on-impl-blocks)
- [Models as arguments](#models-as-arguments)
- [`.with_fn`](#with_fn)

## `prybox::discover!()`

`cargo prybox install` adds one line to `src/lib.rs`, or to `src/main.rs` for an app without a library:

```rust
prybox::discover!();
```

At compile time it reads the crate's source and registers what scripts can use. It reaches what the crate root can name: items in `pub` modules, and items re-exported with `pub use`. An item it can't name is left out rather than failing the build.

## Models

Each `#[model]` becomes a global named after it, such as `User`, whose queries and writes go through the model: its JSON hides secret fields, and writes run its hooks and events and hash its passwords. Its relations, scopes, factory and states, and methods come along. See [Models](scripting.md#models) in the scripting reference for queries.

**Scopes.** A scope is a public associated function in an `impl` of the model. One returning a `Condition` filters like a `where`; one taking and returning a `Builder<Self>` can also order or limit:

```rust
impl Book {
    pub fn long() -> Condition { Book::pages.gt(500) }
    pub fn newest(query: Builder<Book>) -> Builder<Book> { query.order_by(Book::id.desc()) }
}
```

```js
await Book.long().newest().limit(5).get()       // scopes are methods; .scope("long") works too
await User.whereHas("books", q => q.long()).pluck("name")
```

Scopes and factory states keep their Rust names, unlike functions and methods, which become camelCase. A scope whose name a query method already uses, such as `count`, is reachable with `.scope("count")`.

**Factories** defined next to a model (`#[factory(User)] pub struct UserFactory;`) come along, with their state methods:

```js
await User.factory().admin().create({ name: "Root" })      // the definition, then states, then your values
await Book.factory().long().published().count(10).create()  // parents in the definition are created too
```

A state is a `pub fn` that takes only `self` and returns `Self`. States that take arguments can't be chained from scripts; pass the values to `create({..})` instead.

**Counting relations.** `withCount("books")` gives each record a `books_count`, through the query builder's `with_count`. It works for every relation Laravel can count; another relation fails with an error when you try:

```js
await User.withCount("books").get()
```

### Model methods

A record has the model's own methods. Each `pub fn` taking `&self` or `&mut self` in the model's `impl` becomes a method of its records. Associated functions (without `self`) are exposed when marked:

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
await User.byEmail("ann@example.com")   // an associated function, on the model
const ann = await User.find(1)
await ann.displayName()
await ann.promote()                      // a &mut self method: `ann` shows the change
```

- Each call loads the row by its key and runs your method.
- Methods count as writes until marked `#[prybox::expose(read_only)]`, so read-only and dry-run sessions refuse them.
- Methods scripts can't call (generic ones, ones returning `impl Trait`, ones taking `self` by value) are left out. Marking one makes the reason a compile error.
- A model a method or a function returns, alone, in an `Option`, or in a `Vec`, reaches the script as a record, with the model's methods: `(await User.byEmail("ann@example.com")).displayName()`. A model nested in another value, such as a struct's field, arrives as plain data.

## Jobs

Every `#[job]` the crate root can name can be dispatched by its type name, with no registration and no `Deserialize` derive:

```js
await queue.dispatch("RetitleBook", { book: 5, title: "Dune" })        // a model field takes the model's key
await queue.dispatchSync("ReindexBook", { book_id: 5 })                // runs now, in this process
```

A job is built the way the queue worker builds it: from its fields by name, with each model loaded back by its key. `queue.jobs()` and `/jobs` list them.

For a job `discover!()` can't name, register it in the configuration with `.with_job::<MyJob>()`. That job is built with `serde`, so it needs `Deserialize`.

## Container services

`discover!()` finds every service the container builds: `#[singleton]` and `#[bind]` structs, and factory functions by the type they return. Each `pub fn` taking `&self` in the service's own `impl` becomes a method on a global named after the type. A call resolves the service from the container, as `Inject<Catalog>` would, so a `#[singleton]` is the session's one shared instance. Each run of prybox is its own process, so that instance starts fresh, apart from any server running the app.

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
  - methods with a parameter serde can't obviously read. Obvious ones are primitives, `String`, JSON, `Option`/`Vec`/maps of those, your own types that derive `Deserialize`, and your models;
  - methods, scopes, and states under a `#[cfg(..)]` of their own, or in an `impl` with other `cfg`s than its type;
  - `unsafe fn` methods, and methods taking `&mut Application`;
  - methods in an `impl` block outside the type's own module, unless the block names it by path (`impl crate::models::User`), since another type in another module may share its name.

  Whether a parameter is a model, an optional model, or a value serde reads is decided by its type, not its name, so a `dto::Book` beside a `Book` model goes through serde. A type of your own named like a serde type (a `Value` that isn't `serde_json::Value`) still builds; calling the method then fails with an error saying scripts can't pass that type. Likewise an `async` method whose future isn't `Send` (it holds an `Rc` across an `.await`, say) builds, and fails when called. One combination still can't: a parameter whose type serde reads but isn't `Send`, followed by a model parameter.

  Marking such a method `#[prybox::expose]` makes it a compile error that explains what to change.
- **Results and errors are checked when the method runs.** A result that isn't `Serialize`, or an error that only implements `Display`, is reported at runtime rather than failing the build. `#[prybox::expose]` accepts an error that only implements `Display` too.
- **Associated functions** without `self` are exposed only when marked.
- **Renaming and skipping:** `#[prybox::expose(name = "..")]` renames a method, and `#[prybox::expose(skip)]` leaves it out.

To choose exactly what a service exposes, put the attribute on its `impl` block. See [below](#pryboxexpose-on-impl-blocks).

## Events and notifications

`discover!()` finds the app's events (structs that derive `Event`, and the types your `#[listener]`s take) and notifications (`impl Notification<User> for InvoicePaid`, where the notifiable is one of your models). Scripts send them by name, through Laravel's own dispatcher and channels:

```js
await events.dispatch("BookPublished", { book: dune })          // every listener runs
await user.notify("InvoicePaid", { invoice: 42 })                // or notify([a, b], "InvoicePaid", ..)
await notify(user, "InvoicePaid", { invoice: 42 }, { queue: true })   // queued delivery jobs
await events.list()   notifications.list()
```

- **How they're built:** from the fields you pass. A type that derives `Queueable` is built the way the queue worker builds it, so a model field takes a key or a record. Any other type goes through `serde`. A type that has neither says so when you try.
- **Guards:** dispatching an event can do anything, so `--read-only` and `--dry-run` refuse it. Sending a notification now is refused in `--read-only`, and `--dry-run` records it instead of sending it. Queueing a notification is allowed in a dry run, but its jobs wait for a commit the dry run never makes.

## Config sections

Your own configuration sections (structs that derive `Section`) appear in `config()`, under the struct's name in snake case without a `Config` suffix: `PaymentsConfig` is `config("payments")`.

- A section needs `Debug`, because prybox reads its `Debug` output.
- prybox hides fields whose names look secret (`api_key`, `password`, `*_token`, ...) and credentials in URLs.

To add a computed value, use `.with_config_value("services.stripe.mode", |config| json!("live"))` in the [configuration](production.md#configuration).

## `#[prybox::expose]` on functions

Mark any function in your app, and scripts can call it by name (`reparse_book` becomes `reparseBook`):

```rust
/// Parse a book's text again.
#[prybox::expose]
pub async fn reparse_book(id: i64) -> laravel::Result<Book> { /* ... */ }

#[prybox::expose(read_only)]          // allowed in --read-only and --dry-run sessions
pub async fn book_summary(id: i64, with_author: Option<bool>) -> laravel::Result<BookSummary> { /* ... */ }

#[prybox::expose(name = "shout", read_only)]
pub fn make_loud(text: String) -> String { /* ... */ }
```

```js
await reparseBook(1)
await bookSummary(1)                  // `with_author` is an Option, so it may be left out
await fns.shout("hi")                 // every function is on `fns` too
```

- Functions can be `async` or plain.
- Parameters arrive typed, through `serde`. `Option` parameters may be left out. Parameters must be owned values (`String`, not `&str`).
- `&Application` and `Inject<T>` parameters are filled in for you.
- The result can be any `Serialize` value, or a model, which the script gets as a record. A result that isn't `Serialize` fails when the function runs.
- Exposed functions count as writes unless marked `read_only`.
- `/fns` and `prybox.functions()` list every function with its parameters and doc comment.

## `#[prybox::expose]` on `impl` blocks

Put the attribute on a service's `impl` block to choose exactly what it exposes. That also works for services in modules the crate root can't reach, and for services a provider registers in code:

```rust
#[prybox::expose]                      // or #[prybox::expose(read_only)] for every method
impl Library {
    pub async fn lend(&self, book_id: i64) -> laravel::Result<String> { /* ... */ }

    #[prybox::expose(read_only)]
    pub fn loans(&self) -> u64 { /* ... */ }

    #[prybox::expose(skip)]
    pub fn reset(&self, reason: &str) { /* ... */ }
}
```

- An annotated `impl` replaces discovery for that service.
- Each `pub fn` taking `&self` is exposed. A method that can't be exposed fails the build, unless it's marked `#[prybox::expose(skip)]`.
- Exposed methods take `&self`: the container shares services, so `&mut self` can't be called.
- Trait impls aren't exposed; put the attribute on the concrete type's own `impl`.

## Models as arguments

A parameter whose type is one of your models (`book: Book`, `user: Option<User>`) takes its key or a record: `titleOf(42)` or `titleOf(dune)`. prybox loads the row through the model. This works for exposed functions, service methods, and model methods alike.

```rust
#[prybox::expose(read_only)]
pub fn title_of(book: Book) -> String { book.title }
```

```js
await titleOf(1)
await titleOf(await Book.find(2))
```

Fields of jobs, events, and notifications that derive `Queueable` work the same way.

## `.with_fn`

For closures and code you can't annotate, register a function in the configuration. It receives the application and the script's arguments as JSON, and returns JSON:

```rust
Prybox::configure()
    .with_fn("reparseBook", |app, args| async move { Ok(json!({ "ok": true })) })
    .with_read_fn("bookStats", |app, args| async move { Ok(json!({})) })   // allowed in read-only
```

- `.with_fn` functions count as writes. Register ones that only read with `.with_read_fn`.
- A `.with_fn` function wins over an exposed function of the same name.
