use crate::compiler::function::EnumVariant;
use crate::compiler::prelude::*;
use crate::value;
use crate::value::ObjectMapEntry;
use nom::{
    self, IResult, Parser,
    branch::alt,
    bytes::complete::{escaped, tag, take, take_until},
    character::complete::{char, satisfy, space0},
    combinator::{eof, map, not, opt, peek, recognize, rest, verify},
    error::{ContextError, ParseError},
    multi::{many_m_n, many0, many1, separated_list1},
    sequence::{delimited, preceded, terminated},
};
use nom_language::error::VerboseError;
use std::{
    borrow::Cow,
    iter::Peekable,
    str::{Chars, FromStr},
};

static DEFAULT_KEY_VALUE_DELIMITER: Value = Value::from_static_str("=");
static DEFAULT_FIELD_DELIMITER: Value = Value::from_static_str(" ");
static DEFAULT_WHITESPACE: Value = Value::from_static_str("lenient");
static DEFAULT_ACCEPT_STANDALONE_KEY: Value = Value::Boolean(true);

static WHITESPACE_ENUM: &[EnumVariant] = &[
    EnumVariant {
        value: "lenient",
        description: "Ignore whitespace.",
    },
    EnumVariant {
        value: "strict",
        description: "Parse whitespace as normal character.",
    },
];

const PARAMETERS: &[Parameter] = &[
    Parameter::required("value", kind::BYTES, "The string to parse."),
    Parameter::optional("key_value_delimiter", kind::BYTES, "The string that separates the key from the value.")
        .default(&DEFAULT_KEY_VALUE_DELIMITER),
    Parameter::optional("field_delimiter", kind::BYTES, "The string that separates each key-value pair.")
        .default(&DEFAULT_FIELD_DELIMITER),
    Parameter::optional("whitespace", kind::BYTES, "Defines the acceptance of unnecessary whitespace surrounding the configured `key_value_delimiter`.")
        .default(&DEFAULT_WHITESPACE)
        .enum_variants(WHITESPACE_ENUM),
    Parameter::optional("accept_standalone_key", kind::BOOLEAN, "Whether a standalone key should be accepted, the resulting object associates such keys with the boolean value `true`.")
        .default(&DEFAULT_ACCEPT_STANDALONE_KEY),
];

pub fn parse_key_value(
    bytes: &Value,
    key_value_delimiter: &Value,
    field_delimiter: &Value,
    standalone_key: Value,
    whitespace: Whitespace,
) -> Resolved {
    let bytes = bytes.try_bytes_utf8_lossy()?;
    let key_value_delimiter = key_value_delimiter.try_bytes_utf8_lossy()?;
    let field_delimiter = field_delimiter.try_bytes_utf8_lossy()?;
    let standalone_key = standalone_key.try_boolean()?;
    let values = parse(
        &bytes,
        &key_value_delimiter,
        &field_delimiter,
        whitespace,
        standalone_key,
    )?;

    // Construct Value::Object by grouping values with the same key into an array.
    // This logic depends on values not being arrays which is true for this parser.
    let mut map = ObjectMap::new();
    for (key, value) in values {
        match map.entry(key) {
            ObjectMapEntry::Vacant(entry) => {
                entry.insert(value);
            }
            ObjectMapEntry::Occupied(mut entry) => {
                if let Value::Boolean(true) = value {
                    // We are done
                } else {
                    let existing = entry.get_mut();
                    match existing {
                        // A key without value
                        Value::Boolean(true) => *existing = value,
                        Value::Array(array) => array.push(value),
                        _ => {
                            let values = vec![std::mem::replace(existing, Value::Null), value];
                            *existing = Value::Array(values);
                        }
                    }
                }
            }
        }
    }
    Ok(Value::Object(map))
}

#[derive(Clone, Copy, Debug)]
pub struct ParseKeyValue;

