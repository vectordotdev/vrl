use crate::compiler::prelude::*;
use crate::stdlib::json_utils::json_type_def::json_type_def;

fn parse_msgpack(value: Value) -> Resolved {
    let bytes = value.try_bytes()?;
    let parsed: Value = rmp_serde::from_slice(bytes.as_ref())
        .map_err(|e| format!("unable to parse msgpack: {e}"))?;
    Ok(parsed)
}

#[derive(Clone, Copy, Debug)]
pub struct ParseMsgpack;

impl Function for ParseMsgpack {
    fn identifier(&self) -> &'static str {
        "parse_msgpack"
    }

    fn description(&self) -> &'static str {
        "Parses the `value` as [MessagePack](https://msgpack.org)."
    }

    fn category(&self) -> &'static str {
        Category::Parse.as_ref()
    }

    fn internal_failure_reasons(&self) -> &'static [&'static str] {
        &["`value` is not a valid MessagePack-formatted payload."]
    }

    fn return_kind(&self) -> u16 {
        kind::BOOLEAN
            | kind::INTEGER
            | kind::FLOAT
            | kind::BYTES
            | kind::OBJECT
            | kind::ARRAY
            | kind::NULL
    }

    fn notices(&self) -> &'static [&'static str] {
        &["Only MessagePack types that map onto VRL types are returned."]
    }

    fn examples(&self) -> &'static [Example] {
        &[
            example! {
                title: "Parse MessagePack",
                source: r#"parse_msgpack!(decode_base64!("gaVmaWVsZKV2YWx1ZQ=="))"#,
                result: Ok(r#"{ "field": "value" }"#),
            },
            example! {
                title: "array",
                source: r#"parse_msgpack!(decode_base64!("ksMA"))"#,
                result: Ok("[true, 0]"),
            },
            example! {
                title: "string",
                source: r#"parse_msgpack!(decode_base64!("pWhlbGxv"))"#,
                result: Ok("hello"),
            },
            example! {
                title: "integer",
                source: r#"parse_msgpack!(decode_base64!("Kg=="))"#,
                result: Ok("42"),
            },
            example! {
                title: "boolean",
                source: r#"parse_msgpack!(decode_base64!("wg=="))"#,
                result: Ok("false"),
            },
        ]
    }

    fn compile(
        &self,
        _state: &state::TypeState,
        _ctx: &mut FunctionCompileContext,
        arguments: ArgumentList,
    ) -> Compiled {
        let value = arguments.required("value");
        Ok(ParseMsgpackFn { value }.into())
    }

    fn parameters(&self) -> &'static [Parameter] {
        const PARAMETERS: &[Parameter] = &[Parameter::required(
            "value",
            kind::BYTES,
            "The MessagePack payload to parse.",
        )];
        PARAMETERS
    }
}

#[derive(Debug, Clone)]
struct ParseMsgpackFn {
    value: Box<dyn Expression>,
}

impl FunctionExpression for ParseMsgpackFn {
    fn resolve(&self, ctx: &mut Context) -> Resolved {
        let value = self.value.resolve(ctx)?;
        parse_msgpack(value)
    }

    fn type_def(&self, _: &state::TypeState) -> TypeDef {
        json_type_def()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value;

    test_function![
        parse_msgpack => ParseMsgpack;

        parses_object {
            args: func_args![ value: value!(b"\x81\xa5field\xa5value".as_slice()) ],
            want: Ok(value!({ field: "value" })),
            tdef: json_type_def(),
        }

        parses_nested {
            args: func_args![ value: value!(
                b"\x81\xa6object\x84\xa6string\xa5value\xa6number\x2a\xa5array\x92\xa5hello\xa5world\xa7boolean\xc2".as_slice()
            ) ],
            want: Ok(value!({ object: { string: "value", number: 42, array: ["hello", "world"], boolean: false } })),
            tdef: json_type_def(),
        }

        parses_float {
            args: func_args![ value: value!(b"\xcb\x40\x45\x10\xa3\xd7\x0a\x3d\x71".as_slice()) ],
            want: Ok(value!(42.13)),
            tdef: json_type_def(),
        }

        parses_binary {
            args: func_args![ value: value!(b"\xc4\x02\x01\x02".as_slice()) ],
            want: Ok(value!(b"\x01\x02".as_slice())),
            tdef: json_type_def(),
        }

        invalid {
            args: func_args![ value: value!(b"\xc1".as_slice()) ],
            want: Err("unable to parse msgpack: wrong msgpack marker Reserved"),
            tdef: json_type_def(),
        }
    ];

    #[test]
    fn roundtrips_with_serialization() {
        let original = value!({ a: 1, b: [true, null, "x"], c: { d: 1.5 } });
        let bytes = rmp_serde::to_vec_named(&original).unwrap();
        assert_eq!(
            parse_msgpack(Value::from(bytes::Bytes::from(bytes))).unwrap(),
            original
        );
    }
}
