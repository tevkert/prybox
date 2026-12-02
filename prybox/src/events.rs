//! Events and notifications that `prybox::discover!()` found, sent by name from scripts.
//!
//! An event or notification is built from a JSON object of its fields. A type that derives
//! `Queueable` is built the way the queue worker builds it, with each model field given as the
//! model's key; any other type goes through `serde`. Then it goes out through Laravel's own
//! `event::dispatch` or `notification::to(..)`, so every listener and channel runs as usual.

use futures_util::future::BoxFuture;
use serde_json::Value as Json;

/// An event `prybox::discover!()` registered.
#[doc(hidden)]
pub struct EventRegistration {
    /// The event type's name, such as `BookPublished`.
    pub name: &'static str,
    /// Where it's defined.
    pub path: &'static str,
    pub dispatch: fn(Json) -> BoxFuture<'static, laravel::Result<()>>,
}

inventory::collect!(EventRegistration);

/// A notification `prybox::discover!()` registered, for one notifiable model.
#[doc(hidden)]
pub struct NotificationRegistration {
    /// The notification type's name, such as `InvoicePaid`.
    pub name: &'static str,
    /// The model it notifies, such as `User`.
    pub notifiable: &'static str,
    /// Where it's defined.
    pub path: &'static str,
    /// Send (or, with `true`, queue) the notification built from the data to the records whose
    /// keys are given. Returns how many were notified.
    pub send: fn(Vec<Json>, Json, bool) -> BoxFuture<'static, laravel::Result<usize>>,
}

inventory::collect!(NotificationRegistration);

/// One of the app's own configuration sections, a struct that derives `Section`, which
/// `prybox::discover!()` registered.
#[doc(hidden)]
pub struct ConfigSectionRegistration {
    /// Its key in `config()`: the type's name in snake case, without a trailing `Config`.
    pub name: &'static str,
    /// The section's `Debug` output, or `None` when it isn't set or doesn't implement `Debug`.
    pub read: fn(&laravel::config::Config) -> Option<String>,
}

inventory::collect!(ConfigSectionRegistration);

pub(crate) fn config_sections() -> impl Iterator<Item = &'static ConfigSectionRegistration> {
    inventory::iter::<ConfigSectionRegistration>.into_iter()
}

pub(crate) fn events() -> Vec<&'static EventRegistration> {
    let mut events: Vec<_> = inventory::iter::<EventRegistration>.into_iter().collect();
    events.sort_by_key(|event| event.name);
    events
}

pub(crate) fn notifications() -> Vec<&'static NotificationRegistration> {
    let mut notifications: Vec<_> = inventory::iter::<NotificationRegistration>.into_iter().collect();
    notifications.sort_by_key(|notification| (notification.name, notification.notifiable));
    notifications
}

/// Helpers the generated code calls. Not a public API.
#[doc(hidden)]
pub mod support {
    use std::marker::PhantomData;

    use futures_util::future::BoxFuture;
    use serde::de::DeserializeOwned;
    use serde_json::{Value as Json, json};

    /// An event or notification of type `T`, built from a script's fields. Calling
    /// `(&&&Build::<T>::new()).build(..)` picks [`BuildQueueable`], then [`BuildDeserialize`], then
    /// [`BuildFallback`]'s error, so no type breaks the app's build.
    pub struct Build<T>(PhantomData<T>);

    impl<T> Build<T> {
        #[must_use]
        pub const fn new() -> Self {
            Self(PhantomData)
        }
    }

    impl<T> Default for Build<T> {
        fn default() -> Self {
            Self::new()
        }
    }

    fn fields(data: Json) -> Json {
        if data.is_null() { json!({}) } else { data }
    }

    /// A section's `Debug` output, when it has one: `(&Debugged(&section)).debugged()`.
    pub struct Debugged<'a, T>(pub &'a T);

    pub trait DebugOutput {
        fn debugged(&self) -> Option<String>;
    }

    impl<T: std::fmt::Debug> DebugOutput for Debugged<'_, T> {
        fn debugged(&self) -> Option<String> {
            Some(format!("{:?}", self.0))
        }
    }

    pub trait DebugFallback {
        fn debugged(&self) -> Option<String>;
    }

    impl<T> DebugFallback for &Debugged<'_, T> {
        fn debugged(&self) -> Option<String> {
            None
        }
    }

    pub trait BuildQueueable {
        type Value;
        fn build(&self, data: Json, name: &'static str) -> BoxFuture<'static, laravel::Result<Self::Value>>;
    }

    impl<T: laravel::queue::Queueable + Send + 'static> BuildQueueable for &&Build<T> {
        type Value = T;
        fn build(&self, data: Json, name: &'static str) -> BoxFuture<'static, laravel::Result<T>> {
            Box::pin(async move {
                let data = fields(data);
                let retry = crate::exact::with_large_integers(&data);
                let restored = match T::__restore(data).await {
                    Err(error) => match retry {
                        Some(numbers) => T::__restore(numbers).await.map_err(|_| error),
                        None => Err(error),
                    },
                    restored => restored,
                };
                restored.map_err(|error| {
                    laravel::Error::msg(format!(
                        "the fields don't fit `{name}`: {error:#}. Pass each field by name, and a model field as its key"
                    ))
                })
            })
        }
    }

    pub trait BuildDeserialize {
        type Value;
        fn build(&self, data: Json, name: &'static str) -> BoxFuture<'static, laravel::Result<Self::Value>>;
    }

    impl<T: DeserializeOwned + Send + 'static> BuildDeserialize for &Build<T> {
        type Value = T;
        fn build(&self, data: Json, name: &'static str) -> BoxFuture<'static, laravel::Result<T>> {
            let built = crate::exact::deserialize(fields(data))
                .map_err(|error| laravel::Error::msg(format!("the fields don't fit `{name}`: {error}")));
            Box::pin(async move { built })
        }
    }

    pub trait BuildFallback {
        type Value;
        fn build(&self, data: Json, name: &'static str) -> BoxFuture<'static, laravel::Result<Self::Value>>;
    }

    impl<T: Send + 'static> BuildFallback for Build<T> {
        type Value = T;
        fn build(&self, data: Json, name: &'static str) -> BoxFuture<'static, laravel::Result<T>> {
            let _ = data;
            Box::pin(async move {
                Err(laravel::Error::msg(format!(
                    "scripts can't build `{name}`: derive `laravel::queue::Queueable` or `serde::Deserialize` on it"
                )))
            })
        }
    }
}
