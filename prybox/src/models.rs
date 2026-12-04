//! Scripts that go through the application's real models.
//!
//! `prybox::discover!()` (at the crate root) implements [`PryModel`] for each `#[model]`
//! struct and registers it, the way Laravel discovers `#[command]` functions. A script then gets
//! a global per model, such as `User`, whose writes go through the model: `create` hashes
//! `PasswordHash` columns and runs the model's hooks and events, `update` and `delete` load each
//! row and change it through the model, and reads return the model's own JSON, without the
//! fields it keeps secret.
//!
//! Everything here runs only inside a prybox session. An application that registers models
//! but never runs `pry` pays nothing at runtime: the registrations are static data.

use futures_util::future::BoxFuture;
use laravel::db::Builder;
use laravel::model::Model;
use serde_json::{Map, Value as Json};

use crate::bindings::tables::Plan;

/// A model prybox can drive from scripts. `prybox::discover!()` implements it; you don't.
#[doc(hidden)]
pub trait PryModel: Model + serde::Serialize {
    /// The struct's name, which is the script's global, such as `User`.
    const NAME: &'static str;
    /// The key column.
    const KEY: &'static str;
    /// The key's field in the model's JSON, which `#[column(..)]` or serde may name otherwise.
    const RECORD_KEY: &'static str = Self::KEY;
    /// Columns whose values the model never shows: `PasswordHash`, `RememberToken`, `Encrypted`.
    const SECRET_COLUMNS: &'static [&'static str];
    /// The relations `with(..)` can load, by name.
    const RELATIONS: &'static [&'static str];
    /// Every column, in field order.
    const COLUMNS: &'static [&'static str];

    /// Whether `#[factory(Self)]` is defined next to the model.
    const HAS_FACTORY: bool = false;
    /// The factory's state methods scripts may chain, such as `unverified`.
    const FACTORY_STATES: &'static [&'static str] = &[];
    /// Scopes that return a `Condition`, such as `Post::popular()`.
    const CONDITION_SCOPES: &'static [&'static str] = &[];
    /// Scopes that take and return the query, such as `Post::trending(query)`.
    const BUILDER_SCOPES: &'static [&'static str] = &[];

    /// The condition scope named `name`.
    fn __pry_condition_scope(name: &str) -> Option<laravel::db::Condition> {
        let _ = name;
        None
    }

    /// Apply the builder scope named `name`.
    ///
    /// # Errors
    ///
    /// Fails for a scope the model doesn't have.
    fn __pry_builder_scope(name: &str, query: Builder<Self>) -> laravel::Result<Builder<Self>> {
        let _ = query;
        Err(laravel::Error::msg(format!(
            "`{}` has no builder scope `{name}`",
            Self::NAME
        )))
    }

    /// The model's own methods scripts may call: on a record (`user.fullName()`), or on the
    /// model for a marked associated function.
    const METHODS: &'static [ModelMethod] = &[];

    /// Call the method named `method` (its script name): on the record whose key is `key`, or,
    /// without a key, the associated function. Returns the method's result and, for a method
    /// taking `&mut self`, the record as it left it.
    fn __pry_call(
        app: laravel::Application,
        key: Option<Json>,
        method: String,
        args: Vec<Json>,
    ) -> BoxFuture<'static, laravel::Result<(Json, Option<Json>)>> {
        let _ = (app, key, args);
        Box::pin(async move {
            Err(laravel::Error::msg(format!(
                "`{}` has no method `{method}` scripts can call",
                Self::NAME
            )))
        })
    }

    /// Count the relation named `relation` with the query, as `with_count` does.
    ///
    /// # Errors
    ///
    /// Fails for a relation the model doesn't have, or can't count.
    fn __pry_with_count(query: Builder<Self>, relation: &str) -> laravel::Result<Builder<Self>> {
        let _ = query;
        Err(laravel::Error::msg(format!(
            "`{}` can't count `{relation}`",
            Self::NAME
        )))
    }

    /// Whether requests can sign in as this model, because it implements `Authenticatable`.
    fn __pry_authenticatable() -> bool {
        false
    }

    /// Send `request` as the record whose key is `key`.
    fn __pry_acting_as(request: laravel::testing::TestRequest, key: Json) -> Future<laravel::testing::TestRequest> {
        let _ = (request, key);
        Box::pin(async {
            Err(laravel::Error::msg(format!(
                "`{}` can't sign in: it doesn't implement `Authenticatable`",
                Self::NAME
            )))
        })
    }

    /// The relation named `name`, for `whereHas`.
    fn __pry_relation(name: &str) -> Option<RelationHandle> {
        let _ = name;
        None
    }

    /// `Self::query()`.
    fn __query() -> Builder<Self>;
    /// Set each value on a create builder with its typed setter.
    ///
    /// # Errors
    ///
    /// Fails for a column the model doesn't have, or a value that doesn't fit its type.
    fn __fill(create: <Self as Model>::Create, values: Map<String, Json>) -> laravel::Result<<Self as Model>::Create>;
    /// Create a row through the model's create builder.
    fn __create(values: Map<String, Json>) -> BoxFuture<'static, laravel::Result<Self>>;
    /// Create rows with the model's factory: `count` of them (one when `None`), with `states`
    /// applied in order and `values` overriding the definition.
    fn __factory(
        count: Option<usize>,
        states: Vec<String>,
        values: Map<String, Json>,
    ) -> BoxFuture<'static, laravel::Result<Vec<Self>>> {
        let _ = (count, states, values);
        Box::pin(async {
            Err(laravel::Error::msg(format!(
                "`{}` has no factory. Define one next to the model with `#[factory({})]`",
                Self::NAME,
                Self::NAME
            )))
        })
    }
    /// Update the model through its update builder.
    fn __update(&mut self, values: Map<String, Json>) -> BoxFuture<'_, laravel::Result<()>>;
    /// Delete the model, running its `deleting` hook and `Deleted` event.
    fn __delete(self) -> BoxFuture<'static, laravel::Result<()>>;
    /// Load a relation, by name, into every model.
    fn __load<'a>(models: &'a mut Vec<Self>, relation: &'a str) -> BoxFuture<'a, laravel::Result<()>>;
}

