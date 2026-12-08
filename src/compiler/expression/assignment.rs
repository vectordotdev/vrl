use std::{convert::TryFrom, fmt};

use crate::compiler::codes;
use crate::compiler::expression::function_call::FunctionCallError::InvalidArgumentKind;
use crate::compiler::expression::function_call::InvalidArgumentErrorContext;
use crate::compiler::{
    CompileConfig, Context, Expression, ExpressionError, Span, TypeDef,
    compiler::CompilerError,
    expression::{
        Expr, FunctionCall, Query, Resolved, assignment::ErrorVariant::InvalidParentPathSegment,
        container, query, unary,
    },
    parser::{
        Node,
        ast::{self, Ident},
    },
    state::{TypeInfo, TypeState},
    type_def::Details,
    value::{ValueError, kind::DefaultValue},
};
use crate::diagnostic::{DiagnosticMessage, Label, Note};
use crate::path::{OwnedSegment, OwnedTargetPath};
use crate::path::{OwnedValuePath, PathPrefix};
use crate::value::{Kind, Value};

#[derive(Clone, PartialEq)]
pub struct Assignment {
    variant: Variant<Target, Expr>,
    merge_in_place: bool,
}

impl Assignment {
    #[allow(clippy::too_many_lines)]
    pub(crate) fn new(
        node: Node<Variant<Node<ast::AssignmentTarget>, Node<Expr>>>,
        state: &TypeState,
        fallible_rhs: Option<&CompilerError>,
        config: &CompileConfig,
    ) -> Result<Self, Error> {
        let (_, variant) = node.take();

        let variant = match variant {
            Variant::Single { target, expr } => {
                let target_span = target.span();
                let expr_span = expr.span();
                let assignment_span = Span::new(target_span.start(), expr_span.start() - 1);
                // Fallible expressions require infallible assignment.
                if let Some(expr_error) = fallible_rhs {
                    let assignment_error_data = match expr_error {
                        CompilerError::FunctionCallError(InvalidArgumentKind(context)) => {
                            AssignmentErrorData {
                                target: target.to_string(),
                                expression: expr.to_string(),
                                context: Some(context.clone()),
                            }
                        }
                        _ => AssignmentErrorData {
                            target: target.to_string(),
                            expression: expr.to_string(),
                            context: None,
                        },
                    };

                    return Err(Error {
                        variant: ErrorVariant::FallibleAssignment(assignment_error_data),
                        expr_span,
                        assignment_span,
                    });
                }

                // Single-target no-op assignments are useless.
                if matches!(target.as_ref(), ast::AssignmentTarget::Noop) {
                    return Err(Error {
                        variant: ErrorVariant::UnnecessaryNoop(target_span),
                        expr_span,
                        assignment_span,
                    });
                }

                let expr = expr.into_inner();
                let target = Target::try_from(target.into_inner())?;
                verify_mutable(&target, config, expr_span, assignment_span)?;
                verify_overwritable(
                    &target,
                    state,
                    target_span,
                    expr_span,
                    assignment_span,
                    expr.clone(),
                )?;

                Variant::Single {
                    target,
                    expr: Box::new(expr),
                }
            }

            Variant::Infallible { ok, err, expr, .. } => {
                let ok_span = ok.span();
                let err_span = err.span();
                let expr_span = expr.span();
                let assignment_span = Span::new(ok_span.start(), err_span.end());
                let type_def = expr.type_info(state).result;

                // Infallible expressions do not need fallible assignment.
                if type_def.is_infallible() {
                    return Err(Error {
                        variant: ErrorVariant::InfallibleAssignment(
                            ok.to_string(),
                            expr.to_string(),
                            ok_span,
                            err_span,
                        ),
                        expr_span,
                        assignment_span,
                    });
                }

                let ok_noop = matches!(ok.as_ref(), ast::AssignmentTarget::Noop);
                let err_noop = matches!(err.as_ref(), ast::AssignmentTarget::Noop);

                // Infallible-target no-op assignments are useless.
                if ok_noop && err_noop {
                    return Err(Error {
                        variant: ErrorVariant::UnnecessaryNoop(ok_span),
                        expr_span,
                        assignment_span,
                    });
                }

                let expr = expr.into_inner();

                // "ok" target takes on the type definition of the value, but is
                // set to being infallible, as the error will be captured by the
                // "err" target.
                let ok = Target::try_from(ok.into_inner())?;
                verify_mutable(&ok, config, expr_span, ok_span)?;
                verify_overwritable(
                    &ok,
                    state,
                    ok_span,
                    expr_span,
                    assignment_span,
                    expr.clone(),
                )?;

                let type_def = type_def.infallible();
                let default_value = type_def.default_value();

                // "err" target is assigned `null` or a string containing the
                // error message.
                let err = Target::try_from(err.into_inner())?;
                verify_mutable(&err, config, expr_span, err_span)?;
                verify_overwritable(
                    &err,
                    state,
                    err_span,
                    expr_span,
                    assignment_span,
                    expr.clone(),
                )?;

                Variant::Infallible {
                    ok,
                    err,
                    expr: Box::new(expr),
                    default: default_value,
                }
            }
        };

        let merge_in_place = can_merge_in_place(&variant);

        Ok(Self {
            variant,
            merge_in_place,
        })
    }

    /// Get a list of targets for this assignment.
    ///
    /// For regular assignments, this contains a single target, for infallible
    /// assignments, it'll contain both the `ok` and `err` target.
    pub(crate) fn targets(&self) -> Vec<Target> {
        let mut targets = Vec::with_capacity(2);

        match &self.variant {
            Variant::Single { target, .. } => targets.push(target.clone()),
            Variant::Infallible { ok, err, .. } => {
                targets.push(ok.clone());
                targets.push(err.clone());
            }
        }

        targets
    }

    fn should_merge_in_place(&self, ctx: &Context) -> bool {
        if !self.merge_in_place {
            return false;
        }
        let target = match &self.variant {
            Variant::Single { target, .. } => target,
            Variant::Infallible { ok, .. } => ok,
        };
        !matches!(target, Target::External(_)) || ctx.target().supports_in_place_mutation()
    }

