#![allow(clippy::missing_errors_doc)]
pub mod closure;

use crate::compiler::codes;
use crate::diagnostic::{DiagnosticMessage, Label, Note};
use crate::parser::ast::Ident;
use crate::path::OwnedTargetPath;
use crate::prelude::{ValueError, VrlValueConvert};
use crate::value::{KeyString, Value, kind::Collection};
use std::{
    collections::{BTreeMap, HashMap},
    fmt,
};

use super::{
    CompileConfig, Context, Resolved, Span, TypeDef,
    expression::{Block, Container, Expr, Expression, container::Variant},
    state::TypeState,
    value::{Kind, kind},
};

pub type Compiled = Result<Box<dyn Expression>, Box<dyn DiagnosticMessage>>;
pub type CompiledArgument =
    Result<Option<Box<dyn std::any::Any + Send + Sync>>, Box<dyn DiagnosticMessage>>;

pub trait Function: Send + Sync + fmt::Debug {
    /// The identifier by which the function can be called.
    fn identifier(&self) -> &'static str;

    /// A description of the function in Markdown.
    ///
    /// Start with a concise, self-contained paragraph explaining what the function
    /// does. Additional paragraphs can provide more detail about behavior and usage.
    /// The first paragraph can be used as a summary in documentation and tooling.
    fn description(&self) -> &'static str;

    /// The category this function belongs to.
    ///
    /// This categorizes functions for documentation and tooling purposes.
    fn category(&self) -> &'static str;

    /// Human-readable internal failure reasons for the function.
    ///
    /// This returns an empty slice by default, indicating no internal failure
    /// reasons are documented for a function.
    fn internal_failure_reasons(&self) -> &'static [&'static str] {
        &[]
    }

    /// The return type kind(s) this function can return.
    fn return_kind(&self) -> u16;

    /// Human-readable rules describing the return value of the function.
    ///
    /// This returns an empty slice by default, indicating no return rules
    /// are documented for this function.
    fn return_rules(&self) -> &'static [&'static str] {
        &[]
    }

    /// Important notices about the function's behavior or usage.
    ///
    /// This returns an empty slice by default, indicating no notices
    /// are documented for this function.
    fn notices(&self) -> &'static [&'static str] {
        &[]
    }

    /// Whether a function is pure or not. When a function is pure, it is
    /// idempotent and has no side-effects. Otherwise, it is impure.
    fn pure(&self) -> bool {
        true
    }

    /// Whether the compiler should warn when a call's result is discarded.
    /// Functions typically called for their effects can return `false`.
    fn warn_on_unused_result(&self) -> bool {
        true
    }

    /// One or more examples demonstrating usage of the function in VRL source
    /// code.
    fn examples(&self) -> &'static [Example];

    /// Compile a [`Function`] into a type that can be resolved to an
    /// [`Expression`].
    ///
    /// This function is called at compile-time for any `Function` used in the
    /// program.
    ///
    /// At runtime, the `Expression` returned by this function is executed and
    /// resolved to its final [`Value`].
    fn compile(
        &self,
        state: &TypeState,
        ctx: &mut FunctionCompileContext,
        arguments: ArgumentList,
    ) -> Compiled;

    /// An optional list of parameters the function accepts.
    ///
    /// This list is used at compile-time to check function arity, keyword names
    /// and argument type definition.
    fn parameters(&self) -> &'static [Parameter] {
        &[]
    }

    /// An optional closure definition for the function.
    ///
    /// This returns `None` by default, indicating the function doesn't accept
    /// a closure.
    fn closure(&self) -> Option<closure::Definition> {
        None
    }
}

// -----------------------------------------------------------------------------

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Example {
    pub title: &'static str,
    pub source: &'static str,
    pub input: Option<&'static str>,
    pub result: Result<&'static str, &'static str>,
    pub file: &'static str,
    pub line: u32,
    /// Whether this example produces deterministic output.
    /// When false, tests validate output type instead of exact value.
    pub deterministic: bool,
    /// When true, the example is only compiled (not executed) during tests.
    /// Use this for examples that require external resources (network, etc.).
    pub skip: bool,
}

