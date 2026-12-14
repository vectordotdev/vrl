use std::{
    collections::BTreeMap,
    fmt::{self, Write},
};

use serde::ser::{
    Error, Serialize, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant,
    SerializeTuple, SerializeTupleStruct, SerializeTupleVariant, Serializer,
};

use crate::value::KeyString;

#[derive(Debug, snafu::Snafu)]
pub enum EncodingError {
    #[snafu(display("Key is not String."))]
    KeyNotString,
    #[snafu(display("Encoding error: {}.", msg))]
    Other { msg: String },
}

impl Error for EncodingError {
    fn custom<T>(msg: T) -> Self
    where
        T: fmt::Display,
    {
        Self::Other {
            msg: msg.to_string(),
        }
    }
}

/// Encodes input to key value format with specified
/// delimiters in field order where unspecified fields
/// will follow after them. `Flattens_boolean` values
/// to only a key if true.
///
/// # Errors
///
/// Returns an `EncodingError` if the input contains non-`String` map keys.
pub fn to_string<'a, V: Serialize + 'a>(
    input: impl IntoIterator<Item = (&'a KeyString, &'a V)> + 'a,
    fields_order: &[KeyString],
    key_value_delimiter: &str,
    field_delimiter: &str,
    flatten_boolean: bool,
) -> Result<String, EncodingError> {
    let mut output = String::new();

    let mut input = flatten(input, '.')?;

    for field in fields_order {
        match (input.remove(field), flatten_boolean) {
            (Some(Data::Boolean(false)), true) | (None, _) => (),
            (Some(Data::Boolean(true)), true) => {
                encode_string(&mut output, field);
                output.push_str(field_delimiter);
            }
            (Some(value), _) => {
                encode_field(&mut output, field, &value, key_value_delimiter);
                output.push_str(field_delimiter);
            }
        }
    }

    for (key, value) in &input {
        match (value, flatten_boolean) {
            (Data::Boolean(false), true) => (),
            (Data::Boolean(true), true) => {
                encode_string(&mut output, key);
                output.push_str(field_delimiter);
            }
            (_, _) => {
                encode_field(&mut output, key, value, key_value_delimiter);
                output.push_str(field_delimiter);
            }
        }
    }

    if output.ends_with(field_delimiter) {
        output.truncate(output.len() - field_delimiter.len());
    }

    Ok(output)
}

fn flatten<'a>(
    input: impl IntoIterator<Item = (&'a KeyString, impl Serialize)> + 'a,
    separator: char,
) -> Result<BTreeMap<KeyString, Data>, EncodingError> {
    let mut map = BTreeMap::new();
    for (key, value) in input {
        value.serialize(KeyValueSerializer::new(key.clone(), separator, &mut map))?;
    }
    Ok(map)
}

fn encode_field(output: &mut String, key: &str, value: &Data, key_value_delimiter: &str) {
    encode_string(output, key);
    output.push_str(key_value_delimiter);
    match value {
        // A string field is already a string: encode it without copying it first.
        Data::String(value) => encode_string(output, value),
        value => encode_string(output, &value.to_string()),
    }
}

fn encode_string(output: &mut String, str: &str) {
    let needs_quoting = str
        .chars()
        .any(|c| c.is_whitespace() || c == '"' || c == '=');

    if needs_quoting {
        output.write_char('"').unwrap();
    }

    if str.contains(['\\', '"', '\n']) {
        for c in str.chars() {
            match c {
                '\\' => output.push_str(r"\\"),
                '"' => output.push_str(r#"\""#),
                '\n' => output.push_str(r"\\n"),
                _ => output.push(c),
            }
        }
    } else {
        // Nothing to escape: copy the whole string at once.
        output.push_str(str);
    }

    if needs_quoting {
        output.push('"');
    }
}

enum Data {
    None,
    Boolean(bool),
    I64(i64),
    U64(u64),
    F32(f32),
    F64(f64),
    I128(i128),
    U128(u128),
    Char(char),
    String(String),
}

impl fmt::Display for Data {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Data::None => write!(f, "null"),
            Data::Boolean(val) => write!(f, "{val}"),
            Data::I64(val) => write!(f, "{val}"),
            Data::U64(val) => write!(f, "{val}"),
            Data::F32(val) => write!(f, "{val}"),
            Data::F64(val) => write!(f, "{val}"),
            Data::I128(val) => write!(f, "{val}"),
            Data::U128(val) => write!(f, "{val}"),
            Data::Char(val) => write!(f, "{val}"),
            Data::String(val) => write!(f, "{val}"),
        }
    }
}

