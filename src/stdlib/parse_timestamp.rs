use crate::compiler::TimeZone;
use crate::compiler::conversion::Conversion;
use crate::compiler::prelude::*;

fn parse_timestamp(
    value: Value,
    format: &Value,
    timezone: Option<Value>,
    ctx: &Context,
) -> Resolved {
    match value {
        Value::Bytes(v) => parse_timestamp_bytes(v, format, timezone, ctx),
        Value::String(s) => parse_timestamp_bytes(s.into_bytes(), format, timezone, ctx),
        Value::Timestamp(_) => Ok(value),
        _ => Err(format!("unable to convert {} value to timestamp", value.kind_str()).into()),
    }
}

fn parse_timestamp_bytes(
    v: Bytes,
    format: &Value,
    timezone: Option<Value>,
    ctx: &Context,
) -> Resolved {
    let timezone = timezone
        .map(|tz| tz.try_bytes_utf8_lossy().map(std::borrow::Cow::into_owned))
        .transpose()?;
    let timezone = timezone
        .as_deref()
        .map(|timezone| {
            TimeZone::parse(timezone).ok_or(format!("unable to parse timezone: {timezone}"))
        })
        .transpose()?
        .unwrap_or(*ctx.timezone());

    let Value::Array(formats) = format else {
        let format = format.try_bytes_utf8_lossy()?;
        return Conversion::timestamp(&format, timezone)
            .convert(v)
            .map_err(|e| e.to_string().into());
    };

    if formats.is_empty() {
        return Err("format array must not be empty".into());
    }
    for format in formats {
        let format = format.try_bytes_utf8_lossy()?;
        if let Ok(timestamp) = Conversion::timestamp(&format, timezone).convert(v.clone()) {
            return Ok(timestamp);
        }
    }
    Err(format!(
        "No matching timestamp format found for {:?}",
        String::from_utf8_lossy(&v)
    )
    .into())
}

#[derive(Clone, Copy, Debug)]
pub struct ParseTimestamp;

impl Function for ParseTimestamp {
    fn identifier(&self) -> &'static str {
        "parse_timestamp"
    }

    fn description(&self) -> &'static str {
        "Parses the `value` in [strptime](https://docs.rs/chrono/latest/chrono/format/strftime/index.html#specifiers) `format`."
    }

    fn category(&self) -> &'static str {
        Category::Parse.as_ref()
    }

    fn internal_failure_reasons(&self) -> &'static [&'static str] {
        &[
            "`value` fails to parse using the provided `format`, or using every format in the `format` array.",
            "`value` fails to parse using the provided `timezone`.",
        ]
    }

    fn return_kind(&self) -> u16 {
        kind::TIMESTAMP
    }

    fn examples(&self) -> &'static [Example] {
        &[
            example! {
                title: "Parse timestamp",
                source: r#"parse_timestamp!("10-Oct-2020 16:00+00:00", format: "%v %R %:z")"#,
                result: Ok("t'2020-10-10T16:00:00Z'"),
            },
            example! {
                title: "Parse timestamp with the first matching format",
                source: r#"parse_timestamp!("07/Apr/2021:23:09:56 +0000", format: ["%+", "%d/%b/%Y:%H:%M:%S %z"])"#,
                result: Ok("t'2021-04-07T23:09:56Z'"),
            },
            example! {
                title: "Parse timestamp with timezone",
                source: r#"parse_timestamp!("16/10/2019 12:00:00", format: "%d/%m/%Y %H:%M:%S", timezone: "Asia/Taipei")"#,
                result: Ok("t'2019-10-16T04:00:00Z'"),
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
        let format = arguments.required("format");
        let timezone = arguments.optional("timezone");

        Ok(ParseTimestampFn {
            value,
            format,
            timezone,
        }
        .into_expr())
    }

    fn parameters(&self) -> &'static [Parameter] {
        const PARAMETERS: &[Parameter] = &[
            Parameter::required("value", kind::BYTES | kind::TIMESTAMP, "The text of the timestamp."),
            Parameter::required("format", kind::BYTES | kind::ARRAY, "The [strptime](https://docs.rs/chrono/latest/chrono/format/strftime/index.html#specifiers) format, or an array of formats tried in order until one matches.")
                .with_element_kind(kind::BYTES),
            Parameter::optional("timezone", kind::BYTES, "The [TZ database](https://en.wikipedia.org/wiki/List_of_tz_database_time_zones) format. By default, this function parses the timestamp by global [`timezone` option](/docs/reference/configuration//global-options#timezone).
This argument overwrites the setting and is useful for parsing timestamps without a specified timezone, such as `16/10/2019 12:00:00`."),
        ];
        PARAMETERS
    }
}

