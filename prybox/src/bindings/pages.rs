//! `chunk`, `chunkById`, `lazy`, and friends: a query's pages, one at a time.
//!
//! `query.open` starts the query builder's own paging stream (`chunk`, `chunk_by_id`, or
//! `chunk_by_id_desc`) and keeps it in the session under a handle. Each `query.next` fetches one
//! page inside the session's transactions, so the script's loop body runs between queries, under
//! the guards and the timeout. `query.close` drops the stream; the evaluation's end drops any left.

use futures_util::StreamExt as _;
use serde_json::{Value as Json, json};

use super::tables::{self, Spec};
use super::{Args, laravel_error};
use crate::engine::HostError;
use crate::models::Paging;
use crate::session::State;

pub(crate) async fn call(state: &State, name: &str, args: Args) -> Result<Json, HostError> {
    match name {
        "query.open" => {
            let spec_json = args.raw(0);
            let paging: Paging = args.get(1)?;
            let size: u64 = args.get(2)?;
            if size == 0 {
                return Err(HostError::kind("TypeError", "a page holds at least 1 row"));
            }
            let pages = match spec_json["model"].as_str() {
                Some(model) => {
                    let ops = *state
                        .models
                        .iter()
                        .find(|ops| ops.name == model)
                        .ok_or_else(|| HostError::new(format!("no model named `{model}`")))?;
                    let loads: crate::models::Loads = serde_json::from_value(spec_json.clone()).unwrap_or_default();
                    let spec: Spec = serde_json::from_value(spec_json)?;
                    state.prepare_connection(ops.connection).await.map_err(laravel_error)?;
                    tables::prepare(state, &spec, Some(&ops)).await;
                    let compiled = tables::compile(state, spec, Some(&ops))?;
                    if compiled.selected || compiled.reshaped {
                        return Err(HostError::new(
                            "a model query pages through whole models, so it can't select columns",
                        ));
                    }
                    (ops.pages)(compiled.plan, loads, paging, size)
                }
                None => {
                    let spec: Spec = serde_json::from_value(spec_json)?;
                    state
                        .prepare_connection(spec.connection.as_deref())
                        .await
                        .map_err(laravel_error)?;
                    tables::prepare(state, &spec, None).await;
                    tables::pages(tables::compile(state, spec, None)?, paging, size)
                }
            };
            let id = state.next_cursor.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            state.cursors.lock().await.insert(id, pages);
            Ok(json!(id))
        }
        "query.next" => {
            let id: u64 = args.get(0)?;
            let mut pages = state
                .cursors
                .lock()
                .await
                .remove(&id)
                .ok_or_else(|| HostError::new("this query's pages are closed"))?;
            match state
                .in_transaction(async { pages.next().await.transpose() })
                .await
                .map_err(laravel_error)?
            {
                Some(rows) => {
                    state.cursors.lock().await.insert(id, pages);
                    Ok(Json::Array(rows))
                }
                None => Ok(Json::Null),
            }
        }
        "query.close" => {
            let id: u64 = args.get(0)?;
            state.cursors.lock().await.remove(&id);
            Ok(Json::Null)
        }
        other => Err(HostError::new(format!("unknown prybox function `{other}`"))),
    }
}
