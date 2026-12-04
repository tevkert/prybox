//! Functions an application exposes to scripts with `#[prybox::expose]`.
//!
//! The attribute registers each function statically, the way Laravel registers `#[command]`
//! functions, so a session finds them all without any configuration. A function registered with
//! `.with_fn(..)` under the same name wins, as application configuration overrides discovery.

use futures_util::future::BoxFuture;
use laravel::Application;
use serde_json::Value as Json;

/// A function that `#[prybox::expose]` registered.
#[doc(hidden)]
pub struct FnRegistration {
    /// The script's name for it, such as `reparseBook`.
    pub name: &'static str,
    /// Where it's defined, such as `app::services::books::reparse_book`.
    pub path: &'static str,
    /// Whether read-only and dry-run sessions may call it.
    pub read_only: bool,
    /// Its script parameters, as `(name, Rust type)`.
    pub params: &'static [(&'static str, &'static str)],
    /// Its doc comment.
    pub doc: &'static str,
    pub call: fn(Application, Vec<Json>) -> BoxFuture<'static, laravel::Result<Json>>,
}

inventory::collect!(FnRegistration);

/// Every registered function, by name.
pub(crate) fn registered() -> Vec<&'static FnRegistration> {
    let mut functions: Vec<&FnRegistration> = inventory::iter::<FnRegistration>.into_iter().collect();
    functions.sort_by_key(|function| function.name);
    functions
}

/// What a session knows about one script function, for `/fns` and completion.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FunctionInfo {
    /// The script's name for it.
    pub name: String,
    /// Its parameters, as `(name, Rust type)`. Empty for `.with_fn` functions, whose arguments
    /// prybox can't see. Scripts see each as `{ name, type }`, with module paths trimmed.
    #[serde(serialize_with = "params_json")]
    pub params: Vec<(String, String)>,
    /// Its doc comment.
    pub doc: String,
    /// Whether read-only and dry-run sessions may call it.
    pub read_only: bool,
    /// `expose` for `#[prybox::expose]`, `with_fn` for the builder.
    pub source: &'static str,
}

/// A Rust type as scripts see it, without module paths: `Option<crate::models::User>` is
/// `Option<User>`.
pub(crate) fn short_type(ty: &str) -> String {
    let mut out = String::with_capacity(ty.len());
    let mut segment = String::new();
    let mut chars = ty.chars().peekable();
    while let Some(c) = chars.next() {
        if c == ':' && chars.peek() == Some(&':') {
            chars.next();
            segment.clear();
        } else if c.is_alphanumeric() || c == '_' {
            segment.push(c);
        } else {
            out.push_str(&segment);
            segment.clear();
            out.push(c);
        }
    }
    out.push_str(&segment);
    out
}

/// Parameters as `[{ "name": .., "type": .. }]`.
pub(crate) fn params_json<S: serde::Serializer>(params: &[(String, String)], serializer: S) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeSeq as _;
    let mut seq = serializer.serialize_seq(Some(params.len()))?;
    for (name, ty) in params {
        seq.serialize_element(&serde_json::json!({ "name": name, "type": short_type(ty) }))?;
    }
    seq.end()
}

/// Helpers the generated code calls. Not a public API.
#[doc(hidden)]
pub mod support {
    use futures_util::future::BoxFuture;
    use serde::Serialize;
    use serde::de::DeserializeOwned;
    use serde_json::Value as Json;

    /// The script's argument at `index` as the parameter's type. A missing argument is `null`,
    /// so `Option` parameters may be left out.
    ///
    /// # Errors
    ///
    /// Fails when the argument doesn't fit the parameter's type.
    pub fn argument<T: DeserializeOwned>(
        args: &[Json],
        index: usize,
        function: &str,
        param: &str,
    ) -> laravel::Result<T> {
        let value = args.get(index).cloned().unwrap_or(Json::Null);
        crate::exact::deserialize(value).map_err(|error| {
            laravel::Error::msg(format!(
                "{function}(): argument {} (`{param}`) doesn't fit: {error}",
                index + 1
            ))
        })
    }

