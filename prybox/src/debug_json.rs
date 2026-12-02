//! Turning a value's `Debug` output into JSON, for `config()`.
//!
//! Laravel's configuration sections implement `Debug` but not `Serialize`, and their `Debug`
//! output is where the framework hides secrets: the app key, connection URLs, and credentials
//! print as `[redacted]`. Reading that output keeps the framework's own redaction. The reader is
//! tolerant: a struct becomes an object, a list an array, a map an object, `Some(x)` its value,
//! `None` null, and anything it doesn't recognize, such as `30s` or an enum variant, a string.

use serde_json::{Map, Value as Json};

/// The JSON form of `debug`, the output of `{:?}`. `None` when it doesn't parse.
pub(crate) fn parse(debug: &str) -> Option<Json> {
    let mut reader = Reader { text: debug.as_bytes(), at: 0 };
    let value = reader.value()?;
    reader.space();
    (reader.at == reader.text.len()).then_some(value)
}

struct Reader<'a> {
    text: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.get(self.at).copied()
    }

    fn space(&mut self) {
        while self.peek().is_some_and(|byte| byte.is_ascii_whitespace()) {
            self.at += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> bool {
        self.space();
        if self.peek() == Some(byte) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn value(&mut self) -> Option<Json> {
        self.space();
        match self.peek()? {
            b'"' => self.string().map(Json::String),
            b'\'' => self.char().map(Json::String),
            b'[' => {
                // `[redacted]`, as Laravel writes a hidden value...
                if self.text[self.at..].starts_with(b"[redacted]") {
                    self.at += "[redacted]".len();
                    return Some(Json::String("[redacted]".into()));
                }
                self.at += 1;
                self.list(b']').map(Json::Array)
            }
            b'{' => {
                self.at += 1;
                self.map()
            }
            b'(' => {
                self.at += 1;
                let items = self.list(b')')?;
                Some(if items.len() == 1 { items.into_iter().next()? } else { Json::Array(items) })
            }
            _ => self.word(),
        }
    }

    /// A name, possibly followed by `{ fields }` or `(values)`, or a bare token such as `30s`.
    fn word(&mut self) -> Option<Json> {
        let start = self.at;
        while let Some(byte) = self.peek() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b'+') {
                self.at += 1;
            } else if self.text[self.at..].starts_with(b"::") {
                // A path, as in `Driver::Redis`; a lone `:` ends a field's name...
                self.at += 2;
            } else {
                break;
            }
        }
        if self.at == start {
            return None;
        }
        let word = std::str::from_utf8(&self.text[start..self.at]).ok()?.to_owned();
        let after_word = self.at;
        self.space();
        match self.peek() {
            Some(b'{') => {
                self.at += 1;
                self.map()
            }
            Some(b'(') => {
                self.at += 1;
                let items = self.list(b')')?;
                let inner = if items.len() == 1 { items.into_iter().next()? } else { Json::Array(items) };
                // `Some(x)` is `x`; a newtype is its value, as `Url("[redacted]")` reads...
                Some(if word == "Some" || matches!(inner, Json::Object(_) | Json::Array(_)) {
                    inner
                } else {
                    Json::String(match inner {
                        Json::String(text) => format!("{word}({text})"),
                        other => format!("{word}({other})"),
                    })
                })
            }
            _ => {
                self.at = after_word;
                Some(match word.as_str() {
                    "None" => Json::Null,
                    "true" => Json::Bool(true),
                    "false" => Json::Bool(false),
                    _ => word.parse::<i64>().map(Json::from).ok()
                        .or_else(|| word.parse::<f64>().ok().and_then(|n| serde_json::Number::from_f64(n).map(Json::Number)))
                        .unwrap_or(Json::String(word)),
                })
            }
        }
    }

    /// `value, value, ..` up to `close`.
    fn list(&mut self, close: u8) -> Option<Vec<Json>> {
        let mut items = Vec::new();
        loop {
            if self.eat(close) {
                return Some(items);
            }
            if self.text[self.at..].starts_with(b"..") {
                self.at += 2;
                continue;
            }
            items.push(self.value()?);
            if !self.eat(b',') {
                return self.eat(close).then_some(items);
            }
        }
    }

    /// `key: value, ..` up to `}`: a struct's fields or a map's entries.
    fn map(&mut self) -> Option<Json> {
        let mut fields = Map::new();
        loop {
            if self.eat(b'}') {
                return Some(Json::Object(fields));
            }
            self.space();
            if self.text[self.at..].starts_with(b"..") {
                self.at += 2;
                continue;
            }
            let key = match self.value()? {
                Json::String(key) => key,
                other => other.to_string(),
            };
            if !self.eat(b':') {
                return None;
            }
            let value = self.value()?;
            fields.insert(key, value);
            if !self.eat(b',') {
                return self.eat(b'}').then(|| Json::Object(fields));
            }
        }
    }

    fn string(&mut self) -> Option<String> {
        self.at += 1;
        let mut out = String::new();
        loop {
            let byte = self.peek()?;
            self.at += 1;
            match byte {
                b'"' => return Some(out),
                b'\\' => out.push(self.escape()?),
                _ => {
                    // Copy a whole UTF-8 character...
                    let start = self.at - 1;
                    let mut end = self.at;
                    while end < self.text.len() && (self.text[end] & 0b1100_0000) == 0b1000_0000 {
                        end += 1;
                    }
                    out.push_str(std::str::from_utf8(&self.text[start..end]).ok()?);
                    self.at = end;
                }
            }
        }
    }

    fn char(&mut self) -> Option<String> {
        self.at += 1;
        let mut out = String::new();
        loop {
            let byte = self.peek()?;
            self.at += 1;
            match byte {
                b'\'' => return Some(out),
                b'\\' => out.push(self.escape()?),
                _ => out.push(byte as char),
            }
        }
    }

    fn escape(&mut self) -> Option<char> {
        let byte = self.peek()?;
        self.at += 1;
        Some(match byte {
            b'n' => '\n',
            b't' => '\t',
            b'r' => '\r',
            b'0' => '\0',
            b'u' => {
                // `\u{1f600}`
                if self.peek()? != b'{' {
                    return None;
                }
                let end = self.text[self.at..].iter().position(|byte| *byte == b'}')? + self.at;
                let hex = std::str::from_utf8(&self.text[self.at + 1..end]).ok()?;
                self.at = end + 1;
                char::from_u32(u32::from_str_radix(hex, 16).ok()?)?
            }
            other => other as char,
        })
    }
}

