//! Integers across the JavaScript bridge. A JavaScript number holds integers exactly only up to
//! 2^53, so larger ones, such as 64-bit IDs, cross as strings of their digits.

use serde_json::Value as Json;

/// The largest integer a JavaScript number holds exactly: 2^53 - 1.
const SAFE_INTEGER: u64 = (1 << 53) - 1;

/// Make every integer JavaScript can't hold exactly, such as a 64-bit ID past 2^53, a string of
/// its digits, so it reaches scripts, and their results, unchanged.
pub(crate) fn exact_integers(value: &mut Json) {
    match value {
        Json::Number(number) => {
            let unsafe_integer = number.as_i64().map_or_else(
                || number.as_u64().is_some_and(|n| n > SAFE_INTEGER),
                |n| n.unsigned_abs() > SAFE_INTEGER,
            );
            if unsafe_integer {
                *value = Json::String(number.to_string());
            }
        }
        Json::Array(items) => items.iter_mut().for_each(exact_integers),
        Json::Object(fields) => fields.values_mut().for_each(exact_integers),
        _ => {}
    }
}

/// An integer a script passed as a string because JavaScript can't hold it, as
/// [`exact_integers`] gives them out: digits beyond 2^53, without a leading zero.
pub(crate) fn large_integer(text: &str) -> Option<Json> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if let Ok(n) = text.parse::<i64>() {
        return (n.unsigned_abs() > SAFE_INTEGER).then(|| Json::from(n));
    }
    text.parse::<u64>().ok().filter(|n| *n > SAFE_INTEGER).map(Json::from)
}


/// The string a deserialization error rejected where the destination wanted a number, when it's
/// an integer that crossed into JavaScript as digits.
fn rejected_integer(error: &str) -> Option<&str> {
    const REJECTED: &str = "invalid type: string \"";
    let rest = &error[error.find(REJECTED)? + REJECTED.len()..];
    let text = &rest[..rest.find('"')?];
    large_integer(text).is_some().then_some(text)
}

/// `value` with each string equal to `text` made the integer it spells, or `None` when it has none.
fn with_integer(value: &Json, text: &str) -> Option<Json> {
    fn restore(value: &mut Json, text: &str, number: &Json) -> bool {
        match value {
            Json::String(string) if string == text => {
                *value = number.clone();
                true
            }
            Json::Array(items) => items.iter_mut().fold(false, |changed, item| restore(item, text, number) | changed),
            Json::Object(fields) => fields.values_mut().fold(false, |changed, field| restore(field, text, number) | changed),
            _ => false,
        }
    }
    let number = large_integer(text)?;
    let mut copy = value.clone();
    restore(&mut copy, text, &number).then_some(copy)
}

/// How many large integers one value may hold that a retry turns back into numbers.
const RETRIES: usize = 32;

/// Build a `T` from a script's value with `attempt`, such as Laravel's own `Queueable::__restore`.
/// Where it rejects a string of digits because it wanted a number, the string is a 64-bit ID that
/// crossed into JavaScript as digits, so the attempt runs again with that string a number. The
/// error doesn't say where the string was, so each string with the same digits changes: a payload
/// holding one ID both where a number belongs and in free-form JSON gets it as a number in both.
///
/// # Errors
///
/// Fails with the first attempt's error when no retry fits.
pub(crate) async fn restoring<T, E, F, Fut>(value: Json, attempt: F) -> Result<T, E>
where
    E: std::fmt::Display,
    F: Fn(Json) -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let mut current = value;
    let mut first = None;
    for _ in 0..=RETRIES {
        let error = match attempt(current.clone()).await {
            Ok(built) => return Ok(built),
            Err(error) => error,
        };
        let next = rejected_integer(&format!("{error:#}")).and_then(|text| with_integer(&current, text));
        first.get_or_insert(error);
        match next {
            Some(next) => current = next,
            None => break,
        }
    }
    Err(first.expect("the loop ran at least once"))
}