    /// A function's result as JSON.
    ///
    /// # Errors
    ///
    /// Fails when the result can't be shown as JSON.
    pub fn result<T: Serialize>(value: &T) -> laravel::Result<Json> {
        serde_json::to_value(value)
            .map_err(|error| laravel::Error::msg(format!("can't show the result as JSON: {error}")))
    }

    // An exposed function's parameter is filled from the script's argument: a model by its key
    // or a record, anything else through serde. Calling `(&&&Arg::<T>::new()).script_argument(..)`
    // picks the first that fits `T` by autoref specialization.

    /// A parameter of type `T`, on its way from the script.
    pub struct Arg<T>(std::marker::PhantomData<fn() -> T>);

    impl<T> Arg<T> {
        #[must_use]
        pub const fn new() -> Self {
            Self(std::marker::PhantomData)
        }
    }

    impl<T> Arg<T> {
        /// A `T`, only to name its type in code that never runs.
        #[must_use]
        pub fn value(&self) -> T {
            unreachable!("prybox only reads this type")
        }
    }

    /// A value of any type, only in code that never runs.
    #[must_use]
    pub fn unreachable_value<T>() -> T {
        unreachable!("prybox only reads this type")
    }

    impl<T> Default for Arg<T> {
        fn default() -> Self {
            Self::new()
        }
    }

    // A parameter is filled from the script's argument by the first that fits its type, through
    // `(&&&&Arg::<T>::new()).script_argument(..)`: a model by its key or a record, an optional
    // model, anything serde reads, and, for a discovered method, a clear error at run time for
    // the rest, rather than a broken build. `#[prybox::expose]` leaves the last one out, so there
    // a type scripts can't pass is a compile error.

    /// A model parameter, found by its key.
    pub trait ArgModel {
        type Value;
        fn script_argument(
            &self,
            args: &[Json],
            index: usize,
            function: &str,
            param: &str,
        ) -> BoxFuture<'static, laravel::Result<Self::Value>>;
    }

    /// An optional model parameter.
    pub trait ArgOptionalModel {
        type Value;
        fn script_argument(
            &self,
            args: &[Json],
            index: usize,
            function: &str,
            param: &str,
        ) -> BoxFuture<'static, laravel::Result<Self::Value>>;
    }

    /// Any other parameter, through serde.
    pub trait ArgDeserialize {
        type Value;
        fn script_argument(
            &self,
            args: &[Json],
            index: usize,
            function: &str,
            param: &str,
        ) -> BoxFuture<'static, laravel::Result<Self::Value>>;
    }

    /// A discovered parameter of a type scripts can't pass.
    pub trait ArgFallback {
        type Value;
        fn script_argument(
            &self,
            args: &[Json],
            index: usize,
            function: &str,
            param: &str,
        ) -> BoxFuture<'static, laravel::Result<Self::Value>>;
    }