impl Function for ParseKeyValue {
    fn identifier(&self) -> &'static str {
        "parse_key_value"
    }

    fn description(&self) -> &'static str {
        indoc! {r#"
            Parses the `value` in key-value format. Also known as [logfmt](https://brandur.org/logfmt).

            * Keys and values can be wrapped with `"`.
            * `"` characters can be escaped using `\`.
        "#}
    }

    fn category(&self) -> &'static str {
        Category::Parse.as_ref()
    }

    fn internal_failure_reasons(&self) -> &'static [&'static str] {
        &["`value` is not a properly formatted key-value string."]
    }

    fn return_kind(&self) -> u16 {
        kind::OBJECT
    }

    fn notices(&self) -> &'static [&'static str] {
        &[indoc! {"
            All values are returned as strings or as an array of strings for duplicate keys. We
            recommend manually coercing values to desired types as you see fit.
        "}]
    }

    fn parameters(&self) -> &'static [Parameter] {
        PARAMETERS
    }

    fn examples(&self) -> &'static [Example] {
        &[
            example! {
                title: "Parse simple key value pairs",
                source: r#"parse_key_value!("zork=zook zonk=nork")"#,
                result: Ok(r#"{"zork": "zook", "zonk": "nork"}"#),
            },
            example! {
                title: "Parse logfmt log",
                source: indoc! {r#"
                    parse_key_value!(
                        "@timestamp=\"Sun Jan 10 16:47:39 EST 2021\" level=info msg=\"Stopping all fetchers\" tag#production=stopping_fetchers id=ConsumerFetcherManager-1382721708341 module=kafka.consumer.ConsumerFetcherManager"
                    )
                "#},
                result: Ok(indoc! {r#"{
                    "@timestamp": "Sun Jan 10 16:47:39 EST 2021",
                    "level": "info",
                    "msg": "Stopping all fetchers",
                    "tag#production": "stopping_fetchers",
                    "id": "ConsumerFetcherManager-1382721708341",
                    "module": "kafka.consumer.ConsumerFetcherManager"
                }"#}),
            },
            example! {
                title: "Parse comma delimited log",
                source: indoc! {r#"
                    parse_key_value!(
                        "path:\"/cart_link\", host:store.app.com, fwd: \"102.30.171.16\", dyno: web.1, connect:0ms, service:87ms, status:304, bytes:632, protocol:https",
                        field_delimiter: ",",
                        key_value_delimiter: ":"
                    )
                "#},
                result: Ok(indoc! {r#"{
                    "path": "/cart_link",
                    "host": "store.app.com",
                    "fwd": "102.30.171.16",
                    "dyno": "web.1",
                    "connect": "0ms",
                    "service": "87ms",
                    "status": "304",
                    "bytes": "632",
                    "protocol": "https"
                }"#}),
            },
            example! {
                title: "Parse comma delimited log with standalone keys",
                source: indoc! {r#"
                    parse_key_value!(
                        "env:prod,service:backend,region:eu-east1,beta",
                        field_delimiter: ",",
                        key_value_delimiter: ":",
                    )
                "#},
                result: Ok(indoc! {r#"{
                    "env": "prod",
                    "service": "backend",
                    "region": "eu-east1",
                    "beta": true
                }"#}),
            },
            example! {
                title: "Parse duplicate keys",
                source: indoc! {r#"
                    parse_key_value!(
                        "at=info,method=GET,path=\"/index\",status=200,tags=dev,tags=dummy",
                        field_delimiter: ",",
                        key_value_delimiter: "=",
                    )
                "#},
                result: Ok(indoc! {r#"{
                    "at": "info",
                    "method": "GET",
                    "path": "/index",
                    "status": "200",
                    "tags": [
                        "dev",
                        "dummy"
                    ]
                }"#}),
            },
            example! {
                title: "Parse with strict whitespace",
                source: r#"parse_key_value!(s'app=my-app ip=1.2.3.4 user= msg=hello-world', whitespace: "strict")"#,
                result: Ok(
                    r#"{"app": "my-app", "ip": "1.2.3.4", "user": "", "msg": "hello-world"}"#,
                ),
            },
        ]
    }

    fn compile(
        &self,
        state: &state::TypeState,
        _ctx: &mut FunctionCompileContext,
        arguments: ArgumentList,
    ) -> Compiled {
        let value = arguments.required("value");

        let key_value_delimiter = arguments.optional("key_value_delimiter");

        let field_delimiter = arguments.optional("field_delimiter");

        let whitespace = arguments
            .optional_enum("whitespace", &Whitespace::all_value(), state)?
            .unwrap_or_else(|| DEFAULT_WHITESPACE.clone())
            .try_bytes_utf8_lossy()
            .map(|s| Whitespace::from_str(&s).expect("validated enum"))
            .expect("whitespace not bytes");

        let standalone_key = arguments.optional("accept_standalone_key");

        Ok(ParseKeyValueFn {
            value,
            key_value_delimiter,
            field_delimiter,
            whitespace,
            standalone_key,
        }
        .into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Whitespace {
    Strict,
    #[default]
    Lenient,
}

impl Whitespace {
    fn all_value() -> Vec<Value> {
        use Whitespace::{Lenient, Strict};

        vec![Strict, Lenient]
            .into_iter()
            .map(|u| u.as_str().into())
            .collect::<Vec<_>>()
    }

    const fn as_str(self) -> &'static str {
        use Whitespace::{Lenient, Strict};

        match self {
            Strict => "strict",
            Lenient => "lenient",
        }
    }
}

impl FromStr for Whitespace {
    type Err = &'static str;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        use Whitespace::{Lenient, Strict};

        match s {
            "strict" => Ok(Strict),
            "lenient" => Ok(Lenient),
            _ => Err("unknown whitespace variant"),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ParseKeyValueFn {
    pub(crate) value: Box<dyn Expression>,
    pub(crate) key_value_delimiter: Option<Box<dyn Expression>>,
    pub(crate) field_delimiter: Option<Box<dyn Expression>>,
    pub(crate) whitespace: Whitespace,
    pub(crate) standalone_key: Option<Box<dyn Expression>>,
}

impl FunctionExpression for ParseKeyValueFn {
    fn resolve(&self, ctx: &mut Context) -> Resolved {
        let bytes = self.value.resolve(ctx)?;
        let key_value_delimiter = self
            .key_value_delimiter
            .map_resolve_with_default(ctx, || DEFAULT_KEY_VALUE_DELIMITER.clone())?;
        let field_delimiter = self
            .field_delimiter
            .map_resolve_with_default(ctx, || DEFAULT_FIELD_DELIMITER.clone())?;
        let standalone_key = self
            .standalone_key
            .map_resolve_with_default(ctx, || DEFAULT_ACCEPT_STANDALONE_KEY.clone())?;
        let whitespace = self.whitespace;

        parse_key_value(
            &bytes,
            &key_value_delimiter,
            &field_delimiter,
            standalone_key,
            whitespace,
        )
    }

    fn type_def(&self, _: &state::TypeState) -> TypeDef {
        type_def()
    }
}

fn parse<'a>(
    input: &'a str,
    key_value_delimiter: &'a str,
    field_delimiter: &'a str,
    whitespace: Whitespace,
    standalone_key: bool,
) -> ExpressionResult<Vec<(KeyString, Value)>> {
    let (rest, result) = parse_line(
        input,
        key_value_delimiter,
        field_delimiter,
        whitespace,
        standalone_key,
    )
    .map_err(|e| match e {
        nom::Err::Error(e) | nom::Err::Failure(e) => crate::parsing::safe_convert_error(input, e),
        nom::Err::Incomplete(_) => e.to_string(),
    })?;

    if rest.trim().is_empty() {
        Ok(result)
    } else {
        Err("could not parse whole line successfully".into())
    }
}

/// Parse the line as a separated list of key value pairs.
fn parse_line<'a>(
    input: &'a str,
    key_value_delimiter: &'a str,
    field_delimiter: &'a str,
    whitespace: Whitespace,
    standalone_key: bool,
) -> IResult<&'a str, Vec<(KeyString, Value)>, VerboseError<&'a str>> {
    separated_list1(
        parse_field_delimiter(field_delimiter),
        parse_key_value_(
            key_value_delimiter,
            field_delimiter,
            whitespace,
            standalone_key,
        ),
    )
    .parse(input)
}

/// Parses the `field_delimiter` between the key/value pairs.
/// If the `field_delimiter` is a space, we parse as many as we can,
/// If it is not a space eat any whitespace before our `field_delimiter` as well as the `field_delimiter`.
fn parse_field_delimiter<'a, E: ParseError<&'a str> + ContextError<&'a str>>(
    field_delimiter: &'a str,
) -> impl Fn(&'a str) -> IResult<&'a str, &'a str, E> {
    move |input| {
        if field_delimiter == " " {
            map(many1(tag(field_delimiter)), |_| " ").parse(input)
        } else {
            preceded(many0(tag(" ")), tag(field_delimiter)).parse(input)
        }
    }
}

/// Skip whitespace around the `key_value_delimiter`, but never step onto the
/// `field_delimiter`: `key:\tnext` has no value, so `key` is standalone.
fn trim_field_whitespace<'a, E: ParseError<&'a str> + ContextError<&'a str>>(
    field_delimiter: &'a str,
) -> impl Fn(&'a str) -> IResult<&'a str, &'a str, E> {
    move |input| {
        if field_delimiter == " " {
            space0(input)
        } else {
            recognize(terminated(
                many0(char(' ')),
                peek(not(tag(field_delimiter))),
            ))
            .parse(input)
        }
    }
}

/// Parse a single `key=value` tuple.
/// Always accepts `key=`
/// Accept standalone `key` if `standalone_key` is `true`
fn parse_key_value_<'a, E: ParseError<&'a str> + ContextError<&'a str>>(
    key_value_delimiter: &'a str,
    field_delimiter: &'a str,
    whitespace: Whitespace,
    standalone_key: bool,
) -> impl Fn(&'a str) -> IResult<&'a str, (KeyString, Value), E> {
    move |input| {
        map(
            |input| match whitespace {
                Whitespace::Strict => (
                    preceded(
                        space0,
                        parse_key(key_value_delimiter, field_delimiter, standalone_key),
                    ),
                    many_m_n(usize::from(!standalone_key), 1, tag(key_value_delimiter)),
                    parse_value(field_delimiter),
                )
                    .parse(input),
                Whitespace::Lenient => (
                    preceded(
                        space0,
                        parse_key(key_value_delimiter, field_delimiter, standalone_key),
                    ),
                    many_m_n(
                        usize::from(!standalone_key),
                        1,
                        delimited(
                            trim_field_whitespace(field_delimiter),
                            tag(key_value_delimiter),
                            trim_field_whitespace(field_delimiter),
                        ),
                    ),
                    parse_value(field_delimiter),
                )
                    .parse(input),
            },
            |(field, sep, value): (Cow<'_, str>, Vec<&str>, Value)| {
                (
                    field.into(),
                    if sep.len() == 1 { value } else { value!(true) },
                )
            },
        )
        .parse(input)
    }
}

fn escape_str(s: &str) -> Cow<'_, str> {
    if s.contains('\\') {
        let mut out = String::new();
        let mut chars = s.chars().peekable();

        while let Some(c) = chars.next() {
            out.push(escape_char(c, &mut chars));
        }
        Cow::Owned(out)
    } else {
        Cow::Borrowed(s)
    }
}

fn escape_char(c: char, rest: &mut Peekable<Chars>) -> char {
    if c == '\\' {
        match rest.peek() {
            Some('n') => {
                let _ = rest.next();
                '\n'
            }
            Some('\\') => {
                let _ = rest.next();
                '\\'
            }
            Some('"') => {
                let _ = rest.next();
                '\"'
            }
            // Some(_): ignore escape sequences not added by encode_key_value and return the backslash untouched
            // None: // trailing escape char is a little odd... Might need to error here!
            Some(_) | None => c,
        }
    } else {
        c
    }
}

/// Parses a string delimited by the given character.
/// Can be escaped using `\`.
/// The terminator indicates the character that should follow the delimited field.
/// This captures the situation where a field is not actually delimited but starts with
/// some text that appears delimited:
/// `field: "some kind" of value`
/// We want to error in this situation rather than return a partially parsed field.
/// An error means the parser will then attempt to parse this as an undelimited field.
fn parse_delimited<'a, E: ParseError<&'a str> + ContextError<&'a str>>(
    delimiter: char,
    field_terminator: &'a str,
) -> impl Fn(&'a str) -> IResult<&'a str, Cow<'a, str>, E> {
    move |input| {
        terminated(
            delimited(
                char(delimiter),
                map(
                    opt(escaped(
                        satisfy(|c| c != '\\' && c != delimiter),
                        '\\',
                        // match literally any character, there are no invalid escape sequences
                        take(1usize),
                    )),
                    // process the escape sequences that we encode
                    |inner| inner.map_or(Cow::Borrowed(""), escape_str),
                ),
                char(delimiter),
            ),
            peek(alt((
                parse_field_delimiter(field_terminator),
                preceded(space0, eof),
            ))),
        )
        .parse(input)
    }
}

/// An undelimited value is all the text until our `field_delimiter`, or if it is the last value in the line,
/// just take the rest of the string.
fn parse_undelimited<'a, E: ParseError<&'a str> + ContextError<&'a str>>(
    field_delimiter: &'a str,
) -> impl Fn(&'a str) -> IResult<&'a str, Cow<'a, str>, E> {
    move |input| {
        map(alt((take_until(field_delimiter), rest)), |s: &'_ str| {
            Cow::Borrowed(s.trim())
        })
        .parse(input)
    }
}

/// Parses the value.
/// The value has two parsing strategies.
///
/// 1. Parse as a delimited field - currently the delimiter is hardcoded to a `"`.
/// 2. If it does not start with one of the trim values, it is not a delimited field and we parse up to
///    the next `field_delimiter` or the eof.
///
fn parse_value<'a, E: ParseError<&'a str> + ContextError<&'a str>>(
    field_delimiter: &'a str,
) -> impl Fn(&'a str) -> IResult<&'a str, Value, E> {
    move |input| {
        map(
            alt((
                parse_delimited('\'', field_delimiter),
                parse_delimited('"', field_delimiter),
                parse_undelimited(field_delimiter),
            )),
            Into::into,
        )
        .parse(input)
    }
}

type ParseKeyIResult<'a, E> = IResult<&'a str, Cow<'a, str>, E>;

/// Parses the key.
/// Overall parsing strategies are the same as `parse_value`, but we don't need to convert the result to a `Value`.
/// Standalone key are handled here so a quoted standalone key that contains a delimiter will be dealt with correctly.
fn parse_key<'a, E: ParseError<&'a str> + ContextError<&'a str>>(
    key_value_delimiter: &'a str,
    field_delimiter: &'a str,
    standalone_key: bool,
) -> Box<dyn Fn(&'a str) -> ParseKeyIResult<'a, E> + 'a> {
    if standalone_key {
        Box::new(move |input| {
            verify(
                alt((
                    parse_delimited('\'', key_value_delimiter),
                    parse_delimited('\'', field_delimiter),
                    parse_delimited('"', key_value_delimiter),
                    parse_delimited('"', field_delimiter),
                    verify(parse_undelimited(key_value_delimiter), |s: &str| {
                        !s.is_empty() && !s.contains(field_delimiter)
                    }),
                    parse_undelimited(field_delimiter),
                )),
                |key: &str| !key.is_empty(),
            )
            .parse(input)
        })
    } else {
        Box::new(move |input| {
            verify(
                alt((
                    parse_delimited('\'', key_value_delimiter),
                    parse_delimited('"', key_value_delimiter),
                    parse_undelimited(key_value_delimiter),
                )),
                |key: &str| !key.is_empty(),
            )
            .parse(input)
        })
    }
}

fn type_def() -> TypeDef {
    TypeDef::object(Collection::from_unknown(
        Kind::boolean() | Kind::bytes() | Kind::array(Collection::from_unknown(Kind::bytes())),
    ))
    .fallible()
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_long_line_does_not_panic() {
        // nom's convert_error panics on Rust ≥ 1.87 when any column offset
        // ≥ 65535 (fmt width capped at 0xffff).  With standalone_key=false a
        // line that has no `=` delimiter forces a nom Err at EOF, which used
        // to invoke convert_error and panic.
        let input = "a".repeat(65535);
        let err = parse(&input, "=", " ", Whitespace::Lenient, false)
            .expect_err("expected parse error for long-line input");
        let msg = err.to_string();
        assert!(
            msg.contains("line 1") && msg.contains("column 65536"),
            "unexpected error message: {msg}"
        );
    }

    #[test]
    fn test_quote_and_escape_char() {
        assert_eq!(
            Ok(vec![("key".to_string().into(), r"a\a".into()),]),
            parse(r#"key="a\a""#, "=", " ", Whitespace::Strict, true,)
        );

        assert_eq!(
            Ok(vec![(r"a\ a".to_string().into(), "val".into()),]),
            parse(r#""a\ a"=val"#, "=", " ", Whitespace::Strict, true,)
        );
    }

    #[test]
    fn test_parse() {
        assert_eq!(
            Ok(vec![
                ("ook".to_string().into(), "pook".into()),
                (
                    "@timestamp".to_string().into(),
                    "2020-12-31T12:43:22.2322232Z".into()
                ),
                ("key#hash".to_string().into(), "value".into()),
                (
                    "key=with=special=characters".to_string().into(),
                    "value".into()
                ),
                ("key".to_string().into(), "with special=characters".into()),
            ]),
            parse(
                r#"ook=pook @timestamp=2020-12-31T12:43:22.2322232Z key#hash=value "key=with=special=characters"=value key="with special=characters""#,
                "=",
                " ",
                Whitespace::Lenient,
                false,
            )
        );
    }

    #[test]
    fn test_parse_key_value() {
        assert_eq!(
            Ok(("", ("ook".to_string().into(), "pook".into()))),
            parse_key_value_::<VerboseError<&str>>("=", " ", Whitespace::Lenient, false)(
                "ook=pook"
            )
        );

        assert_eq!(
            Ok(("", ("key".to_string().into(), "".into()))),
            parse_key_value_::<VerboseError<&str>>("=", " ", Whitespace::Strict, false)("key=")
        );

        assert!(
            parse_key_value_::<VerboseError<&str>>("=", " ", Whitespace::Strict, false)("=value")
                .is_err()
        );
    }

    #[test]
    fn test_parse_key_values() {
        assert_eq!(
            Ok(vec![
                ("ook".to_string().into(), "pook".into()),
                ("onk".to_string().into(), "ponk".into())
            ]),
            parse("ook=pook onk=ponk", "=", " ", Whitespace::Lenient, false)
        );
    }

    #[test]
    fn test_parse_key_values_strict() {
        assert_eq!(
            Ok(vec![
                ("ook".to_string().into(), "".into()),
                ("onk".to_string().into(), "ponk".into())
            ]),
            parse("ook= onk=ponk", "=", " ", Whitespace::Strict, false)
        );
    }

    #[test]
    fn test_parse_standalone_key() {
        assert_eq!(
            Ok(vec![
                ("foo".to_string().into(), "bar".into()),
                ("foobar".to_string().into(), value!(true))
            ]),
            parse("foo:bar ,   foobar   ", ":", ",", Whitespace::Lenient, true)
        );
    }

    #[test]
    fn test_multiple_standalone_key() {
        assert_eq!(
            Ok(vec![
                ("foo".to_string().into(), "bar".into()),
                ("foobar".to_string().into(), value!(true)),
                ("bar".to_string().into(), "baz".into()),
                ("barfoo".to_string().into(), value!(true)),
            ]),
            parse(
                "foo=bar foobar bar=baz barfoo",
                "=",
                " ",
                Whitespace::Lenient,
                true
            )
        );
    }

    #[test]
    fn test_only_standalone_key() {
        assert_eq!(
            Ok(vec![
                ("foo".to_string().into(), value!(true)),
                ("bar".to_string().into(), value!(true)),
                ("foobar".to_string().into(), value!(true)),
                ("baz".to_string().into(), value!(true)),
                ("barfoo".to_string().into(), value!(true)),
            ]),
            parse(
                "foo bar foobar baz barfoo",
                "=",
                " ",
                Whitespace::Lenient,
                true
            )
        );
    }

    #[test]
    fn test_parse_single_standalone_key() {
        assert_eq!(
            Ok(vec![("foobar".to_string().into(), value!(true))]),
            parse("foobar", ":", ",", Whitespace::Lenient, true)
        );
    }

    #[test]
    fn test_parse_standalone_key_strict() {
        assert_eq!(
            Ok(vec![
                ("foo".to_string().into(), "bar".into()),
                ("foobar".to_string().into(), value!(true))
            ]),
            parse("foo:bar ,   foobar   ", ":", ",", Whitespace::Strict, true)
        );
    }

    #[test]
    fn test_standalone_key_followed_by_key_value() {
        // A key without a value must not swallow the next `key: value` pair
        // when the key/value delimiter is also valid inside the next key.
        assert_eq!(
            Ok(vec![
                ("field1".to_string().into(), value!(true)),
                ("field2".to_string().into(), "2".into()),
            ]),
            parse("field1:\tfield2:2", ":", "\t", Whitespace::Lenient, true)
        );
        // Leading whitespace before the key is still trimmed in lenient mode.
        assert_eq!(
            Ok(vec![
                ("field1".to_string().into(), value!(true)),
                ("field2".to_string().into(), "2".into()),
            ]),
            parse(
                "  field1:\t  field2:2",
                ":",
                "\t",
                Whitespace::Lenient,
                true
            )
        );
    }

    #[test]
    fn test_standalone_key_followed_by_quoted_value() {
        assert_eq!(
            Ok(vec![
                ("field1".to_string().into(), value!(true)),
                ("field2".to_string().into(), "v".into()),
            ]),
            parse(
                "field1:\tfield2:\"v\"",
                ":",
                "\t",
                Whitespace::Lenient,
                true
            )
        );
    }

    #[test]
    fn test_parse_tab_delimiter() {
        let res = parse_field_delimiter::<VerboseError<&str>>("\t")(" \tzonk");
        assert_eq!(("zonk", "\t"), res.unwrap());
    }

    #[test]
    fn test_parse_key() {
        // delimited
        assert_eq!(
            Ok(("", Cow::Borrowed("noog"))),
            parse_key::<VerboseError<&str>>("=", " ", false)(r#""noog""#)
        );

        // undelimited
        assert_eq!(
            Ok(("", Cow::Borrowed("noog"))),
            parse_key::<VerboseError<&str>>("=", " ", false)("noog")
        );

        // delimited with escaped char (1)
        assert_eq!(
            Ok(("=baz", Cow::Borrowed(r#"foo " bar"#))),
            parse_key::<VerboseError<&str>>("=", " ", false)(r#""foo \" bar"=baz"#)
        );

        // delimited with escaped char (2)
        assert_eq!(
            Ok(("=baz", Cow::Borrowed(r#"foo \ " \ bar"#))),
            parse_key::<VerboseError<&str>>("=", " ", false)(r#""foo \\ \" \ bar"=baz"#)
        );

        // delimited with escaped char (3)
        assert_eq!(
            Ok(("=baz", Cow::Borrowed(r"foo \ bar"))),
            parse_key::<VerboseError<&str>>("=", " ", false)(r#""foo \ bar"=baz"#)
        );

        // Standalone key
        assert_eq!(
            Ok((" bar=baz", Cow::Borrowed("foo"))),
            parse_key::<VerboseError<&str>>("=", " ", true)("foo bar=baz")
        );

        // empty is invalid
        assert!(parse_key::<VerboseError<&str>>("=", " ", true)("").is_err());
        assert!(parse_key::<VerboseError<&str>>("=", " ", false)("").is_err());

        // quoted but empty also invalid
        assert!(parse_key::<VerboseError<&str>>("=", " ", true)(r#""""#).is_err());
        assert!(parse_key::<VerboseError<&str>>("=", " ", false)(r#""""#).is_err());
    }

    #[test]
    fn test_parse_value() {
        // delimited
        assert_eq!(
            Ok(("", "noog".into())),
            parse_value::<VerboseError<&str>>(" ")(r#""noog""#)
        );

        // undelimited
        assert_eq!(
            Ok(("", "noog".into())),
            parse_value::<VerboseError<&str>>(" ")("noog")
        );

        // empty delimited
        assert_eq!(
            Ok(("", "".into())),
            parse_value::<VerboseError<&str>>(" ")(r#""""#)
        );

        // empty undelimited
        assert_eq!(
            Ok(("", "".into())),
            parse_value::<VerboseError<&str>>(" ")("")
        );
    }

    #[test]
    fn test_parse_delimited_with_single_quotes() {
        assert_eq!(
            Ok(("", Cow::Borrowed("test"))),
            parse_delimited::<VerboseError<&str>>('\'', " ")("'test'")
        );
    }

    #[test]
    fn test_parse_key_values_with_single_quotes() {
        assert_eq!(
            Ok(vec![
                ("key1".to_string().into(), "val1".into()),
                ("key2".to_string().into(), "val2".into())
            ]),
            parse("key1=val1,key2='val2'", "=", ",", Whitespace::Strict, false)
        );
    }

    #[test]
    fn test_parse_key_values_with_single_quotes_and_nested_double_quotes() {
        assert_eq!(
            Ok(vec![
                ("key1".to_string().into(), "val1".into()),
                (
                    "key2".to_string().into(),
                    "some value with \"nested quotes\"".into()
                )
            ]),
            parse(
                r#"key1=val1,key2='some value with "nested quotes"'"#,
                "=",
                ",",
                Whitespace::Strict,
                false
            )
        );
    }

    #[test]
    fn test_parse_delimited_with_internal_quotes() {
        assert!(parse_delimited::<VerboseError<&str>>('"', "=")(r#""noog" nonk"#).is_err());
    }

    #[test]
    fn test_parse_delimited_with_internal_delimiters() {
        assert_eq!(
            Ok(("", Cow::Borrowed("noog nonk"))),
            parse_delimited::<VerboseError<&str>>('"', " ")(r#""noog nonk""#)
        );
    }

    #[test]
    fn test_parse_undelimited_with_quotes() {
        assert_eq!(
            Ok(("", Cow::Borrowed(r#""noog" nonk"#))),
            parse_undelimited::<VerboseError<&str>>(":")(r#""noog" nonk"#)
        );
    }

    test_function![
        parse_key_value => ParseKeyValue;

        default {
            args: func_args! [
                value: r#"at=info method=GET path=/ host=myapp.herokuapp.com request_id=8601b555-6a83-4c12-8269-97c8e32cdb22 fwd="204.204.204.204" dyno=web.1 connect=1ms service=18ms status=200 bytes=13 tls_version=tls1.1 protocol=http"#,
            ],
            want: Ok(value!({at: "info",
                             method: "GET",
                             path: "/",
                             host: "myapp.herokuapp.com",
                             request_id: "8601b555-6a83-4c12-8269-97c8e32cdb22",
                             fwd: "204.204.204.204",
                             dyno: "web.1",
                             connect: "1ms",
                             service: "18ms",
                             status: "200",
                             bytes: "13",
                             tls_version: "tls1.1",
                             protocol: "http"})),
            tdef: type_def(),
        }

        logfmt {
            args: func_args! [
                value: r#"level=info msg="Stopping all fetchers" tag=stopping_fetchers id=ConsumerFetcherManager-1382721708341 module=kafka.consumer.ConsumerFetcherManager"#
            ],
            want: Ok(value!({level: "info",
                             msg: "Stopping all fetchers",
                             tag: "stopping_fetchers",
                             id: "ConsumerFetcherManager-1382721708341",
                             module: "kafka.consumer.ConsumerFetcherManager"})),
            tdef: type_def(),
        }

        // From https://github.com/vectordotdev/vector/issues/5347
        real_case {
            args: func_args! [
                value: r#"SerialNum=100018002000001906146520 GenTime="2019-10-24 14:25:03" SrcIP=10.10.254.2 DstIP=10.10.254.7 Protocol=UDP SrcPort=137 DstPort=137 PolicyID=3 Action=PERMIT Content="Session Backout""#
            ],
            want: Ok(value!({SerialNum: "100018002000001906146520",
                             GenTime: "2019-10-24 14:25:03",
                             SrcIP: "10.10.254.2",
                             DstIP: "10.10.254.7",
                             Protocol: "UDP",
                             SrcPort: "137",
                             DstPort: "137",
                             PolicyID: "3",
                             Action: "PERMIT",
                             Content: "Session Backout"})),
            tdef: type_def(),
        }

        strict {
            args: func_args! [
                value: "foo= bar= tar=data",
                whitespace: "strict"
            ],
            want: Ok(value!({foo: "",
                             bar: "",
                             tar: "data"})),
            tdef: type_def(),
        }

        spaces {
            args: func_args! [
                value: r#""zork one" : "zoog\"zink\"zork"        nonk          : nink"#,
                key_value_delimiter: ":",
            ],
            want: Ok(value!({"zork one": r#"zoog"zink"zork"#,
                             nonk: "nink"})),
            tdef: type_def(),
        }

        delimited {
            args: func_args! [
                value: r#""zork one":"zoog\"zink\"zork", nonk:nink"#,
                key_value_delimiter: ":",
                field_delimiter: ",",
            ],
            want: Ok(value!({"zork one": r#"zoog"zink"zork"#,
                             nonk: "nink"})),
            tdef: type_def(),
        }

        delimited_with_spaces {
            args: func_args! [
                value: r#""zork one" : "zoog\"zink\"zork"  ,      nonk          : nink"#,
                key_value_delimiter: ":",
                field_delimiter: ",",
            ],
            want: Ok(value!({"zork one": r#"zoog"zink"zork"#,
                             nonk: "nink"})),
            tdef: type_def(),
        }

        multiple_chars {
            args: func_args! [
                value: r#""zork one" -- "zoog\"zink\"zork"  ||    nonk          -- nink"#,
                key_value_delimiter: "--",
                field_delimiter: "||",
            ],
            want: Ok(value!({"zork one": r#"zoog"zink"zork"#,
                             nonk: "nink"})),
            tdef: type_def(),
        }

        error {
            args: func_args! [
                value: "I am not a valid line.",
                key_value_delimiter: "--",
                field_delimiter: "||",
                accept_standalone_key: false,
            ],
            want: Err("0: at line 1, in Tag:\nI am not a valid line.\n                      ^\n\n1: at line 1, in ManyMN:\nI am not a valid line.\n                      ^\n\n"),
            tdef: type_def(),
        }

        // The following case demonstrates a scenario that could potentially be considered an
        // error, but isn't. It is possible that we are missing a separator here (between nink and
        // norgle), but it parses it successfully and just assumes all the text after the
        // key_value_delimiter is the value since there is no terminator to stop the parsing.
        missing_separator {
            args: func_args! [
                value: "zork: zoog, nonk: nink norgle: noog",
                key_value_delimiter: ":",
                field_delimiter: ",",
            ],
            want: Ok(value!({zork: "zoog",
                             nonk: "nink norgle: noog"})),
            tdef: type_def(),
        }

        // If the value field is delimited and we miss the separator,
        // the following field is consumed by the current one.
        missing_separator_delimited {
            args: func_args! [
                value: r#"zork: zoog, nonk: "nink" norgle: noog"#,
                key_value_delimiter: ":",
                field_delimiter: ",",
            ],
            want: Ok(value!({zork: "zoog",
                             nonk: r#""nink" norgle: noog"#})),
            tdef: type_def(),
        }

        multi_line_with_quotes {
            args: func_args! [
                value: "To: tom\ntest: \"tom\" test",
                key_value_delimiter: ":",
                field_delimiter: "\n",
            ],
            want: Ok(value!({"To": "tom",
                             "test": "\"tom\" test"})),
            tdef: type_def(),
        }

        multi_line_with_quotes_spaces {
            args: func_args! [
                value: "To: tom\ntest: \"tom test\"  ",
                key_value_delimiter: ":",
                field_delimiter: "\n",
            ],
            want: Ok(value!({"To": "tom",
                             "test": "tom test"})),
            tdef: type_def(),
        }

        duplicate_keys {
            args: func_args! [
                value: r#"Cc:"tom" Cc:"bob""#,
                key_value_delimiter: ":",
                field_delimiter: " ",
            ],
            want: Ok(value!({"Cc": ["tom", "bob"]})),
            tdef: type_def(),
        }

        duplicate_keys_no_value {
            args: func_args! [
                value: r#"Cc Cc:"bob""#,
                key_value_delimiter: ":",
                field_delimiter: " ",
            ],
            want: Ok(value!({"Cc": "bob"})),
            tdef: type_def(),
        }

        escaped_tab_escapes_in_quoted_value {
            args: func_args! [
                value: r#"level=info field="escaped tabs \t\t""#,
                key_value_delimiter: "=",
                field_delimiter: " ",
            ],
            want: Ok(value!({
                "field": "escaped tabs \\t\\t",
                "level": "info",
            })),
            tdef: type_def(),
        }

        escaped_quote_escapes_in_quoted_value {
            args: func_args! [
                value: r#"level=info field="quote -> \" <-""#,
                key_value_delimiter: "=",
                field_delimiter: " ",
            ],
            want: Ok(value!({
                "field": "quote -> \" <-",
                "level": "info",
            })),
            tdef: type_def(),
        }

        invalid_quotes_in_quoted_value {
            args: func_args! [
                value: r#"level=error field="no quote here """#,
                //                 this extra quote causes  ~
                //               the quoted parser to fail
                //                        and these quotes ~~
                //       cause the unquoted parser to fail
                //             when there is an empty key!

                key_value_delimiter: "=",
                field_delimiter: " ",
            ],
            want: Err("could not parse whole line successfully"),
            tdef: type_def(),
        }

        empty_keys_are_invalid {
            args: func_args! [
                value: "level=info =(key)",
                key_value_delimiter: "=",
                field_delimiter: " ",
            ],
            want: Ok(value!({
                "=(key)": true,
                "level": "info",
            })),
            tdef: type_def(),
        }

        unquoted_field_delimiter_followed_by_key_value_delimiter {
            args: func_args! [
                value: r"argh=no =",
                key_value_delimiter: "=",
                field_delimiter: " ",
            ],
            want: Ok(value!({
                "argh": "no",
                "=": true,
            })),
            tdef: type_def(),
        }

        field_delimiter_followed_by_unpaired_quote_followed_by_key_value_delimiter {
            args: func_args! [
                value: r"argh=no '=",
                key_value_delimiter: "=",
                field_delimiter: " ",
            ],
            want: Ok(value!({
                "argh": "no",
                "'": "",
            })),
            tdef: type_def(),
        }

        quoted_key_value_delimiter {
            args: func_args! [
                value: r#"argh="no =""#,
                key_value_delimiter: "=",
                field_delimiter: " ",
            ],
            want: Ok(value!({
                "argh": "no =",
            })),
            tdef: type_def(),
        }

        backslash_key {
            args: func_args! [
                value: r#"\="oh boy""#,
                key_value_delimiter: "=",
                field_delimiter: " ",
            ],
            want: Ok(value!({
                "\\": "oh boy",
            })),
            tdef: type_def(),
        }
    ];
}