/// Macro to create an Example with automatic source location tracking
#[macro_export]
macro_rules! example {
    (
        title: $title:expr,
        source: $source:expr,
        input: $input:expr,
        result: $result:expr $(,)?
    ) => {
        $crate::compiler::function::Example {
            title: $title,
            source: $source,
            input: Some($input),
            result: $result,
            file: file!(),
            line: line!(),
            deterministic: true,
            skip: false,
        }
    };
    (
        title: $title:expr,
        source: $source:expr,
        result: $result:expr $(,)?
    ) => {
        $crate::compiler::function::Example {
            title: $title,
            source: $source,
            input: None,
            result: $result,
            file: file!(),
            line: line!(),
            deterministic: true,
            skip: false,
        }
    };
    (
        title: $title:expr,
        source: $source:expr,
        result: $result:expr,
        deterministic: $det:expr $(,)?
    ) => {
        $crate::compiler::function::Example {
            title: $title,
            source: $source,
            input: None,
            result: $result,
            file: file!(),
            line: line!(),
            deterministic: $det,
            skip: false,
        }
    };
    (
        title: $title:expr,
        source: $source:expr,
        result: $result:expr,
        skip: true $(,)?
    ) => {
        $crate::compiler::function::Example {
            title: $title,
            source: $source,
            input: None,
            result: $result,
            file: file!(),
            line: line!(),
            deterministic: true,
            skip: true,
        }
    };
}

// This type is re-exposed so renaming it is a breaking change.
#[allow(clippy::module_name_repetitions)]
pub struct FunctionCompileContext {
    span: Span,
    config: CompileConfig,
    target_queries: Vec<OwnedTargetPath>,
}

impl FunctionCompileContext {
    #[must_use]
    pub fn new(span: Span, config: CompileConfig) -> Self {
        Self {
            span,
            config,
            target_queries: Vec::new(),
        }
    }

    /// Span information for the function call.
    #[must_use]
    pub fn span(&self) -> Span {
        self.span
    }

    /// Get an immutable reference to a stored external context, if one exists.
    #[must_use]
    pub fn get_external_context<T: 'static>(&self) -> Option<&T> {
        self.config.get_custom()
    }

    /// Get a mutable reference to a stored external context, if one exists.
    pub fn get_external_context_mut<T: 'static>(&mut self) -> Option<&mut T> {
        self.config.get_custom_mut()
    }

    #[must_use]
    pub fn is_read_only_path(&self, path: &OwnedTargetPath) -> bool {
        self.config.is_read_only_path(path)
    }

    /// Consume the `FunctionCompileContext`, returning the (potentially mutated) `AnyMap`.
    #[must_use]
    pub fn into_config(self) -> CompileConfig {
        self.config
    }

    /// Records a path of the target that the function reads, in addition to the queries passed to
    /// it as arguments.
    ///
    /// Recorded paths are added to [`ProgramInfo::target_queries`](crate::compiler::ProgramInfo),
    /// which targets can use to prepare only the fields a program reads. For example, `unnest`
    /// records the root of its target, because it copies the rest of the target around each
    /// element of the array.
    pub fn record_target_query(&mut self, path: OwnedTargetPath) {
        self.target_queries.push(path);
    }

    pub(crate) fn into_parts(self) -> (CompileConfig, Vec<OwnedTargetPath>) {
        (self.config, self.target_queries)
    }
}