    fn resolve_merge_in_place<const NEED_VALUE: bool>(&self, ctx: &mut Context) -> Resolved {
        use Variant::{Infallible, Single};

        let (Single { expr, .. } | Infallible { expr, .. }) = &self.variant;
        let Expr::Op(op) = expr.as_ref() else {
            unreachable!("merge_in_place requires Op");
        };

        match &self.variant {
            Single { target, .. } => {
                let rhs = op.rhs.resolve(ctx)?;
                target.merge_in_place::<NEED_VALUE>(rhs, ctx)
            }
            Infallible {
                ok, err, default, ..
            } => match op
                .rhs
                .resolve(ctx)
                .and_then(|rhs| ok.merge_in_place::<NEED_VALUE>(rhs, ctx))
            {
                Ok(value) => {
                    // `value` was cloned (when NEED_VALUE) before writing `err`,
                    // preserving semantics even when `ok` and `err` alias.
                    err.insert(Value::Null, ctx);
                    Ok(value)
                }
                Err(error) => {
                    if matches!(
                        error,
                        ExpressionError::Interrupted | ExpressionError::Break { .. }
                    ) {
                        return Err(error);
                    }

                    ok.insert(default.clone(), ctx);
                    let value = Value::from(error.to_string());
                    if NEED_VALUE {
                        err.insert(value.clone(), ctx);
                        Ok(value)
                    } else {
                        err.insert(value, ctx);
                        Ok(Value::Null)
                    }
                }
            },
        }
    }
}

/// Returns `true` when `target = target | rhs` (including `target |= rhs`) can
/// safely merge `rhs` into `target` in place without changing program semantics.
fn can_merge_in_place(variant: &Variant<Target, Expr>) -> bool {
    let (target, expr) = match variant {
        Variant::Single { target, expr } => (target, expr.as_ref()),
        Variant::Infallible { ok, expr, .. } => (ok, expr.as_ref()),
    };

    let Expr::Op(op) = expr else {
        return false;
    };

    if op.opcode != ast::Opcode::Merge {
        return false;
    }

    let lhs_matches = match op.lhs.as_ref() {
        Expr::Query(query) => query_matches_target(query, target),
        Expr::Variable(var) => matches!(
            target,
            Target::Internal(ident, path) if var.ident() == ident && path.is_root()
        ),
        _ => false,
    };

    if !lhs_matches {
        return false;
    }

    !expr_may_mutate_target(&op.rhs, target)
}

fn query_matches_target(query: &Query, target: &Target) -> bool {
    match (query.target(), target) {
        (query::Target::External(prefix), Target::External(target_path)) => {
            *prefix == target_path.prefix && *query.path() == target_path.path
        }
        (query::Target::Internal(var), Target::Internal(ident, path)) => {
            var.ident() == ident && query.path() == path
        }
        _ => false,
    }
}

fn paths_may_overlap(a: &OwnedValuePath, b: &OwnedValuePath) -> bool {
    for (s1, s2) in a.segments.iter().zip(b.segments.iter()) {
        match (s1, s2) {
            (OwnedSegment::Field(f1), OwnedSegment::Field(f2)) if f1 != f2 => return false,
            (OwnedSegment::Index(i1), OwnedSegment::Index(i2)) if *i1 < 0 || *i2 < 0 => {
                return true;
            }
            (OwnedSegment::Index(i1), OwnedSegment::Index(i2)) if i1 != i2 => return false,
            (OwnedSegment::Field(_), OwnedSegment::Field(_))
            | (OwnedSegment::Index(_), OwnedSegment::Index(_)) => {}
            // Mixed Field/Index at the same depth can replace the parent container.
            _ => return true,
        }
    }
    true
}

fn targets_may_overlap(a: &Target, b: &Target) -> bool {
    match (a, b) {
        (Target::External(p1), Target::External(p2)) => {
            p1.prefix == p2.prefix && paths_may_overlap(&p1.path, &p2.path)
        }
        (Target::Internal(i1, p1), Target::Internal(i2, p2)) => {
            i1 == i2 && paths_may_overlap(p1, p2)
        }
        _ => false,
    }
}

fn container_may_mutate_target(container: &container::Container, target: &Target) -> bool {
    match &container.variant {
        container::Variant::Group(group) => expr_may_mutate_target(group.inner(), target),
        container::Variant::Block(block) => block
            .exprs()
            .iter()
            .any(|e| expr_may_mutate_target(e, target)),
        container::Variant::Array(array) => array.iter().any(|e| expr_may_mutate_target(e, target)),
        container::Variant::Object(object) => {
            object.values().any(|e| expr_may_mutate_target(e, target))
        }
    }
}

fn call_may_mutate_target(call: &FunctionCall, target: &Target) -> bool {
    if !call.pure {
        return true;
    }

    if call
        .arguments()
        .iter()
        .any(|arg| expr_may_mutate_target(arg.inner().expr(), target))
    {
        return true;
    }

    if let Some(closure) = call.closure()
        && closure
            .block
            .exprs()
            .iter()
            .any(|e| expr_may_mutate_target(e, target))
    {
        return true;
    }

    false
}

/// Conservatively returns `true` if evaluating `expr` could mutate `target`.
fn expr_may_mutate_target(expr: &Expr, target: &Target) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Variable(_) | Expr::Noop(_) | Expr::Break(_) => false,
        Expr::Abort(_) | Expr::Return(_) => true,
        Expr::Unary(unary) => match unary.variant() {
            unary::Variant::Not(not) => expr_may_mutate_target(not.inner(), target),
        },
        Expr::Op(op) => {
            expr_may_mutate_target(&op.lhs, target) || expr_may_mutate_target(&op.rhs, target)
        }
        Expr::Container(container) => container_may_mutate_target(container, target),
        Expr::IfStatement(if_stmt) => {
            if_stmt
                .predicate
                .exprs()
                .iter()
                .any(|e| expr_may_mutate_target(e, target))
                || if_stmt
                    .if_block
                    .exprs()
                    .iter()
                    .any(|e| expr_may_mutate_target(e, target))
                || if_stmt
                    .else_block
                    .as_ref()
                    .is_some_and(|b| b.exprs().iter().any(|e| expr_may_mutate_target(e, target)))
        }
        Expr::Query(query) => match query.target() {
            query::Target::Internal(_) | query::Target::External(_) => false,
            query::Target::FunctionCall(call) => call_may_mutate_target(call, target),
            query::Target::Container(container) => container_may_mutate_target(container, target),
        },
        Expr::Assignment(assignment) => match &assignment.variant {
            Variant::Single {
                target: assign_target,
                expr,
            } => targets_may_overlap(assign_target, target) || expr_may_mutate_target(expr, target),
            Variant::Infallible { ok, err, expr, .. } => {
                targets_may_overlap(ok, target)
                    || targets_may_overlap(err, target)
                    || expr_may_mutate_target(expr, target)
            }
        },
        Expr::FunctionCall(call) => call_may_mutate_target(call, target),
    }
}

fn verify_mutable(
    target: &Target,
    config: &CompileConfig,
    expr_span: Span,
    assignment_span: Span,
) -> Result<(), Error> {
    match target {
        Target::External(target_path) => {
            if config.is_read_only_path(target_path) {
                Err(Error {
                    variant: ErrorVariant::ReadOnly,
                    expr_span,
                    assignment_span,
                })
            } else {
                Ok(())
            }
        }
        Target::Internal(_, _) | Target::Noop => Ok(()),
    }
}

