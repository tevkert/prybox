//! Keeping a session alive when app code panics.
//!
//! A framework call runs app code: an exposed function, a model hook, a job. A panic there would
//! otherwise unwind through the session and end it, losing every variable the user built up
//! (PsySH survives the same by forking a process per input). [`Guarded`] catches the panic and
//! turns it into a `PanicError` the script can catch, naming where it happened.
//!
//! While a guarded call is being polled, this thread's panic hook stays quiet and records the
//! panic's location instead, so the panic doesn't also print over the REPL or into `--json`'s
//! stderr. Panics anywhere else in the process still reach the previous hook.

use std::cell::{Cell, RefCell};
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Once;
use std::task::{Context, Poll};

use futures_util::future::BoxFuture;
use serde_json::Value as Json;

use crate::engine::HostError;

thread_local! {
    static GUARDED: Cell<bool> = const { Cell::new(false) };
    static LOCATION: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn install_hook() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if GUARDED.get() {
                let location = info
                    .location()
                    .map(|location| format!("{}:{}", location.file(), location.line()));
                LOCATION.with(|slot| *slot.borrow_mut() = location);
            } else {
                previous(info);
            }
        }));
    });
}

/// A framework call whose panics become a `PanicError`.
pub(crate) struct Guarded {
    inner: Option<BoxFuture<'static, Result<Json, HostError>>>,
}

impl Guarded {
    pub(crate) fn new(inner: BoxFuture<'static, Result<Json, HostError>>) -> Self {
        install_hook();
        Self { inner: Some(inner) }
    }
}

impl Future for Guarded {
    type Output = Result<Json, HostError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Some(inner) = self.inner.as_mut() else {
            return Poll::Ready(Err(HostError::kind("PanicError", "this call already panicked")));
        };

        let was_guarded = GUARDED.replace(true);
        let polled = std::panic::catch_unwind(AssertUnwindSafe(|| inner.as_mut().poll(cx)));
        GUARDED.set(was_guarded);

        match polled {
            Ok(poll) => poll,
            Err(payload) => {
                // The panicked future can't be polled again...
                self.inner = None;
                let message = payload
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_owned())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "a panic without a message".to_owned());
                let location = LOCATION.with(|slot| slot.borrow_mut().take());
                let message = match location {
                    Some(location) => format!("{message} (at {location})"),
                    None => message,
                };
                Poll::Ready(Err(HostError::kind(
                    "PanicError",
                    format!("the app code panicked: {message}"),
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panic_becomes_an_error() {
        let error = Guarded::new(Box::pin(async {
            let list: Vec<i64> = Vec::new();
            Ok(Json::from(list[3]))
        }))
        .await
        .unwrap_err();
        assert_eq!(error.kind, "PanicError");
        assert!(error.message.contains("index out of bounds"), "{}", error.message);
        assert!(
            error.message.contains("panic_guard.rs"),
            "the location is kept: {}",
            error.message
        );
    }

    #[tokio::test]
    async fn results_pass_through() {
        assert_eq!(
            Guarded::new(Box::pin(async { Ok(Json::from(1)) })).await.unwrap(),
            Json::from(1)
        );
    }
}

/// Run `check`, which panics to say no, as a test assertion does, and report whether it passed.
/// Inside a guarded call the panic stays quiet, and its location isn't kept.
pub(crate) fn passes(check: impl FnOnce()) -> bool {
    let passed = std::panic::catch_unwind(AssertUnwindSafe(check)).is_ok();
    LOCATION.with(|slot| slot.borrow_mut().take());
    passed
}
