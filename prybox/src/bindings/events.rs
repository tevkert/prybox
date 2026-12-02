//! `events.dispatch("BookPublished", { book: 5 })` and `notify(user, "InvoicePaid", { .. })`.

use serde::Deserialize;
use serde_json::{Value as Json, json};

use super::{Args, laravel_error};
use crate::engine::HostError;
use crate::events;
use crate::guard::{self, Effect};
use crate::session::State;

#[derive(Deserialize)]
struct Recipient {
    model: Option<String>,
    key: Json,
}

pub(crate) async fn call(state: &State, name: &str, args: Args) -> Result<Json, HostError> {
    match name {
        "event.list" => Ok(json!(events::events().iter().map(|event| json!({ "name": event.name, "path": event.path })).collect::<Vec<_>>())),
        "event.dispatch" => {
            let event: String = args.get(0)?;
            let payload = args.raw(1);
            let registration = events::events().into_iter().find(|registered| registered.name == event).ok_or_else(|| {
                let known: Vec<&str> = events::events().iter().map(|event| event.name).collect();
                HostError::new(format!(
                    "no event named `{event}`. Events: {}",
                    if known.is_empty() { "none (add `prybox::discover!();` to src/lib.rs)".to_owned() } else { known.join(", ") }
                ))
            })?;
            guard::check(state.mode(), Effect::External, &format!("events.dispatch(\"{event}\"), whose listeners may do anything"))?;
            state.in_transaction((registration.dispatch)(payload)).await.map_err(laravel_error)?;
            Ok(Json::Null)
        }
        "notification.list" => Ok(json!(
            events::notifications()
                .iter()
                .map(|notification| json!({ "name": notification.name, "notifiable": notification.notifiable, "path": notification.path }))
                .collect::<Vec<_>>()
        )),
        "notification.send" => {
            let notification: String = args.get(0)?;
            let recipients: Vec<Recipient> = args.get(1)?;
            let data = args.raw(2);
            let queue: bool = args.get_or(3, false)?;
            if recipients.is_empty() {
                return Err(HostError::kind("TypeError", "notify(..) needs a record, a key, or a list of them"));
            }

            let candidates: Vec<_> = events::notifications().into_iter().filter(|registered| registered.name == notification).collect();
            if candidates.is_empty() {
                let known: Vec<String> =
                    events::notifications().iter().map(|n| format!("{} (to {})", n.name, n.notifiable)).collect();
                return Err(HostError::new(format!(
                    "no notification named `{notification}`. Notifications: {}",
                    if known.is_empty() { "none (add `prybox::discover!();` to src/lib.rs)".to_owned() } else { known.join(", ") }
                )));
            }
            // The records say which notifiable it's for; bare keys need a notification with one...
            let models: Vec<&str> = recipients.iter().filter_map(|recipient| recipient.model.as_deref()).collect();
            let registration = match models.first() {
                Some(model) => {
                    if models.iter().any(|other| other != model) {
                        return Err(HostError::new("notify(..) sends to records of one model at a time"));
                    }
                    candidates.iter().find(|registered| registered.notifiable == *model).ok_or_else(|| {
                        HostError::new(format!("`{notification}` doesn't notify a `{model}`"))
                    })?
                }
                None => match candidates.as_slice() {
                    [only] => only,
                    _ => {
                        let names: Vec<&str> = candidates.iter().map(|registered| registered.notifiable).collect();
                        return Err(HostError::new(format!(
                            "`{notification}` notifies {}; pass records to say which",
                            names.join(" and ")
                        )));
                    }
                },
            };

            let (effect, action) = if queue {
                (Effect::QueuePush, format!("queueing the `{notification}` notification"))
            } else {
                (Effect::External, format!("sending the `{notification}` notification (queue it with {{ queue: true }})"))
            };
            guard::check(state.mode(), effect, &action)?;
            let keys = recipients.into_iter().map(|recipient| recipient.key).collect();
            let sent = state.in_transaction((registration.send)(keys, data, queue)).await.map_err(laravel_error)?;
            Ok(json!(sent))
        }
        other => Err(HostError::new(format!("unknown prybox function `{other}`"))),
    }
}