/// Ensure that the given target is allowed to be changed.
///
/// This returns an error if an assignment is done to an object field or array
/// index, while the parent of the field/index isn't an actual object/array.
fn verify_overwritable(
    target: &Target,
    state: &TypeState,
    target_span: Span,
    expr_span: Span,
    assignment_span: Span,
    rhs_expr: Expr,
) -> Result<(), Error> {
    let mut path = target.path();

    let root_kind = match target {
        Target::Noop => Kind::any(),
        Target::Internal(ident, _) => state
            .local
            .variable(ident)
            .map_or_else(Kind::any, |detail| detail.type_def.kind().clone()),
        Target::External(_) => state.external.target_kind().clone(),
    };

    let mut parent_span = target_span;
    let mut remainder_str = String::new();

    // Walk the entire path from back to front. If the popped segment is a field
    // or index, check the segment before it, and ensure that its kind is an
    // object or array.
    while let Some(last) = path.segments.pop() {
        let parent_kind = root_kind.at_path(&path);

        // TODO: This assumes that the Display impl of `OwnedSegment` exactly matches the
        // VRL source code, which is not always the same. `saturating_sub` is used to guard
        // against panics here, but the spans can be inaccurate in some cases. A different
        // approach should be taken here
        // https://github.com/vectordotdev/vrl/issues/206
        let (variant, segment_span, valid) = match last {
            segment @ OwnedSegment::Field(_) => {
                let segment_str = segment.to_string();
                let segment_start = parent_span.end().saturating_sub(segment_str.len());
                let segment_span = Span::new(segment_start, parent_span.end());

                parent_span = Span::new(parent_span.start(), segment_start.saturating_sub(1));
                remainder_str.insert_str(0, &format!(".{segment_str}"));

                ("object", segment_span, parent_kind.contains_object())
            }
            OwnedSegment::Index(index) => {
                let segment_start = parent_span.end().saturating_sub(format!("[{index}]").len());
                let segment_span = Span::new(segment_start, parent_span.end());

                parent_span = Span::new(parent_span.start(), segment_start);
                remainder_str.insert_str(0, &format!("[{index}]"));

                ("array", segment_span, parent_kind.contains_array())
            }
        };

        if valid {
            continue;
        }

        let parent_str = match target {
            Target::Internal(ident, _) => format!("{ident}{path}"),
            Target::External(_) => {
                if path.is_root() && remainder_str.starts_with('.') {
                    #[allow(clippy::assigning_clones)]
                    {
                        remainder_str = remainder_str[1..].to_owned();
                    }
                }

                format!(".{path}")
            }
            Target::Noop => unreachable!(),
        };

        return Err(Error {
            variant: InvalidParentPathSegment {
                variant,
                parent_kind,
                parent_span,
                segment_span,
                parent_str,
                remainder_str,
                rhs_expr,
            },
            expr_span,
            assignment_span,
        });
    }

    Ok(())
}

impl Expression for Assignment {
    fn resolve(&self, ctx: &mut Context) -> Resolved {
        if self.should_merge_in_place(ctx) {
            self.resolve_merge_in_place::<true>(ctx)
        } else {
            self.variant.resolve(ctx)
        }
    }

    fn resolve_unused(&self, ctx: &mut Context) -> Result<(), ExpressionError> {
        if self.should_merge_in_place(ctx) {
            self.resolve_merge_in_place::<false>(ctx).map(|_| ())
        } else {
            self.variant.resolve_unused(ctx)
        }
    }

    fn type_info(&self, state: &TypeState) -> TypeInfo {
        self.variant.type_info(state)
    }
}

impl fmt::Display for Assignment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use Variant::{Infallible, Single};

        match &self.variant {
            Single { target, expr } => write!(f, "{target} = {expr}"),
            Infallible { ok, err, expr, .. } => write!(f, "{ok}, {err} = {expr}"),
        }
    }
}

impl fmt::Debug for Assignment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use Variant::{Infallible, Single};

        match &self.variant {
            Single { target, expr } => write!(f, "{target:?} = {expr:?}"),
            Infallible { ok, err, expr, .. } => {
                write!(f, "Ok({ok:?}), Err({err:?}) = {expr:?}")
            }
        }
    }
}

// -----------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum Target {
    Noop,
    Internal(Ident, OwnedValuePath),
    External(OwnedTargetPath),
}

impl Target {
    fn insert_type_def(&self, state: &mut TypeState, new_type_def: TypeDef, value: Option<Value>) {
        match self {
            Self::Noop => {}
            Self::Internal(ident, path) => {
                let type_def = match state.local.variable(ident) {
                    None => TypeDef::never().with_type_inserted(path, new_type_def),
                    Some(Details { type_def, .. }) => {
                        type_def.clone().with_type_inserted(path, new_type_def)
                    }
                };

                let details = Details { type_def, value };
                state.local.insert_variable(ident.clone(), details);
            }

            Self::External(target_path) => match target_path.prefix {
                PathPrefix::Event => {
                    state.external.update_target(Details {
                        type_def: state
                            .external
                            .target()
                            .type_def
                            .clone()
                            .with_type_inserted(&target_path.path, new_type_def),
                        value,
                    });
                }
                PathPrefix::Metadata => {
                    let mut kind = state.external.metadata_kind().clone();
                    kind.insert(&target_path.path, new_type_def.kind().clone());
                    state.external.update_metadata(kind);
                }
            },
        }
    }

    fn insert(&self, value: Value, ctx: &mut Context) {
        use Target::{External, Internal, Noop};

        match self {
            Noop => {}
            Internal(ident, path) => {
                // Get the provided path, or else insert into the variable
                // without any path appended and return early.
                if path.is_root() {
                    return ctx.state_mut().insert_variable(ident.clone(), value);
                }

                // Update existing variable using the provided path, or create a
                // new value in the store.
                match ctx.state_mut().variable_mut(ident) {
                    Some(stored) => {
                        stored.insert(path, value);
                    }
                    None => ctx
                        .state_mut()
                        .insert_variable(ident.clone(), value.at_path(path)),
                }
            }

            External(path) => {
                drop(ctx.target_mut().target_insert(path, value));
            }
        }
    }

    fn merge_in_place<const NEED_VALUE: bool>(&self, rhs: Value, ctx: &mut Context) -> Resolved {
        use Target::{External, Internal, Noop};

        let lhs = match self {
            Noop => unreachable!("noop target cannot merge in place"),
            Internal(ident, path) => ctx
                .state_mut()
                .variable_mut(ident)
                .and_then(|v| v.get_mut(path)),
            External(path) => ctx.target_mut().target_get_mut(path).ok().flatten(),
        };

        match (lhs, rhs) {
            (Some(Value::Object(lhs_map)), Value::Object(rhs_map)) => {
                lhs_map.extend(rhs_map);
                if NEED_VALUE {
                    Ok(Value::Object(lhs_map.clone()))
                } else {
                    Ok(Value::Null)
                }
            }
            (Some(lhs), rhs) => Err(ValueError::Merge(lhs.kind(), rhs.kind()).into()),
            (None, rhs) => Err(ValueError::Merge(Kind::null(), rhs.kind()).into()),
        }
    }

