use crate::compiler::prelude::*;

fn find_first<T>(value: Value, ctx: &mut Context, runner: &closure::Runner<T>) -> Resolved
where
    T: Fn(&mut Context) -> Resolved,
{
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                if is_match(&runner.run_key_value(ctx, &key, &value)?)? {
                    return Ok(Value::Object(ObjectMap::from([(key, value)])));
                }
            }
            Ok(Value::Null)
        }

        Value::Array(array) => {
            for (index, value) in array.into_iter().enumerate() {
                if is_match(&runner.run_index_value(ctx, index, &value)?)? {
                    return Ok(value);
                }
            }
            Ok(Value::Null)
        }

        _ => Err("function requires collection types as input".into()),
    }
}

fn element_kind(kind: &Kind) -> Kind {
    let mut element = Kind::never();
    if let Some(array) = kind.as_array() {
        element = element.union(array.reduced_kind());
    }
    if let Some(object) = kind.as_object() {
        element = element.union(object.reduced_kind());
    }
    element
}

fn is_match(value: &Value) -> Result<bool, ExpressionError> {
    value
        .as_boolean()
        .ok_or_else(|| format!("closure must return a boolean, got {}", value.kind()).into())
}

#[derive(Clone, Copy, Debug)]
pub struct FindFirst;

impl Function for FindFirst {
    fn identifier(&self) -> &'static str {
        "find_first"
    }

    fn description(&self) -> &'static str {
        indoc! {"
            Returns the first element of a collection for which the closure
            returns `true`, or `null` if no element matches.

            For arrays, the matching element is returned. For objects, an
            object containing only the first matching key-value pair is
            returned. Iteration stops at the first match.

            This function *does not* support recursive iteration.

            The function uses the function closure syntax to allow reading
            the key-value or index-value combination for each item in the
            collection.

            The same scoping rules apply to closure blocks as they do for
            regular blocks. This means that any variable defined in parent scopes
            is accessible, and mutations to those variables are preserved,
            but any new variables instantiated in the closure block are
            unavailable outside of the block.

            See the examples below to learn about the closure syntax.
        "}
    }

    fn category(&self) -> &'static str {
        Category::Enumerate.as_ref()
    }

    fn return_kind(&self) -> u16 {
        kind::ANY
    }

    fn return_rules(&self) -> &'static [&'static str] {
        &[
            "Returns the first matching element if `value` is an array.",
            "Returns an object with the first matching key-value pair if `value` is an object.",
            "Returns `null` if no element matches.",
        ]
    }

    fn parameters(&self) -> &'static [Parameter] {
        const PARAMETERS: &[Parameter] = &[Parameter::required(
            "value",
            kind::OBJECT | kind::ARRAY,
            "The array or object to search.",
        )];
        PARAMETERS
    }

    fn examples(&self) -> &'static [Example] {
        &[
            example! {
                title: "Find the first string in an array",
                source: r#"find_first([{}, "abc", "def"]) -> |_index, value| { is_string(value) }"#,
                result: Ok(r#""abc""#),
            },
            example! {
                title: "Find the first matching key-value pair in an object",
                source: r#"find_first({ "a": 1, "b": 2, "c": 3 }) -> |_key, value| { value > 1 }"#,
                result: Ok(r#"{ "b": 2 }"#),
            },
            example! {
                title: "No match",
                source: "find_first([1, 2, 3]) -> |_index, value| { value > 5 }",
                result: Ok("null"),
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
        let input_kind = value.type_def(state).into();
        let closure = arguments.required_closure()?;

        Ok(FindFirstFn {
            value,
            input_kind,
            closure,
        }
        .into())
    }

    fn closure(&self) -> Option<closure::Definition> {
        use closure::{Definition, Input, Output, Variable, VariableKind};

        Some(Definition {
            inputs: vec![Input {
                parameter_keyword: "value",
                kind: Kind::object(Collection::any()).or_array(Collection::any()),
                variables: vec![
                    Variable {
                        kind: VariableKind::TargetInnerKey,
                    },
                    Variable {
                        kind: VariableKind::TargetInnerValue,
                    },
                ],
                output: Output::Kind(Kind::boolean()),
                example: example! {
                    title: "find first array element",
                    source: "find_first([1, 2]) -> |_index, value| { value > 1 }",
                    result: Ok("2"),
                },
            }],
            is_iterator: true,
            supports_break: false,
        })
    }
}

#[derive(Debug, Clone)]
struct FindFirstFn {
    value: Box<dyn Expression>,
    input_kind: Kind,
    closure: Closure,
}

impl FunctionExpression for FindFirstFn {
    fn resolve(&self, ctx: &mut Context) -> ExpressionResult<Value> {
        let value = self.value.resolve(ctx)?;
        let Closure {
            variables,
            block,
            block_type_def: _,
        } = &self.closure;
        let runner = closure::Runner::new(variables, |ctx| match block.resolve(ctx) {
            Ok(value) | Err(ExpressionError::Return { value, .. }) => Ok(value),
            err @ Err(_) => err,
        });

        find_first(value, ctx, &runner)
    }

    fn type_def(&self, ctx: &state::TypeState) -> TypeDef {
        let type_def = self.value.type_def(ctx);
        let input = &self.input_kind;

        let mut kind = Kind::null();
        if let Some(array) = input.as_array() {
            kind = kind.union(array.reduced_kind());
        }
        if input.contains_object() {
            kind = kind.union(Kind::object(Collection::any()));
        }

        // Closure parameters are inferred from a single collection variant, and
        // from the argument's type after its side effects, so the predicate can
        // yield a non-boolean at runtime when either differs from the input.
        let ambiguous_input = (input.contains_array() && input.contains_object())
            || element_kind(type_def.kind())
                .is_superset(&element_kind(input))
                .is_err();

        type_def
            .with_kind(kind.without_undefined())
            .maybe_fallible(ambiguous_input)
    }
}
