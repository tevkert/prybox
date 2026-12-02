//! # prybox
//!
//! An interactive REPL and production scripting console for [Laravel for Rust] applications: a
//! single-binary, compiler-free alternative to `artisan tinker`, scripted in JavaScript on an
//! embedded QuickJS engine.
//!
//! ```no_run
//! use laravel::Application;
//!
//! Application::configure()
//!     .with_providers(|providers| {
//!         providers.add(prybox::Prybox::provider());
//!     });
//! ```
//!
//! Then run `./app pry` for the REPL, or `./app pry -e 'await db.books.count()' --json --read-only`
//! from a script or an agent. See the README for the full tour.
//!
//! The crate is layered so each part can be reused on its own:
//!
//! - [`engine`]: QuickJS with top-level `await`, timeouts, and a JSON bridge to a [`engine::Host`].
//!   It knows nothing about Laravel or terminals.
//! - [`Session`]: the host that wires the engine to an [`Application`](laravel::Application),
//!   with read-only and dry-run [guards](guard), schema introspection, and auditing.
//! - Frontends: the `reedline` REPL and the headless runner, which only talk to a [`Session`].
//!
//! [Laravel for Rust]: https://github.com/laravel/rust-framework

#![warn(missing_docs)]

mod bindings;
mod builder;
mod command;
#[cfg(feature = "database")]
mod convert;
mod debug_json;
pub mod effects;
pub mod engine;
mod events;
mod exact;
pub mod expose;
pub mod guard;
pub mod headless;
mod jobs;
#[cfg(feature = "database")]
pub mod models;
pub mod output;
mod panic_guard;
mod repl;
pub mod schema;
pub mod serve;
mod session;

pub use builder::{Prybox, PryboxBuilder, PryboxConfig, PryboxServiceProvider, Registration};
pub use command::{Pry, PryArgs};
pub use effects::Effects;
pub use engine::{EvalError, Output};
pub use guard::{AuditEvent, AuditLog, AuditPhase, Mode};
pub use session::{Evaluation, LogSink, Session, SessionOptions};

/// Expose an async (or plain) function to scripts, as `reparseBook(1)` for `reparse_book`.
///
/// ```ignore
/// /// Parse a book's text again.
/// #[prybox::expose]
/// pub async fn reparse_book(id: i64) -> laravel::Result<Book> { .. }
///
/// #[prybox::expose(name = "stats", read_only)]
/// pub async fn book_stats(app: &laravel::Application) -> laravel::Result<serde_json::Value> { .. }
/// ```
///
/// Parameters come from the script's arguments, through `serde`, except `&Application` and
/// `Inject<T>`, which prybox fills in. The result must implement `Serialize`. `read_only` lets
/// read-only and dry-run sessions call it. Functions are found automatically; a `.with_fn(..)`
/// of the same name wins.
pub use prybox_macros::expose;

/// Make the app available to scripts: its models, jobs, container services, events,
/// notifications, and configuration sections. Place it once in `src/lib.rs`:
/// `prybox::discover!();`. `cargo prybox install` adds it for you.
///
/// At compile time it reads the crate's source and finds:
///
/// - Each `#[model]` the crate root can name, as a global such as `User` whose writes go through
///   the model: hooks, events, and password hashing. Its relations, scopes, factory and states,
///   and methods come along.
/// - Each `#[job]`, which scripts dispatch by name with `queue.dispatch("ReindexBook", { .. })`.
/// - Each `#[singleton]` and `#[bind]` service (structs, and factory functions by the type they
///   return). Every `pub fn` taking `&self` in the service's own `impl` blocks becomes a method,
///   as in `Billing.refund(42)`, that resolves the service from the container and calls it.
///   Methods it can't call from a script (`&mut self`, generic, or with parameters serde can't
///   obviously read) are left out, and every method counts as a write until it's marked
///   `#[prybox::expose(read_only)]`. A method marked `#[prybox::expose(skip)]` is left out;
///   `#[prybox::expose(name = "..")]` renames it. A service whose `impl` carries
///   `#[prybox::expose]` is exposed only through that.
/// - Each event: structs that derive `Event`, and the types `#[listener]`s take. Scripts dispatch
///   them with `events.dispatch("OrderShipped", { order: 5 })`.
/// - Each `impl Notification<M> for T` whose notifiable `M` is a model. Scripts send them with
///   `notify(user, "InvoicePaid", { amount: 5 })`.
///
/// Events and notifications are built from the script's fields: through `Queueable` when the type
/// derives it (model fields take keys), or else through `serde`.
pub use prybox_macros::discover;

/// Expands to its input when prybox has its `database` feature, and to nothing otherwise, so the
/// model glue `discover!()` generates compiles in either build. Not a public API.
#[cfg(feature = "database")]
#[doc(hidden)]
#[macro_export]
macro_rules! __prybox_database {
    ($($tokens:tt)*) => { $($tokens)* };
}

/// Expands to its input when prybox has its `database` feature, and to nothing otherwise.
#[cfg(not(feature = "database"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __prybox_database {
    ($($tokens:tt)*) => {};
}

/// Expands to its input when prybox lacks its `database` feature, and to nothing otherwise: there,
/// a marked function's model parameter can't be looked up, so it fails when called instead of
/// breaking the build. Not a public API.
#[cfg(feature = "database")]
#[doc(hidden)]
#[macro_export]
macro_rules! __prybox_without_database {
    ($($tokens:tt)*) => {};
}

/// Expands to its input when prybox lacks its `database` feature, and to nothing otherwise.
#[cfg(not(feature = "database"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __prybox_without_database {
    ($($tokens:tt)*) => { $($tokens)* };
}

#[doc(hidden)]
pub mod __private {
    pub use futures_util::future::BoxFuture;
    pub use inventory;
    pub use serde_json::{Map, Value as Json};

    pub use crate::builder::DispatchOptions;
    pub use crate::events::support::{
        Build, BuildDeserialize, BuildFallback, BuildQueueable, DebugFallback, DebugOutput, Debugged,
    };
    pub use crate::events::{ConfigSectionRegistration, EventRegistration, NotificationRegistration};
    pub use crate::expose::FnRegistration;
    pub use crate::expose::support::{
        Arg, ArgDeserialize, ArgFallback, ArgModel, ArgOptionalModel, FailDisplay, FailFallback, FailInto, Failure,
        FutureOf, LocalFuture, SendFuture, Sendable, ShowFallback, ShowModel, ShowModels, ShowOptionalModel,
        ShowSerialize, Shown, argument, result, unreachable_value,
    };
    pub use crate::jobs::{JobRegistration, restored};
    #[cfg(feature = "database")]
    pub use crate::models::ModelMethod;
    #[cfg(feature = "database")]
    pub use crate::models::support::{
        ActAs, ActAsFallback, ActAsUser, Count, CountFallback, CountRelation, find, model_argument, model_json,
        optional_model_argument,
    };
    #[cfg(feature = "database")]
    pub use crate::models::support::{
        Load, LoadEager, LoadFallback, Parse, ParseDeserialize, ParseFallback, Relate, RelateFallback, RelateHandle,
        embedded, encrypted, encrypted_optional, none_of, secret_text, secret_text_optional, unknown_column,
        unknown_relation, unknown_state,
    };
    #[cfg(feature = "database")]
    pub use crate::models::{ModelRegistration, PryModel, RelationHandle, ops};
}
