//! A dry run's effects outside the database, recorded instead of made.
//!
//! The database rolls a dry run's writes back, but email, notifications, text messages,
//! broadcasts, and HTTP requests would leave the building, from the script or from app code it
//! runs, such as a model hook that emails a customer. For each dry-run evaluation, prybox puts
//! laravel-rust's own fakes in their place, and reports what they recorded.

use serde::Serialize;

/// What a dry run recorded instead of sending.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Effects {
    /// Email, one line each, such as `Welcome sent via `smtp` to [ann@example.com]: "Hi"`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mail: Vec<String>,
    /// Notifications, one line for each notifiable, with what each channel built.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notifications: Vec<String>,
    /// Text messages sent directly, not as a notification.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sms: Vec<String>,
    /// Broadcasts to the app's real-time channels.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub broadcasts: Vec<String>,
    /// HTTP requests, which got an empty `200` unless their URL is one the configuration lets
    /// through.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub http: Vec<HttpRequest>,
}

/// An HTTP request a dry run recorded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HttpRequest {
    /// The method, such as `POST`.
    pub method: String,
    /// The full URL.
    pub url: String,
}

impl Effects {
    /// Whether nothing was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.mail.is_empty()
            && self.notifications.is_empty()
            && self.sms.is_empty()
            && self.broadcasts.is_empty()
            && self.http.is_empty()
    }

    /// One line for each effect, for people.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let tagged =
            |tag: &str, items: &[String]| items.iter().map(|item| format!("{tag}: {item}")).collect::<Vec<_>>();
        let mut lines = tagged("mail", &self.mail);
        lines.extend(tagged("notification", &self.notifications));
        lines.extend(tagged("sms", &self.sms));
        lines.extend(tagged("broadcast", &self.broadcasts));
        lines.extend(
            self.http
                .iter()
                .map(|request| format!("http: {} {}", request.method, request.url)),
        );
        lines
    }
}

/// The fakes standing in for the outside world while a dry run evaluates. Dropping it restores
/// whatever was there before.
pub(crate) struct Recorder {
    mail: laravel::mail::MailFake,
    notifications: laravel::notification::NotificationFake,
    sms: laravel::sms::SmsFake,
    broadcasts: laravel::broadcast::BroadcastFake,
    http: laravel::http::client::HttpFake,
}

impl Recorder {
    /// Put the fakes in place, letting HTTP requests to `allowed_http` URLs through. `None`
    /// outside an application context, where there's nothing to fake.
    pub(crate) fn start(allowed_http: &[String]) -> Option<Self> {
        laravel::context::Context::current()?;
        Some(Self {
            mail: laravel::mail::fake(),
            notifications: laravel::notification::fake(),
            sms: laravel::sms::fake(),
            broadcasts: laravel::broadcast::fake(),
            http: laravel::http::client::fake().allow_stray_requests(allowed_http.iter().cloned()),
        })
    }

    /// What the fakes recorded.
    pub(crate) fn finish(self) -> Effects {
        // Only their `Debug` lists every record whatever its type, one line each...
        Effects {
            mail: listed(&format!("{:#?}", self.mail)),
            notifications: listed(&format!("{:#?}", self.notifications)),
            sms: listed(&format!("{:#?}", self.sms)),
            broadcasts: listed(&format!("{:#?}", self.broadcasts)),
            http: self
                .http
                .sent()
                .iter()
                .map(|request| HttpRequest {
                    method: request.method().to_string(),
                    url: request.url().to_string(),
                })
                .collect(),
        }
    }
}

/// The strings a fake's pretty `Debug` lists, one per line, as `"..",`.
fn listed(debug: &str) -> Vec<String> {
    debug
        .lines()
        .filter_map(|line| line.trim().strip_prefix('"')?.strip_suffix("\",").map(unescape))
        .collect()
}

/// A string as `Debug` escaped it, unescaped.
fn unescape(escaped: &str) -> String {
    let mut text = String::with_capacity(escaped.len());
    let mut chars = escaped.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            text.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => text.push('\n'),
            Some('r') => text.push('\r'),
            Some('t') => text.push('\t'),
            Some('0') => text.push('\0'),
            Some('u') => {
                let code: String = chars.by_ref().skip(1).take_while(|c| *c != '}').collect();
                text.extend(u32::from_str_radix(&code, 16).ok().and_then(char::from_u32));
            }
            Some(other) => text.push(other),
            None => text.push('\\'),
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_lines_a_fake_lists() {
        #[derive(Debug)]
        #[allow(dead_code)]
        struct Fake {
            recorded: Vec<String>,
        }
        let fake = Fake {
            recorded: vec![
                "Welcome sent via `smtp` to [a@b.c]: \"Hi\\there\"\n\u{7}".into(),
                "Second".into(),
            ],
        };
        assert_eq!(listed(&format!("{fake:#?}")), fake.recorded);
        assert_eq!(
            listed(&format!("{:#?}", Fake { recorded: Vec::new() })),
            Vec::<String>::new()
        );
    }
}