#[derive(Debug, Clone)]
struct ParseTimestampFn {
    value: Box<dyn Expression>,
    format: Box<dyn Expression>,
    timezone: Option<Box<dyn Expression>>,
}

impl FunctionExpression for ParseTimestampFn {
    fn resolve(&self, ctx: &mut Context) -> Resolved {
        let value = self.value.resolve(ctx)?;
        let format = self.format.resolve(ctx)?;
        let tz = self
            .timezone
            .as_ref()
            .map(|tz| tz.resolve(ctx))
            .transpose()?;
        parse_timestamp(value, &format, tz, ctx)
    }

    fn type_def(&self, _: &state::TypeState) -> TypeDef {
        TypeDef::timestamp().fallible(/* always fallible because the format and the timezone need to be parsed at runtime */)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value;
    use chrono::{DateTime, Utc};

    test_function![
        parse_timestamp => ParseTimestamp;

        parse_timestamp {
            args: func_args![
                value: DateTime::parse_from_rfc2822("Wed, 16 Oct 2019 12:00:00 +0000")
                    .unwrap()
                    .with_timezone(&Utc),
                format:"%d/%m/%Y:%H:%M:%S %z"
            ],
            want: Ok(value!(
                DateTime::parse_from_rfc2822("Wed, 16 Oct 2019 12:00:00 +0000")
                    .unwrap()
                    .with_timezone(&Utc)
            )),
            tdef: TypeDef::timestamp().fallible(),
            tz: TimeZone::default(),
        }

        parse_text {
            args: func_args![
                value: "16/10/2019:12:00:00 +0000",
                format: "%d/%m/%Y:%H:%M:%S %z"
            ],
            want: Ok(value!(
                DateTime::parse_from_rfc2822("Wed, 16 Oct 2019 12:00:00 +0000")
                    .unwrap()
                    .with_timezone(&Utc)
            )),
            tdef: TypeDef::timestamp().fallible(),
            tz: TimeZone::default(),
        }

        parse_text_with_tz {
            args: func_args![
                value: "16/10/2019:12:00:00",
                format: "%d/%m/%Y:%H:%M:%S"
            ],
            want: Ok(value!(
                DateTime::parse_from_rfc2822("Wed, 16 Oct 2019 10:00:00 +0000")
                    .unwrap()
                    .with_timezone(&Utc)
            )),
            tdef: TypeDef::timestamp().fallible(),
            tz: TimeZone::Named(chrono_tz::Europe::Paris),
        }

        // test without Daylight Saving Time (DST)
        parse_text_with_timezone_args_no_dst {
            args: func_args![
                value: "31/12/2019:12:00:00",
                format: "%d/%m/%Y:%H:%M:%S",
                timezone: "Europe/Paris"
            ],
            want: Ok(value!(
                DateTime::parse_from_rfc2822("Tue, 31 Dec 2019 11:00:00 +0000")
                    .unwrap()
                    .with_timezone(&Utc)
            )),
            tdef: TypeDef::timestamp().fallible(),
            tz: TimeZone::default(),
        }

        parse_text_with_favor_timezone_args_than_tz_no_dst {
            args: func_args![
                value: "31/12/2019:12:00:00",
                format: "%d/%m/%Y:%H:%M:%S",
                timezone: "Europe/Paris"
            ],
            want: Ok(value!(
                DateTime::parse_from_rfc2822("Tue, 31 Dec 2019 11:00:00 +0000")
                    .unwrap()
                    .with_timezone(&Utc)
            )),
            tdef: TypeDef::timestamp().fallible(),
            tz: TimeZone::Named(chrono_tz::Europe::London),
        }

        err_timezone_args {
            args: func_args![
                value: "16/10/2019:12:00:00",
                format: "%d/%m/%Y:%H:%M:%S",
                timezone: "Europe/Pariss"
            ],
            want: Err("unable to parse timezone: Europe/Pariss"),
            tdef: TypeDef::timestamp().fallible(),
            tz: TimeZone::default(),
        }

        parse_text_with_format_array {
            args: func_args![
                value: "07/Apr/2021:23:09:56 +0000",
                format: value!(["%+", "%d/%b/%Y:%H:%M:%S %z"])
            ],
            want: Ok(value!(
                DateTime::parse_from_rfc2822("Wed, 07 Apr 2021 23:09:56 +0000")
                    .unwrap()
                    .with_timezone(&Utc)
            )),
            tdef: TypeDef::timestamp().fallible(),
            tz: TimeZone::default(),
        }

        parse_text_with_format_array_uses_first_match {
            args: func_args![
                value: "01/02/2021:12:00:00",
                format: value!(["%d/%m/%Y:%H:%M:%S", "%m/%d/%Y:%H:%M:%S"])
            ],
            want: Ok(value!(
                DateTime::parse_from_rfc2822("Mon, 01 Feb 2021 12:00:00 +0000")
                    .unwrap()
                    .with_timezone(&Utc)
            )),
            tdef: TypeDef::timestamp().fallible(),
            tz: TimeZone::Named(chrono_tz::UTC),
        }

        parse_text_with_format_array_and_timezone_args {
            args: func_args![
                value: "31/12/2019:12:00:00",
                format: value!(["%+", "%d/%m/%Y:%H:%M:%S"]),
                timezone: "Europe/Paris"
            ],
            want: Ok(value!(
                DateTime::parse_from_rfc2822("Tue, 31 Dec 2019 11:00:00 +0000")
                    .unwrap()
                    .with_timezone(&Utc)
            )),
            tdef: TypeDef::timestamp().fallible(),
            tz: TimeZone::default(),
        }

        err_format_array_no_match {
            args: func_args![
                value: "not a timestamp",
                format: value!(["%+", "%d/%m/%Y:%H:%M:%S"])
            ],
            want: Err(r#"No matching timestamp format found for "not a timestamp""#),
            tdef: TypeDef::timestamp().fallible(),
            tz: TimeZone::default(),
        }

        err_format_array_empty {
            args: func_args![
                value: "16/10/2019:12:00:00",
                format: value!([])
            ],
            want: Err("format array must not be empty"),
            tdef: TypeDef::timestamp().fallible(),
            tz: TimeZone::default(),
        }

        err_format_array_non_string {
            args: func_args![
                value: "16/10/2019:12:00:00",
                format: value!([1])
            ],
            want: Err("expected string, got integer"),
            tdef: TypeDef::timestamp().fallible(),
            tz: TimeZone::default(),
        }

        err_value_null {
            args: func_args![
                value: value!(null),
                format: "%d/%m/%Y:%H:%M:%S",
            ],
            want: Err("unable to convert null value to timestamp"),
            tdef: TypeDef::timestamp().fallible(),
            tz: TimeZone::default(),
        }
    ];

    #[test]
    fn compiler_rejects_non_string_formats() {
        let fns = vec![Box::new(ParseTimestamp) as Box<dyn crate::compiler::Function>];

        let src = r#"parse_timestamp!("2021-04-07T23:09:56Z", format: ["%+", "%d/%m/%Y"])"#;
        assert!(crate::compiler::compile(src, &fns).is_ok());

        let src = r#"parse_timestamp!("2021-04-07T23:09:56Z", format: [1])"#;
        assert!(crate::compiler::compile(src, &fns).is_err());
    }
}
