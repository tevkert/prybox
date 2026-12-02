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


/// `value` with each string that [`large_integer`] reads as an integer made that number again, or
/// `None` when it has none.
pub(crate) fn with_large_integers(value: &Json) -> Option<Json> {
    fn restore(value: &mut Json) -> bool {
        match value {
            Json::String(text) => match large_integer(text) {
                Some(number) => {
                    *value = number;
                    true
                }
                None => false,
            },
            Json::Array(items) => items.iter_mut().fold(false, |changed, item| restore(item) | changed),
            Json::Object(fields) => fields.values_mut().fold(false, |changed, field| restore(field) | changed),
            _ => false,
        }
    }
    let mut copy = value.clone();
    restore(&mut copy).then_some(copy)
}

/// Deserialize a script's value. A value that doesn't fit is tried again with its large-integer
/// strings as numbers, so a 64-bit ID that crossed into JavaScript as digits fits an `i64` field,
/// while a string field of digits stays a string. The retry turns every such string into a
/// number, so a value that needs it can't also hold text of more than 15 digits.
///
/// # Errors
///
/// Fails, with the first attempt's error, when neither fits.
pub(crate) fn deserialize<T: serde::de::DeserializeOwned>(value: Json) -> Result<T, serde_json::Error> {
    let retry = with_large_integers(&value);
    serde_json::from_value(value).or_else(|error| match retry {
        Some(numbers) => serde_json::from_value(numbers).map_err(|_| error),
        None => Err(error),
    })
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
        // ...and so does a long one, when nothing else in the value needs the retry.
        let text: String = deserialize(json!("9007199254740993")).unwrap();
        assert_eq!(text, "9007199254740993");
    }
}