    fn path(&self) -> OwnedValuePath {
        match self {
            Self::Noop => OwnedValuePath::root(),
            Self::Internal(_, path) => path.clone(),
            Self::External(target_path) => target_path.path.clone(),
        }
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use Target::{External, Internal, Noop};

        match self {
            Noop => f.write_str("_"),
            Internal(ident, path) if path.is_root() => ident.fmt(f),
            Internal(ident, path) => write!(f, "{ident}{path}"),
            External(path) => write!(f, "{path}"),
        }
    }
}

impl fmt::Debug for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use Target::{External, Internal, Noop};

        match self {
            Noop => f.write_str("Noop"),
            Internal(ident, path) => {
                if path.is_root() {
                    write!(f, "Internal({ident})")
                } else {
                    write!(f, "Internal({ident}{path})")
                }
            }
            External(path) => write!(f, "External({path})"),
        }
    }
}

impl TryFrom<ast::AssignmentTarget> for Target {
    type Error = Error;

    fn try_from(target: ast::AssignmentTarget) -> Result<Self, Error> {
        use Target::{External, Internal, Noop};

        let target = match target {
            ast::AssignmentTarget::Noop => Noop,
            ast::AssignmentTarget::Query(query) => {
                let ast::Query { target, path } = query;

                let (target_span, target) = target.take();
                let (path_span, path) = path.take();

                let span = Span::new(target_span.start(), path_span.end());

                match target {
                    ast::QueryTarget::Internal(ident) => Internal(ident, path),
                    ast::QueryTarget::External(prefix) => {
                        External(OwnedTargetPath { prefix, path })
                    }
                    _ => {
                        return Err(Error {
                            variant: ErrorVariant::InvalidTarget(span),
                            expr_span: span,
                            assignment_span: span,
                        });
                    }
                }
            }
            ast::AssignmentTarget::Internal(ident, path) => {
                Internal(ident, path.unwrap_or_else(OwnedValuePath::root))
            }
            ast::AssignmentTarget::External(path) => {
                External(path.unwrap_or_else(OwnedTargetPath::event_root))
            }
        };

        Ok(target)
    }
}

// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Variant<T, U> {
    Single {
        target: T,
        expr: Box<U>,
    },
    Infallible {
        ok: T,
        err: T,
        expr: Box<U>,

        /// The default `ok` value used when the expression results in an error.
        default: Value,
    },
}

impl<U> Expression for Variant<Target, U>
where
    U: Expression + Clone,
{
    fn resolve(&self, ctx: &mut Context) -> Resolved {
        use Variant::{Infallible, Single};

        let value = match self {
            Single { target, expr } => {
                let value = expr.resolve(ctx)?;
                target.insert(value.clone(), ctx);
                value
            }
            Infallible {
                ok,
                err,
                expr,
                default,
            } => match expr.resolve(ctx) {
                Ok(value) => {
                    ok.insert(value.clone(), ctx);
                    err.insert(Value::Null, ctx);
                    value
                }
                Err(error) => {
                    if matches!(
                        error,
                        ExpressionError::Interrupted | ExpressionError::Break { .. }
                    ) {
                        return Err(error);
                    }

                    ok.insert(default.clone(), ctx);
                    let value = Value::from(error.to_string());
                    err.insert(value.clone(), ctx);
                    value
                }
            },
        };

        Ok(value)
    }

    fn resolve_unused(&self, ctx: &mut Context) -> Result<(), ExpressionError> {
        use Variant::{Infallible, Single};

        match self {
            Single { target, expr } => {
                let value = expr.resolve(ctx)?;
                target.insert(value, ctx);
            }
            Infallible {
                ok,
                err,
                expr,
                default,
            } => match expr.resolve(ctx) {
                Ok(value) => {
                    ok.insert(value, ctx);
                    err.insert(Value::Null, ctx);
                }
                Err(error) => {
                    if matches!(
                        error,
                        ExpressionError::Interrupted | ExpressionError::Break { .. }
                    ) {
                        return Err(error);
                    }

                    ok.insert(default.clone(), ctx);
                    err.insert(Value::from(error.to_string()), ctx);
                }
            },
        }

        Ok(())
    }

    fn type_info(&self, state: &TypeState) -> TypeInfo {
        let mut state = state.clone();
        match &self {
            Variant::Single { target, expr } => {
                let expr_result = expr.apply_type_info(&mut state).impure();

                let const_value = expr.resolve_constant(&state);
                target.insert_type_def(&mut state, expr_result.clone(), const_value);
                TypeInfo::new(state, expr_result)
            }
            Variant::Infallible {
                ok,
                err,
                expr,
                default,
            } => {
                let expr_result = expr.apply_type_info(&mut state);

                // The "ok" type is either the result of the expression, or a "default" value when the expression fails.
                let ok_type = expr_result
                    .clone()
                    .union(TypeDef::from(default.kind()))
                    .infallible();

                let const_value = expr.resolve_constant(&state);
                ok.insert_type_def(&mut state, ok_type, const_value);

                // The "err" type is either the error message "bytes" or "null" (not undefined).
                let err_type = TypeDef::from(Kind::bytes().or_null());
                err.insert_type_def(&mut state, err_type, None);

                // Return type of the assignment expression itself is either the "expr" type or "bytes (the error message).
                let assignment_result = expr_result.infallible().impure().or_bytes();

                TypeInfo::new(state, assignment_result)
            }
        }
    }
}

impl<T, U> fmt::Display for Variant<T, U>
where
    T: fmt::Display,
    U: fmt::Display,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use Variant::{Infallible, Single};

        match self {
            Single { target, expr } => write!(f, "{target} = {expr}"),
            Infallible { ok, err, expr, .. } => write!(f, "{ok}, {err} = {expr}"),
        }
    }
}

// -----------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) struct Error {
    variant: ErrorVariant,
    expr_span: Span,
    assignment_span: Span,
}

#[derive(Debug)]
pub(crate) struct AssignmentErrorData {
    target: String,
    expression: String,
    context: Option<InvalidArgumentErrorContext>,
}