/// Deserialize a script's value. Where the destination rejects a string of digits because it
/// wanted a number, at that exact place, the string is a 64-bit ID that crossed into JavaScript as
/// digits, and is made a number again. Every other string stays a string, even one with the same
/// digits.
///
/// # Errors
///
/// Fails, with the first attempt's error, when nothing fits.
pub(crate) fn deserialize<T: serde::de::DeserializeOwned>(value: Json) -> Result<T, serde_json::Error> {
    let mut current = value;
    let mut first = None;
    for _ in 0..=RETRIES {
        let error = match serde_path_to_error::deserialize(&current) {
            Ok(built) => return Ok(built),
            Err(error) => error,
        };
        let next = rejected_integer(&error.inner().to_string()).and_then(|text| at_path(&current, error.path(), text));
        first.get_or_insert(error.into_inner());
        match next {
            Some(next) => current = next,
            None => break,
        }
    }
    Err(first.expect("the loop ran at least once"))
}

/// `value` with the string `text` at `path` made the integer it spells, or `None` when the path
/// doesn't lead to that string. A path through an enum variant, which the JSON doesn't spell the
/// same way, falls back to every string with those digits.
fn at_path(value: &Json, path: &serde_path_to_error::Path, text: &str) -> Option<Json> {
    use serde_path_to_error::Segment;
    let mut copy = value.clone();
    let mut target = &mut copy;
    for segment in path.iter() {
        target = match (segment, target) {
            (Segment::Seq { index }, Json::Array(items)) => items.get_mut(*index)?,
            (Segment::Map { key }, Json::Object(fields)) => fields.get_mut(key)?,
            _ => return with_integer(value, text),
        };
    }
    if target.as_str() != Some(text) {
        return None;
    }
    *target = large_integer(text)?;
    Some(copy)
}

#[cfg(test)]
mod exact_integer_tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn integers_javascript_cant_hold_become_strings_and_back() {
        let mut value = json!({ "id": 9_007_199_254_740_993_i64, "small": 42, "max": 9_007_199_254_740_991_i64, "neg": -9_007_199_254_740_993_i64, "f": 1.5 });
        exact_integers(&mut value);
        assert_eq!(
            value,
            json!({ "id": "9007199254740993", "small": 42, "max": 9_007_199_254_740_991_i64, "neg": "-9007199254740993", "f": 1.5 })
        );
        assert_eq!(large_integer("9007199254740993"), Some(json!(9_007_199_254_740_993_i64)));
        assert_eq!(large_integer("42"), None, "small numbers stay what they are");
        assert_eq!(large_integer("09007199254740993"), None, "a leading zero means text");
        assert_eq!(large_integer("12a"), None);
    }

    #[test]
    fn deserializes_large_integers_that_crossed_as_strings() {
        #[derive(serde::Deserialize, Debug, PartialEq)]
        struct Job {
            id: i64,
            phone: String,
        }
        // A text field of digits below 2^53, such as a card number, stays text...
        let job: Job = deserialize(json!({ "id": "9007199254740993", "phone": "4111111111111111" })).unwrap();
        assert_eq!(job, Job { id: 9_007_199_254_740_993, phone: "4111111111111111".into() });
        // ...and so does a long one...
        let text: String = deserialize(json!("9007199254740993")).unwrap();
        assert_eq!(text, "9007199254740993");
    }

    #[test]
    fn converts_only_the_strings_the_destination_wants_as_numbers() {
        #[derive(serde::Deserialize, Debug, PartialEq)]
        struct Args {
            id: i64,
            parent: Option<u64>,
            reference: String,
            context: Json,
        }
        let args: Args = deserialize(json!({
            "id": "9007199254740993",
            "parent": "9007199254740994",
            "reference": "9007199254740995",
            "context": { "reference": "9007199254740996" },
        }))
        .unwrap();
        assert_eq!(
            args,
            Args {
                id: 9_007_199_254_740_993,
                parent: Some(9_007_199_254_740_994),
                reference: "9007199254740995".into(),
                context: json!({ "reference": "9007199254740996" }),
            }
        );
        // The same digits where a string belongs stay a string...
        let args: Args = deserialize(json!({
            "id": "9007199254740993",
            "parent": null,
            "reference": "9007199254740993",
            "context": ["9007199254740993"],
        }))
        .unwrap();
        assert_eq!((args.reference.as_str(), args.context), ("9007199254740993", json!(["9007199254740993"])));
        let error = deserialize::<Args>(json!({ "id": "abc", "parent": null, "reference": "", "context": null })).unwrap_err();
        assert!(error.to_string().contains("\"abc\""), "{error}");
    }
}
