use crate::compiler::prelude::*;

fn encode_msgpack(value: &Value) -> Resolved {
    rmp_serde::to_vec_named(value)
        .map(|bytes| Value::from(bytes::Bytes::from(bytes)))
        .map_err(|e| format!("unable to encode msgpack: {e}").into())
}

#[derive(Clone, Copy, Debug)]
pub struct EncodeMsgpack;

impl Function for EncodeMsgpack {
    fn identifier(&self) -> &'static str {
        "encode_msgpack"
    }

    fn description(&self) -> &'static str {
        "Encodes the `value` to [MessagePack](https://msgpack.org)."
    }

    fn category(&self) -> &'static str {
        Category::Codec.as_ref()
    }

    fn internal_failure_reasons(&self) -> &'static [&'static str] {
        &["`value` cannot be encoded as MessagePack."]
    }

    fn return_kind(&self) -> u16 {
        kind::BYTES
    }

    fn notices(&self) -> &'static [&'static str] {
        &[
            "Bytes, timestamps and regular expressions are encoded as MessagePack strings, mirroring `encode_json`.",
        ]
    }

    fn parameters(&self) -> &'static [Parameter] {
        const PARAMETERS: &[Parameter] = &[Parameter::required(
            "value",
            kind::ANY,
            "The value to convert to MessagePack.",
        )];
        PARAMETERS
    }

    fn compile(
        &self,
        _state: &state::TypeState,
        _ctx: &mut FunctionCompileContext,
        arguments: ArgumentList,
    ) -> Compiled {
        let value = arguments.required("value");
        Ok(EncodeMsgpackFn { value }.into())
    }

    fn examples(&self) -> &'static [Example] {
        &[
            example! {
                title: "Encode object to MessagePack",
                source: r#"encode_base64(encode_msgpack({"field": "value"}))"#,
                result: Ok("gaVmaWVsZKV2YWx1ZQ=="),
            },
            example! {
                title: "Encode array to MessagePack",
                source: r"encode_base64(encode_msgpack([true, 0]))",
                result: Ok("ksMA"),
            },
        ]
    }
}

#[derive(Clone, Debug)]
struct EncodeMsgpackFn {
    value: Box<dyn Expression>,
}

impl FunctionExpression for EncodeMsgpackFn {
    fn resolve(&self, ctx: &mut Context) -> Resolved {
        let value = self.value.resolve(ctx)?;
        encode_msgpack(&value)
    }

    fn type_def(&self, _: &state::TypeState) -> TypeDef {
        TypeDef::bytes().fallible()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value;

    test_function![
        encode_msgpack => EncodeMsgpack;

        object {
            args: func_args![ value: value!({ field: "value" }) ],
            want: Ok(value!(b"\x81\xa5field\xa5value".as_slice())),
            tdef: TypeDef::bytes().fallible(),
        }

        array {
            args: func_args![ value: value!([true, 0]) ],
            want: Ok(value!(b"\x92\xc3\x00".as_slice())),
            tdef: TypeDef::bytes().fallible(),
        }

        null {
            args: func_args![ value: value!(null) ],
            want: Ok(value!(b"\xc0".as_slice())),
            tdef: TypeDef::bytes().fallible(),
        }
    ];
}