type Future<T> = BoxFuture<'static, laravel::Result<T>>;

/// What a model query loads beside its models: relations (`with`) and relation counts
/// (`withCount`), by name.
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub(crate) struct Loads {
    #[serde(default)]
    pub with: Vec<String>,
    #[serde(default, rename = "withCount")]
    pub counts: Vec<String>,
}

/// A query's pages as JSON, fetched one at a time as a script asks for them.
pub(crate) type Pages = futures_util::stream::BoxStream<'static, laravel::Result<Vec<Json>>>;

/// How a query pages through its rows, as Laravel's `chunk`, `chunkById`, and `chunkByIdDesc` do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Paging {
    /// A limit and an offset, in the query's own order.
    Offset,
    /// After the previous page's last key, so the loop body may update or delete rows.
    Id,
    /// Like `Id`, from the largest key down.
    IdDesc,
}

/// One of a model's own methods that scripts may call.
#[doc(hidden)]
#[derive(Debug)]
pub struct ModelMethod {
    /// The script's name for it, such as `fullName`.
    pub name: &'static str,
    /// Whether read-only and dry-run sessions may call it.
    pub read_only: bool,
    /// Its script parameters, as `(name, Rust type)`.
    pub params: &'static [(&'static str, &'static str)],
    /// Its doc comment.
    pub doc: &'static str,
    /// Whether it's called on a record (`&self` or `&mut self`), not on the model.
    pub on_record: bool,
}

/// A relation `whereHas` can follow: its related table, and the `exists` condition it builds.
#[doc(hidden)]
pub struct RelationHandle {
    pub table: &'static str,
    pub exists: Box<dyn Fn(Option<laravel::db::Condition>) -> laravel::db::Condition + Send + Sync>,
}

/// Runs the model's factory: how many records (one when `None`), the states to apply, and values
/// for columns.
pub(crate) type FactoryFn = fn(Option<usize>, Vec<String>, Map<String, Json>) -> Future<Vec<Json>>;

/// Calls a model method by name with its arguments, on the record with the given key or, without
/// one, on the model. Returns the method's value and, for a record, the record afterwards.
pub(crate) type CallFn = fn(laravel::Application, Option<Json>, String, Vec<Json>) -> Future<(Json, Option<Json>)>;