struct KeyValueSerializer<'a> {
    key: KeyString,
    separator: char,
    output: &'a mut BTreeMap<KeyString, Data>,
}

impl<'a> KeyValueSerializer<'a> {
    fn new(key: KeyString, separator: char, output: &'a mut BTreeMap<KeyString, Data>) -> Self {
        Self {
            key,
            separator,
            output,
        }
    }

    fn indexed(self) -> IndexedKeyValueSerializer<'a> {
        IndexedKeyValueSerializer {
            index: 0,
            ser: self,
        }
    }

    fn keyed(self) -> KeyedKeyValueSerializer<'a> {
        KeyedKeyValueSerializer {
            key: None,
            ser: self,
        }
    }

    fn descend(mut self, child: impl fmt::Display) -> Self {
        self.key = format!("{}{}{child}", self.key, self.separator).into();
        self
    }

    fn child(&mut self, child: impl fmt::Display) -> KeyValueSerializer<'_> {
        KeyValueSerializer {
            key: format!("{}{}{child}", self.key, self.separator).into(),
            separator: self.separator,
            output: self.output,
        }
    }

    #[allow(clippy::unnecessary_wraps)]
    fn process(self, data: Data) -> Result<(), EncodingError> {
        self.output.insert(self.key, data);
        Ok(())
    }
}

impl<'a> Serializer for KeyValueSerializer<'a> {
    type Ok = ();
    type Error = EncodingError;

    type SerializeSeq = IndexedKeyValueSerializer<'a>;
    type SerializeTuple = IndexedKeyValueSerializer<'a>;
    type SerializeTupleStruct = IndexedKeyValueSerializer<'a>;
    type SerializeTupleVariant = IndexedKeyValueSerializer<'a>;
    type SerializeMap = KeyedKeyValueSerializer<'a>;
    type SerializeStruct = Self;
    type SerializeStructVariant = Self;

    fn serialize_bool(self, v: bool) -> Result<Self::Ok, Self::Error> {
        self.process(Data::Boolean(v))
    }

    fn serialize_i8(self, v: i8) -> Result<Self::Ok, Self::Error> {
        self.process(Data::I64(i64::from(v)))
    }

    fn serialize_i16(self, v: i16) -> Result<Self::Ok, Self::Error> {
        self.process(Data::I64(i64::from(v)))
    }

    fn serialize_i32(self, v: i32) -> Result<Self::Ok, Self::Error> {
        self.process(Data::I64(i64::from(v)))
    }

    fn serialize_i64(self, v: i64) -> Result<Self::Ok, Self::Error> {
        self.process(Data::I64(v))
    }

    fn serialize_u8(self, v: u8) -> Result<Self::Ok, Self::Error> {
        self.process(Data::U64(u64::from(v)))
    }
    fn serialize_u16(self, v: u16) -> Result<Self::Ok, Self::Error> {
        self.process(Data::U64(u64::from(v)))
    }

    fn serialize_u32(self, v: u32) -> Result<Self::Ok, Self::Error> {
        self.process(Data::U64(u64::from(v)))
    }

    fn serialize_u64(self, v: u64) -> Result<Self::Ok, Self::Error> {
        self.process(Data::U64(v))
    }

    fn serialize_f32(self, v: f32) -> Result<Self::Ok, Self::Error> {
        self.process(Data::F32(v))
    }

    fn serialize_f64(self, v: f64) -> Result<Self::Ok, Self::Error> {
        self.process(Data::F64(v))
    }

    fn serialize_i128(self, v: i128) -> Result<Self::Ok, Self::Error> {
        self.process(Data::I128(v))
    }

    fn serialize_u128(self, v: u128) -> Result<Self::Ok, Self::Error> {
        self.process(Data::U128(v))
    }

    fn serialize_char(self, v: char) -> Result<Self::Ok, Self::Error> {
        self.process(Data::Char(v))
    }

