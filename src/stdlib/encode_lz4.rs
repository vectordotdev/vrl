use crate::compiler::prelude::*;
use lz4rip::block::{Profile, get_maximum_output_size};

static DEFAULT_PREPEND_SIZE: Value = Value::Boolean(true);

const PARAMETERS: &[Parameter] = &[
    Parameter::required("value", kind::BYTES, "The string to encode."),
    Parameter::optional(
        "prepend_size",
        kind::BOOLEAN,
        "Whether to prepend the original size to the compressed data.",
    )
    .default(&DEFAULT_PREPEND_SIZE),
];

fn encode_lz4(value: Value, prepend_size: bool) -> Resolved {
    let value = value.try_bytes()?;
    // One buffer for the prefix and the block, so that a large value is never held compressed twice.
    let start = if prepend_size { size_of::<u32>() } else { 0 };
    let mut encoded = vec![0; start + get_maximum_output_size(value.len())];
    if prepend_size {
        let size = u32::try_from(value.len()).map_err(|_| "value is too large for a u32 size")?;
        encoded[..start].copy_from_slice(&size.to_le_bytes());
    }
    // `Standard` writes about as many bytes as `lz4_flex` did. `Fast` takes less time but writes more.
    let len = Profile::Standard
        .compress_into(&value, &mut encoded[start..])
        .map_err(|e| format!("unable to encode value with lz4: {e}"))?;
    encoded.truncate(start + len);
    encoded.shrink_to_fit();
    Ok(Value::Bytes(encoded.into()))
}

#[derive(Clone, Copy, Debug)]
pub struct EncodeLz4;

impl Function for EncodeLz4 {
    fn identifier(&self) -> &'static str {
        "encode_lz4"
    }

    fn description(&self) -> &'static str {
        indoc! {"
            Encodes the `value` to [Lz4](https://lz4.github.io/lz4/). This function compresses the
            input string into an lz4 block. If `prepend_size` is set to `true`, it prepends the
            original uncompressed size to the compressed data. This is useful for some
            implementations of lz4 that require the original size to be known before decoding.
        "}
    }

    fn category(&self) -> &'static str {
        Category::Codec.as_ref()
    }

    fn return_kind(&self) -> u16 {
        kind::BYTES
    }

    fn examples(&self) -> &'static [Example] {
        &[example! {
            title: "Encode to Lz4",
            source: r#"encode_base64(encode_lz4!("The quick brown fox jumps over 13 lazy dogs.", true))"#,
            result: Ok("LAAAAPAdVGhlIHF1aWNrIGJyb3duIGZveCBqdW1wcyBvdmVyIDEzIGxhenkgZG9ncy4="),
        }]
    }

    fn compile(
        &self,
        _state: &state::TypeState,
        _ctx: &mut FunctionCompileContext,
        arguments: ArgumentList,
    ) -> Compiled {
        let value = arguments.required("value");
        let prepend_size = arguments.optional("prepend_size");

        Ok(EncodeLz4Fn {
            value,
            prepend_size,
        }
        .into())
    }

    fn parameters(&self) -> &'static [Parameter] {
        PARAMETERS
    }
}

#[derive(Clone, Debug)]
struct EncodeLz4Fn {
    value: Box<dyn Expression>,
    prepend_size: Option<Box<dyn Expression>>,
}

impl FunctionExpression for EncodeLz4Fn {
    fn resolve(&self, ctx: &mut Context) -> Resolved {
        let value = self.value.resolve(ctx)?;
        let prepend_size = self
            .prepend_size
            .map_resolve_with_default(ctx, || DEFAULT_PREPEND_SIZE.clone())?
            .try_boolean()?;

        encode_lz4(value, prepend_size)
    }

    fn type_def(&self, _state: &state::TypeState) -> TypeDef {
        // Always fallible due to the possibility of decoding errors that VRL can't detect
        TypeDef::bytes().fallible()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::value;
    use nom::AsBytes;

    fn decode_base64(text: &str) -> Vec<u8> {
        base64_simd::STANDARD
            .decode_to_vec(text)
            .expect("Cannot decode from Base64")
    }

    test_function![
        encode_lz4 => EncodeLz4;

        success {
            args: func_args![value: value!("The quick brown fox jumps over 13 lazy dogs."), prepend_size: value!(true)],
            want: Ok(value!(decode_base64("LAAAAPAdVGhlIHF1aWNrIGJyb3duIGZveCBqdW1wcyBvdmVyIDEzIGxhenkgZG9ncy4=").as_bytes())),
            tdef: TypeDef::bytes().fallible(),
        }

        success_without_size {
            args: func_args![value: value!("The quick brown fox jumps over 13 lazy dogs."), prepend_size: value!(false)],
            want: Ok(value!(decode_base64("8B1UaGUgcXVpY2sgYnJvd24gZm94IGp1bXBzIG92ZXIgMTMgbGF6eSBkb2dzLg==").as_bytes())),
            tdef: TypeDef::bytes().fallible(),
        }
    ];
}