/// One model's operations, as plain function pointers, so the session can hold every model in
/// one list.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct ModelOps {
    pub(crate) name: &'static str,
    pub(crate) table: &'static str,
    /// The connection the model's queries run on, or `None` for the default one.
    pub(crate) connection: Option<&'static str>,
    pub(crate) key: &'static str,
    /// The key's field in a record.
    pub(crate) record_key: &'static str,
    pub(crate) secret_columns: &'static [&'static str],
    pub(crate) relations: &'static [&'static str],
    pub(crate) columns: &'static [&'static str],
    pub(crate) has_factory: bool,
    pub(crate) factory_states: &'static [&'static str],
    pub(crate) factory: FactoryFn,
    pub(crate) condition_scopes: &'static [&'static str],
    pub(crate) builder_scopes: &'static [&'static str],
    pub(crate) condition_scope: fn(&str) -> Option<laravel::db::Condition>,
    pub(crate) relation: fn(&str) -> Option<RelationHandle>,
    pub(crate) get: fn(Plan, Loads) -> Future<Vec<Json>>,
    pub(crate) count: fn(Plan) -> Future<u64>,
    pub(crate) exists: fn(Plan) -> Future<bool>,
    pub(crate) rows: fn(Plan) -> Future<Json>,
    pub(crate) create: fn(Map<String, Json>) -> Future<Json>,
    pub(crate) update: fn(Plan, Map<String, Json>) -> Future<Vec<Json>>,
    pub(crate) delete: fn(Plan) -> Future<u64>,
    pub(crate) pages: fn(Plan, Loads, Paging, u64) -> Pages,
    pub(crate) authenticatable: fn() -> bool,
    pub(crate) acting_as: fn(laravel::testing::TestRequest, Json) -> Future<laravel::testing::TestRequest>,
    pub(crate) methods: &'static [ModelMethod],
    pub(crate) call: CallFn,
}

impl std::fmt::Debug for ModelOps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelOps")
            .field("name", &self.name)
            .field("table", &self.table)
            .finish_non_exhaustive()
    }
}

/// A model that `prybox::discover!()` registered.
#[doc(hidden)]
pub struct ModelRegistration {
    pub ops: fn() -> ModelOps,
}

inventory::collect!(ModelRegistration);

/// Every registered model.
pub(crate) fn registered() -> Vec<ModelOps> {
    let mut models: Vec<ModelOps> = inventory::iter::<ModelRegistration>
        .into_iter()
        .map(|model| (model.ops)())
        .collect();
    models.sort_by_key(|model| model.name);
    models.dedup_by_key(|model| model.name);
    models
}

/// The operations for `M`.
#[doc(hidden)]
#[must_use]
pub fn ops<M: PryModel>() -> ModelOps {
    ModelOps {
        name: M::NAME,
        table: M::META.table,
        connection: M::META.connection,
        key: M::KEY,
        record_key: M::RECORD_KEY,
        secret_columns: M::SECRET_COLUMNS,
        relations: M::RELATIONS,
        columns: M::COLUMNS,
        has_factory: M::HAS_FACTORY,
        factory_states: M::FACTORY_STATES,
        factory: |count, states, values| {
            Box::pin(async move { M::__factory(count, states, values).await?.iter().map(to_json).collect() })
        },
        condition_scopes: M::CONDITION_SCOPES,
        builder_scopes: M::BUILDER_SCOPES,
        condition_scope: M::__pry_condition_scope,
        relation: M::__pry_relation,
        get: |plan, loads| Box::pin(get::<M>(plan, loads)),
        count: |plan| Box::pin(async move { query::<M>(plan)?.count().await }),
        exists: |plan| Box::pin(async move { query::<M>(plan)?.exists().await }),
        rows: |plan| {
            Box::pin(async move {
                let rows = query::<M>(plan)?.into_query().select().await?;
                crate::convert::rows_to_json(&rows)
            })
        },
        create: |values| {
            Box::pin(async move {
                let model = M::__create(values).await?;
                to_json(&model)
            })
        },
        update: |plan, values| Box::pin(update::<M>(plan, values)),
        delete: |plan| Box::pin(delete::<M>(plan)),
        pages: pages::<M>,
        authenticatable: M::__pry_authenticatable,
        acting_as: M::__pry_acting_as,
        methods: M::METHODS,
        call: M::__pry_call,
    }
}

fn to_json<M: serde::Serialize>(model: &M) -> laravel::Result<Json> {
    serde_json::to_value(model).map_err(|error| laravel::Error::msg(format!("can't show the model as JSON: {error}")))
}