// -----------------------------------------------------------------------------

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct EnumVariant {
    pub value: &'static str,
    pub description: &'static str,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Parameter {
    /// The keyword of the parameter.
    ///
    /// Arguments can be passed in both using the keyword, or as a positional
    /// argument.
    pub keyword: &'static str,

    /// The type kind(s) this parameter expects to receive.
    ///
    /// If an invalid kind is provided, the compiler will return a compile-time
    /// error.
    pub kind: u16,

    /// For array parameters, the type kind(s) allowed for the array's elements.
    ///
    /// When [`kind`] includes [`kind::ARRAY`] and this is not [`kind::ANY`], the
    /// compiler restricts the array's element kind accordingly:
    /// - If the argument's element kind is a subset, the call is infallible.
    /// - If the argument's element kind is unknown or a superset, the call is
    ///   automatically marked fallible.
    ///
    /// Defaults to [`kind::ANY`] (no element-type constraint). Ignored when
    /// [`kind`] does not include [`kind::ARRAY`].
    pub element_kind: u16,

    /// Whether or not this is a required parameter.
    ///
    /// If it isn't, the function can be called without errors, even if the
    /// argument matching this parameter is missing.
    pub required: bool,

    /// A description of what this parameter does.
    pub description: &'static str,

    /// The default value for this parameter, if any.
    ///
    /// Notes on creating a `Option<&'static Value>`:
    ///
    /// * If the inner [`Value`] is copiable, such as [`Value::Integer`], you likely won't have issues.
    /// * If the value can contain owned data, such as [`Value::Bytes`], use [`LazyLock`](std::sync::LazyLock)
    ///   to create static [`Value`] instances. If you are already in a [`LazyLock`](std::sync::LazyLock) block,
    ///   you'll have to create another [`LazyLock`](std::sync::LazyLock) in order to make both static.
    pub default: Option<&'static Value>,

    /// Enum variants for this parameter, if the parameter accepts a limited set of values.
    pub enum_variants: Option<&'static [EnumVariant]>,
}

impl Parameter {
    /// Create a required parameter with default values for `default` and `enum_variants`.
    #[must_use]
    pub const fn required(keyword: &'static str, kind: u16, description: &'static str) -> Self {
        Self {
            keyword,
            kind,
            element_kind: kind::ANY,
            required: true,
            description,
            default: None,
            enum_variants: None,
        }
    }

    /// Create an optional parameter with default values for `default` and `enum_variants`.
    #[must_use]
    pub const fn optional(keyword: &'static str, kind: u16, description: &'static str) -> Self {
        Self {
            keyword,
            kind,
            element_kind: kind::ANY,
            required: false,
            description,
            default: None,
            enum_variants: None,
        }
    }

    /// Set the default value for this parameter.
    #[must_use]
    pub const fn default(mut self, value: &'static Value) -> Self {
        self.default = Some(value);
        self
    }

    /// Set the enum variants for this parameter.
    #[must_use]
    pub const fn enum_variants(mut self, variants: &'static [EnumVariant]) -> Self {
        self.enum_variants = Some(variants);
        self
    }

    /// For an array parameter, restrict the kind of its elements.
    ///
    /// The compiler uses this to infer call-site fallibility: a subset match is
    /// infallible; a superset or unknown match is fallible; a disjoint match is
    /// a compile error. Ignored when [`kind`] does not include [`kind::ARRAY`].
    #[must_use]
    pub const fn with_element_kind(mut self, element_kind: u16) -> Self {
        self.element_kind = element_kind;
        self
    }

    pub(crate) const fn has_element_kind_constraint(&self) -> bool {
        (self.kind & kind::ARRAY) == kind::ARRAY && self.element_kind != kind::ANY
    }

    pub(crate) fn kind_without_element_constraint(&self) -> Kind {
        kind_from_bits(self.kind)
    }

    pub(crate) fn array_element_kind(&self) -> Option<Kind> {
        self.has_element_kind_constraint()
            .then(|| kind_from_bits(self.element_kind))
    }

    #[must_use]
    pub fn kind(&self) -> Kind {
        let mut kind = self.kind_without_element_constraint();

        if let Some(element) = self.array_element_kind() {
            kind.add_array(Collection::from_unknown(element));
        }

        kind
    }
}

