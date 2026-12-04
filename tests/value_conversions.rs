#![cfg(feature = "compiler")]

use std::borrow::Cow;

use bytes::Bytes;
use chrono::{TimeZone, Utc};
use regex::Regex;
use vrl::compiler::{state::TypeState, value::ValueError};
use vrl::value::{Kind, ObjectMap, Value};

#[test]
fn conversions_are_available_without_importing_a_trait() {
    assert_eq!(Value::from(42).try_integer(), Ok(42));
    assert_eq!(Value::from_f64_or_zero(1.5).try_float(), Ok(1.5));
    assert_eq!(Value::from(true).try_boolean(), Ok(true));
    assert_eq!(Value::Null.try_null(), Ok(()));

    let timestamp = Utc.timestamp_opt(1_234, 0).unwrap();
    assert_eq!(Value::Timestamp(timestamp).try_timestamp(), Ok(timestamp));

    let regex = Regex::new("^hello$").unwrap();
    assert_eq!(
        Value::Regex(regex.clone().into()).try_regex(),
        Ok(regex.into())
    );

    let array = vec![Value::from(42), Value::Null];
    assert_eq!(Value::Array(array.clone()).try_array(), Ok(array));

    let object = ObjectMap::from([("answer".into(), Value::from(42))]);
    assert_eq!(Value::Object(object.clone()).try_object(), Ok(object));
}

#[test]
fn bytes_accept_both_string_representations() {
    let bytes = Bytes::from_static(b"hello\xff");
    assert_eq!(Value::Bytes(bytes.clone()).try_bytes(), Ok(bytes));
    assert_eq!(
        Value::String("hello".into()).try_bytes(),
        Ok(Bytes::from_static(b"hello"))
    );
    assert_eq!(
        Value::Null.try_bytes(),
        Err(ValueError::Expected {
            got: Kind::null(),
            expected: Kind::bytes(),
        })
    );
}

#[test]
fn extraction_stays_strict_while_numeric_coercion_casts() {
    let float = Value::from_f64_or_zero(-3.75);
    assert_eq!(
        float.clone().try_integer(),
        Err(ValueError::Expected {
            got: Kind::float(),
            expected: Kind::integer(),
        })
    );
    assert_eq!(float.try_into_i64(), Ok(-3));
    assert_eq!(float.try_into_f64(), Ok(-3.75));

    let integer = Value::from(42);
    assert_eq!(
        integer.clone().try_float(),
        Err(ValueError::Expected {
            got: Kind::integer(),
            expected: Kind::float(),
        })
    );
    assert_eq!(integer.try_into_i64(), Ok(42));
    assert_eq!(integer.try_into_f64(), Ok(42.0));
    assert_eq!(
        Value::from("42").try_into_i64(),
        Err(ValueError::Coerce(Kind::bytes(), Kind::integer()))
    );
}

#[test]
fn lossy_text_borrows_valid_utf8_and_replaces_invalid_bytes() {
    for value in [Value::from("hello"), Value::String("hello".into())] {
        assert!(matches!(
            value.try_bytes_utf8_lossy(),
            Ok(Cow::Borrowed("hello"))
        ));
    }

    let invalid = Value::Bytes(Bytes::from_static(b"hello\xff"));
    assert_eq!(invalid.try_bytes_utf8_lossy().unwrap(), "hello\u{fffd}");
    assert_eq!(
        Value::Null.try_bytes_utf8_lossy(),
        Err(ValueError::Expected {
            got: Kind::null(),
            expected: Kind::bytes(),
        })
    );
}

#[test]
fn values_convert_to_constant_expressions_without_a_trait_import() {
    let value = Value::Array(vec![Value::from(42), Value::Null]);
    let expression = value.clone().into_expression();
    assert_eq!(
        expression.resolve_constant(&TypeState::default()),
        Some(value)
    );
}

#[test]
fn existing_qualified_calls_and_generic_bounds_remain_supported() {
    fn bytes<T: vrl::compiler::value::VrlValueConvert>(value: T) -> Result<Bytes, ValueError> {
        value.try_bytes()
    }

    assert_eq!(
        bytes(Value::from("hello")),
        Ok(Bytes::from_static(b"hello"))
    );
    assert_eq!(
        vrl::compiler::value::VrlValueConvert::try_into_i64(&Value::from_f64_or_zero(3.75)),
        Ok(3)
    );
    assert_eq!(
        vrl::compiler::value::VrlValueConvert::try_boolean(Value::Null),
        Err(ValueError::Expected {
            got: Kind::null(),
            expected: Kind::boolean(),
        })
    );
}