/// The model query for a plan: its clauses, then its builder scopes.
fn query<M: PryModel>(plan: Plan) -> laravel::Result<Builder<M>> {
    let scopes = plan.scopes.clone();
    let mut builder = plan.apply(M::__query());
    for scope in &scopes {
        builder = M::__pry_builder_scope(scope, builder)?;
    }
    Ok(builder)
}

async fn load<M: PryModel>(plan: Plan, loads: &Loads) -> laravel::Result<Vec<M>> {
    let mut models = counted::<M>(query::<M>(plan)?, &loads.counts)?.get().await?;
    load_relations(&mut models, &loads.with).await?;
    Ok(models)
}

/// The query, counting each relation in `counts` through the model's own `with_count`.
fn counted<M: PryModel>(mut query: Builder<M>, counts: &[String]) -> laravel::Result<Builder<M>> {
    for relation in counts {
        known_relation::<M>(relation)?;
        query = M::__pry_with_count(query, relation)?;
    }
    Ok(query)
}

fn known_relation<M: PryModel>(relation: &str) -> laravel::Result<()> {
    if M::RELATIONS.contains(&relation) {
        return Ok(());
    }
    Err(laravel::Error::msg(format!(
        "`{}` has no relation `{relation}`. Its relations: {}",
        M::NAME,
        if M::RELATIONS.is_empty() {
            "none".to_owned()
        } else {
            M::RELATIONS.join(", ")
        }
    )))
}

/// The query's models in pages, through the model's own `chunk`, `chunk_by_id`, or
/// `chunk_by_id_desc`, with `with` relations loaded into each page.
fn pages<M: PryModel>(plan: Plan, loads: Loads, paging: Paging, size: u64) -> Pages {
    use futures_util::TryStreamExt as _;
    let query = match query::<M>(plan).and_then(|query| counted::<M>(query, &loads.counts)) {
        Ok(query) => query,
        Err(error) => return Box::pin(futures_util::stream::once(async { Err(error) })),
    };
    let models = match paging {
        Paging::Offset => query.chunk(size),
        Paging::Id => query.chunk_by_id(size),
        Paging::IdDesc => query.chunk_by_id_desc(size),
    };
    Box::pin(models.and_then(move |mut models| {
        let loads = loads.clone();
        async move {
            load_relations(&mut models, &loads.with).await?;
            models.iter().map(to_json).collect()
        }
    }))
}

async fn load_relations<M: PryModel>(models: &mut Vec<M>, with: &[String]) -> laravel::Result<()> {
    for relation in with {
        known_relation::<M>(relation)?;
        M::__load(models, relation).await?;
    }
    Ok(())
}

async fn get<M: PryModel>(plan: Plan, loads: Loads) -> laravel::Result<Vec<Json>> {
    load::<M>(plan, &loads).await?.iter().map(to_json).collect()
}

/// Update each model the plan matches, one at a time, so each runs its hooks and events.
async fn update<M: PryModel>(plan: Plan, values: Map<String, Json>) -> laravel::Result<Vec<Json>> {
    let mut models = load::<M>(plan, &Loads::default()).await?;
    for model in &mut models {
        model.__update(values.clone()).await?;
    }
    models.iter().map(to_json).collect()
}

/// Delete each model the plan matches, one at a time, so each runs its hooks and events.
async fn delete<M: PryModel>(plan: Plan) -> laravel::Result<u64> {
    let models = load::<M>(plan, &Loads::default()).await?;
    let mut deleted = 0;
    for model in models {
        model.__delete().await?;
        deleted += 1;
    }
    Ok(deleted)
}

/// Helpers the generated code calls. Not a public API.
#[doc(hidden)]
pub mod support {
    use std::marker::PhantomData;

    use super::PryModel;