#[derive(thiserror::Error, Debug)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum ErrorVariant {
    #[error("unnecessary no-op assignment")]
    UnnecessaryNoop(Span),

    #[error("unhandled fallible assignment")]
    FallibleAssignment(AssignmentErrorData),

    #[error("unnecessary error assignment")]
    InfallibleAssignment(String, String, Span, Span),

    #[error("invalid assignment target")]
    InvalidTarget(Span),

    #[error("mutation of read-only value")]
    ReadOnly,

    #[error("parent path segment rejects this mutation")]
    InvalidParentPathSegment {
        variant: &'static str,
        parent_kind: Kind,
        parent_span: Span,
        parent_str: String,
        segment_span: Span,
        remainder_str: String,
        rhs_expr: Expr,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#}", self.variant)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.variant)
    }
}

impl DiagnosticMessage for Error {
    fn code(&self) -> usize {
        use ErrorVariant::{
            FallibleAssignment, InfallibleAssignment, InvalidTarget, ReadOnly, UnnecessaryNoop,
        };

        match &self.variant {
            UnnecessaryNoop(..) => codes::CompilerCode::UnnecessaryNoop as usize,
            FallibleAssignment(..) => codes::ExprCode::FallibleAssignment as usize,
            InfallibleAssignment(..) => codes::ExprCode::InfallibleAssignment as usize,
            InvalidTarget(..) => codes::CompilerCode::InvalidTarget as usize,
            InvalidParentPathSegment { .. } => {
                codes::CompilerCode::InvalidParentPathSegment as usize
            }
            ReadOnly => codes::ValueCode::ReadOnlyMutation as usize,
        }
    }

    fn labels(&self) -> Vec<Label> {
        use ErrorVariant::{
            FallibleAssignment, InfallibleAssignment, InvalidTarget, ReadOnly, UnnecessaryNoop,
        };

        match &self.variant {
            UnnecessaryNoop(target_span) => vec![
                Label::primary("this no-op assignment has no effect", self.expr_span),
                Label::context("either assign to a path or variable here", *target_span),
                Label::context("or remove the assignment", self.assignment_span),
            ],
            FallibleAssignment(AssignmentErrorData {
                target,
                expression,
                context,
            }) => {
                let mut labels = vec![Label::primary(
                    "this expression is fallible because at least one argument's type cannot be verified to be valid",
                    self.expr_span,
                )];
                if let Some(context) = context {
                    let helper = "update the expression to be infallible by adding a `!`";
                    if context.arguments_fmt.is_empty() {
                        labels.push(Label::primary(helper, self.expr_span));
                    } else {
                        labels.push(
                            Label::primary(format!(
                                "`{}` argument type is `{}` and this function expected a parameter `{}` of type `{}`",
                                context.arguments_fmt[0],
                                context.got,
                                context.parameter.keyword,
                                context.parameter.kind()),
                                           self.expr_span));

                        let fixed_expression = expression.replace(
                            context.function_ident,
                            format!("{}!", context.function_ident).as_str(),
                        );
                        labels.push(Label::primary(
                            format!("{helper}: `{fixed_expression}`"),
                            self.expr_span,
                        ));
                    }
                }

                labels.extend(vec![
                    Label::context(
                        "or change this to an infallible assignment:",
                        self.assignment_span,
                    ),
                    Label::context(
                        format!("{target}, err = {expression}"),
                        self.assignment_span,
                    ),
                ]);

                labels
            }
            InfallibleAssignment(target, expr, ok_span, err_span) => vec![
                Label::primary("this error assignment is unnecessary", err_span),
                Label::context("because this expression can't fail", self.expr_span),
                Label::context(format!("use: {target} = {expr}"), ok_span),
            ],
            InvalidTarget(span) => vec![
                Label::primary("invalid assignment target", span),
                Label::context("use one of variable or path", span),
            ],
            ReadOnly => vec![Label::primary(
                "mutation of read-only value",
                self.assignment_span,
            )],
            InvalidParentPathSegment {
                variant,
                parent_kind,
                parent_span,
                segment_span,
                ..
            } => vec![
                Label::primary(
                    if variant == &"object" {
                        "querying a field of a non-object type is unsupported"
                    } else {
                        "indexing into a non-array type is unsupported"
                    },
                    segment_span,
                ),
                Label::context(
                    format!("this path resolves to a value of type {parent_kind}"),
                    parent_span,
                ),
            ],
        }
    }

