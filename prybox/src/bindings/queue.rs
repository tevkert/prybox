//! `queue.dispatch(..)` and `queue.dispatchSync(..)` for jobs registered with `with_job`.

use laravel::queue::Job;
use laravel::time::SignedDuration;
use serde::de::DeserializeOwned;
use serde_json::{Value as Json, json};

use super::{Args, laravel_error};
use crate::builder::DispatchOptions;
use crate::engine::HostError;
use crate::guard::{self, Effect};
use crate::session::State;

pub(crate) async fn call(state: &State, name: &str, args: Args) -> Result<Json, HostError> {
    if name == "queue.jobs" {
        return Ok(Json::Array(
            state
                .jobs
                .iter()
                .map(|job| json!({ "name": job.name, "type": job.short_name }))
                .collect(),
        ));
    }

    let job_name: String = args.get(0)?;
    let payload = args.raw(1);
    let Some(job) = crate::builder::find_job(&state.jobs, &job_name) else {
        let known: Vec<&str> = state.jobs.iter().map(|job| job.short_name.as_str()).collect();
        return Err(HostError::new(format!(
            "no job named `{job_name}` is registered with prybox. Registered: [{}]. Add `prybox::discover!();` to src/lib.rs or src/main.rs (`cargo prybox install` does it), or register one with `Prybox::configure().with_job::<MyJob>()`",
            known.join(", ")
        )));
    };

    let dispatch = job.dispatch.clone();
    match name {
        "queue.dispatch" => {
            // Inside a transaction, the queue holds the job until the commit, so a dry run's
            // rollback discards it...
            guard::check(
                state.mode(),
                Effect::QueuePush,
                &format!("queue.dispatch(\"{job_name}\")"),
            )?;
            let options: DispatchOptions = args.get_or(2, DispatchOptions::default())?;
            state
                .in_transaction(dispatch(payload, Some(options)))
                .await
                .map_err(laravel_error)
        }
        "queue.dispatchSync" => {
            // A synchronous job may do anything, so only normal mode runs it...
            guard::check(
                state.mode(),
                Effect::External,
                &format!("queue.dispatchSync(\"{job_name}\")"),
            )?;
            state
                .in_transaction(dispatch(payload, None))
                .await
                .map_err(laravel_error)
        }
        other => Err(HostError::new(format!("unknown prybox function `{other}`"))),
    }
}

/// Build `J` from JSON with `serde` and dispatch it, for jobs registered with `with_job`.
pub(crate) async fn dispatch<J>(payload: Json, options: Option<DispatchOptions>) -> laravel::Result<Json>
where
    J: Job + DeserializeOwned,
{
    let payload = if payload.is_null() { json!({}) } else { payload };
    let job: J = crate::exact::deserialize(payload)
        .map_err(|error| laravel::Error::msg(format!("the payload doesn't fit job `{}`: {error}", J::NAME)))?;
    send(job, options).await
}

/// Dispatch `job`: onto the queue with `options`, or synchronously without.
pub(crate) async fn send<J: Job>(job: J, options: Option<DispatchOptions>) -> laravel::Result<Json> {
    match options {
        None => {
            laravel::queue::dispatch_sync(job).await?;
            Ok(json!({ "job": J::NAME, "sync": true }))
        }
        Some(options) => {
            let mut pending = laravel::queue::dispatch(job);
            if let Some(connection) = options.connection.clone() {
                pending = pending.on_connection(connection);
            }
            if let Some(queue) = options.queue.clone() {
                pending = pending.on_queue(queue);
            }
            if let Some(seconds) = options.delay {
                pending = pending.delay(SignedDuration::from_secs(i64::try_from(seconds).unwrap_or(i64::MAX)));
            }
            let id = pending.await?;
            Ok(
                json!({ "job": J::NAME, "id": id.to_string(), "queue": options.queue, "connection": options.connection }),
            )
        }
    }
}