    /// The model a script passes for a parameter: its key, or a record (an object with the key).
    ///
    /// # Errors
    ///
    /// Fails when the value has no key, or no row has that key.
    pub async fn find<M: PryModel>(value: Json, function: &str, param: &str) -> laravel::Result<M> {
        let key = match value {
            Json::Object(mut fields) => fields.remove(M::RECORD_KEY).unwrap_or(Json::Null),
            other => other,
        };
        if key.is_null() {
            return Err(laravel::Error::msg(format!(
                "{function}(): `{param}` takes a `{}`: pass its {} or a record",
                M::NAME,
                M::KEY
            )));
        }
        // As the key's own type, so digits become a number only for an integer key, such as a
        // 64-bit ID JavaScript couldn't hold, and stay text for a text key...
        let condition = match crate::exact::deserialize::<<M as laravel::model::Model>::Key>(key.clone()) {
            Ok(typed) => laravel::db::col(M::KEY).eq(typed),
            Err(_) => laravel::db::col(M::KEY).eq(crate::convert::bind(&key)),
        };
        let found = M::__query().filter(condition).first().await?;
        found.ok_or_else(|| laravel::Error::msg(format!("{function}(): no `{}` with {} {key}", M::NAME, M::KEY)))
    }

    /// The script's argument at `index`, a model given by its key or a record.
    ///
    /// # Errors
    ///
    /// Fails like [`find`].
    pub async fn model_argument<M: PryModel>(
        args: &[Json],
        index: usize,
        function: &str,
        param: &str,
    ) -> laravel::Result<M> {
        find(args.get(index).cloned().unwrap_or(Json::Null), function, param).await
    }

    /// Like [`model_argument`], where `null` or a missing argument is `None`.
    ///
    /// # Errors
    ///
    /// Fails like [`find`].
    pub async fn optional_model_argument<M: PryModel>(
        args: &[Json],
        index: usize,
        function: &str,
        param: &str,
    ) -> laravel::Result<Option<M>> {
        match args.get(index) {
            None | Some(Json::Null) => Ok(None),
            Some(value) => find(value.clone(), function, param).await.map(Some),
        }
    }

    /// A relation to count with the model's own `with_count`: `Count::<M, R>` picks
    /// [`CountRelation`] when the relation can be counted, and [`CountFallback`]'s error
    /// otherwise, so no relation breaks the app's build.
    pub struct Count<M, R>(pub R, PhantomData<M>);

    impl<M, R> Count<M, R> {
        #[must_use]
        pub const fn new(relation: R) -> Self {
            Self(relation, PhantomData)
        }
    }

    pub trait CountRelation<M> {
        /// # Errors
        /// Never; the fallback fails.
        fn with_count(&self, query: laravel::db::Builder<M>) -> laravel::Result<laravel::db::Builder<M>>;
    }

    impl<M: laravel::model::Model, R: laravel::model::IntoCount<M> + Copy> CountRelation<M> for Count<M, R> {
        fn with_count(&self, query: laravel::db::Builder<M>) -> laravel::Result<laravel::db::Builder<M>> {
            Ok(query.with_count(self.0))
        }
    }

    pub trait CountFallback<M> {
        /// # Errors
        /// Always: the relation can't be counted.
        fn with_count(&self, query: laravel::db::Builder<M>) -> laravel::Result<laravel::db::Builder<M>>;
    }

    impl<M: PryModel, R> CountFallback<M> for &Count<M, R> {
        fn with_count(&self, query: laravel::db::Builder<M>) -> laravel::Result<laravel::db::Builder<M>> {
            let _ = query;
            Err(laravel::Error::msg(format!("`{}` can't count that relation", M::NAME)))
        }
    }

    /// Requests that sign in as a model's record: `ActAs::<M>` picks [`ActAsUser`] when `M`
    /// implements `Authenticatable`, and [`ActAsFallback`]'s error otherwise.
    pub struct ActAs<M>(PhantomData<M>);

    impl<M> ActAs<M> {
        #[must_use]
        pub const fn new() -> Self {
            Self(PhantomData)
        }
    }

    impl<M> Default for ActAs<M> {
        fn default() -> Self {
            Self::new()
        }
    }

    pub trait ActAsUser {
        fn authenticatable(&self) -> bool;
        fn acting_as(
            &self,
            request: laravel::testing::TestRequest,
            key: Json,
        ) -> BoxFuture<'static, laravel::Result<laravel::testing::TestRequest>>;
    }

    impl<M: PryModel + laravel::auth::Authenticatable> ActAsUser for ActAs<M> {
        fn authenticatable(&self) -> bool {
            true
        }