#[allow(arithmetic_overflow)]
pub(crate) fn kind_from_bits(n: u16) -> Kind {
    let mut kind = Kind::never();

    if (n & kind::BYTES) == kind::BYTES {
        kind.add_bytes();
    }
    if (n & kind::INTEGER) == kind::INTEGER {
        kind.add_integer();
    }
    if (n & kind::FLOAT) == kind::FLOAT {
        kind.add_float();
    }
    if (n & kind::BOOLEAN) == kind::BOOLEAN {
        kind.add_boolean();
    }
    if (n & kind::OBJECT) == kind::OBJECT {
        kind.add_object(Collection::any());
    }
    if (n & kind::ARRAY) == kind::ARRAY {
        kind.add_array(Collection::any());
    }
    if (n & kind::TIMESTAMP) == kind::TIMESTAMP {
        kind.add_timestamp();
    }
    if (n & kind::REGEX) == kind::REGEX {
        kind.add_regex();
    }
    if (n & kind::NULL) == kind::NULL {
        kind.add_null();
    }
    if (n & kind::UNDEFINED) == kind::UNDEFINED {
        kind.add_undefined();
    }

    kind
}

// -----------------------------------------------------------------------------

/// A value that is either a compile-time constant or a runtime expression.
#[derive(Debug, Clone)]
pub enum ConstOrExpr<T = Value> {
    /// Value resolved at compile time.
    Const(T),
    /// Expression resolved at runtime on every call.
    Expr(Box<dyn Expression>),
}

impl ConstOrExpr<Value> {
    pub fn new(expr: Box<dyn Expression>, state: &TypeState) -> Self {
        match expr.resolve_constant(state) {
            Some(cnst) => Self::Const(cnst),
            None => Self::Expr(expr),
        }
    }

    pub fn optional(expr: Option<Box<dyn Expression>>, state: &TypeState) -> Option<Self> {
        expr.map(|expr| Self::new(expr, state))
    }

    pub fn resolve(&self, ctx: &mut Context) -> Resolved {
        match self {
            Self::Const(value) => Ok(value.clone()),
            Self::Expr(expr) => expr.resolve(ctx),
        }
    }
}

impl ConstOrExpr<bool> {
    pub fn new(expr: Box<dyn Expression>, state: &TypeState) -> Result<Self, ValueError> {
        Ok(match expr.resolve_constant(state) {
            Some(cnst) => Self::Const(cnst.try_boolean()?),
            None => Self::Expr(expr),
        })
    }

    pub fn default(
        expr: Option<Box<dyn Expression>>,
        state: &TypeState,
        default: &'static Value,
    ) -> Result<Self, ValueError> {
        debug_assert!(
            default.is_boolean(),
            "default value for ConstOrExpr<bool> must be boolean"
        );
        match expr {
            None => match default {
                Value::Boolean(bool) => Ok(Self::Const(*bool)),
                _ => unreachable!("Invalid default value type provided, must be boolean"),
            },
            Some(expression) => Self::new(expression, state),
        }
    }

    #[inline]
    pub fn resolve(&self, ctx: &mut Context) -> Result<bool, ValueError> {
        match self {
            Self::Const(value) => Ok(*value),
            Self::Expr(expr) => expr.resolve(ctx)?.try_boolean(),
        }
    }
}

impl ConstOrExpr<i64> {
    pub fn new(expr: Box<dyn Expression>, state: &TypeState) -> Result<Self, ValueError> {
        Ok(match expr.resolve_constant(state) {
            Some(cnst) => Self::Const(cnst.try_integer()?),
            None => Self::Expr(expr),
        })
    }

    pub fn default(
        expr: Option<Box<dyn Expression>>,
        state: &TypeState,
        default: &'static Value,
    ) -> Result<Self, ValueError> {
        debug_assert!(
            default.is_integer(),
            "default value for ConstOrExpr<i64> must be integer"
        );
        match expr {
            None => match default {
                Value::Integer(int) => Ok(Self::Const(*int)),
                _ => unreachable!("Invalid default value type provided, must be integer"),
            },
            Some(expression) => Self::new(expression, state),
        }
    }