    fn serialize_str(self, v: &str) -> Result<Self::Ok, Self::Error> {
        self.process(Data::String(v.to_owned()))
    }

    fn serialize_bytes(self, v: &[u8]) -> Result<Self::Ok, Self::Error> {
        self.process(Data::String(String::from_utf8_lossy(v).into_owned()))
    }

    fn serialize_none(self) -> Result<Self::Ok, Self::Error> {
        self.process(Data::None)
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<Self::Ok, Self::Error> {
        value.serialize(self)
    }

    fn serialize_unit(self) -> Result<Self::Ok, Self::Error> {
        self.process(Data::None)
    }

    fn serialize_unit_struct(self, name: &'static str) -> Result<Self::Ok, Self::Error> {
        self.descend(name).process(Data::None)
    }

    fn serialize_unit_variant(
        self,
        name: &'static str,
        _: u32,
        variant: &'static str,
    ) -> Result<Self::Ok, Self::Error> {
        self.descend(name).descend(variant).process(Data::None)
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        value: &T,
    ) -> Result<Self::Ok, Self::Error> {
        value.serialize(self.descend(name))
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        _: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<Self::Ok, Self::Error> {
        value.serialize(self.descend(name).descend(variant))
    }

    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
        Ok(self.indexed())
    }

    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, Self::Error> {
        Ok(self.indexed())
    }

    fn serialize_tuple_struct(
        self,
        name: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, Self::Error> {
        Ok(self.descend(name).indexed())
    }

    fn serialize_tuple_variant(
        self,
        name: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, Self::Error> {
        Ok(self.descend(name).descend(variant).indexed())
    }

    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
        Ok(self.keyed())
    }

    fn serialize_struct(
        self,
        name: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStruct, Self::Error> {
        Ok(self.descend(name))
    }

    fn serialize_struct_variant(
        self,
        name: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, Self::Error> {
        Ok(self.descend(name).descend(variant))
    }
}

impl SerializeStruct for KeyValueSerializer<'_> {
    type Ok = ();
    type Error = EncodingError;
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Self::Error> {
        value.serialize(self.child(key))
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(())
    }
}

impl SerializeStructVariant for KeyValueSerializer<'_> {
    type Ok = ();
    type Error = EncodingError;
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Self::Error> {
        value.serialize(self.child(key))
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(())
    }
}

struct IndexedKeyValueSerializer<'a> {
    index: usize,
    ser: KeyValueSerializer<'a>,
}

impl IndexedKeyValueSerializer<'_> {
    fn process<T: ?Sized + Serialize>(&mut self, data: &T) -> Result<(), EncodingError> {
        let key = self.index;
        self.index += 1;
        data.serialize(self.ser.child(key))
    }
}

impl SerializeTuple for IndexedKeyValueSerializer<'_> {
    type Ok = ();
    type Error = EncodingError;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Self::Error> {
        self.process(value)
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(())
    }
}

impl SerializeSeq for IndexedKeyValueSerializer<'_> {
    type Ok = ();
    type Error = EncodingError;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Self::Error> {
        self.process(value)
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(())
    }
}

impl SerializeTupleStruct for IndexedKeyValueSerializer<'_> {
    type Ok = ();
    type Error = EncodingError;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Self::Error> {
        self.process(value)
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(())
    }
}

impl SerializeTupleVariant for IndexedKeyValueSerializer<'_> {
    type Ok = ();
    type Error = EncodingError;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Self::Error> {
        self.process(value)
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(())
    }
}

struct KeyedKeyValueSerializer<'a> {
    key: Option<String>,
    ser: KeyValueSerializer<'a>,
}

