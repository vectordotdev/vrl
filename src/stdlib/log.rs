use crate::compiler::function::EnumVariant;
use crate::compiler::prelude::*;

static DEFAULT_LEVEL: Value = Value::from_static_str("info");
static DEFAULT_RATE_LIMIT_SECS: Value = Value::Integer(1);

static LEVEL_ENUM: &[EnumVariant] = &[
    EnumVariant {
        value: "trace",
        description: "Log at the `trace` level.",
    },
    EnumVariant {
        value: "debug",
        description: "Log at the `debug` level.",
    },
    EnumVariant {
        value: "info",
        description: "Log at the `info` level.",
    },
    EnumVariant {
        value: "warn",
        description: "Log at the `warn` level.",
    },
    EnumVariant {
        value: "error",
        description: "Log at the `error` level.",
    },
];

const PARAMETERS: &[Parameter] = &[
    Parameter::required("value", kind::ANY, "The value to log."),
    Parameter::optional("level", kind::BYTES, "The log level.")
        .default(&DEFAULT_LEVEL)
        .enum_variants(LEVEL_ENUM),
    Parameter::optional("rate_limit_secs", kind::INTEGER, "Specifies that the log message is output no more than once per the given number of seconds.
Use a value of `0` to turn rate limiting off.")
        .default(&DEFAULT_RATE_LIMIT_SECS),
];

#[derive(Clone, Copy, Debug)]
pub struct Log;

impl Function for Log {
    fn identifier(&self) -> &'static str {
        "log"
    }

    fn description(&self) -> &'static str {
        "Logs the `value` to [stdout](https://en.wikipedia.org/wiki/Standard_streams#Standard_output_(stdout)) at the specified `level`."
    }

    fn category(&self) -> &'static str {
        Category::Debug.as_ref()
    }

    fn return_kind(&self) -> u16 {
        kind::NULL
    }

    fn pure(&self) -> bool {
        false
    }

    fn warn_on_unused_result(&self) -> bool {
        false
    }

    fn parameters(&self) -> &'static [Parameter] {
        PARAMETERS
    }

    fn examples(&self) -> &'static [Example] {
        &[
            example! {
                title: "Log a message",
                source: r#"log("Hello, World!", level: "info", rate_limit_secs: 60)"#,
                result: Ok("null"),
            },
            example! {
                title: "Log an error",
                source: indoc! {r#"
                    . = { "field": "not an integer" }
                    _, err = to_int(.field)
                    if err != null {
                        log(err, level: "error")
                    }
                "#},
                result: Ok("null"),
            },
        ]
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn compile(
        &self,
        state: &state::TypeState,
        ctx: &mut FunctionCompileContext,
        arguments: ArgumentList,
    ) -> Compiled {
        use tracing::Level;

        let levels: &[Value] = &[
            "trace".into(),
            "debug".into(),
            "info".into(),
            "warn".into(),
            "error".into(),
        ];

        let value = arguments.required("value");
        let level = arguments
            .optional_enum("level", levels, state)?
            .unwrap_or_else(|| DEFAULT_LEVEL.clone())
            .try_bytes()
            .expect("log level not bytes");

        let level = match level.as_ref() {
            b"trace" => Level::TRACE,
            b"debug" => Level::DEBUG,
            b"info" => Level::INFO,
            b"warn" => Level::WARN,
            b"error" => Level::ERROR,
            _ => unreachable!(),
        };

        let rate_limit_secs = ConstOrExpr::<i64>::default(
            arguments.optional("rate_limit_secs"),
            state,
            &DEFAULT_RATE_LIMIT_SECS,
        )?;

        Ok(implementation::LogFn {
            span: ctx.span(),
            value,
            level,
            rate_limit_secs,
        }
        .into())
    }

    #[cfg(target_arch = "wasm32")]
    fn compile(
        &self,
        _state: &state::TypeState,
        ctx: &mut FunctionCompileContext,
        _arguments: ArgumentList,
    ) -> Compiled {
        Ok(super::WasmUnsupportedFunction::new(ctx.span(), TypeDef::null().infallible()).into())
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod implementation {
    use tracing::{Level, debug, error, info, trace, warn};

    use crate::compiler::prelude::*;

    pub(super) fn log(rate_limit_secs: i64, level: Level, value: &Value, span: Span) -> Resolved {
        let res = value.to_string_lossy();
        match level {
            Level::TRACE => {
                trace!(message = %res, internal_log_rate_secs = rate_limit_secs, vrl_position = span.start());
            }
            Level::DEBUG => {
                debug!(message = %res, internal_log_rate_secs = rate_limit_secs, vrl_position = span.start());
            }
            Level::WARN => {
                warn!(message = %res, internal_log_rate_secs = rate_limit_secs, vrl_position = span.start());
            }
            Level::ERROR => {
                error!(message = %res, internal_log_rate_secs = rate_limit_secs, vrl_position = span.start());
            }
            Level::INFO => {
                info!(message = %res, internal_log_rate_secs = rate_limit_secs, vrl_position = span.start());
            }
        }
        Ok(Value::Null)
    }

    #[derive(Debug, Clone)]
    pub(super) struct LogFn {
        pub(super) span: Span,
        pub(super) value: Box<dyn Expression>,
        pub(super) level: Level,
        pub(super) rate_limit_secs: ConstOrExpr<i64>,
    }

    impl FunctionExpression for LogFn {
        fn resolve(&self, ctx: &mut Context) -> Resolved {
            let value = self.value.resolve(ctx)?;
            let rate_limit_secs = self.rate_limit_secs.resolve(ctx)?;

            let span = self.span;

            log(rate_limit_secs, self.level, &value, span)
        }

        fn type_def(&self, _: &state::TypeState) -> TypeDef {
            TypeDef::null().infallible().impure()
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use tracing_test::traced_test;
    use tracing::Level;

    use super::*;
    use crate::value;

    test_function![
        log => Log;

        doesnotcrash {
            args: func_args! [ value: value!(42),
                               level: value!("warn"),
                               rate_limit_secs: value!(5) ],
            want: Ok(Value::Null),
            tdef: TypeDef::null().infallible().impure(),
        }
    ];

    #[traced_test]
    #[test]
    fn output_quotes() {
        // Check that a message is logged without additional quotes
        implementation::log(
            1,
            Level::WARN,
            &value!("simple test message"),
            Span::default(),
        )
        .unwrap();

        assert!(!logs_contain("\"simple test message\""));
        assert!(logs_contain("simple test message"));
    }
}