    #[inline]
    pub fn resolve(&self, ctx: &mut Context) -> Result<i64, ValueError> {
        match self {
            Self::Const(value) => Ok(*value),
            Self::Expr(expr) => expr.resolve(ctx)?.try_integer(),
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct ArgumentList {
    pub(crate) arguments: HashMap<&'static str, Expr>,

    /// A closure argument differs from regular arguments, in that it isn't an
    /// expression by itself, and it also isn't tied to a parameter string in
    /// the function call.
    ///
    /// We do still want to store the closure in the argument list, to allow
    /// function implementors access to the closure through `Function::compile`.
    closure: Option<Closure>,
}

impl ArgumentList {
    #[must_use]
    pub fn optional(&self, keyword: &'static str) -> Option<Box<dyn Expression>> {
        self.optional_expr(keyword).map(|v| Box::new(v) as _)
    }

    #[must_use]
    pub fn required(&self, keyword: &'static str) -> Box<dyn Expression> {
        Box::new(self.required_expr(keyword)) as _
    }

    pub fn optional_literal(
        &self,
        keyword: &'static str,
        state: &TypeState,
    ) -> Result<Option<Value>, Error> {
        self.optional_expr(keyword)
            .map(|expr| match expr.resolve_constant(state) {
                Some(value) => Ok(value),
                _ => Err(Error::UnexpectedExpression {
                    keyword,
                    expected: "literal",
                    expr: Box::new(expr),
                }),
            })
            .transpose()
    }

    pub fn required_literal(
        &self,
        keyword: &'static str,
        state: &TypeState,
    ) -> Result<Value, Error> {
        Ok(required(self.optional_literal(keyword, state)?))
    }

    pub fn optional_enum(
        &self,
        keyword: &'static str,
        variants: &[Value],
        state: &TypeState,
    ) -> Result<Option<Value>, Error> {
        self.optional_literal(keyword, state)?
            .map(|value| {
                variants
                    .iter()
                    .find(|v| *v == &value)
                    .cloned()
                    .ok_or(Error::InvalidEnumVariant {
                        keyword,
                        value,
                        variants: variants.to_vec(),
                    })
            })
            .transpose()
    }

    pub fn required_enum(
        &self,
        keyword: &'static str,
        variants: &[Value],
        state: &TypeState,
    ) -> Result<Value, Error> {
        Ok(required(self.optional_enum(keyword, variants, state)?))
    }

    pub fn optional_query(
        &self,
        keyword: &'static str,
    ) -> Result<Option<crate::compiler::expression::Query>, Error> {
        self.optional_expr(keyword)
            .map(|expr| match expr {
                Expr::Query(query) => Ok(query),
                expr => Err(Error::UnexpectedExpression {
                    keyword,
                    expected: "query",
                    expr: Box::new(expr),
                }),
            })
            .transpose()
    }

    pub fn required_query(
        &self,
        keyword: &'static str,
    ) -> Result<crate::compiler::expression::Query, Error> {
        Ok(required(self.optional_query(keyword)?))
    }

    /// Cloning a `Const` variant allocates a fresh `Pool` per clone so each worker thread gets its
    /// own pool (the underlying NFA/DFA is `Arc`-shared). A shared `Arc<Regex>` would collapse all
    /// workers onto one pool, routing all but one through the slow path.
    pub fn optional_regex(
        &self,
        keyword: &'static str,
        state: &TypeState,
    ) -> Option<ConstOrExpr<regex::Regex>> {
        self.optional_expr(keyword).map(|expr| {
            match expr
                .resolve_constant(state)
                .and_then(|v| v.as_regex().cloned())
            {
                Some(regex) => ConstOrExpr::Const(regex),
                None => ConstOrExpr::Expr(Box::new(expr)),
            }
        })
    }

    pub fn required_regex(
        &self,
        keyword: &'static str,
        state: &TypeState,
    ) -> ConstOrExpr<regex::Regex> {
        required(self.optional_regex(keyword, state))
    }

    pub fn optional_object(
        &self,
        keyword: &'static str,
    ) -> Result<Option<BTreeMap<KeyString, Expr>>, Error> {
        self.optional_expr(keyword)
            .map(|expr| match expr {
                Expr::Container(Container {
                    variant: Variant::Object(object),
                }) => Ok(object.into_inner()),
                expr => Err(Error::UnexpectedExpression {
                    keyword,
                    expected: "object",
                    expr: Box::new(expr),
                }),
            })
            .transpose()
    }

    pub fn required_object(
        &self,
        keyword: &'static str,
    ) -> Result<BTreeMap<KeyString, Expr>, Error> {
        Ok(required(self.optional_object(keyword)?))
    }

    pub fn optional_array(&self, keyword: &'static str) -> Result<Option<Vec<Expr>>, Error> {
        self.optional_expr(keyword)
            .map(|expr| match expr {
                Expr::Container(Container {
                    variant: Variant::Array(array),
                }) => Ok(array.into_inner()),
                expr => Err(Error::UnexpectedExpression {
                    keyword,
                    expected: "array",
                    expr: Box::new(expr),
                }),
            })
            .transpose()
    }

    pub fn required_array(&self, keyword: &'static str) -> Result<Vec<Expr>, Error> {
        Ok(required(self.optional_array(keyword)?))
    }

    #[must_use]
    pub fn optional_closure(&self) -> Option<&Closure> {
        self.closure.as_ref()
    }

    pub fn required_closure(&self) -> Result<Closure, Error> {
        self.optional_closure()
            .cloned()
            .ok_or(Error::ExpectedFunctionClosure)
    }

    pub(crate) fn insert(&mut self, k: &'static str, v: Expr) {
        self.arguments.insert(k, v);
    }

    pub(crate) fn set_closure(&mut self, closure: Closure) {
        self.closure = Some(closure);
    }

    pub(crate) fn optional_expr(&self, keyword: &'static str) -> Option<Expr> {
        self.arguments.get(keyword).cloned()
    }

    #[must_use]
    pub fn required_expr(&self, keyword: &'static str) -> Expr {
        required(self.optional_expr(keyword))
    }
}

fn required<T>(argument: Option<T>) -> T {
    argument.expect("invalid function signature")
}

#[cfg(any(test, feature = "test"))]
mod test_impls {
    use super::{ArgumentList, HashMap, Span, Value};
    use crate::compiler::expression::{Expr, FunctionArgument};
    use crate::compiler::parser::Node;

    impl From<HashMap<&'static str, Value>> for ArgumentList {
        fn from(map: HashMap<&'static str, Value>) -> Self {
            Self {
                arguments: map
                    .into_iter()
                    .map(|(k, v)| (k, v.into()))
                    .collect::<HashMap<_, _>>(),
                closure: None,
            }
        }
    }

    impl From<HashMap<&'static str, Expr>> for ArgumentList {
        fn from(map: HashMap<&'static str, Expr>) -> Self {
            Self {
                arguments: map,
                closure: None,
            }
        }
    }

    impl From<ArgumentList> for Vec<(&'static str, Option<FunctionArgument>)> {
        fn from(args: ArgumentList) -> Self {
            args.arguments
                .iter()
                .map(|(key, expr)| {
                    (
                        *key,
                        Some(FunctionArgument::new(
                            None,
                            Node::new(Span::default(), expr.clone()),
                        )),
                    )
                })
                .collect()
        }
    }
}

// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Closure {
    pub variables: Vec<Ident>,
    pub block: Block,
    pub block_type_def: TypeDef,
}

