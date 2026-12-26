use crate::compiler::prelude::*;

use std::collections::BTreeMap;

use syslog_loose::decompose_pri;

const MAX_PRIORITY: i64 = 191;

fn priority_from_bytes(bytes: &[u8]) -> Result<i64, ExpressionError> {
    let text = String::from_utf8_lossy(bytes);
    let digits = text
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
        .unwrap_or(&text);

    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("syslog priority '{text}' not valid").into());
    }

    digits
        .parse::<i64>()
        .map_err(|_| format!("syslog priority '{text}' not valid").into())
}

fn parse_syslog_priority(value: Value) -> Resolved {
    let priority = match value {
        Value::Integer(priority) => priority,
        v @ (Value::Bytes(_) | Value::String(_)) => {
            priority_from_bytes(v.as_bytes().expect("bytes-like"))?
        }
        value => {
            return Err(ValueError::Expected {
                got: value.kind(),
                expected: Kind::integer() | Kind::bytes(),
            }
            .into());
        }
    };

    // Priority = Facility * 8 + Severity: https://datatracker.ietf.org/doc/html/rfc5424#section-6.2.1
    let decomposed = u8::try_from(priority)
        .ok()
        .filter(|pri| i64::from(*pri) <= MAX_PRIORITY)
        .map(decompose_pri);
    let Some((Some(facility), Some(severity))) = decomposed else {
        return Err(format!("syslog priority {priority} not valid").into());
    };

    Ok(Value::Object(ObjectMap::from([
        ("priority".into(), priority.into()),
        ("facility".into(), facility.as_str().into()),
        ("facility_code".into(), (facility as i64).into()),
        ("severity".into(), severity.as_str().into()),
        ("severity_code".into(), (severity as i64).into()),
    ])))
}

fn inner_kind() -> BTreeMap<Field, Kind> {
    BTreeMap::from([
        ("priority".into(), Kind::integer()),
        ("facility".into(), Kind::bytes()),
        ("facility_code".into(), Kind::integer()),
        ("severity".into(), Kind::bytes()),
        ("severity_code".into(), Kind::integer()),
    ])
}

#[derive(Clone, Copy, Debug)]
pub struct ParseSyslogPriority;

