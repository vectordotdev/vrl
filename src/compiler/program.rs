use crate::path::OwnedTargetPath;

use super::state::{TypeInfo, TypeState};
use super::{
    Context, Expression, Resolved,
    expression::{Block, for_loop},
};

#[derive(Debug, Clone)]
pub struct Program {
    /// The initial state that the program was compiled with.
    pub(crate) initial_state: TypeState,
    pub(crate) expressions: Block,
    pub(crate) info: ProgramInfo,
}

impl Program {
    /// Retrieves the state of the type system before the program runs.
    #[must_use]
    pub fn initial_type_state(&self) -> TypeState {
        self.initial_state.clone()
    }

    /// Retrieves the state of the type system after the program runs.
    #[must_use]
    pub fn final_type_info(&self) -> TypeInfo {
        for_loop::program_type_info(&self.expressions, &self.initial_state)
    }

    /// Get detailed information about the program, as collected by the VRL
    /// compiler.
    #[must_use]
    pub fn info(&self) -> &ProgramInfo {
        &self.info
    }

    /// Resolve the program to its final [`Value`](`crate::value::Value`).
    ///
    /// # Errors
    ///
    /// Returns an error if the program resulted in a runtime error.
    pub fn resolve(&self, ctx: &mut Context) -> Resolved {
        self.expressions.resolve(ctx)
    }
}

// This type is re-exposed so renaming it is a breaking change.
#[allow(clippy::module_name_repetitions)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramInfo {
    /// Returns whether the compiled program can fail at runtime.
    ///
    /// A program can only fail at runtime if the fallible-function-call
    /// (`foo!()`) is used within the source.
    pub fallible: bool,

    /// Returns whether the compiled program can be aborted at runtime.
    ///
    /// A program can only abort at runtime if there's an explicit `abort`
    /// statement in the source.
    pub abortable: bool,

    /// A list of possible queries made to the external [`target`](`OwnedTargetPath`) at runtime.
    pub target_queries: Vec<OwnedTargetPath>,

    /// A list of possible assignments made to the external [`target`](`OwnedTargetPath`) at
    /// runtime.
    pub target_assignments: Vec<OwnedTargetPath>,
}

#[cfg(all(test, feature = "stdlib"))]
mod tests {
    use indoc::indoc;

    use crate::compiler::{
        CompileConfig, TargetValue, TimeZone, codes, compile, compile_with_state, runtime::Runtime,
    };
    use crate::owned_value_path;
    use crate::parser::ast::Ident;
    use crate::value::{Kind, ObjectMap, Value};