        fn acting_as(
            &self,
            request: laravel::testing::TestRequest,
            key: Json,
        ) -> BoxFuture<'static, laravel::Result<laravel::testing::TestRequest>> {
            Box::pin(async move {
                let user: M = find(key, "the request", "as").await?;
                Ok(request.acting_as(&user))
            })
        }
    }

    pub trait ActAsFallback {
        fn authenticatable(&self) -> bool;
        fn acting_as(
            &self,
            request: laravel::testing::TestRequest,
            key: Json,
        ) -> BoxFuture<'static, laravel::Result<laravel::testing::TestRequest>>;
    }

    impl<M: PryModel> ActAsFallback for &ActAs<M> {
        fn authenticatable(&self) -> bool {
            false
        }

        fn acting_as(
            &self,
            request: laravel::testing::TestRequest,
            key: Json,
        ) -> BoxFuture<'static, laravel::Result<laravel::testing::TestRequest>> {
            let _ = (request, key);
            Box::pin(async {
                Err(laravel::Error::msg(format!(
                    "`{}` can't sign in: it doesn't implement `Authenticatable`",
                    M::NAME
                )))
            })
        }
    }

    /// A model as scripts see it.
    ///
    /// # Errors
    ///
    /// Fails when the model can't be shown as JSON.
    pub fn model_json<M: PryModel>(model: &M) -> laravel::Result<Json> {
        super::to_json(model)
    }

    use futures_util::future::BoxFuture;
    use serde::de::DeserializeOwned;
    use serde_json::Value as Json;

    /// Parses a script's JSON value into a column's type. Calling `(&Parse::<T>::new()).parse(..)`
    /// picks [`ParseDeserialize`] when `T` implements `Deserialize`, and [`ParseFallback`]'s
    /// clear error otherwise, so a column of an unusual type never breaks the app's build.
    pub struct Parse<T>(PhantomData<T>);

    impl<T> Parse<T> {
        #[must_use]
        pub const fn new() -> Self {
            Self(PhantomData)
        }
    }

    impl<T> Parse<T> {
        /// The parser for a column, its type inferred from the model's typed column constant,
        /// such as `Book::title`, so the generated code never names a field's type.
        #[must_use]
        pub const fn column<M>(_column: &laravel::model::Column<M, T>) -> Self {
            Self::new()
        }
    }

    /// The plain text a `PasswordHash` or `RememberToken` column takes, which the model hashes.
    #[must_use]
    pub const fn secret_text<M, T>(_column: &laravel::model::Column<M, T>) -> Parse<String> {
        Parse::new()
    }

    /// The plain text, or `null`, an `Option` of a secret column takes.
    #[must_use]
    pub const fn secret_text_optional<M, T>(_column: &laravel::model::Column<M, Option<T>>) -> Parse<Option<String>> {
        Parse::new()
    }

    /// The plain value an `Encrypted<T>` column takes, which the model encrypts.
    #[must_use]
    pub const fn encrypted<M, T>(_column: &laravel::model::Column<M, laravel::crypt::Encrypted<T>>) -> Parse<T> {
        Parse::new()
    }

    /// The plain value, or `null`, an `Option<Encrypted<T>>` column takes.
    #[must_use]
    pub const fn encrypted_optional<M, T>(
        _column: &laravel::model::Column<M, Option<laravel::crypt::Encrypted<T>>>,
    ) -> Parse<Option<T>> {
        Parse::new()
    }

    /// `None` for an `Option` column, its type inferred from the column.
    #[must_use]
    pub const fn none_of<M, T>(_column: &laravel::model::Column<M, Option<T>>) -> Option<T> {
        None
    }

    /// The error for an `#[embed]` field, which scripts set column by column through the table.
    pub fn embedded(model: &str, field: &str) -> laravel::Error {
        laravel::Error::msg(format!(
            "`{model}.{field}` is an embedded value, which prybox can't build from a script"
        ))
    }

    impl<T> Default for Parse<T> {
        fn default() -> Self {
            Self::new()
        }
    }

    pub trait ParseDeserialize<T> {
        /// Parse `value` for `column` of `model`.
        ///
        /// # Errors
        ///
        /// Fails when the value doesn't fit the column's type.
        fn parse(&self, model: &str, column: &str, value: Json) -> laravel::Result<T>;
    }

    impl<T: DeserializeOwned> ParseDeserialize<T> for Parse<T> {
        fn parse(&self, model: &str, column: &str, value: Json) -> laravel::Result<T> {
            crate::exact::deserialize(value)
                .map_err(|error| laravel::Error::msg(format!("`{model}.{column}` doesn't take that value: {error}")))
        }
    }

    pub trait ParseFallback<T> {
        /// Refuse a column whose type can't be built from JSON.
        ///
        /// # Errors
        ///
        /// Always.
        fn parse(&self, model: &str, column: &str, value: Json) -> laravel::Result<T>;
    }

    impl<T> ParseFallback<T> for &Parse<T> {
        fn parse(&self, model: &str, column: &str, _value: Json) -> laravel::Result<T> {
            Err(laravel::Error::msg(format!(
                "`{model}.{column}` has a type prybox can't build from a script ({}); set it from Rust",
                std::any::type_name::<T>()
            )))
        }
    }

    /// Loads a relation by its method, such as `User::books`. Like [`Parse`], it falls back to an
    /// error for a relation `ModelList::load` doesn't take, instead of failing the build.
    pub struct Load<R>(pub R);

    pub trait LoadEager<M> {
        /// Load the relation into `models`.
        fn load<'a>(&self, models: &'a mut Vec<M>) -> BoxFuture<'a, laravel::Result<()>>;
    }

    impl<M, R> LoadEager<M> for Load<R>
    where
        M: laravel::model::Model,
        R: laravel::model::IntoEager<M> + Clone + Send + 'static,
    {
        fn load<'a>(&self, models: &'a mut Vec<M>) -> BoxFuture<'a, laravel::Result<()>> {
            use laravel::model::ModelList as _;
            models.load(self.0.clone())
        }
    }

    pub trait LoadFallback<M> {
        /// Refuse a relation that can't be loaded by name.
        fn load<'a>(&self, models: &'a mut Vec<M>) -> BoxFuture<'a, laravel::Result<()>>;
    }

    impl<M, R> LoadFallback<M> for &Load<R> {
        fn load<'a>(&self, _models: &'a mut Vec<M>) -> BoxFuture<'a, laravel::Result<()>> {
            Box::pin(async { Err(laravel::Error::msg("this relation can't be loaded from a script")) })
        }
    }

    /// Builds the `whereHas` handle of a relation method, such as `User::books`, for the model
    /// `M`. Like [`Load`], it falls back to `None` for something that isn't a relation.
    pub struct Relate<M, R>(pub R, PhantomData<M>);

    impl<M, R> Relate<M, R> {
        #[must_use]
        pub const fn new(relation: R) -> Self {
            Self(relation, PhantomData)
        }
    }

    pub trait RelateHandle {
        /// The relation's handle.
        fn handle(&self) -> Option<super::RelationHandle>;
    }

    impl<M, R> RelateHandle for Relate<M, R>
    where
        M: laravel::model::Model,
        R: laravel::model::Relation<M>,
    {
        fn handle(&self) -> Option<super::RelationHandle> {
            let relation = self.0;
            Some(super::RelationHandle {
                table: <R::Related as laravel::model::Model>::META.table,
                exists: Box::new(move |condition| match condition {
                    Some(condition) => relation.exists_where(condition),
                    None => relation.exists(),
                }),
            })
        }
    }

    pub trait RelateFallback {
        /// No handle: not a relation whereHas can follow.
        fn handle(&self) -> Option<super::RelationHandle>;
    }

    impl<M, R> RelateFallback for &Relate<M, R> {
        fn handle(&self) -> Option<super::RelationHandle> {
            None
        }
    }

    /// The error for a column the model doesn't have.
    pub fn unknown_column(model: &str, column: &str, columns: &[&str]) -> laravel::Error {
        laravel::Error::msg(format!(
            "`{model}` has no column `{column}`. Its columns: {}",
            columns.join(", ")
        ))
    }

    /// The error for a factory state the model's factory doesn't have.
    pub fn unknown_state(model: &str, state: &str, states: &[&str]) -> laravel::Error {
        let known = if states.is_empty() {
            "none".to_owned()
        } else {
            states.join(", ")
        };
        laravel::Error::msg(format!(
            "`{model}`'s factory has no state `{state}`. Its states: {known}"
        ))
    }

    /// The error for a relation the model doesn't have.
    pub fn unknown_relation(model: &str, relation: &str) -> laravel::Error {
        laravel::Error::msg(format!("`{model}` has no relation `{relation}`"))
    }
}