    fn notes(&self) -> Vec<Note> {
        use ErrorVariant::{FallibleAssignment, InfallibleAssignment};

        match &self.variant {
            FallibleAssignment(..) => {
                vec![Note::SeeErrorDocs, Note::SeeFunctionCharacteristicsDocs]
            }
            InfallibleAssignment(..) => {
                vec![Note::SeeErrorDocs]
            }
            InvalidParentPathSegment {
                variant,
                parent_str,
                remainder_str,
                rhs_expr,
                ..
            } => {
                let mut notes = vec![];

                notes.append(&mut Note::solution(
                    format!("change parent value to {variant}, before assignment"),
                    if variant == &"object" {
                        vec![
                            format!("{parent_str} = {{}}"),
                            format!("{parent_str}{remainder_str} = {rhs_expr}"),
                        ]
                    } else {
                        vec![
                            format!("{parent_str} = []"),
                            format!("{parent_str}{remainder_str} = {rhs_expr}"),
                        ]
                    },
                ));

                notes.push(Note::SeeErrorDocs);

                notes
            }
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod test {
    use crate::compiler::codes;
    use crate::compiler::state::{ExternalEnv, LocalEnv};
    use crate::compiler::{CompileConfig, TypeState, compile_with_state};
    use crate::value::Kind;

    #[test]
    fn never_assignment_to_target() {
        let src = ". = abort";
        let result = compile_with_state(
            src,
            &[],
            &TypeState {
                local: LocalEnv::default(),
                external: ExternalEnv::new_with_kind(Kind::boolean(), Kind::integer()),
            },
            CompileConfig::default(),
        )
        .unwrap();
        assert_eq!(
            result
                .program
                .final_type_info()
                .state
                .external
                .target()
                .type_def
                .kind(),
            &Kind::boolean()
        );
    }

    #[test]
    fn never_assignment_to_metadata() {
        let src = "% = abort";
        let result = compile_with_state(
            src,
            &[],
            &TypeState {
                local: LocalEnv::default(),
                external: ExternalEnv::new_with_kind(Kind::boolean(), Kind::integer()),
            },
            CompileConfig::default(),
        )
        .unwrap();
        assert_eq!(
            result
                .program
                .final_type_info()
                .state
                .external
                .metadata_kind(),
            &Kind::integer()
        );
    }

    #[test]
    fn never_assignment_to_new_local() {
        let src = "foo = abort";
        let result = compile_with_state(
            src,
            &[],
            &TypeState {
                local: LocalEnv::default(),
                external: ExternalEnv::new_with_kind(Kind::boolean(), Kind::integer()),
            },
            CompileConfig::default(),
        )
        .unwrap();
        assert_eq!(
            result
                .program
                .final_type_info()
                .state
                .local
                .variable(&"foo".to_string().into())
                .unwrap()
                .type_def
                .kind(),
            &Kind::never()
        );
    }

    #[test]
    fn never_assignment_to_existing_local() {
        let src = "foo = 3; foo = abort";
        let result = compile_with_state(
            src,
            &[],
            &TypeState {
                local: LocalEnv::default(),
                external: ExternalEnv::new_with_kind(Kind::boolean(), Kind::integer()),
            },
            CompileConfig::default(),
        )
        .unwrap();
        assert_eq!(
            result
                .program
                .final_type_info()
                .state
                .local
                .variable(&"foo".to_string().into())
                .unwrap()
                .type_def
                .kind(),
            &Kind::integer()
        );
    }

    /// Regression for vectordotdev/vrl#453: a discarded fallible expression
    /// followed by an assignment in the same block must not attach its
    /// fallibility to the assignment as `E103: unhandled fallible assignment`.
    /// The discarded fallibility belongs to the prior expression (E100), and
    /// must point at that prior expression's span.
    #[test]
    fn discarded_fallible_does_not_taint_next_assignment() {
        let src = indoc::indoc! {r"
            output = []
            for_each(.) -> |key, value| {
                e = {}
                set(e, [key], value)
                output = push(output, e)
            }
            . = output
        "};
        assert_eq!(
            error_codes_and_spans(src),
            vec![(100, "set(e, [key], value)".to_owned())],
        );
    }

    /// Regression for vectordotdev/vrl#36: same root cause as #453 but in a
    /// plain block (no closure). The fallibility of `push(.x, 1)` previously
    /// landed on the *next* assignment (`.b = 2`); after the fix it must land
    /// on the actual fallible call.
    #[test]
    fn discarded_fallible_in_plain_block() {
        let src = indoc::indoc! {r"
            {
                .a = 1
                push(.x, 1)
                .b = 2
            }
        "};
        assert_eq!(error_codes_and_spans(src), vec![(110, ".x".to_owned())]);
    }

    #[test]
    fn multiple_unhandled_fallibilities_surface_in_one_pass() {
        let src = indoc::indoc! {r"
            {
                push(.x, 1)
                .b = push(.y, 2)
            }
        "};
        assert_eq!(
            error_codes_and_spans(src),
            vec![(103, "push(.y, 2)".to_owned()), (110, ".x".to_owned())],
        );
    }

    /// An outer consumer (`abort`) wraps a block with an inner unhandled
    /// fallibility. That fallibility belongs to the abort scope and must
    /// not leak as a separate E100/E110 once abort raises its own error.
    #[test]
    fn priors_in_consumer_scope_do_not_leak() {
        let src = indoc::indoc! {r"
            abort {
                push(.x, 1)
                .b = push(.y, 2)
            }
        "};
        assert_eq!(
            error_codes_and_spans(src),
            vec![(103, "push(.y, 2)".to_owned())],
        );
    }

    /// `1 ?? rhs` is rejected as an unnecessary error coalescing operation
    /// (E651). The rhs's fallibility is subsumed by the op-level error
    /// and must not double-report as E100 at the root drain.
    #[test]
    fn op_hard_error_drains_subexpression_fallibilities() {
        assert_eq!(
            error_codes_and_spans("1 ?? parse_json(\"{}\")"),
            vec![(
                codes::CompilerCode::UnnecessaryCoalesce as usize,
                "1".to_owned()
            )],
        );
    }

    /// Compile `src` and return the error code and source text covered by
    /// each error's primary label, in emission order. Panics on success.
    fn error_codes_and_spans(src: &str) -> Vec<(usize, String)> {
        crate::compiler::compile(src, &crate::stdlib::all())
            .err()
            .expect("expected compilation to fail")
            .iter()
            .filter(|d| d.is_error())
            .map(|d| {
                let primary = d
                    .labels
                    .iter()
                    .find(|l| l.primary)
                    .expect("error should have a primary label");
                (
                    d.code,
                    src[primary.span.start()..primary.span.end()].to_owned(),
                )
            })
            .collect()
    }

    #[cfg(feature = "stdlib")]
    mod merge_in_place_tests {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use super::super::*;
        use crate::compiler::{
            Program, SecretTarget, Target as RuntimeTarget, TargetValue, TimeZone, compile,
            runtime::Runtime,
        };
        use crate::value;
        use crate::value::Secrets;

        fn find_last_assignment(program: &Program) -> &Assignment {
            program
                .expressions
                .exprs()
                .iter()
                .rev()
                .find_map(|expr| match expr {
                    Expr::Assignment(a) => Some(a),
                    _ => None,
                })
                .expect("expected an Assignment expression")
        }

        fn compiles_with_merge_in_place(src: &str) -> bool {
            let program = compile(src, &crate::stdlib::all())
                .unwrap_or_else(|d| panic!("compile failed for `{src}`: {d:?}"))
                .program;
            find_last_assignment(&program).merge_in_place
        }

        #[test]
        fn detects_safe_in_place_merges() {
            assert!(compiles_with_merge_in_place(r#". |= { "b": 2 }"#));
            assert!(compiles_with_merge_in_place(r#". = . | { "b": 2 }"#));
            assert!(compiles_with_merge_in_place(
                ". |= object!(parse_json!(string!(.msg)))"
            ));
            assert!(compiles_with_merge_in_place(
                r#".foo = {}; .foo |= { "b": 2 }"#
            ));
            assert!(compiles_with_merge_in_place(
                r#".foo = {}; .foo |= { .bar = 1; { "b": 2 } }"#
            ));
            assert!(compiles_with_merge_in_place(r#"x = {}; x |= { "b": 2 }"#));
            assert!(compiles_with_merge_in_place(
                r#"x = { "a": {} }; x.a |= { x.b = 1; { "b": 2 } }"#
            ));
            assert!(compiles_with_merge_in_place(
                "., err |= parse_key_value(string!(.msg))"
            ));
            assert!(compiles_with_merge_in_place(r#"% = {}; % |= { "b": 2 }"#));
            // Cross-prefix mutations are disjoint
            assert!(compiles_with_merge_in_place(
                r#"% = {}; % |= { .a = 1; { "b": 2 } }"#
            ));
            assert!(compiles_with_merge_in_place(
                r#". |= { %a = 1; { "b": 2 } }"#
            ));
            // Disjoint non-negative array indices
            assert!(compiles_with_merge_in_place(
                r#".a = [{}, {}]; .a[0] |= { .a[1] = 2; { "b": 2 } }"#
            ));
        }

        #[test]
        fn falls_back_when_rhs_may_mutate_target() {
            // Non-matching LHS
            assert!(!compiles_with_merge_in_place(
                r#".b = {}; .a = .b | { "x": 1 }"#
            ));
            // Impure function (`del`)
            assert!(!compiles_with_merge_in_place(
                r#". |= { del(.a); { "b": 2 } }"#
            ));
            // Assignment to descendant of target
            assert!(!compiles_with_merge_in_place(
                r#". |= { .a = 99; { "b": 2 } }"#
            ));
            assert!(!compiles_with_merge_in_place(
                r#".foo = {}; .foo |= { .foo.x = 1; { "b": 2 } }"#
            ));
            // Assignment to ancestor of target
            assert!(!compiles_with_merge_in_place(
                r#".foo = {}; .foo.bar = {}; .foo.bar |= { .foo = { "bar": { "x": 1 } }; { "b": 2 } }"#
            ));
            // Same metadata prefix
            assert!(!compiles_with_merge_in_place(
                r#"% = {}; % |= { %a = 1; { "b": 2 } }"#
            ));
            // Mutation of same internal variable
            assert!(!compiles_with_merge_in_place(
                r#"x = {}; x |= { x.a = 1; { "b": 2 } }"#
            ));
            // Mutation inside a closure
            assert!(!compiles_with_merge_in_place(
                r#". |= { for_each(.) -> |_k, _v| { .a = 1 }; { "b": 2 } }"#
            ));
            // Negative array index with distinct deeper field can still shift elements
            assert!(!compiles_with_merge_in_place(
                r#"
                .a = if .long == true {
                    [{ "b": { "x": 1 }, "c": 0 }, { "b": { "w": 9 }, "c": 0 }]
                } else {
                    [{ "b": { "x": 1 }, "c": 0 }]
                }
                .a[0].b |= { .a[-2].c = 20; { "y": 2 } }
                "#
            ));
            // Nested infallible `err` target mutating outer target
            assert!(!compiles_with_merge_in_place(
                r#". |= { x, .a = parse_int("bad"); { "b": 2 } }"#
            ));
        }

        #[derive(Debug)]
        struct CountingTarget {
            inner: TargetValue,
            gets: AtomicUsize,
            get_muts: AtomicUsize,
            inserts: AtomicUsize,
        }

        impl CountingTarget {
            fn new(value: Value) -> Self {
                Self {
                    inner: TargetValue {
                        value,
                        metadata: Value::Object(crate::value::ObjectMap::default()),
                        secrets: Secrets::default(),
                    },
                    gets: AtomicUsize::new(0),
                    get_muts: AtomicUsize::new(0),
                    inserts: AtomicUsize::new(0),
                }
            }
        }

        impl SecretTarget for CountingTarget {
            fn get_secret(&self, key: &str) -> Option<&str> {
                self.inner.get_secret(key)
            }
            fn insert_secret(&mut self, key: &str, value: &str) {
                self.inner.insert_secret(key, value);
            }
            fn remove_secret(&mut self, key: &str) {
                self.inner.remove_secret(key);
            }
        }

        impl RuntimeTarget for CountingTarget {
            fn target_insert(
                &mut self,
                path: &OwnedTargetPath,
                value: Value,
            ) -> Result<(), String> {
                self.inserts.fetch_add(1, Ordering::Relaxed);
                self.inner.target_insert(path, value)
            }
            fn target_get(&self, path: &OwnedTargetPath) -> Result<Option<&Value>, String> {
                self.gets.fetch_add(1, Ordering::Relaxed);
                self.inner.target_get(path)
            }
            fn target_get_mut(
                &mut self,
                path: &OwnedTargetPath,
            ) -> Result<Option<&mut Value>, String> {
                self.get_muts.fetch_add(1, Ordering::Relaxed);
                self.inner.target_get_mut(path)
            }
            fn target_remove(
                &mut self,
                path: &OwnedTargetPath,
                compact: bool,
            ) -> Result<Option<Value>, String> {
                self.inner.target_remove(path, compact)
            }
            fn supports_in_place_mutation(&self) -> bool {
                true
            }
        }

        #[derive(Debug)]
        struct NonInPlaceTarget {
            inner: TargetValue,
            inserts: AtomicUsize,
        }

        impl SecretTarget for NonInPlaceTarget {
            fn get_secret(&self, key: &str) -> Option<&str> {
                self.inner.get_secret(key)
            }
            fn insert_secret(&mut self, key: &str, value: &str) {
                self.inner.insert_secret(key, value);
            }
            fn remove_secret(&mut self, key: &str) {
                self.inner.remove_secret(key);
            }
        }

        impl RuntimeTarget for NonInPlaceTarget {
            fn target_insert(
                &mut self,
                path: &OwnedTargetPath,
                value: Value,
            ) -> Result<(), String> {
                self.inserts.fetch_add(1, Ordering::Relaxed);
                self.inner.target_insert(path, value)
            }
            fn target_get(&self, path: &OwnedTargetPath) -> Result<Option<&Value>, String> {
                self.inner.target_get(path)
            }
            fn target_get_mut(
                &mut self,
                _path: &OwnedTargetPath,
            ) -> Result<Option<&mut Value>, String> {
                Err("target_get_mut unsupported".to_owned())
            }
            fn target_remove(
                &mut self,
                path: &OwnedTargetPath,
                compact: bool,
            ) -> Result<Option<Value>, String> {
                self.inner.target_remove(path, compact)
            }
        }

        #[test]
        fn resolve_unused_merges_in_place_without_cloning_or_reinserting() {
            let program = compile(r#". |= { "b": 2, "a": 10 }; null"#, &crate::stdlib::all())
                .unwrap()
                .program;
            let mut target = CountingTarget::new(value!({ "a": 1, "c": 3 }));
            let mut runtime = Runtime::default();

            let result = runtime
                .resolve(&mut target, &program, &TimeZone::default())
                .unwrap();

            assert_eq!(result, Value::Null);
            assert_eq!(target.inner.value, value!({ "a": 10, "b": 2, "c": 3 }));
            // 1 get is from Runtime::resolve_inner validating root exists; 0 gets from `. |= ...`.
            assert_eq!(target.gets.load(Ordering::Relaxed), 1);
            assert_eq!(target.get_muts.load(Ordering::Relaxed), 1);
            assert_eq!(target.inserts.load(Ordering::Relaxed), 0);
        }

        #[test]
        fn resolve_unused_infallible_merges_in_place_without_cloning() {
            let program = compile(
                r#"., err |= parse_key_value("b=2"); null"#,
                &crate::stdlib::all(),
            )
            .unwrap()
            .program;
            let mut target = CountingTarget::new(value!({ "a": 1 }));
            let mut runtime = Runtime::default();

            let result = runtime
                .resolve(&mut target, &program, &TimeZone::default())
                .unwrap();

            assert_eq!(result, Value::Null);
            assert_eq!(target.inner.value, value!({ "a": 1, "b": "2" }));
            assert_eq!(target.gets.load(Ordering::Relaxed), 1);
            assert_eq!(target.get_muts.load(Ordering::Relaxed), 1);
            assert_eq!(target.inserts.load(Ordering::Relaxed), 0);
        }

        #[test]
        fn custom_target_without_in_place_support_falls_back_to_target_insert() {
            let program = compile(r#". |= { "b": 2 }; null"#, &crate::stdlib::all())
                .unwrap()
                .program;
            let mut target = NonInPlaceTarget {
                inner: TargetValue {
                    value: value!({ "a": 1 }),
                    metadata: value!({}),
                    secrets: Secrets::default(),
                },
                inserts: AtomicUsize::new(0),
            };

            let result = Runtime::default()
                .resolve(&mut target, &program, &TimeZone::default())
                .unwrap();

            assert_eq!(result, Value::Null);
            assert_eq!(target.inner.value, value!({ "a": 1, "b": 2 }));
            assert_eq!(target.inserts.load(Ordering::Relaxed), 1);
        }

        fn disable_merge_in_place(expr: &mut Expr) {
            match expr {
                Expr::Assignment(a) => {
                    a.merge_in_place = false;
                    match &mut a.variant {
                        Variant::Single { expr, .. } | Variant::Infallible { expr, .. } => {
                            disable_merge_in_place(expr);
                        }
                    }
                }
                Expr::Container(c) => {
                    if let container::Variant::Block(b) = &mut c.variant {
                        for e in b.exprs_mut() {
                            disable_merge_in_place(e);
                        }
                    }
                }
                Expr::IfStatement(i) => {
                    for e in i.if_block.exprs_mut() {
                        disable_merge_in_place(e);
                    }
                    if let Some(else_block) = &mut i.else_block {
                        for e in else_block.exprs_mut() {
                            disable_merge_in_place(e);
                        }
                    }
                }
                Expr::Op(op) => {
                    disable_merge_in_place(&mut op.lhs);
                    disable_merge_in_place(&mut op.rhs);
                }
                _ => {}
            }
        }

        #[test]
        #[allow(clippy::too_many_lines)]
        fn equivalence_with_fallback_across_edge_cases() {
            // (source, initial event, expected `merge_in_place` on last assignment)
            let cases: &[(&str, Value, bool)] = &[
                (r#". |= { "b": 2 }"#, value!({ "a": 1 }), true),
                (r#". |= { "a": 2, "b": 3 }"#, value!({ "a": 1 }), true),
                (r#". |= { "b": 2 }; null"#, value!({ "a": 1 }), true),
                (
                    r#".foo = object!(.foo); .foo |= { "b": 2 }"#,
                    value!({ "foo": { "a": 1 } }),
                    true,
                ),
                (
                    r#".foo = object!(.foo); .foo |= { .bar = 9; { "b": 2 } }"#,
                    value!({ "foo": { "a": 1 } }),
                    true,
                ),
                (r#"x = { "a": 1 }; x |= { "b": 2 }; x"#, value!({}), true),
                (
                    r#"x = { "a": { "k": 1 } }; x.a |= { x.b = 9; { "b": 2 } }; x"#,
                    value!({}),
                    true,
                ),
                (r#"% = { "a": 1 }; % |= { "b": 2 }"#, value!({}), true),
                (
                    r#"% = { "a": 1 }; % |= { .x = 9; { "b": 2 } }"#,
                    value!({}),
                    true,
                ),
                (
                    r#"., err |= parse_key_value("b=2")"#,
                    value!({ "a": 1 }),
                    true,
                ),
                (
                    r#"., err |= object(parse_json!("123"))"#,
                    value!({ "a": 1 }),
                    true,
                ),
                // `ok` and `err` alias or overlap:
                (
                    r#".a = object!(.a); .a, .a |= parse_key_value("b=2")"#,
                    value!({ "a": { "x": 1 } }),
                    true,
                ),
                (
                    r#".a = object!(.a); .a, .a |= object(parse_json!("123"))"#,
                    value!({ "a": { "x": 1 } }),
                    true,
                ),
                (
                    r#"., .err |= parse_key_value("b=2")"#,
                    value!({ "a": 1 }),
                    true,
                ),
                (
                    r#"., .err |= object(parse_json!("123"))"#,
                    value!({ "a": 1 }),
                    true,
                ),
                // Runtime non-object target:
                (r#". |= { "b": 2 }"#, value!(1), true),
                (r#"., err |= parse_key_value("b=2")"#, value!(1), true),
                // RHS mutates target (must fall back and preserve snapshot semantics):
                (r#". |= { del(.a); { "b": 2 } }"#, value!({ "a": 1 }), false),
                (r#". |= { .a = 99; { "b": 2 } }"#, value!({ "a": 1 }), false),
                (
                    r#". |= { for_each(.) -> |_k, _v| { .a = 99 }; { "b": 2 } }"#,
                    value!({ "a": 1 }),
                    false,
                ),
                // Negative index shifting elements across deeper distinct fields:
                (
                    r#"
                    .a = if .long == true {
                        [{ "b": { "x": 1 }, "c": 0 }, { "b": { "w": 9 }, "c": 0 }]
                    } else {
                        [{ "b": { "x": 1 }, "c": 0 }]
                    }
                    .a[0].b |= { .a[-2].c = 20; { "y": 2 } }
                    "#,
                    value!({ "long": false }),
                    false,
                ),
            ];

            for (src, initial, expected_in_place) in cases {
                let optimized = compile(src, &crate::stdlib::all())
                    .unwrap_or_else(|d| panic!("compile failed for `{src}`: {d:?}"))
                    .program;
                assert_eq!(
                    find_last_assignment(&optimized).merge_in_place,
                    *expected_in_place,
                    "unexpected merge_in_place flag for `{src}`"
                );
                let mut baseline = optimized.clone();
                for expr in baseline.expressions.exprs_mut() {
                    disable_merge_in_place(expr);
                }

                let mut opt_target = TargetValue {
                    value: initial.clone(),
                    metadata: value!({}),
                    secrets: Secrets::default(),
                };
                let mut base_target = TargetValue {
                    value: initial.clone(),
                    metadata: value!({}),
                    secrets: Secrets::default(),
                };

                let opt_res =
                    Runtime::default().resolve(&mut opt_target, &optimized, &TimeZone::default());
                let base_res =
                    Runtime::default().resolve(&mut base_target, &baseline, &TimeZone::default());

                assert_eq!(opt_res, base_res, "result mismatch for `{src}`");
                assert_eq!(
                    opt_target.value, base_target.value,
                    "event mismatch for `{src}`"
                );
                assert_eq!(
                    opt_target.metadata, base_target.metadata,
                    "metadata mismatch for `{src}`"
                );
            }
        }
    }
}