impl Closure {
    #[must_use]
    pub fn new<T: Into<Ident>>(variables: Vec<T>, block: Block, block_type_def: TypeDef) -> Self {
        Self {
            variables: variables.into_iter().map(Into::into).collect(),
            block,
            block_type_def,
        }
    }
}

// -----------------------------------------------------------------------------

#[derive(thiserror::Error, Debug, PartialEq)]
pub enum Error {
    #[error("unexpected expression type")]
    UnexpectedExpression {
        keyword: &'static str,
        expected: &'static str,
        expr: Box<Expr>,
    },

    #[error(r#"invalid enum variant""#)]
    InvalidEnumVariant {
        keyword: &'static str,
        value: Value,
        variants: Vec<Value>,
    },

    #[error("this argument must be a static expression")]
    ExpectedStaticExpression {
        keyword: &'static str,
        expr: Box<Expr>,
    },

    #[error("invalid argument")]
    InvalidArgument {
        keyword: &'static str,
        value: Value,
        error: &'static str,
    },

    #[error("missing function closure")]
    ExpectedFunctionClosure,

    #[error("mutation of read-only value")]
    ReadOnlyMutation { context: String },
}

impl crate::diagnostic::DiagnosticMessage for Error {
    fn code(&self) -> usize {
        use Error::{
            ExpectedFunctionClosure, ExpectedStaticExpression, InvalidArgument, InvalidEnumVariant,
            ReadOnlyMutation, UnexpectedExpression,
        };

        match self {
            UnexpectedExpression { .. } => codes::FunctionCode::UnexpectedExpression as usize,
            InvalidEnumVariant { .. } => codes::FunctionCode::InvalidEnumVariant as usize,
            ExpectedStaticExpression { .. } => {
                codes::FunctionCode::ExpectedStaticExpression as usize
            }
            InvalidArgument { .. } => codes::FunctionCode::InvalidArgument as usize,
            ExpectedFunctionClosure => codes::FunctionCode::ExpectedFunctionClosure as usize,
            ReadOnlyMutation { .. } => codes::ValueCode::ReadOnlyMutation as usize,
        }
    }

