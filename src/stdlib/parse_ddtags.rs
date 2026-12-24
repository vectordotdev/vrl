use crate::compiler::prelude::*;
use crate::value::ObjectMapEntry;
use std::collections::BTreeMap;

static DEFAULT_MULTIVALUE: Value = Value::Boolean(true);

const PARAMETERS: &[Parameter] = &[
    Parameter::required(
        "value",
        kind::BYTES,
        "The Datadog tag string to parse (comma-separated key:value pairs).",
    ),
    Parameter::optional(
        "multivalue",
        kind::BOOLEAN,
        "If true (default), all values are wrapped in arrays to support duplicate keys. If false, the first value for each key wins.",
    )
    .default(&DEFAULT_MULTIVALUE),
    Parameter::optional(
        "only",
        kind::ARRAY,
        "A literal array of tag keys to keep, each a string literal. All other tags are skipped. Keys match regardless of ASCII case, and the result uses the spelling given here. If omitted, all tags are kept.",
    ),
];

/// Yields `(key, value)` pairs, skipping empty segments and empty keys. Standalone keys have no value.
/// Splits on the first colon only, so values may contain colons (URLs, ARNs).
fn iter_tags(input: &str) -> impl Iterator<Item = (&str, Option<&str>)> {
    input.split(',').filter_map(|segment| {
        let segment = segment.trim();
        let (key, value) = match segment.split_once(':') {
            Some((key, value)) => (key.trim(), Some(value.trim())),
            None => (segment, None),
        };
        (!key.is_empty()).then_some((key, value))
    })
}

fn tag_value(value: Option<&str>) -> Value {
    value.map_or(Value::Boolean(true), Value::from)
}

/// Returns the key to store the tag under, or `None` if `only` excludes it.
fn output_key<'a>(key: &'a str, only: Option<&'a [KeyString]>) -> Option<&'a str> {
    match only {
        None => Some(key),
        Some(only) => only
            .iter()
            .map(AsRef::as_ref)
            .find(|allowed: &&str| allowed.eq_ignore_ascii_case(key)),
    }
}

fn collect_multivalue(input: &str, only: Option<&[KeyString]>) -> Value {
    let mut map: BTreeMap<KeyString, Vec<Value>> = BTreeMap::new();
    for (key, value) in iter_tags(input) {
        if let Some(key) = output_key(key, only) {
            map.entry(KeyString::from(key))
                .or_default()
                .push(tag_value(value));
        }
    }
    Value::Object(map.into_iter().map(|(k, v)| (k, Value::Array(v))).collect())
}

fn collect_single_value(input: &str, only: Option<&[KeyString]>) -> Value {
    let mut map = ObjectMap::new();
    let mut remaining = only.map_or(usize::MAX, <[_]>::len);
    for (key, value) in iter_tags(input) {
        let Some(key) = output_key(key, only) else {
            continue;
        };
        if let ObjectMapEntry::Vacant(entry) = map.entry(KeyString::from(key)) {
            entry.insert(tag_value(value));
            remaining -= 1;
            // The first value wins, so later tags cannot change the result.
            if remaining == 0 {
                break;
            }
        }
    }
    Value::Object(map)
}

fn parse_ddtags(value: &Value, multivalue: Value, only: Option<&[KeyString]>) -> Resolved {
    let input = value.try_bytes_utf8_lossy()?;
    Ok(if multivalue.try_boolean()? {
        collect_multivalue(&input, only)
    } else {
        collect_single_value(&input, only)
    })
}

/// Resolves the `only` items at compile time, dropping repeats that differ only by ASCII case.
fn resolve_only(items: Vec<expression::Expr>) -> Result<Vec<KeyString>, function::Error> {
    let mut only: Vec<KeyString> = Vec::with_capacity(items.len());
    for expr in items {
        // Only literals: a variable's compile-time value can be stale by the time the call runs.
        let expression::Expr::Literal(literal) = &expr else {
            return Err(function::Error::ExpectedStaticExpression {
                keyword: "only",
                expr: Box::new(expr),
            });
        };
        let value = literal.to_value();
        let Ok(key) = value.try_bytes_utf8_lossy().map(KeyString::from) else {
            return Err(function::Error::InvalidArgument {
                keyword: "only",
                value,
                error: "expected a string value",
            });
        };
        if !only.iter().any(|seen| seen.eq_ignore_ascii_case(&key)) {
            only.push(key);
        }
    }
    Ok(only)
}

#[derive(Clone, Copy, Debug)]
pub struct ParseDdtags;

