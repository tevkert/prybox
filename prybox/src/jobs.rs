//! Jobs that `prybox::jobs!()` found, dispatched by name from scripts.
//!
//! A discovered job is built the way the queue worker builds it: from a JSON object of its fields,
//! with each model field given as the model's key, through `Queueable::__restore`. So a job with a
//! `book: Book` field is dispatched as `queue.dispatch("ReindexBook", { book: 5 })`, and the job
//! needs no `Deserialize` implementation.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use laravel::queue::{Job, Queueable};
use serde_json::{Value as Json, json};

use crate::builder::{DispatchOptions, JobEntry};

/// A job that `prybox::jobs!()` registered.
#[doc(hidden)]
pub struct JobRegistration {
    /// `Job::NAME`.
    pub name: &'static str,
    /// The job type's own name, such as `ReindexBook`.
    pub short_name: &'static str,
    pub dispatch: fn(Json, Option<DispatchOptions>) -> BoxFuture<'static, laravel::Result<Json>>,
}

inventory::collect!(JobRegistration);

/// Build `J` from its stored form and dispatch it.
#[doc(hidden)]
pub fn restored<J: Job>(payload: Json, options: Option<DispatchOptions>) -> BoxFuture<'static, laravel::Result<Json>> {
    Box::pin(async move {
        let payload = if payload.is_null() { json!({}) } else { payload };
        let retry = crate::exact::with_large_integers(&payload);
        let restored = match <J as Queueable>::__restore(payload).await {
            Err(error) => match retry {
                Some(numbers) => <J as Queueable>::__restore(numbers).await.map_err(|_| error),
                None => Err(error),
            },
            restored => restored,
        };
        let job = restored.map_err(|error| {
            let name = std::any::type_name::<J>().rsplit("::").next().unwrap_or(J::NAME);
            laravel::Error::msg(format!(
                "the payload doesn't fit job `{name}`: {error:#}. Pass each field by name, and a model field as its key"
            ))
        })?;
        crate::bindings::queue::send(job, options).await
    })
}

/// Every discovered job, then the ones `with_job` registered, which replace discovered jobs of the
/// same name.
pub(crate) fn merged(configured: &[JobEntry]) -> Vec<JobEntry> {
    let mut jobs: Vec<JobEntry> = inventory::iter::<JobRegistration>
        .into_iter()
        .map(|job| {
            let dispatch = job.dispatch;
            JobEntry { name: job.name, short_name: job.short_name.to_owned(), dispatch: Arc::new(move |payload, options| dispatch(payload, options)) }
        })
        .collect();
    for job in configured {
        jobs.retain(|existing| existing.name != job.name);
        jobs.push(job.clone());
    }
    jobs.sort_by(|a, b| a.short_name.cmp(&b.short_name));
    jobs.dedup_by(|a, b| a.name == b.name);
    jobs
}