    fn labels(&self) -> Vec<Label> {
        use Error::{
            ExpectedFunctionClosure, ExpectedStaticExpression, InvalidArgument, InvalidEnumVariant,
            ReadOnlyMutation, UnexpectedExpression,
        };

        match self {
            UnexpectedExpression {
                keyword,
                expected,
                expr,
            } => vec![
                Label::primary(
                    format!(r#"unexpected expression for argument "{keyword}""#),
                    Span::default(),
                ),
                Label::context(format!("received: {}", expr.as_str()), Span::default()),
                Label::context(format!("expected: {expected}"), Span::default()),
            ],

            InvalidEnumVariant {
                keyword,
                value,
                variants,
            } => vec![
                Label::primary(
                    format!(r#"invalid enum variant for argument "{keyword}""#),
                    Span::default(),
                ),
                Label::context(format!("received: {value}"), Span::default()),
                Label::context(
                    format!(
                        "expected one of: {}",
                        variants
                            .iter()
                            .map(std::string::ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    Span::default(),
                ),
            ],

            ExpectedStaticExpression { keyword, expr } => vec![
                Label::primary(
                    format!(r#"expected static expression for argument "{keyword}""#),
                    Span::default(),
                ),
                Label::context(format!("received: {}", expr.as_str()), Span::default()),
            ],

            InvalidArgument {
                keyword,
                value,
                error,
            } => vec![
                Label::primary(format!(r#"invalid argument "{keyword}""#), Span::default()),
                Label::context(format!("received: {value}"), Span::default()),
                Label::context(format!("error: {error}"), Span::default()),
            ],

            ExpectedFunctionClosure => vec![],
            ReadOnlyMutation { context } => vec![
                Label::primary("mutation of read-only value", Span::default()),
                Label::context(context, Span::default()),
            ],
        }
    }

    fn notes(&self) -> Vec<Note> {
        vec![Note::SeeCodeDocs(self.code())]
    }
}

impl From<Error> for Box<dyn crate::diagnostic::DiagnosticMessage> {
    fn from(error: Error) -> Self {
        Box::new(error) as _
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parameter_kind() {
        struct TestCase {
            parameter_kind: u16,
            kind: Kind,
        }

        for (
            title,
            TestCase {
                parameter_kind,
                kind,
            },
        ) in HashMap::from([
            (
                "bytes",
                TestCase {
                    parameter_kind: kind::BYTES,
                    kind: Kind::bytes(),
                },
            ),
            (
                "integer",
                TestCase {
                    parameter_kind: kind::INTEGER,
                    kind: Kind::integer(),
                },
            ),
        ]) {
            let parameter = Parameter::optional("", parameter_kind, "");

            assert_eq!(parameter.kind(), kind, "{title}");
        }
    }
}