impl SerializeMap for KeyedKeyValueSerializer<'_> {
    type Ok = ();
    type Error = EncodingError;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), Self::Error> {
        use serde_json::{Value, to_value};
        match to_value(key) {
            Ok(Value::String(key)) => {
                self.key = Some(key);
                Ok(())
            }
            _ => Err(EncodingError::KeyNotString),
        }
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Self::Error> {
        let key = self.key.take().expect("Key must be present.");
        value.serialize(self.ser.child(key))
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde::Serialize;
    use serde_json::{Value, json};

    use super::*;
    use crate::btreemap;

    #[test]
    fn single_element() {
        assert_eq!(
            &to_string::<Value>(
                &btreemap! {
                    "lvl" => "info"
                },
                &[],
                "=",
                " ",
                true
            )
            .unwrap(),
            "lvl=info"
        );
    }

    #[test]
    fn multiple_elements() {
        assert_eq!(
            &to_string::<Value>(
                &btreemap! {
                    "lvl" => "info",
                    "log_id" => 12345
                },
                &[],
                "=",
                " ",
                true
            )
            .unwrap(),
            "log_id=12345 lvl=info"
        );
    }

    #[test]
    fn string_with_spaces() {
        assert_eq!(
            &to_string::<Value>(
                &btreemap! {
                    "lvl" => "info",
                    "msg" => "This is a log message"
                },
                &[],
                "=",
                " ",
                true
            )
            .unwrap(),
            r#"lvl=info msg="This is a log message""#
        );
    }

    #[test]
    fn string_with_quotes() {
        assert_eq!(
            &to_string::<Value>(
                &btreemap! {
                    "lvl" => "info",
                    "msg" => "{\"key\":\"value\"}"
                },
                &[],
                "=",
                " ",
                true
            )
            .unwrap(),
            r#"lvl=info msg="{\"key\":\"value\"}""#
        );
    }

    #[test]
    fn string_with_equal_sign() {
        assert_eq!(
            &to_string::<Value>(
                &btreemap! {
                    "lvl" => "info",
                    "msg" => "="
                },
                &[],
                "=",
                " ",
                true
            )
            .unwrap(),
            r#"lvl=info msg="=""#
        );
    }

    #[test]
    fn flatten_boolean() {
        assert_eq!(
            &to_string::<Value>(
                &btreemap! {
                    "beta" => true,
                    "prod" => false,
                    "lvl" => "info",
                    "msg" => "This is a log message",
                },
                &[],
                "=",
                " ",
                true
            )
            .unwrap(),
            r#"beta lvl=info msg="This is a log message""#
        );
    }

    #[test]
    fn dont_flatten_boolean() {
        assert_eq!(
            &to_string::<Value>(
                &btreemap! {
                    "beta" => true,
                    "prod" => false,
                    "lvl" => "info",
                    "msg" => "This is a log message",
                },
                &[],
                "=",
                " ",
                false
            )
            .unwrap(),
            r#"beta=true lvl=info msg="This is a log message" prod=false"#
        );
    }

    #[test]
    fn other_delimiters() {
        assert_eq!(
            &to_string::<Value>(
                &btreemap! {
                    "tag_a" => "val_a",
                    "tag_b" => "val_b",
                    "tag_c" => true,
                },
                &[],
                ":",
                ",",
                true
            )
            .unwrap(),
            "tag_a:val_a,tag_b:val_b,tag_c"
        );
    }

    #[test]
    fn string_with_characters_to_escape() {
        assert_eq!(
            &to_string::<Value>(
                &btreemap! {
                    "lvl" => "info",
                    "msg" => r#"payload: {"code": 200}\n"#,
                    "another_field" => "some\nfield\\and things",
                    "space key" => "foo"
                },
                &[],
                "=",
                " ",
                true
            )
            .unwrap(),
            r#"another_field="some\\nfield\\and things" lvl=info msg="payload: {\"code\": 200}\\n" "space key"=foo"#
        );
    }

    #[test]
    fn nested_fields() {
        assert_eq!(
            &to_string::<Value>(
                &btreemap! {
                    "log" => json!({
                        "file": {
                            "path": "encode_key_value.rs"
                        },
                    }),
                    "agent" => json!({
                        "name": "vector",
                        "id": 1234
                    }),
                    "network" => json!({
                        "ip": [127, 0, 0, 1],
                        "proto": "tcp"
                    }),
                    "event" => "log"
                },
                &[],
                "=",
                " ",
                true
            )
            .unwrap(),
            "agent.id=1234 agent.name=vector event=log log.file.path=encode_key_value.rs network.ip.0=127 network.ip.1=0 network.ip.2=0 network.ip.3=1 network.proto=tcp"
        );
    }

    #[test]
    fn fields_ordering() {
        assert_eq!(
            &to_string::<Value>(
                &btreemap! {
                    "disabled" => false,
                    "lvl" => "info",
                    "msg" => "This is a log message",
                    "log_id" => 12345,
                    "ready" => true,
                },
                &["disabled", "lvl", "absent", "ready", "msg"].map(KeyString::from),
                "=",
                " ",
                true
            )
            .unwrap(),
            r#"lvl=info ready msg="This is a log message" log_id=12345"#
        );
    }

    #[test]
    fn nested_fields_ordering() {
        assert_eq!(
            &to_string::<Value>(
                &btreemap! {
                    "log" => json!({
                        "file": {
                            "path": "encode_key_value.rs"
                        },
                    }),
                    "agent" => json!({
                        "name": "vector",
                    }),
                    "event" => "log"
                },
                &[
                    KeyString::from("event"),
                    KeyString::from("log.file.path"),
                    KeyString::from("agent.name"),
                ],
                "=",
                " ",
                true
            )
            .unwrap(),
            "event=log log.file.path=encode_key_value.rs agent.name=vector"
        );
    }

    #[test]
    fn non_string_keys() {
        #[derive(Serialize)]
        struct IntegerMap(BTreeMap<i32, String>);

        assert!(
            &to_string::<IntegerMap>(
                &btreemap! {
                    "inner_map" => IntegerMap(btreemap!{
                        0 => "Hello",
                        1 => "World"
                    })
                },
                &[],
                "=",
                " ",
                true
            )
            .is_err()
        );
    }

    #[test]
    fn preserves_rust_scalar_values_in_struct_fields() {
        #[derive(Serialize)]
        struct Metrics {
            signed: (i8, i16, i32, i128),
            unsigned: (u8, u16, u32, u128),
            ratios: (f32, f64),
            separator: char,
        }

        let key = KeyString::from("metric");
        let metrics = Metrics {
            signed: (i8::MIN, i16::MIN, i32::MIN, i128::MIN),
            unsigned: (u8::MAX, u16::MAX, u32::MAX, u128::MAX),
            ratios: (0.1, 0.123_456_789_012_345),
            separator: '=',
        };

        assert_eq!(
            to_string([(&key, &metrics)], &[], "=", " ", true).unwrap(),
            concat!(
                "metric.Metrics.ratios.0=0.1 metric.Metrics.ratios.1=0.123456789012345 ",
                r#"metric.Metrics.separator="=" "#,
                "metric.Metrics.signed.0=-128 metric.Metrics.signed.1=-32768 ",
                "metric.Metrics.signed.2=-2147483648 ",
                "metric.Metrics.signed.3=-170141183460469231731687303715884105728 ",
                "metric.Metrics.unsigned.0=255 metric.Metrics.unsigned.1=65535 ",
                "metric.Metrics.unsigned.2=4294967295 ",
                "metric.Metrics.unsigned.3=340282366920938463463374607431768211455",
            )
        );
    }

    #[test]
    fn flattens_enum_variants_with_named_and_indexed_fields() {
        #[derive(Serialize)]
        struct Delay(u16, u16);

        #[derive(Serialize)]
        enum Event {
            Idle,
            Retry(Delay),
            Position(i16, i16),
            Started {
                attempt: Option<u16>,
                note: Option<&'static str>,
            },
        }

        let key = KeyString::from("event");
        let events = [
            Event::Idle,
            Event::Retry(Delay(1, 8)),
            Event::Position(-3, 5),
            Event::Started {
                attempt: Some(2),
                note: None,
            },
        ];

        assert_eq!(
            to_string([(&key, &events)], &[], "=", " ", true).unwrap(),
            concat!(
                "event.0.Event.Idle=null ",
                "event.1.Event.Retry.Delay.0=1 event.1.Event.Retry.Delay.1=8 ",
                "event.2.Event.Position.0=-3 event.2.Event.Position.1=5 ",
                "event.3.Event.Started.attempt=2 event.3.Event.Started.note=null",
            )
        );
    }

    #[test]
    fn propagates_custom_serialization_errors() {
        struct InvalidField;

        impl Serialize for InvalidField {
            fn serialize<S: Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("invalid field"))
            }
        }

        let key = KeyString::from("field");
        let error = to_string([(&key, &InvalidField)], &[], "=", " ", true).unwrap_err();

        assert!(matches!(error, EncodingError::Other { msg } if msg == "invalid field"));
    }
}