    #[cfg(feature = "database")]
    impl<M: crate::models::PryModel> ArgModel for &&&Arg<M> {
        type Value = M;
        fn script_argument(
            &self,
            args: &[Json],
            index: usize,
            function: &str,
            param: &str,
        ) -> BoxFuture<'static, laravel::Result<M>> {
            let (value, function, param) = (
                args.get(index).cloned().unwrap_or(Json::Null),
                function.to_owned(),
                param.to_owned(),
            );
            Box::pin(async move { crate::models::support::find(value, &function, &param).await })
        }
    }

    #[cfg(feature = "database")]
    impl<M: crate::models::PryModel> ArgOptionalModel for &&Arg<Option<M>> {
        type Value = Option<M>;
        fn script_argument(
            &self,
            args: &[Json],
            index: usize,
            function: &str,
            param: &str,
        ) -> BoxFuture<'static, laravel::Result<Option<M>>> {
            let (value, function, param) = (
                args.get(index).cloned().unwrap_or(Json::Null),
                function.to_owned(),
                param.to_owned(),
            );
            Box::pin(async move {
                if value.is_null() {
                    Ok(None)
                } else {
                    crate::models::support::find(value, &function, &param).await.map(Some)
                }
            })
        }
    }

    impl<T: DeserializeOwned + Send + 'static> ArgDeserialize for &Arg<T> {
        type Value = T;
        fn script_argument(
            &self,
            args: &[Json],
            index: usize,
            function: &str,
            param: &str,
        ) -> BoxFuture<'static, laravel::Result<T>> {
            let value = argument(args, index, function, param);
            Box::pin(async move { value })
        }
    }

    impl<T: 'static> ArgFallback for Arg<T> {
        type Value = T;
        fn script_argument(
            &self,
            _args: &[Json],
            index: usize,
            function: &str,
            param: &str,
        ) -> BoxFuture<'static, laravel::Result<T>> {
            let error = laravel::Error::msg(format!(
                "{function}(): argument {} (`{param}`) is a `{}`, which doesn't implement serde's `Deserialize`, so a script can't pass one",
                index + 1,
                std::any::type_name::<T>()
            ));
            Box::pin(async move { Err(error) })
        }
    }

    // A discovered method's result and error types aren't known to implement `Serialize` or
    // convert into `laravel::Error`, and a method that doesn't mustn't break the app's build. So
    // the generated code picks an implementation by autoref specialization: `(&Shown(&v)).show(..)`
    // uses `Serialize` when the type has it, and the fallback otherwise.

    // A discovered async method's future isn't known to be `Send`, which prybox's runtime needs.
    // `(&&FutureOf::of(&future)).sendable(future, ..)` boxes it when it is, and fails otherwise.

    /// The type of a discovered async method's future.
    pub struct FutureOf<F>(std::marker::PhantomData<fn() -> F>);

    impl<F> FutureOf<F> {
        #[must_use]
        pub const fn of(_future: &F) -> Self {
            Self(std::marker::PhantomData)
        }
    }

    /// A future, boxed to run on prybox's runtime.
    pub type Sendable<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;

    pub trait SendFuture {
        type Future: Future;
        /// # Errors
        /// Never: the future is `Send`.
        fn sendable<'a>(
            &self,
            future: Self::Future,
            function: &str,
        ) -> laravel::Result<Sendable<'a, <Self::Future as Future>::Output>>
        where
            Self::Future: 'a;
    }

    impl<F: Future + Send> SendFuture for &FutureOf<F> {
        type Future = F;
        fn sendable<'a>(&self, future: F, _function: &str) -> laravel::Result<Sendable<'a, F::Output>>
        where
            F: 'a,
        {
            Ok(Box::pin(future))
        }
    }

    pub trait LocalFuture {
        type Future: Future;
        /// # Errors
        /// Always: the future isn't `Send`.
        fn sendable<'a>(
            &self,
            future: Self::Future,
            function: &str,
        ) -> laravel::Result<Sendable<'a, <Self::Future as Future>::Output>>
        where
            Self::Future: 'a;
    }

    impl<F: Future> LocalFuture for FutureOf<F> {
        type Future = F;
        fn sendable<'a>(&self, future: F, function: &str) -> laravel::Result<Sendable<'a, F::Output>>
        where
            F: 'a,
        {
            drop(future);
            Err(laravel::Error::msg(format!(
                "{function}(): its future isn't `Send`, so prybox can't run it; mark it `#[prybox::expose(skip)]`, or keep values that aren't `Send` out of it"
            )))
        }
    }

    /// A function's result, on its way to JSON. `(&&&Shown(&value)).show(..)` sends a model, or
    /// an `Option` or `Vec` of one, as records the script can call the model's methods on; any
    /// other `Serialize` value as itself; and fails for the rest.
    pub struct Shown<'a, T>(pub &'a T);

    /// A model result.
    pub trait ShowModel {
        /// # Errors
        /// Fails when the model can't be shown as JSON.
        fn show(&self, function: &str) -> laravel::Result<Json>;
    }

    /// An optional model result.
    pub trait ShowOptionalModel {
        /// # Errors
        /// Fails when the model can't be shown as JSON.
        fn show(&self, function: &str) -> laravel::Result<Json>;
    }

    /// A list of models.
    pub trait ShowModels {
        /// # Errors
        /// Fails when a model can't be shown as JSON.
        fn show(&self, function: &str) -> laravel::Result<Json>;
    }

    #[cfg(feature = "database")]
    impl<M: crate::models::PryModel> ShowModel for &&Shown<'_, M> {
        fn show(&self, _function: &str) -> laravel::Result<Json> {
            Ok(
                serde_json::json!({ "$prybox": "record", "model": M::NAME, "value": crate::models::support::model_json(self.0)? }),
            )
        }
    }

    #[cfg(feature = "database")]
    impl<M: crate::models::PryModel> ShowOptionalModel for &&Shown<'_, Option<M>> {
        fn show(&self, function: &str) -> laravel::Result<Json> {
            self.0
                .as_ref()
                .map_or(Ok(Json::Null), |model| (&&&Shown(model)).show(function))
        }
    }

    #[cfg(feature = "database")]
    impl<M: crate::models::PryModel> ShowModels for &&Shown<'_, Vec<M>> {
        fn show(&self, _function: &str) -> laravel::Result<Json> {
            let rows = self
                .0
                .iter()
                .map(crate::models::support::model_json)
                .collect::<laravel::Result<Vec<_>>>()?;
            Ok(serde_json::json!({ "$prybox": "records", "model": M::NAME, "value": rows }))
        }
    }

    pub trait ShowSerialize {
        /// # Errors
        /// Fails when the value can't be shown as JSON.
        fn show(&self, function: &str) -> laravel::Result<Json>;
    }

    impl<T: Serialize> ShowSerialize for &Shown<'_, T> {
        fn show(&self, _function: &str) -> laravel::Result<Json> {
            result(self.0)
        }
    }

    pub trait ShowFallback {
        /// # Errors
        /// Always: the value has no JSON form.
        fn show(&self, function: &str) -> laravel::Result<Json>;
    }

    impl<T> ShowFallback for Shown<'_, T> {
        fn show(&self, function: &str) -> laravel::Result<Json> {
            Err(laravel::Error::msg(format!(
                "{function}() ran, but returns a `{}`, which doesn't implement `Serialize`, so prybox can't show it",
                std::any::type_name::<T>()
            )))
        }
    }

    /// A discovered method's error, on its way to a `laravel::Error`.
    pub struct Failure<E>(std::cell::Cell<Option<E>>);

    impl<E> Failure<E> {
        pub fn new(error: E) -> Self {
            Self(std::cell::Cell::new(Some(error)))
        }

        fn take(&self) -> E {
            self.0.take().expect("prybox converts an error once")
        }
    }

    /// Errors that convert, as `?` would: called as `(&&Failure::new(e)).into_error()`.
    pub trait FailInto {
        // By reference, so method lookup picks the most specific impl; generated code calls it.
        #[allow(clippy::wrong_self_convention)]
        fn into_error(&self) -> laravel::Error;
    }

    impl<E: Into<laravel::Error>> FailInto for &Failure<E> {
        fn into_error(&self) -> laravel::Error {
            self.take().into()
        }
    }

    /// Errors that only display.
    pub trait FailDisplay {
        // By reference, so method lookup picks the most specific impl; generated code calls it.
        #[allow(clippy::wrong_self_convention)]
        fn into_error(&self) -> laravel::Error;
    }

    impl<E: std::fmt::Display> FailDisplay for &&Failure<E> {
        fn into_error(&self) -> laravel::Error {
            laravel::Error::msg(self.take().to_string())
        }
    }

    /// Any other error.
    pub trait FailFallback {
        // By reference, so method lookup picks the most specific impl; generated code calls it.
        #[allow(clippy::wrong_self_convention)]
        fn into_error(&self) -> laravel::Error;
    }

    impl<E> FailFallback for Failure<E> {
        fn into_error(&self) -> laravel::Error {
            drop(self.take());
            laravel::Error::msg(format!("failed with a `{}`", std::any::type_name::<E>()))
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn trims_module_paths_from_types() {
        assert_eq!(super::short_type("Option<crate::models::User>"), "Option<User>");
        assert_eq!(super::short_type("Vec<(i64,std::string::String)>"), "Vec<(i64,String)>");
        assert_eq!(super::short_type("i64"), "i64");
    }
}