    #[test]
    fn final_type_info_preserves_loop_state_on_caught_error() {
        let source = indoc! {r#"
            x = 1
            {
                for _ in [1] {
                    x = "s"
                    to_int!("bad")
                    x = 1
                }
                1 / 0
            } ?? null
            .y = x
            %y = x
            x
        "#};
        let program = compile(source, &crate::stdlib::all()).unwrap().program;
        let info = program.final_type_info();
        let expected = Kind::integer().or_bytes();
        assert_eq!(info.result.kind(), &expected);
        assert_eq!(
            info.state
                .external
                .target_kind()
                .at_path(&owned_value_path!("y")),
            expected
        );
        assert_eq!(
            info.state
                .external
                .metadata_kind()
                .at_path(&owned_value_path!("y")),
            expected
        );

        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let result = Runtime::default().resolve(&mut target, &program, &TimeZone::default());
        assert_eq!(result, Ok(Value::from("s")));
        assert_eq!(
            target.value.get(&owned_value_path!("y")),
            Some(&Value::from("s"))
        );
        assert_eq!(
            target.metadata.get(&owned_value_path!("y")),
            Some(&Value::from("s"))
        );
    }

    #[test]
    fn final_type_info_preserves_loop_state_on_return() {
        let return_with_loop_operand = indoc! {r#"
            .y = false
            return {
                for _ in [1] {
                    .y = "s"
                }
                7
            }
            .y = 42
        "#};
        let return_from_loop_body = indoc! {r#"
            .y = false
            for _ in [1] {
                .y = "s"
                return 7
            }
        "#};
        for source in [return_with_loop_operand, return_from_loop_body] {
            let program = compile(source, &[]).unwrap().program;
            let info = program.final_type_info();
            assert_eq!(info.result.returns(), &Kind::integer());
            assert_eq!(
                info.state
                    .external
                    .target_kind()
                    .at_path(&owned_value_path!("y")),
                Kind::boolean().or_bytes()
            );

            let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
            let result = Runtime::default().resolve(&mut target, &program, &TimeZone::default());
            assert_eq!(result, Ok(Value::from(7)));
            assert_eq!(
                target.value.get(&owned_value_path!("y")),
                Some(&Value::from("s"))
            );
        }
    }

    #[test]
    fn final_type_info_preserves_loop_state_on_uncaught_abort_and_error() {
        let fns = crate::stdlib::all();

        for (label, source) in [
            (
                "for-loop return then abort",
                r#".foo = 1; for _ in [] { .foo = "s"; return 0 }; .foo = 2; abort"#,
            ),
            (
                "for-loop body abort",
                r#".foo = "a"; for _ in [1] { .foo = 2; abort }"#,
            ),
            (
                "for-loop bang failure before overwrite",
                r#".foo = "a"; for _ in [1] { .foo = 2; to_int!("bad"); .foo = "a" }"#,
            ),
            (
                "for-loop conditional abort before overwrite",
                r#".foo = "a"; for _ in [1] { if true { .foo = 2; abort }; .foo = "a" }"#,
            ),
            (
                "for-loop aborting closure before overwrite",
                r#".foo = "a"; for _ in [1] { for_each([1]) -> |_, _| { .foo = 2; abort }; .foo = "a" }"#,
            ),
            (
                "for-loop iterable abort",
                r#".foo = "a"; for _ in { .foo = 2; abort } { null }"#,
            ),
            (
                "for-loop return then abort with message block",
                r#".foo = 1; for _ in [] { .foo = "s"; return 0 }; abort { .foo = 2; "stop" }"#,
            ),
        ] {
            let compiled = compile(source, &fns)
                .unwrap_or_else(|err| panic!("{label}: expected compile success, got: {err:?}"));
            let final_info = compiled.program.final_type_info();
            let foo_kind = final_info
                .state
                .external
                .target_kind()
                .at_path(&owned_value_path!("foo"));
            assert!(
                foo_kind.contains_integer(),
                "expected {label} final .foo kind to include integer, got: {foo_kind}"
            );

            let Err(errs) = compile_with_state(
                "snakecase(.foo)",
                &fns,
                &final_info.state,
                CompileConfig::default(),
            ) else {
                panic!("{label}: expected subsequent snakecase(.foo) to fail compilation");
            };
            assert_eq!(
                errs[0].code,
                codes::ExprCode::InvalidArgumentKind as usize,
                "{label}: expected E110, got: {errs:?}"
            );
        }
    }

    #[test]
    fn final_type_info_negative_controls_do_not_leak_or_overwiden() {
        let fns = crate::stdlib::all();

        for (label, source) in [
            (
                "continuing x + 1 after loop with abort",
                r#"x = 1; for _ in [] { x = "s"; abort }; x + 1"#,
            ),
            (
                "continuing snakecase after loop with body abort",
                r#".foo = "a"; for _ in [1] { .foo = 2; abort }; snakecase(.foo)"#,
            ),
        ] {
            let res = compile(source, &fns);
            assert!(
                res.is_ok(),
                "{label}: expected compilation to succeed, got: {:?}",
                res.err()
            );
        }

        for (label, source, expected_kind) in [
            (
                "statically infallible bang call does not widen",
                r#".foo = "a"; for _ in [1] { .foo = 2; upcase!("a"); .foo = "a" }"#,
                Kind::bytes(),
            ),
            (
                "coalesced error cleared before overwrite",
                r#".foo = "a"; for _ in [1] { { .foo = 2; to_int("bad") } ?? null; .foo = "a" }"#,
                Kind::bytes(),
            ),
            (
                "infallible assignment error cleared before overwrite",
                r#".foo = "a"; for _ in [1] { _, _err = { .foo = 2; to_int("bad") }; .foo = "a" }"#,
                Kind::bytes(),
            ),
            (
                "infallible assignment abort-after-fallible cleared before overwrite",
                r#".foo = "a"; for _ in [1] { _, _err = { if false { 1 / 0 }; .foo = 2; abort }; .foo = "a" }"#,
                Kind::bytes(),
            ),
            (
                "coalesced error keeps exact recovery union",
                r#".foo = "a"; for _ in [1] { { .foo = 2; to_int("bad"); .foo = "a" } ?? null }"#,
                Kind::bytes().or_integer(),
            ),
        ] {
            let compiled = compile(source, &fns)
                .unwrap_or_else(|err| panic!("{label}: compile failed: {err:?}"));
            let foo_kind = compiled
                .program
                .final_type_info()
                .state
                .external
                .target_kind()
                .at_path(&owned_value_path!("foo"));
            assert_eq!(foo_kind, expected_kind, "{label}");
        }

        let compiled_pattern =
            compile(r#"x = 1; for x in [1] { x = "s"; abort }"#, &fns).expect("compiles");
        let x_kind = compiled_pattern
            .program
            .final_type_info()
            .state
            .local
            .variable(&Ident::new("x"))
            .expect("x in final state")
            .type_def
            .kind()
            .clone();
        assert_eq!(x_kind, Kind::integer());

        let compiled_scoped =
            compile(r#"for _ in [1] { y = "s"; abort }"#, &fns).expect("compiles");
        assert!(
            compiled_scoped
                .program
                .final_type_info()
                .state
                .local
                .variable(&Ident::new("y"))
                .is_none(),
            "loop-local variable y must not leak into final_type_info"
        );
    }
}