/// Hide values whose names say they're secret, such as `api_key` or `password`, and credentials
/// in URLs, for configuration whose `Debug` output wasn't written to hide them.
pub(crate) fn redact(value: &mut Json) {
    match value {
        Json::Object(fields) => {
            for (name, field) in fields.iter_mut() {
                if secret_name(name) && !field.is_null() {
                    *field = Json::String("[redacted]".into());
                } else {
                    redact(field);
                }
            }
        }
        Json::Array(items) => items.iter_mut().for_each(redact),
        Json::String(text) => {
            if let Some(scrubbed) = scrub_url(text) {
                *text = scrubbed;
            }
        }
        _ => {}
    }
}

/// Hide credentials in URLs only, for output whose `Debug` already hides named secrets.
pub(crate) fn scrub_urls(value: &mut Json) {
    match value {
        Json::Object(fields) => fields.values_mut().for_each(scrub_urls),
        Json::Array(items) => items.iter_mut().for_each(scrub_urls),
        Json::String(text) => {
            if let Some(scrubbed) = scrub_url(text) {
                *text = scrubbed;
            }
        }
        _ => {}
    }
}

fn secret_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["key", "secret", "password", "passwd", "token", "credential", "private", "dsn", "signature"]
        .iter()
        .any(|word| name == *word || name.ends_with(&format!("_{word}")) || name.starts_with(&format!("{word}_")) || name.contains(&format!("_{word}_")))
}

/// `scheme://user:password@host` as `scheme://[redacted]@host`.
fn scrub_url(text: &str) -> Option<String> {
    let scheme_end = text.find("://")? + 3;
    let rest = &text[scheme_end..];
    let at = rest.find('@')?;
    if rest[..at].contains('/') {
        return None;
    }
    Some(format!("{}[redacted]@{}", &text[..scheme_end], &rest[at + 1..]))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reads_debug_output() {
        let debug = r#"App { name: "Shop \"One\"", env: Production, debug: false, key: Some("[redacted]"), previous_keys: "[0 redacted]", ids: [1, 2], ratio: 1.5, timeout: 30s, source: Url([redacted]), pool: Pool { max: 10, hosts: {"a": Host { port: 5432 }} }, empty: None, list: [], unit: () }"#;
        assert_eq!(
            parse(debug).unwrap(),
            json!({
                "name": "Shop \"One\"", "env": "Production", "debug": false, "key": "[redacted]",
                "previous_keys": "[0 redacted]", "ids": [1, 2], "ratio": 1.5, "timeout": "30s",
                "source": "Url([redacted])", "pool": { "max": 10, "hosts": { "a": { "port": 5432 } } },
                "empty": null, "list": [], "unit": [],
            })
        );
        assert_eq!(parse("Thing { .. }").unwrap(), json!({}));
        assert!(parse("Broken { a: ").is_none());
    }

    #[test]
    fn redacts_secret_names_and_url_credentials() {
        let mut value = json!({
            "api_key": "sk_live", "key": "k", "password": "p", "keyboard": "fine", "monkey": "fine",
            "nested": { "client_secret": "s", "url": "redis://user:pass@cache:6379/0", "plain": "https://example.com/a@b" },
            "token_ttl": 60, "missing_token": null,
        });
        redact(&mut value);
        assert_eq!(
            value,
            json!({
                "api_key": "[redacted]", "key": "[redacted]", "password": "[redacted]", "keyboard": "fine", "monkey": "fine",
                "nested": { "client_secret": "[redacted]", "url": "redis://[redacted]@cache:6379/0", "plain": "https://example.com/a@b" },
                "token_ttl": "[redacted]", "missing_token": null,
            })
        );
    }
}
