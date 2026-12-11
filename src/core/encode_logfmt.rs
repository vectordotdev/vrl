use std::collections::BTreeMap;

use crate::value::{KeyString, Value};
use serde::Serialize;

use super::encode_key_value::{EncodingError, to_string as encode_key_value};

/// Serialize the input value map into a logfmt string.
///
/// # Errors
///
/// Returns an `EncodingError` if any of the keys are not strings.
pub fn encode_map<'a, V: Serialize + 'a>(
    input: impl IntoIterator<Item = (&'a KeyString, &'a V)> + 'a,
) -> Result<String, EncodingError> {
    encode_key_value(input, &[], "=", " ", true)
}

/// Serialize the input value into a logfmt string. If the value is not an object,
/// it is treated as the value of an object where the key is "message".
///
/// # Errors
///
/// Returns an `EncodingError` if any of the keys are not strings.
pub fn encode_value(input: &Value) -> Result<String, EncodingError> {
    if let Some(map) = input.as_object() {
        encode_map(map)
    } else {
        let mut map = BTreeMap::new();
        map.insert("message".into(), &input);
        encode_map(&map)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_objects_and_wraps_other_values_as_messages() {
        let cases = [
            (
                crate::value!({
                    http: { status: 200 },
                    message: "request complete",
                    ready: true,
                    disabled: false,
                }),
                r#"http.status=200 message="request complete" ready"#,
            ),
            (crate::value!({}), ""),
            (
                Value::from("request complete"),
                r#"message="request complete""#,
            ),
            (
                crate::value!([1, "two words"]),
                r#"message.0=1 message.1="two words""#,
            ),
            (Value::Null, "message=null"),
        ];

        for (input, expected) in cases {
            assert_eq!(encode_value(&input).unwrap(), expected, "{input:?}");
        }
    }

    #[test]
    fn replaces_invalid_utf8_in_byte_fields() {
        struct ByteField<'a>(&'a [u8]);

        impl Serialize for ByteField<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_bytes(self.0)
            }
        }

        let key = KeyString::from("payload");
        let bytes = ByteField(b"ok\xff");

        assert_eq!(encode_map([(&key, &bytes)]).unwrap(), "payload=ok\u{fffd}");
    }
}