impl Function for ParseDdtags {
    fn identifier(&self) -> &'static str {
        "parse_ddtags"
    }

    fn description(&self) -> &'static str {
        indoc! {r#"
            Parses the `value` as a Datadog tag string: comma-separated `key:value` pairs
            such as `"env:prod,host:server1,host:server2"`.

            When `multivalue` is `true` (the default), every value is wrapped in an array so
            that duplicate keys are preserved. When `multivalue` is `false`, the first
            value for each key wins and values are stored as plain strings.

            Use `only` to keep just the tags you need. This is cheaper than parsing every
            tag, particularly when using `multivalue: false`, where parsing stops as soon as every
            listed key has been found.
        "#}
    }

    fn category(&self) -> &'static str {
        Category::Parse.as_ref()
    }

    fn return_kind(&self) -> u16 {
        kind::OBJECT
    }

    fn return_rules(&self) -> &'static [&'static str] {
        &[
            "When `multivalue` is `true`, returns an object mapping each key to an array of strings (or booleans for standalone keys).",
            "When `multivalue` is `false`, returns an object mapping each key to a single string (or boolean). Duplicate keys are resolved in favor of the first occurrence.",
        ]
    }

    fn notices(&self) -> &'static [&'static str] {
        &[indoc! {"
            Tags without a colon become standalone keys with a boolean `true` value.
            Only the first colon separates the key from the value, so values can contain
            colons. Whitespace around keys and values is trimmed. Empty segments from
            leading, trailing, or consecutive commas are ignored.
        "}]
    }

    fn parameters(&self) -> &'static [Parameter] {
        PARAMETERS
    }

    fn examples(&self) -> &'static [Example] {
        &[
            example! {
                title: "Parse Datadog tags (multivalue, default)",
                source: r#"parse_ddtags("env:prod,host:server1")"#,
                result: Ok(r#"{"env": ["prod"], "host": ["server1"]}"#),
            },
            example! {
                title: "Parse Datadog tags with duplicate keys",
                source: r#"parse_ddtags("env:prod,host:a,host:b")"#,
                result: Ok(r#"{"env": ["prod"], "host": ["a", "b"]}"#),
            },
            example! {
                title: "Parse Datadog tags (single-value mode)",
                source: r#"parse_ddtags("env:prod,host:a,host:b", multivalue: false)"#,
                result: Ok(r#"{"env": "prod", "host": "a"}"#),
            },
            example! {
                title: "Standalone keys and colons in values",
                source: r#"parse_ddtags("novalue,url:https://example.com:8080/path", multivalue: false)"#,
                result: Ok(r#"{"novalue": true, "url": "https://example.com:8080/path"}"#),
            },
            example! {
                title: "Keep only some tags",
                source: r#"parse_ddtags("env:prod,host:a,service:web,host:b", only: ["env", "host"])"#,
                result: Ok(r#"{"env": ["prod"], "host": ["a", "b"]}"#),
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
        let multivalue = arguments.optional("multivalue");

        let only = arguments
            .optional_array("only")?
            .map(resolve_only)
            .transpose()?;

        Ok(ParseDdtagsFn {
            value,
            multivalue,
            only,
        }
        .into())
    }
}

#[derive(Debug, Clone)]
struct ParseDdtagsFn {
    value: Box<dyn Expression>,
    multivalue: Option<Box<dyn Expression>>,
    only: Option<Vec<KeyString>>,
}

impl FunctionExpression for ParseDdtagsFn {
    fn resolve(&self, ctx: &mut Context) -> Resolved {
        let value = self.value.resolve(ctx)?;
        let multivalue = self
            .multivalue
            .map_resolve_with_default(ctx, || DEFAULT_MULTIVALUE.clone())?;
        parse_ddtags(&value, multivalue, self.only.as_deref())
    }

    fn type_def(&self, _: &state::TypeState) -> TypeDef {
        type_def()
    }
}

// `multivalue` may be dynamic, so the type covers both the plain and the array form.
fn type_def() -> TypeDef {
    let scalar = Kind::bytes() | Kind::boolean();
    TypeDef::object(Collection::from_unknown(
        scalar.clone() | Kind::array(Collection::from_unknown(scalar)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value;

    test_function![
        parse_ddtags => ParseDdtags;

        basic_multivalue {
            args: func_args![value: "env:prod,host:server1"],
            want: Ok(value!({"env": ["prod"], "host": ["server1"]})),
            tdef: type_def(),
        }

        duplicate_keys_multivalue {
            args: func_args![value: "env:prod,host:a,host:b"],
            want: Ok(value!({"env": ["prod"], "host": ["a", "b"]})),
            tdef: type_def(),
        }

        duplicate_keys_single_value_first_wins {
            args: func_args![value: "env:prod,host:a,host:b", multivalue: false],
            want: Ok(value!({"env": "prod", "host": "a"})),
            tdef: type_def(),
        }

        standalone_key_multivalue {
            args: func_args![value: "env:prod,standalone"],
            want: Ok(value!({"env": ["prod"], "standalone": [true]})),
            tdef: type_def(),
        }

        standalone_key_single_value {
            args: func_args![value: "env:prod,standalone", multivalue: false],
            want: Ok(value!({"env": "prod", "standalone": true})),
            tdef: type_def(),
        }

        empty_input {
            args: func_args![value: ""],
            want: Ok(value!({})),
            tdef: type_def(),
        }

        whitespace_trimming {
            args: func_args![value: " env : prod , host : server1 ", multivalue: false],
            want: Ok(value!({"env": "prod", "host": "server1"})),
            tdef: type_def(),
        }

        multiple_colons_in_value {
            args: func_args![value: "url:http://example.com:8080/path", multivalue: false],
            want: Ok(value!({"url": "http://example.com:8080/path"})),
            tdef: type_def(),
        }

        trailing_and_leading_commas {
            args: func_args![value: ",env:prod,,host:a,", multivalue: false],
            want: Ok(value!({"env": "prod", "host": "a"})),
            tdef: type_def(),
        }

        empty_key_skipped {
            args: func_args![value: ":value,env:prod", multivalue: false],
            want: Ok(value!({"env": "prod"})),
            tdef: type_def(),
        }

        realistic_ddtags {
            args: func_args![value: "env:prod,host:server1,region:us-east-1,service:web,version:1.2.3,host:server2,team:platform"],
            want: Ok(value!({
                "env": ["prod"],
                "host": ["server1", "server2"],
                "region": ["us-east-1"],
                "service": ["web"],
                "team": ["platform"],
                "version": ["1.2.3"],
            })),
            tdef: type_def(),
        }

        only_multivalue_keeps_late_duplicates {
            args: func_args![value: "host:a,env:prod,team:x,host:b", only: value!(["host", "env"])],
            want: Ok(value!({"env": ["prod"], "host": ["a", "b"]})),
            tdef: type_def(),
        }

        only_single_value_first_wins {
            args: func_args![value: "team:x,host:a,host:b,env:prod,env:dev", multivalue: false, only: value!(["host", "env"])],
            want: Ok(value!({"env": "prod", "host": "a"})),
            tdef: type_def(),
        }

        only_missing_key_is_left_out {
            args: func_args![value: "env:prod,host:a", multivalue: false, only: value!(["env", "team"])],
            want: Ok(value!({"env": "prod"})),
            tdef: type_def(),
        }

        only_empty_multivalue {
            args: func_args![value: "env:prod", only: value!([])],
            want: Ok(value!({})),
            tdef: type_def(),
        }

        only_empty_single_value {
            args: func_args![value: "env:prod", multivalue: false, only: value!([])],
            want: Ok(value!({})),
            tdef: type_def(),
        }

        only_ignores_case_and_uses_list_spelling {
            args: func_args![value: "ENV:a,env:b,host:c", only: value!(["Env"])],
            want: Ok(value!({"Env": ["a", "b"]})),
            tdef: type_def(),
        }

        only_repeated_entries {
            args: func_args![value: "env:prod,team:x,host:a", multivalue: false, only: value!(["env", "ENV", "env", "host"])],
            want: Ok(value!({"env": "prod", "host": "a"})),
            tdef: type_def(),
        }

        only_standalone_key_and_whitespace {
            args: func_args![value: " canary , env : prod ,other", multivalue: false, only: value!(["canary", "env"])],
            want: Ok(value!({"canary": true, "env": "prod"})),
            tdef: type_def(),
        }

        only_rejects_non_string_items {
            args: func_args![value: "env:prod", only: value!([1])],
            want: Err("invalid argument"),
            tdef: type_def(),
        }
    ];

    #[test]
    fn only_rejects_non_literal_lists() {
        for source in [
            r#"parse_ddtags("env:prod", only: [.key])"#,
            r#"parse_ddtags("env:prod", only: array!(.keys))"#,
            r#"key = "env"; parse_ddtags("env:prod", only: [key])"#,
        ] {
            assert!(crate::compiler::compile(source, &crate::stdlib::all()).is_err());
        }
    }
}