impl Function for ParseSyslogPriority {
    fn identifier(&self) -> &'static str {
        "parse_syslog_priority"
    }

    fn description(&self) -> &'static str {
        "Parses the `value`, a Syslog [priority](https://datatracker.ietf.org/doc/html/rfc5424#section-6.2.1) (`PRI`) value, into its facility and severity. The priority is `facility * 8 + severity`, so valid priorities range from `0` to `191`. Both the keywords and the numeric codes are returned. The keywords match the `facility` and `severity` fields returned by `parse_syslog`, so this function can be used as a fallback when a message cannot be fully parsed as Syslog."
    }

    fn category(&self) -> &'static str {
        Category::Parse.as_ref()
    }

    fn internal_failure_reasons(&self) -> &'static [&'static str] {
        &[
            "`value` is not an integer between `0` and `191`, or a string containing one, optionally wrapped in angle brackets (for example `<34>`).",
        ]
    }

    fn return_kind(&self) -> u16 {
        kind::OBJECT
    }

    fn parameters(&self) -> &'static [Parameter] {
        const PARAMETERS: &[Parameter] = &[Parameter::required(
            "value",
            kind::INTEGER | kind::BYTES,
            "The Syslog priority, either as an integer or as a string such as `\"34\"` or `\"<34>\"`.",
        )];
        PARAMETERS
    }

    fn examples(&self) -> &'static [Example] {
        &[
            example! {
                title: "Parse Syslog priority",
                source: "parse_syslog_priority!(22)",
                result: Ok(indoc! {r#"{
                    "facility": "mail",
                    "facility_code": 2,
                    "priority": 22,
                    "severity": "info",
                    "severity_code": 6
                }"#}),
            },
            example! {
                title: "Parse Syslog priority header",
                source: r#"parse_syslog_priority!("<165>")"#,
                result: Ok(indoc! {r#"{
                    "facility": "local4",
                    "facility_code": 20,
                    "priority": 165,
                    "severity": "notice",
                    "severity_code": 5
                }"#}),
            },
            example! {
                title: "Invalid priority",
                source: "parse_syslog_priority!(192)",
                result: Err(
                    r#"function call error for "parse_syslog_priority" at (0:27): syslog priority 192 not valid"#,
                ),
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

        Ok(ParseSyslogPriorityFn { value }.into())
    }
}

#[derive(Debug, Clone)]
struct ParseSyslogPriorityFn {
    value: Box<dyn Expression>,
}

impl FunctionExpression for ParseSyslogPriorityFn {
    fn resolve(&self, ctx: &mut Context) -> Resolved {
        let value = self.value.resolve(ctx)?;
        parse_syslog_priority(value)
    }

    fn type_def(&self, _: &state::TypeState) -> TypeDef {
        TypeDef::object(inner_kind()).fallible()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value;

    test_function![
        parse_syslog_priority => ParseSyslogPriority;

        integer {
            args: func_args![value: 22],
            want: Ok(value!({
                priority: 22,
                facility: "mail",
                facility_code: 2,
                severity: "info",
                severity_code: 6,
            })),
            tdef: TypeDef::object(inner_kind()).fallible(),
        }

        lowest {
            args: func_args![value: 0],
            want: Ok(value!({
                priority: 0,
                facility: "kern",
                facility_code: 0,
                severity: "emerg",
                severity_code: 0,
            })),
            tdef: TypeDef::object(inner_kind()).fallible(),
        }

        highest {
            args: func_args![value: 191],
            want: Ok(value!({
                priority: 191,
                facility: "local7",
                facility_code: 23,
                severity: "debug",
                severity_code: 7,
            })),
            tdef: TypeDef::object(inner_kind()).fallible(),
        }

        audit {
            args: func_args![value: 104],
            want: Ok(value!({
                priority: 104,
                facility: "audit",
                facility_code: 13,
                severity: "emerg",
                severity_code: 0,
            })),
            tdef: TypeDef::object(inner_kind()).fallible(),
        }

        alert {
            args: func_args![value: 113],
            want: Ok(value!({
                priority: 113,
                facility: "alert",
                facility_code: 14,
                severity: "alert",
                severity_code: 1,
            })),
            tdef: TypeDef::object(inner_kind()).fallible(),
        }

        clockd {
            args: func_args![value: 123],
            want: Ok(value!({
                priority: 123,
                facility: "clockd",
                facility_code: 15,
                severity: "err",
                severity_code: 3,
            })),
            tdef: TypeDef::object(inner_kind()).fallible(),
        }

        string {
            args: func_args![value: "34"],
            want: Ok(value!({
                priority: 34,
                facility: "auth",
                facility_code: 4,
                severity: "crit",
                severity_code: 2,
            })),
            tdef: TypeDef::object(inner_kind()).fallible(),
        }

        angle_brackets {
            args: func_args![value: "<165>"],
            want: Ok(value!({
                priority: 165,
                facility: "local4",
                facility_code: 20,
                severity: "notice",
                severity_code: 5,
            })),
            tdef: TypeDef::object(inner_kind()).fallible(),
        }

        too_large {
            args: func_args![value: 192],
            want: Err("syslog priority 192 not valid"),
            tdef: TypeDef::object(inner_kind()).fallible(),
        }

        negative {
            args: func_args![value: -1],
            want: Err("syslog priority -1 not valid"),
            tdef: TypeDef::object(inner_kind()).fallible(),
        }

        string_too_large {
            args: func_args![value: "<999>"],
            want: Err("syslog priority 999 not valid"),
            tdef: TypeDef::object(inner_kind()).fallible(),
        }

        string_overflow {
            args: func_args![value: "99999999999999999999"],
            want: Err("syslog priority '99999999999999999999' not valid"),
            tdef: TypeDef::object(inner_kind()).fallible(),
        }

        empty_string {
            args: func_args![value: ""],
            want: Err("syslog priority '' not valid"),
            tdef: TypeDef::object(inner_kind()).fallible(),
        }

        empty_brackets {
            args: func_args![value: "<>"],
            want: Err("syslog priority '<>' not valid"),
            tdef: TypeDef::object(inner_kind()).fallible(),
        }

        signed_string {
            args: func_args![value: "+22"],
            want: Err("syslog priority '+22' not valid"),
            tdef: TypeDef::object(inner_kind()).fallible(),
        }

        unclosed_bracket {
            args: func_args![value: "<22"],
            want: Err("syslog priority '<22' not valid"),
            tdef: TypeDef::object(inner_kind()).fallible(),
        }

        trailing_message {
            args: func_args![value: "<22>hello"],
            want: Err("syslog priority '<22>hello' not valid"),
            tdef: TypeDef::object(inner_kind()).fallible(),
        }
    ];
}
