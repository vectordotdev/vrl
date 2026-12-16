use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use crate::compiler::context::BindingScopeGuard;
use crate::compiler::expression::{Block, Expr, Resolved};
use crate::compiler::parser::ast::{self, ForPattern, Ident};
use crate::compiler::state::{TypeInfo, TypeState};
use crate::compiler::type_def::Details;
use crate::compiler::{Context, Expression, ExpressionError, Span, TypeDef, codes};
use crate::diagnostic::{DiagnosticMessage, Label};
use crate::path::PathPrefix;
use crate::value::kind::Collection;
use crate::value::{Kind, ObjectMap, Value};

pub(crate) const MAX_LOOP_REPASSES: usize = 128;
pub(crate) const MAX_CACHE_ENTRIES_PER_LOOP: usize = 16;

#[derive(Debug, Clone, PartialEq)]
pub struct For {
    pub span: Span,
    pub pattern: ForPattern,
    pub iterable: Box<Expr>,
    pub block: Block,
}

#[derive(Debug)]
enum LoopItem {
    Single(Value),
    KeyValue(Value, Value),
}

impl For {
    #[must_use]
    pub fn new(span: Span, pattern: ForPattern, iterable: Box<Expr>, block: Block) -> Self {
        Self {
            span,
            pattern,
            iterable,
            block,
        }
    }

    fn resolve_items<'a, I>(
        &self,
        ctx: &mut Context,
        first_ident: Option<&'a Ident>,
        second_ident: Option<&'a Ident>,
        items: I,
    ) -> Resolved
    where
        I: IntoIterator<Item = Result<LoopItem, ExpressionError>>,
    {
        let mut guard = BindingScopeGuard::new(ctx, first_ident, second_ident);

        for item_res in items {
            guard.ctx_mut().checkpoint()?;
            let item = item_res?;
            match item {
                LoopItem::Single(value) => guard.set_single(value),
                LoopItem::KeyValue(key, value) => guard.set_key_value(key, value),
            }

            match self.block.resolve_unused(guard.ctx_mut()) {
                Ok(()) | Err(ExpressionError::Continue { .. }) => {}
                Err(ExpressionError::Break { .. }) => break,
                Err(err) => return Err(err),
            }
        }

        Ok(Value::Null)
    }

    fn resolve_array(&self, arr: Vec<Value>, ctx: &mut Context) -> Resolved {
        match &self.pattern {
            ForPattern::Single(val_node) => {
                let first_ident = (!is_wildcard(val_node.inner())).then(|| val_node.inner());
                let items = arr.into_iter().map(|v| Ok(LoopItem::Single(v)));
                self.resolve_items(ctx, first_ident, None, items)
            }
            ForPattern::KeyValue(key_node, val_node) => {
                let has_first = !is_wildcard(key_node.inner());
                let first_ident = has_first.then(|| key_node.inner());
                let second_ident = (!is_wildcard(val_node.inner())).then(|| val_node.inner());

                let span = self.span;
                let items = arr.into_iter().enumerate().map(move |(idx, item)| {
                    let key_val = if has_first {
                        let idx_i64 = i64::try_from(idx).map_err(|_| ExpressionError::Error {
                            message: "array index overflow".to_string(),
                            labels: vec![Label::primary("array index overflow", span)],
                            notes: vec![],
                        })?;
                        Value::Integer(idx_i64)
                    } else {
                        Value::Null
                    };
                    Ok(LoopItem::KeyValue(key_val, item))
                });
                self.resolve_items(ctx, first_ident, second_ident, items)
            }
        }
    }

    fn resolve_object(&self, map: ObjectMap, ctx: &mut Context) -> Resolved {
        match &self.pattern {
            ForPattern::KeyValue(key_node, val_node) => {
                let has_first = !is_wildcard(key_node.inner());
                let first_ident = has_first.then(|| key_node.inner());
                let second_ident = (!is_wildcard(val_node.inner())).then(|| val_node.inner());

                let items = map.into_iter().map(move |(key, val)| {
                    let key_val = if has_first {
                        Value::from(key)
                    } else {
                        Value::Null
                    };
                    Ok(LoopItem::KeyValue(key_val, val))
                });
                self.resolve_items(ctx, first_ident, second_ident, items)
            }
            ForPattern::Single(_) => {
                let message = "iterating over an object requires a key-value pattern: 'for key, value in ...'".to_string();
                Err(ExpressionError::Error {
                    labels: vec![Label::primary(&message, self.span)],
                    message,
                    notes: vec![],
                })
            }
        }
    }
}

impl For {
    fn eval_for_body_fixed_point(
        &self,
        pre_loop_state: &TypeState,
        iterable_kind: &Kind,
        ctx: &mut LoopEvalContext,
        track_errors: bool,
    ) -> ForBodyFixedPoint {
        let mut current_state = pre_loop_state.clone();
        let body_footprint = LoopFootprint::for_block_with_pattern(&self.pattern, &self.block);
        let mut budget_widened = ctx.remaining_repasses == 0;
        if budget_widened {
            body_footprint.widen_written_state(&mut current_state);
        }

        let mut accumulated_break_state: Option<TypeState> = None;
        let mut accumulated_return_state: Option<TypeState> = None;
        let mut accumulated_error_state: Option<TypeState> = None;
        let mut fallible = false;
        let mut final_returns = Kind::never();
        let mut iterations = 0;

        loop {
            let mut iter_state = current_state.clone();
            let pattern_idents = bind_for_pattern(&self.pattern, iterable_kind, &mut iter_state);

            let flow = eval_loop_block_with_ctx(&self.block, &iter_state, ctx, track_errors);
            fallible |= flow.result.is_fallible();
            final_returns = final_returns.union(flow.result.returns().clone());

            let restore_and_canon = |opt: Option<TypeState>| {
                opt.map(|mut s| {
                    restore_pattern_variables(&mut s, pre_loop_state, &pattern_idents);
                    canonicalize_type_state(&mut s);
                    s
                })
            };

            let back_edge_state =
                restore_and_canon(merge_opt_state(flow.normal, flow.continue_state));

            accumulated_break_state =
                merge_opt_state(accumulated_break_state, restore_and_canon(flow.break_state));
            if let Some(ref mut brk) = accumulated_break_state {
                canonicalize_type_state(brk);
            }
            accumulated_return_state = merge_opt_state(
                accumulated_return_state,
                restore_and_canon(flow.return_state),
            );
            if let Some(ref mut ret) = accumulated_return_state {
                canonicalize_type_state(ret);
            }
            accumulated_error_state =
                merge_opt_state(accumulated_error_state, restore_and_canon(flow.error_state));
            if let Some(ref mut err) = accumulated_error_state {
                canonicalize_type_state(err);
            }

            let mut next_state = match back_edge_state {
                Some(back_state) => current_state.clone().merge(back_state),
                None => current_state.clone(),
            };
            canonicalize_type_state(&mut next_state);

            if next_state == current_state || budget_widened {
                current_state = next_state;
                break;
            }

            if ctx.remaining_repasses == 0 {
                body_footprint.widen_written_state(&mut next_state);
                current_state = next_state;
                budget_widened = true;
                continue;
            }
            ctx.remaining_repasses -= 1;

            iterations += 1;
            if iterations >= WIDEN_AFTER_ITERATIONS {
                widen_differing_states(
                    &current_state,
                    &mut next_state,
                    iterations >= FALLBACK_WIDEN_ITERATIONS,
                );
            }
            current_state = next_state;
        }

        ForBodyFixedPoint {
            header_state: current_state,
            break_state: accumulated_break_state,
            return_state: accumulated_return_state,
            error_state: accumulated_error_state,
            fallible,
            returns: final_returns,
            budget_widened,
        }
    }

    pub(crate) fn eval_for_in_loop_with_ctx(
        &self,
        state: &TypeState,
        ctx: &mut LoopEvalContext,
    ) -> (TypeState, LoopFlow) {
        self.eval_for_in_loop_inner(state, ctx, false)
    }

    fn eval_for_in_loop_inner(
        &self,
        state: &TypeState,
        ctx: &mut LoopEvalContext,
        track_errors: bool,
    ) -> (TypeState, LoopFlow) {
        let footprint = LoopFootprint::for_expr(self);
        let projected_input =
            (!footprint.opaque && !track_errors).then(|| footprint.project(state));

        if let Some(ref input) = projected_input
            && let Some(cached) = ctx.lookup(self.span, input)
        {
            return cached.apply(state);
        }

        let iter_flow = eval_loop_expr_inner(&self.iterable, state, ctx, track_errors);
        let Some(mut pre_loop_state) = iter_flow.normal else {
            let mut fallback_header = self.iterable.type_info(state).state;
            canonicalize_type_state(&mut fallback_header);
            return (
                fallback_header,
                LoopFlow {
                    normal: None,
                    break_state: iter_flow.break_state,
                    continue_state: iter_flow.continue_state,
                    return_state: iter_flow.return_state,
                    error_state: iter_flow.error_state,
                    result: TypeDef::never()
                        .maybe_fallible(iter_flow.result.is_fallible())
                        .with_returns(iter_flow.result.returns().clone()),
                },
            );
        };

        canonicalize_type_state(&mut pre_loop_state);
        let fixed = self.eval_for_body_fixed_point(
            &pre_loop_state,
            iter_flow.result.kind(),
            ctx,
            track_errors,
        );

        let mut post_loop_normal =
            merge_opt_state(Some(fixed.header_state.clone()), fixed.break_state)
                .expect("at least header_state")
                .merge(pre_loop_state);
        canonicalize_type_state(&mut post_loop_normal);

        let result_flow = LoopFlow {
            normal: Some(post_loop_normal),
            break_state: iter_flow.break_state,
            continue_state: iter_flow.continue_state,
            return_state: merge_opt_state(iter_flow.return_state, fixed.return_state),
            error_state: merge_opt_state(iter_flow.error_state, fixed.error_state),
            result: TypeDef::null()
                .maybe_fallible(iter_flow.result.is_fallible() || fixed.fallible)
                .with_returns(iter_flow.result.returns().clone().union(fixed.returns)),
        };

        if let Some(input) = projected_input
            && !fixed.budget_widened
        {
            ctx.insert(
                self.span,
                input,
                CachedLoopEntry::from_result(&footprint, &fixed.header_state, &result_flow),
            );
        }

        (fixed.header_state, result_flow)
    }

    pub(crate) fn resolve_loop_type_info(&self, state: &TypeState) -> (TypeState, TypeInfo) {
        let mut ctx = LoopEvalContext::new();
        self.resolve_loop_type_info_with_ctx(state, &mut ctx)
    }

    pub(crate) fn resolve_loop_type_info_with_ctx(
        &self,
        state: &TypeState,
        ctx: &mut LoopEvalContext,
    ) -> (TypeState, TypeInfo) {
        let (header_state, flow) = self.eval_for_in_loop_with_ctx(state, ctx);
        let mut final_state = merge_opt_state(
            flow.normal,
            merge_opt_state(flow.break_state, flow.continue_state),
        )
        .unwrap_or_else(|| header_state.clone());
        canonicalize_type_state(&mut final_state);
        (header_state, TypeInfo::new(final_state, flow.result))
    }
}

impl Expression for For {
    fn resolve(&self, ctx: &mut Context) -> Resolved {
        let collection = self.iterable.resolve(ctx)?;
        match collection {
            Value::Array(arr) => self.resolve_array(arr, ctx),
            Value::Object(map) => self.resolve_object(map, ctx),
            other => {
                let message = format!("expected array or object, got {}", other.kind_str());
                Err(ExpressionError::Error {
                    labels: vec![Label::primary(&message, self.span)],
                    message,
                    notes: vec![],
                })
            }
        }
    }

    fn type_info(&self, state: &TypeState) -> TypeInfo {
        self.resolve_loop_type_info(state).1
    }
}

struct ForBodyFixedPoint {
    header_state: TypeState,
    break_state: Option<TypeState>,
    return_state: Option<TypeState>,
    error_state: Option<TypeState>,
    fallible: bool,
    returns: Kind,
    budget_widened: bool,
}

pub(crate) struct LoopFlow {
    pub(crate) normal: Option<TypeState>,
    pub(crate) break_state: Option<TypeState>,
    pub(crate) continue_state: Option<TypeState>,
    pub(crate) return_state: Option<TypeState>,
    pub(crate) error_state: Option<TypeState>,
    pub(crate) result: TypeDef,
}

impl LoopFlow {
    fn from_type_info(info: TypeInfo, input_state: &TypeState) -> Self {
        let error_state = info
            .result
            .is_fallible()
            .then(|| input_state.clone().merge(info.state.clone()));
        let normal = (!info.result.is_never()).then_some(info.state);
        Self {
            normal,
            break_state: None,
            continue_state: None,
            return_state: None,
            error_state,
            result: info.result,
        }
    }

    fn never() -> Self {
        Self {
            normal: None,
            break_state: None,
            continue_state: None,
            return_state: None,
            error_state: None,
            result: TypeDef::never(),
        }
    }

    fn merge_branch(
        self,
        other: Self,
        combine_result: impl FnOnce(TypeDef, TypeDef) -> TypeDef,
    ) -> Self {
        Self {
            normal: merge_opt_state(self.normal, other.normal),
            break_state: merge_opt_state(self.break_state, other.break_state),
            continue_state: merge_opt_state(self.continue_state, other.continue_state),
            return_state: merge_opt_state(self.return_state, other.return_state),
            error_state: merge_opt_state(self.error_state, other.error_state),
            result: combine_result(self.result, other.result),
        }
    }

    fn with_prefix(mut self, prefix: Self) -> Self {
        if prefix.result.is_fallible() {
            self.result = self.result.fallible();
        }
        self.result
            .returns_mut()
            .merge_keep(prefix.result.returns().clone(), false);
        self.break_state = merge_opt_state(prefix.break_state, self.break_state);
        self.continue_state = merge_opt_state(prefix.continue_state, self.continue_state);
        self.return_state = merge_opt_state(prefix.return_state, self.return_state);
        self.error_state = merge_opt_state(prefix.error_state, self.error_state);
        self
    }

    fn with_result(mut self, result: TypeDef) -> Self {
        self.result = result;
        self
    }

    fn catch_return(mut self) -> Self {
        self.error_state = merge_opt_state(self.error_state, self.return_state.take());
        *self.result.returns_mut() = Kind::never();
        self
    }

    fn diverge_abort(self) -> Self {
        Self {
            normal: None,
            break_state: self.break_state,
            continue_state: self.continue_state,
            return_state: self.return_state,
            error_state: merge_opt_state(self.error_state, self.normal),
            result: TypeDef::never()
                .maybe_fallible(self.result.is_fallible())
                .with_returns(self.result.returns().clone()),
        }
    }

    fn diverge_return(self) -> Self {
        let mut returns = self.result.returns().clone();
        if self.normal.is_some() {
            returns.merge_keep(self.result.kind().clone(), false);
        }
        Self {
            normal: None,
            break_state: self.break_state,
            continue_state: self.continue_state,
            return_state: merge_opt_state(self.return_state, self.normal),
            error_state: self.error_state,
            result: TypeDef::never()
                .maybe_fallible(self.result.is_fallible())
                .with_returns(returns),
        }
    }
}

struct LoopFlowSeq {
    normal: Option<TypeState>,
    break_state: Option<TypeState>,
    continue_state: Option<TypeState>,
    return_state: Option<TypeState>,
    error_state: Option<TypeState>,
    fallible: bool,
    returns: Kind,
}

impl LoopFlowSeq {
    fn new(state: &TypeState) -> Self {
        Self {
            normal: Some(state.clone()),
            break_state: None,
            continue_state: None,
            return_state: None,
            error_state: None,
            fallible: false,
            returns: Kind::never(),
        }
    }

    fn step_with_ctx(
        &mut self,
        expr: &Expr,
        track_fallibility: bool,
        ctx: &mut LoopEvalContext,
        track_errors: bool,
    ) -> Option<TypeDef> {
        let active_state = self.normal.as_ref()?;
        let flow = eval_loop_expr_inner(expr, active_state, ctx, track_errors);
        if track_fallibility && flow.result.is_fallible() {
            self.fallible = true;
        }
        self.returns
            .merge_keep(flow.result.returns().clone(), false);
        self.normal = flow.normal;
        self.break_state = merge_opt_state(self.break_state.take(), flow.break_state);
        self.continue_state = merge_opt_state(self.continue_state.take(), flow.continue_state);
        self.return_state = merge_opt_state(self.return_state.take(), flow.return_state);
        self.error_state = merge_opt_state(self.error_state.take(), flow.error_state);
        Some(flow.result)
    }

    fn finish(self, result: TypeDef) -> LoopFlow {
        LoopFlow {
            normal: self.normal,
            break_state: self.break_state,
            continue_state: self.continue_state,
            return_state: self.return_state,
            error_state: self.error_state,
            result: result
                .maybe_fallible(self.fallible)
                .with_returns(self.returns),
        }
    }

    fn finish_never(self) -> LoopFlow {
        LoopFlow {
            normal: None,
            break_state: self.break_state,
            continue_state: self.continue_state,
            return_state: self.return_state,
            error_state: self.error_state,
            result: TypeDef::never()
                .maybe_fallible(self.fallible)
                .with_returns(self.returns),
        }
    }
}

fn merge_opt_state(a: Option<TypeState>, b: Option<TypeState>) -> Option<TypeState> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.merge(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

pub(crate) fn expr_contains_loop_jump(expr: &Expr) -> bool {
    expr_matches_control_flow(expr, false, true)
}

pub(crate) fn expr_contains_for(expr: &Expr) -> bool {
    expr_matches_control_flow(expr, true, false)
}

pub(crate) fn expr_needs_loop_eval(expr: &Expr) -> bool {
    expr_matches_control_flow(expr, true, true)
}

fn expr_matches_control_flow(expr: &Expr, include_nested_for: bool, include_exits: bool) -> bool {
    use crate::compiler::expression::{FunctionCall, container::Variant, query::Target, unary};

    let call_matches_control_flow = |call: &FunctionCall| {
        (include_exits && call.closure().is_some_and(closure_may_exit_with_error))
            || call.arguments().iter().any(|arg| {
                expr_matches_control_flow(arg.inner().expr(), include_nested_for, include_exits)
            })
            || (include_nested_for
                && call.closure().is_some_and(|closure| {
                    closure
                        .block
                        .exprs()
                        .iter()
                        .any(|e| expr_matches_control_flow(e, true, false))
                }))
    };

    match expr {
        Expr::Break(_) | Expr::Continue(_) => include_exits,
        Expr::Abort(abort) => {
            include_exits
                || abort.message().is_some_and(|message| {
                    expr_matches_control_flow(message, include_nested_for, include_exits)
                })
        }
        Expr::Return(ret) => {
            include_exits
                || expr_matches_control_flow(ret.expr(), include_nested_for, include_exits)
        }
        // A nested `for` loop captures jumps from its body, but jumps inside its
        // `iterable` still target the enclosing `for` loop. When evaluating with a
        // shared `LoopEvalContext`, nested `for` loops must also go through
        // `eval_loop_expr_with_ctx` so they share the summary cache and pass budget.
        Expr::For(for_expr) => {
            include_nested_for
                || expr_matches_control_flow(&for_expr.iterable, false, include_exits)
        }
        Expr::Literal(_) | Expr::Variable(_) | Expr::Noop(_) => false,
        // Arguments can abort, return, or contain a nested loop. An abort from a
        // callback can also reach a handler around the call.
        Expr::FunctionCall(call) => call_matches_control_flow(call),
        Expr::Container(container) => match &container.variant {
            Variant::Group(group) => {
                expr_matches_control_flow(group.inner_expr(), include_nested_for, include_exits)
            }
            Variant::Block(block) => block
                .exprs()
                .iter()
                .any(|e| expr_matches_control_flow(e, include_nested_for, include_exits)),
            Variant::Array(array) => array
                .iter()
                .any(|e| expr_matches_control_flow(e, include_nested_for, include_exits)),
            Variant::Object(object) => object
                .values()
                .any(|e| expr_matches_control_flow(e, include_nested_for, include_exits)),
        },
        Expr::IfStatement(if_stmt) => {
            if_stmt
                .predicate
                .block()
                .exprs()
                .iter()
                .any(|e| expr_matches_control_flow(e, include_nested_for, include_exits))
                || if_stmt
                    .if_block
                    .exprs()
                    .iter()
                    .any(|e| expr_matches_control_flow(e, include_nested_for, include_exits))
                || if_stmt.else_block.as_ref().is_some_and(|b| {
                    b.exprs()
                        .iter()
                        .any(|e| expr_matches_control_flow(e, include_nested_for, include_exits))
                })
        }
        Expr::Op(op) => {
            (include_nested_for && include_exits && op.opcode == ast::Opcode::Err)
                || expr_matches_control_flow(&op.lhs, include_nested_for, include_exits)
                || expr_matches_control_flow(&op.rhs, include_nested_for, include_exits)
        }
        Expr::Assignment(assignment) => match assignment.variant() {
            crate::compiler::expression::assignment::Variant::Single { expr, .. } => {
                expr_matches_control_flow(expr, include_nested_for, include_exits)
            }
            crate::compiler::expression::assignment::Variant::Infallible { expr, .. } => {
                (include_nested_for && include_exits)
                    || expr_matches_control_flow(expr, include_nested_for, include_exits)
            }
        },
        Expr::Query(query) => match query.target() {
            Target::Internal(_) | Target::External(_) => false,
            Target::FunctionCall(call) => call_matches_control_flow(call),
            Target::Container(container) => expr_matches_control_flow(
                &Expr::Container(container.clone()),
                include_nested_for,
                include_exits,
            ),
        },
        Expr::Unary(unary) => match unary.variant() {
            unary::Variant::Not(not) => {
                expr_matches_control_flow(not.inner_expr(), include_nested_for, include_exits)
            }
        },
    }
}

fn eval_loop_sequence(
    exprs: &[Expr],
    state: &TypeState,
    ctx: &mut LoopEvalContext,
    track_errors: bool,
    reset_per_expr: bool,
) -> LoopFlow {
    let mut seq = LoopFlowSeq::new(state);
    let mut result = TypeDef::null();
    let mut after_never_expression = false;

    for expr in exprs {
        if reset_per_expr {
            ctx.reset();
        }
        let Some(expr_result) = seq.step_with_ctx(expr, !after_never_expression, ctx, track_errors)
        else {
            break;
        };
        if expr_result.is_never() {
            after_never_expression = true;
        }
        result = expr_result;
    }
    seq.finish(result)
}

pub(crate) fn program_type_info(block: &Block, state: &TypeState) -> TypeInfo {
    if !block.exprs().iter().any(expr_contains_for) {
        return block.type_info(state);
    }

    // Give independent root expressions their own loop analysis budget, and track
    // uncaught runtime-error / abort exit states for the final program schema.
    let flow = eval_loop_sequence(
        block.exprs(),
        state,
        &mut LoopEvalContext::new(),
        true,
        true,
    );
    let final_state = merge_opt_state(
        flow.normal,
        merge_opt_state(flow.return_state, flow.error_state),
    )
    .unwrap_or_else(|| block.type_info(state).state);
    TypeInfo::new(final_state, flow.result)
}

fn eval_loop_block_with_ctx(
    block: &Block,
    state: &TypeState,
    ctx: &mut LoopEvalContext,
    track_errors: bool,
) -> LoopFlow {
    if !track_errors && !block.exprs().iter().any(expr_needs_loop_eval) {
        return LoopFlow::from_type_info(block.type_info(state), state);
    }

    let parent_locals = state.local.clone();
    let mut flow = eval_loop_sequence(block.exprs(), state, ctx, track_errors, false);
    if block.is_scoped() {
        let apply_scope = |opt: &mut Option<TypeState>| {
            if let Some(s) = opt {
                s.local = parent_locals.clone().apply_child_scope(s.local.clone());
            }
        };
        apply_scope(&mut flow.normal);
        apply_scope(&mut flow.break_state);
        apply_scope(&mut flow.continue_state);
        apply_scope(&mut flow.return_state);
        apply_scope(&mut flow.error_state);
    }
    flow
}

fn record_arg_exit_states(
    arg_error: Option<TypeState>,
    arg_return: Option<TypeState>,
    error_state: &mut Option<TypeState>,
    caught_return_state: &mut Option<TypeState>,
) {
    *error_state = merge_opt_state(error_state.take(), arg_error);
    if let Some(ret_state) = arg_return {
        *caught_return_state = merge_opt_state(caught_return_state.take(), Some(ret_state.clone()));
        *error_state = merge_opt_state(error_state.take(), Some(ret_state));
    }
}

const MAX_ISOLATED_MUTATING_ARGS: usize = 8;

/// Converges a subset of call arguments to a bounded fixed point starting from `initial_state`.
fn converge_argument_subset(
    args: &[ast::Node<crate::compiler::expression::FunctionArgument>],
    subset_indices: &[usize],
    initial_state: &TypeState,
    subset_footprint: &LoopFootprint,
    ctx: &mut LoopEvalContext,
    track_errors: bool,
) -> (TypeState, bool) {
    let mut acc = initial_state.clone();
    canonicalize_type_state(&mut acc);
    if subset_indices.is_empty() {
        return (acc, false);
    }
    if let &[only_idx] = subset_indices {
        let flow = eval_loop_expr_inner(args[only_idx].inner().expr(), &acc, ctx, track_errors);
        if let Some(next_state) = flow.normal {
            acc = acc.merge(next_state);
            canonicalize_type_state(&mut acc);
        }
        return (acc, false);
    }

    let mut budget_widened = ctx.is_exhausted();
    if budget_widened {
        subset_footprint.widen_written_state(&mut acc);
    }
    let mut iterations = 0;

    loop {
        let mut next_acc = acc.clone();
        for &idx in subset_indices {
            let flow = eval_loop_expr_inner(args[idx].inner().expr(), &acc, ctx, track_errors);
            if let Some(next_state) = flow.normal {
                next_acc = next_acc.merge(next_state);
            }
        }
        canonicalize_type_state(&mut next_acc);

        if next_acc == acc || budget_widened {
            acc = next_acc;
            break;
        }

        if !ctx.consume_repass() {
            subset_footprint.widen_written_state(&mut next_acc);
            acc = next_acc;
            budget_widened = true;
            continue;
        }

        iterations += 1;
        if iterations >= WIDEN_AFTER_ITERATIONS {
            widen_differing_states(&acc, &mut next_acc, iterations >= FALLBACK_WIDEN_ITERATIONS);
        }
        acc = next_acc;
    }

    (acc, budget_widened)
}

struct UnorderedArgEvalState<'a> {
    ctx: &'a mut LoopEvalContext,
    track_errors: bool,
    error_state: &'a mut Option<TypeState>,
    caught_return_state: &'a mut Option<TypeState>,
    results: Vec<Option<TypeDef>>,
}

impl UnorderedArgEvalState<'_> {
    fn eval(&mut self, idx: usize, expr: &Expr, input: &TypeState) -> Option<TypeState> {
        let flow = eval_loop_expr_inner(expr, input, self.ctx, self.track_errors);
        record_arg_exit_states(
            flow.error_state,
            flow.return_state,
            self.error_state,
            self.caught_return_state,
        );
        self.results[idx] = Some(flow.result);
        flow.normal
    }
}

fn footprint_for_indices(arg_footprints: &[LoopFootprint], indices: &[usize]) -> LoopFootprint {
    let mut combined = LoopFootprint::default();
    for &idx in indices {
        combined.merge_from(&arg_footprints[idx]);
    }
    combined
}

fn eval_mutating_unordered_args(
    args: &[ast::Node<crate::compiler::expression::FunctionArgument>],
    arg_footprints: &[LoopFootprint],
    mutating_indices: &[usize],
    initial_state: &TypeState,
    eval_state: &mut UnorderedArgEvalState<'_>,
) -> TypeState {
    let mut final_acc = initial_state.clone();
    canonicalize_type_state(&mut final_acc);

    if let &[only_mut] = mutating_indices {
        if let Some(next_state) =
            eval_state.eval(only_mut, args[only_mut].inner().expr(), initial_state)
        {
            final_acc = final_acc.merge(next_state);
            canonicalize_type_state(&mut final_acc);
        }
        return final_acc;
    }

    if mutating_indices.is_empty() {
        return final_acc;
    }

    let full_footprint = footprint_for_indices(arg_footprints, mutating_indices);
    let (full_acc, full_exhausted) = converge_argument_subset(
        args,
        mutating_indices,
        initial_state,
        &full_footprint,
        eval_state.ctx,
        eval_state.track_errors,
    );
    let isolate_siblings = !full_exhausted && mutating_indices.len() <= MAX_ISOLATED_MUTATING_ARGS;
    if !isolate_siblings {
        final_acc = full_acc.clone();
    }

    for &m in mutating_indices {
        let input_m = if isolate_siblings && !eval_state.ctx.is_exhausted() {
            let subset: Vec<usize> = mutating_indices
                .iter()
                .copied()
                .filter(|&idx| idx != m)
                .collect();
            let subset_footprint = footprint_for_indices(arg_footprints, &subset);
            converge_argument_subset(
                args,
                &subset,
                initial_state,
                &subset_footprint,
                eval_state.ctx,
                eval_state.track_errors,
            )
            .0
        } else {
            full_acc.clone()
        };

        if let Some(next_state) = eval_state.eval(m, args[m].inner().expr(), &input_m) {
            final_acc = final_acc.merge(next_state);
        }
    }
    canonicalize_type_state(&mut final_acc);
    final_acc
}

/// Re-evaluates unordered call arguments without feeding any argument's own output
/// back into itself (directly or transitively), so sibling dependencies in any
/// runtime order converge for error recovery and call fallibility.
fn iterate_unordered_call_arguments(
    call: &crate::compiler::expression::FunctionCall,
    initial_state: &TypeState,
    ctx: &mut LoopEvalContext,
    track_errors: bool,
    error_state: &mut Option<TypeState>,
    caught_return_state: &mut Option<TypeState>,
) -> (TypeState, TypeDef, bool) {
    let args = call.arguments();
    let is_speculative = call.is_speculative_placeholder();
    let arg_footprints: Vec<LoopFootprint> = args
        .iter()
        .map(|arg| LoopFootprint::for_call_arg(arg.inner().expr(), is_speculative))
        .collect();
    let mutating_indices: Vec<usize> = arg_footprints
        .iter()
        .enumerate()
        .filter_map(|(idx, fp)| fp.writes_state().then_some(idx))
        .collect();

    let mut eval_state = UnorderedArgEvalState {
        ctx,
        track_errors,
        error_state,
        caught_return_state,
        results: vec![None; args.len()],
    };
    let final_acc = eval_mutating_unordered_args(
        args,
        &arg_footprints,
        &mutating_indices,
        initial_state,
        &mut eval_state,
    );

    for (idx, fp) in arg_footprints.iter().enumerate() {
        if !fp.writes_state() {
            eval_state.eval(idx, args[idx].inner().expr(), &final_acc);
        }
    }

    // Re-check argument type constraints and callee `type_def` under the converged state
    // without re-evaluating arguments against their own outputs.
    let (converged_info, converged_may_fail) =
        call.eval_with_arg_mapper(&final_acc, false, |arg, _st| {
            call.arguments()
                .iter()
                .position(|a| std::ptr::eq(a.inner().expr(), arg))
                .and_then(|idx| eval_state.results[idx].clone())
                .expect("every argument was evaluated")
        });

    (final_acc, converged_info.result, converged_may_fail)
}

fn eval_function_call_with_ctx(
    call: &crate::compiler::expression::FunctionCall,
    state: &TypeState,
    ctx: &mut LoopEvalContext,
    track_errors: bool,
) -> LoopFlow {
    let mut error_state = None;
    let mut caught_return_state = None;
    let ordered_arguments = call.evaluates_arguments_in_order();
    let mut reaches_call = true;
    let mut any_arg_mutated = false;
    // Functions without a declared evaluation order may evaluate arguments lazily
    // or out of source order (e.g. `decode_punycode`, `replace`), so accumulate
    // every normal-returning argument state and keep `normal` active.
    let mut arg_states = (!ordered_arguments).then(|| state.clone());
    let (mut info, mut may_fail) =
        call.eval_with_arg_mapper(state, ordered_arguments, |arg, st| {
            if !reaches_call {
                return TypeDef::never();
            }

            let flow = eval_loop_expr_inner(arg, st, ctx, track_errors);
            record_arg_exit_states(
                flow.error_state,
                flow.return_state,
                &mut error_state,
                &mut caught_return_state,
            );
            if let Some(next_state) = flow.normal {
                if !ordered_arguments && call.arguments().len() > 1 && next_state != *st {
                    any_arg_mutated = true;
                }
                if let Some(acc) = arg_states.take() {
                    arg_states = Some(acc.merge(next_state.clone()));
                }
                *st = next_state;
            } else if ordered_arguments {
                reaches_call = false;
            }
            flow.result
        });
    if !ordered_arguments
        && call.arguments().len() > 1
        && any_arg_mutated
        && let Some(ref mut acc) = arg_states
    {
        let (converged_acc, converged_result, converged_may_fail) =
            iterate_unordered_call_arguments(
                call,
                state,
                ctx,
                track_errors,
                &mut error_state,
                &mut caught_return_state,
            );
        *acc = converged_acc;
        may_fail |= converged_may_fail;
        info.result = info.result.union(converged_result);
    }
    if !ordered_arguments && let Some(ret_state) = caught_return_state {
        info.state = info.state.merge(ret_state);
    }
    // An enclosing handler can recover from a call failure even when `!`
    // suppresses static fallibility. A callback may also exit with a catchable
    // error (abort, return, nested bang call, or unhandled fallible expression)
    // after writing to variables or the target, without reporting a fallible
    // return type.
    // For unordered functions, any failing or returning argument can execute
    // after a sibling argument's mutation, even if a later argument overwrites
    // `*st` or the callee itself is infallible.
    let failing_closure = (track_errors && reaches_call)
        .then(|| call.closure())
        .flatten()
        .and_then(|closure| {
            let footprint = LoopFootprint::for_closure(closure);
            (closure.block_type_def.is_fallible() || footprint.may_exit_with_error)
                .then_some(footprint)
        });
    if (reaches_call && may_fail)
        || failing_closure.is_some()
        || (!ordered_arguments && error_state.is_some())
    {
        let mut recovery_state = match arg_states {
            Some(acc) => acc.merge(info.state.clone()),
            None => state.clone().merge(info.state.clone()),
        };
        if let Some(footprint) = failing_closure {
            footprint.widen_written_state(&mut recovery_state);
        }
        error_state = merge_opt_state(error_state, Some(recovery_state));
    }
    let result = if reaches_call {
        info.result
    } else {
        info.result.with_kind(Kind::never())
    };
    // Preserve `normal: Some(info.state)` for unordered calls even if an argument
    // diverges in source order, since lazy callees may skip that argument at runtime.
    LoopFlow {
        normal: reaches_call.then_some(info.state),
        break_state: None,
        continue_state: None,
        return_state: None,
        error_state,
        result,
    }
}

pub(crate) fn eval_loop_expr_with_ctx(
    expr: &Expr,
    state: &TypeState,
    ctx: &mut LoopEvalContext,
) -> LoopFlow {
    eval_loop_expr_inner(expr, state, ctx, false)
}

pub(crate) fn eval_error_coalesce_lhs(
    expr: &Expr,
    state: &TypeState,
    ctx: &mut LoopEvalContext,
) -> LoopFlow {
    eval_loop_expr_inner(expr, state, ctx, true).catch_return()
}

#[allow(clippy::too_many_lines)]
fn eval_loop_expr_inner(
    expr: &Expr,
    state: &TypeState,
    ctx: &mut LoopEvalContext,
    track_errors: bool,
) -> LoopFlow {
    use crate::compiler::expression::{assignment, container::Variant, query::Target, unary};
    use crate::parser::ast::Opcode;

    let is_leaf = matches!(expr, Expr::Literal(_) | Expr::Variable(_) | Expr::Noop(_))
        || matches!(
            expr,
            Expr::Query(q) if matches!(q.target(), Target::Internal(_) | Target::External(_))
        );
    if (!track_errors && !expr_needs_loop_eval(expr)) || is_leaf {
        return LoopFlow::from_type_info(expr.type_info(state), state);
    }

    match expr {
        Expr::Break(_) => LoopFlow {
            normal: None,
            break_state: Some(state.clone()),
            continue_state: None,
            return_state: None,
            error_state: None,
            result: TypeDef::never(),
        },
        Expr::Continue(_) => LoopFlow {
            normal: None,
            break_state: None,
            continue_state: Some(state.clone()),
            return_state: None,
            error_state: None,
            result: TypeDef::never(),
        },
        Expr::For(for_expr) => for_expr.eval_for_in_loop_inner(state, ctx, track_errors).1,
        Expr::FunctionCall(call) => eval_function_call_with_ctx(call, state, ctx, track_errors),
        Expr::Container(container) => match &container.variant {
            Variant::Group(group) => {
                eval_loop_expr_inner(group.inner_expr(), state, ctx, track_errors)
            }
            Variant::Block(block) => eval_loop_block_with_ctx(block, state, ctx, track_errors),
            Variant::Array(array) => {
                let mut seq = LoopFlowSeq::new(state);
                let mut type_defs = Vec::with_capacity(array.len());

                for item in array.iter() {
                    let Some(type_def) = seq.step_with_ctx(item, true, ctx, track_errors) else {
                        break;
                    };
                    let type_def = type_def.upgrade_undefined();
                    if type_def.is_never() || seq.normal.is_none() {
                        return seq.finish_never();
                    }
                    type_defs.push(type_def);
                }

                let collection = type_defs
                    .into_iter()
                    .enumerate()
                    .map(|(index, type_def)| (index.into(), type_def.into()))
                    .collect::<BTreeMap<_, _>>();
                seq.finish(TypeDef::array(collection))
            }
            Variant::Object(object) => {
                let mut seq = LoopFlowSeq::new(state);
                let mut type_defs = BTreeMap::new();

                for (k, item) in object.iter() {
                    let Some(type_def) = seq.step_with_ctx(item, true, ctx, track_errors) else {
                        break;
                    };
                    let type_def = type_def.upgrade_undefined();
                    if type_def.is_never() || seq.normal.is_none() {
                        return seq.finish_never();
                    }
                    type_defs.insert(k.clone(), type_def);
                }

                let collection = type_defs
                    .into_iter()
                    .map(|(field, type_def)| (field.into(), type_def.into()))
                    .collect::<BTreeMap<_, _>>();
                seq.finish(TypeDef::object(collection))
            }
        },
        Expr::IfStatement(if_stmt) => {
            let mut pred_flow =
                eval_loop_block_with_ctx(if_stmt.predicate.block(), state, ctx, track_errors);
            let Some(after_pred_state) = pred_flow.normal.take() else {
                return pred_flow;
            };

            let if_flow =
                eval_loop_block_with_ctx(&if_stmt.if_block, &after_pred_state, ctx, track_errors);
            let branch_flow = if let Some(else_block) = &if_stmt.else_block {
                let else_flow =
                    eval_loop_block_with_ctx(else_block, &after_pred_state, ctx, track_errors);
                if_flow.merge_branch(else_flow, TypeDef::union)
            } else {
                let fallthrough = LoopFlow {
                    normal: Some(after_pred_state),
                    break_state: None,
                    continue_state: None,
                    return_state: None,
                    error_state: None,
                    result: TypeDef::null(),
                };
                if_flow.merge_branch(fallthrough, |if_res, _| if_res.or_null())
            };
            branch_flow.with_prefix(pred_flow)
        }
        Expr::Assignment(assignment) => match assignment.variant() {
            assignment::Variant::Single { target, expr } => {
                let mut rhs_flow = eval_loop_expr_inner(expr, state, ctx, track_errors);
                let expr_result = rhs_flow.result.clone().impure();
                if let Some(ref mut s) = rhs_flow.normal {
                    let const_value = expr.resolve_constant(s);
                    target.insert_type_def(s, expr_result.clone().infallible(), const_value);
                }
                rhs_flow.with_result(expr_result)
            }
            assignment::Variant::Infallible {
                ok,
                err,
                expr,
                default,
            } => {
                let rhs_flow = eval_loop_expr_inner(expr, state, ctx, true).catch_return();
                let catch_state = merge_opt_state(rhs_flow.normal, rhs_flow.error_state);
                if let Some(mut s) = catch_state {
                    let expr_result = rhs_flow.result;
                    let ok_type = expr_result
                        .clone()
                        .union(TypeDef::from(default.kind()))
                        .infallible();
                    let err_type = TypeDef::from(Kind::bytes().or_null());
                    let assignment_result = expr_result.infallible().impure().or_bytes();
                    let const_value = expr.resolve_constant(&s);
                    ok.insert_type_def(&mut s, ok_type, const_value);
                    err.insert_type_def(&mut s, err_type, None);
                    LoopFlow {
                        normal: Some(s),
                        break_state: rhs_flow.break_state,
                        continue_state: rhs_flow.continue_state,
                        return_state: rhs_flow.return_state,
                        error_state: None,
                        result: assignment_result,
                    }
                } else {
                    LoopFlow {
                        normal: None,
                        break_state: rhs_flow.break_state,
                        continue_state: rhs_flow.continue_state,
                        return_state: rhs_flow.return_state,
                        error_state: None,
                        result: rhs_flow.result,
                    }
                }
            }
        },
        Expr::Op(op) => {
            let lhs_flow = if op.opcode == Opcode::Err {
                eval_error_coalesce_lhs(&op.lhs, state, ctx)
            } else {
                eval_loop_expr_inner(&op.lhs, state, ctx, track_errors)
            };
            let lhs_def = lhs_flow.result.clone();
            let lhs_value = op.lhs.resolve_constant(state);

            let coalesce_error_state = if op.opcode == Opcode::Err {
                let Some(error_state) = lhs_flow.error_state.clone() else {
                    return lhs_flow;
                };
                Some(error_state)
            } else {
                None
            };
            let (normal_from_lhs, rhs_input_state) = match lhs_flow.normal {
                None => match coalesce_error_state {
                    Some(error_state) => (None, error_state),
                    None => return lhs_flow,
                },
                Some(lhs_state) => {
                    let normal_from_lhs = match op.opcode {
                        Opcode::Err => Some(lhs_state.clone()),
                        Opcode::Or => {
                            if lhs_def.is_null() || lhs_value == Some(Value::Boolean(false)) {
                                None
                            } else if !(lhs_def.contains_null() || lhs_def.contains_boolean())
                                || lhs_value == Some(Value::Boolean(true))
                            {
                                return LoopFlow {
                                    normal: Some(lhs_state),
                                    break_state: lhs_flow.break_state,
                                    continue_state: lhs_flow.continue_state,
                                    return_state: lhs_flow.return_state,
                                    error_state: lhs_flow.error_state,
                                    result: lhs_def,
                                };
                            } else {
                                Some(lhs_state.clone())
                            }
                        }
                        Opcode::And => {
                            if lhs_def.is_null() || lhs_value == Some(Value::Boolean(false)) {
                                return LoopFlow {
                                    normal: Some(lhs_state),
                                    break_state: lhs_flow.break_state,
                                    continue_state: lhs_flow.continue_state,
                                    return_state: lhs_flow.return_state,
                                    error_state: lhs_flow.error_state,
                                    result: TypeDef::boolean()
                                        .maybe_fallible(lhs_def.is_fallible())
                                        .with_returns(lhs_def.returns().clone()),
                                };
                            } else if lhs_value == Some(Value::Boolean(true)) {
                                None
                            } else {
                                Some(lhs_state.clone())
                            }
                        }
                        _ => None,
                    };
                    (normal_from_lhs, coalesce_error_state.unwrap_or(lhs_state))
                }
            };

            let rhs_value = op.rhs.resolve_constant(&rhs_input_state);
            let mut rhs_flow = eval_loop_expr_inner(&op.rhs, &rhs_input_state, ctx, track_errors);
            if op.opcode == Opcode::Or {
                rhs_flow = rhs_flow.catch_return();
            }
            let rhs_def = rhs_flow.result;
            let normal = merge_opt_state(normal_from_lhs, rhs_flow.normal);
            let result = if normal.is_some() {
                op.compute_result_type(lhs_def, lhs_value.as_ref(), rhs_def, rhs_value.as_ref())
            } else {
                let mut returns = lhs_def.returns().clone();
                returns.merge_keep(rhs_def.returns().clone(), false);
                let fallible = if op.opcode == Opcode::Err {
                    rhs_def.is_fallible()
                } else {
                    lhs_def.is_fallible() || rhs_def.is_fallible()
                };
                TypeDef::never()
                    .maybe_fallible(fallible)
                    .with_returns(returns)
            };
            let mut error_state = if op.opcode == Opcode::Err {
                rhs_flow.error_state
            } else {
                merge_opt_state(lhs_flow.error_state, rhs_flow.error_state)
            };
            if result.is_fallible()
                && let Some(ref n) = normal
            {
                error_state = merge_opt_state(error_state, Some(n.clone()));
            }
            LoopFlow {
                normal,
                break_state: merge_opt_state(lhs_flow.break_state, rhs_flow.break_state),
                continue_state: merge_opt_state(lhs_flow.continue_state, rhs_flow.continue_state),
                return_state: merge_opt_state(lhs_flow.return_state, rhs_flow.return_state),
                error_state,
                result,
            }
        }
        Expr::Query(query) => match query.target() {
            Target::Container(container) => {
                let mut flow = eval_loop_expr_inner(
                    &Expr::Container(container.clone()),
                    state,
                    ctx,
                    track_errors,
                );
                if flow.normal.is_some() {
                    flow.result = flow.result.at_path(query.path());
                }
                flow
            }
            Target::FunctionCall(call) => {
                let mut flow = eval_function_call_with_ctx(call, state, ctx, track_errors);
                if flow.normal.is_some() {
                    flow.result = flow.result.at_path(query.path());
                }
                flow
            }
            Target::Internal(_) | Target::External(_) => unreachable!(),
        },
        Expr::Unary(unary) => match unary.variant() {
            unary::Variant::Not(not) => {
                let inner_flow = eval_loop_expr_inner(not.inner_expr(), state, ctx, track_errors);
                let base_result = if inner_flow.normal.is_some() {
                    TypeDef::boolean()
                } else {
                    TypeDef::never()
                };
                let result = base_result
                    .maybe_fallible(inner_flow.result.is_fallible())
                    .with_returns(inner_flow.result.returns().clone());
                inner_flow.with_result(result)
            }
        },
        Expr::Abort(abort) => match abort.message() {
            Some(msg) => eval_loop_expr_inner(msg, state, ctx, track_errors).diverge_abort(),
            None => LoopFlow {
                error_state: Some(state.clone()),
                ..LoopFlow::never()
            },
        },
        Expr::Return(ret) => {
            eval_loop_expr_inner(ret.expr(), state, ctx, track_errors).diverge_return()
        }
        Expr::Literal(_) | Expr::Variable(_) | Expr::Noop(_) => unreachable!(),
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct ProjectedLoopState {
    locals: BTreeMap<Ident, Details>,
    event: Option<Details>,
    metadata: Option<Kind>,
}

#[derive(Clone)]
pub(crate) struct LoopStatePatch {
    locals: BTreeMap<Ident, Details>,
    event: Option<Details>,
    metadata: Option<Kind>,
}

impl LoopStatePatch {
    pub(crate) fn apply(&self, base: &TypeState) -> TypeState {
        let mut out = base.clone();
        for (ident, details) in &self.locals {
            out.local.insert_variable(ident.clone(), details.clone());
        }
        if let Some(ref event) = self.event {
            out.external.update_target(event.clone());
        }
        if let Some(ref metadata) = self.metadata {
            out.external.update_metadata(metadata.clone());
        }
        canonicalize_type_state(&mut out);
        out
    }
}

struct CachedLoopEntry {
    header: LoopStatePatch,
    normal: Option<LoopStatePatch>,
    break_state: Option<LoopStatePatch>,
    continue_state: Option<LoopStatePatch>,
    return_state: Option<LoopStatePatch>,
    error_state: Option<LoopStatePatch>,
    result: TypeDef,
}

impl CachedLoopEntry {
    fn from_result(footprint: &LoopFootprint, header: &TypeState, flow: &LoopFlow) -> Self {
        Self {
            header: footprint.patch_from(header),
            normal: flow.normal.as_ref().map(|s| footprint.patch_from(s)),
            break_state: flow.break_state.as_ref().map(|s| footprint.patch_from(s)),
            continue_state: flow
                .continue_state
                .as_ref()
                .map(|s| footprint.patch_from(s)),
            return_state: flow.return_state.as_ref().map(|s| footprint.patch_from(s)),
            error_state: flow.error_state.as_ref().map(|s| footprint.patch_from(s)),
            result: flow.result.clone(),
        }
    }

    fn apply(&self, base: &TypeState) -> (TypeState, LoopFlow) {
        (
            self.header.apply(base),
            LoopFlow {
                normal: self.normal.as_ref().map(|p| p.apply(base)),
                break_state: self.break_state.as_ref().map(|p| p.apply(base)),
                continue_state: self.continue_state.as_ref().map(|p| p.apply(base)),
                return_state: self.return_state.as_ref().map(|p| p.apply(base)),
                error_state: self.error_state.as_ref().map(|p| p.apply(base)),
                result: self.result.clone(),
            },
        )
    }
}

pub(crate) struct LoopEvalContext {
    remaining_repasses: usize,
    cache: HashMap<Span, Vec<(ProjectedLoopState, CachedLoopEntry)>>,
}

impl LoopEvalContext {
    pub(crate) fn new() -> Self {
        Self::with_budget(MAX_LOOP_REPASSES)
    }

    pub(crate) fn with_budget(remaining_repasses: usize) -> Self {
        Self {
            remaining_repasses,
            cache: HashMap::new(),
        }
    }

    pub(crate) fn reset(&mut self) {
        self.remaining_repasses = MAX_LOOP_REPASSES;
        self.cache.clear();
    }

    pub(crate) fn invalidate(&mut self, span: Span) {
        self.cache.remove(&span);
    }

    pub(crate) const fn is_exhausted(&self) -> bool {
        self.remaining_repasses == 0
    }

    pub(crate) fn consume_repass(&mut self) -> bool {
        if self.remaining_repasses == 0 {
            false
        } else {
            self.remaining_repasses -= 1;
            true
        }
    }

    fn lookup(&self, span: Span, input: &ProjectedLoopState) -> Option<&CachedLoopEntry> {
        self.cache
            .get(&span)?
            .iter()
            .find_map(|(cached_in, out)| (cached_in == input).then_some(out))
    }

    fn insert(&mut self, span: Span, input: ProjectedLoopState, entry: CachedLoopEntry) {
        let bucket = self.cache.entry(span).or_default();
        if bucket.len() < MAX_CACHE_ENTRIES_PER_LOOP && !bucket.iter().any(|(k, _)| k == &input) {
            bucket.push((input, entry));
        }
    }
}

#[derive(Default, Clone, Copy)]
struct ExternalAccess {
    reads: bool,
    writes: bool,
}

impl ExternalAccess {
    fn mark_read(&mut self) {
        self.reads = true;
    }

    fn mark_read_write(&mut self) {
        self.reads = true;
        self.writes = true;
    }

    const fn touched(self) -> bool {
        self.reads || self.writes
    }
}

pub(crate) fn closure_may_exit_with_error(closure: &crate::compiler::function::Closure) -> bool {
    closure.block_type_def.is_fallible() || LoopFootprint::for_closure(closure).may_exit_with_error
}

#[derive(Default)]
pub(crate) struct LoopFootprint {
    read_locals: BTreeSet<Ident>,
    written_locals: BTreeSet<Ident>,
    event: ExternalAccess,
    metadata: ExternalAccess,
    pub(crate) opaque: bool,
    may_exit_with_error: bool,
}

impl LoopFootprint {
    fn for_closure(closure: &crate::compiler::function::Closure) -> Self {
        let mut footprint = Self::default();
        footprint.visit_closure(closure, &mut Vec::new());
        footprint
    }

    fn for_call_arg(expr: &Expr, is_speculative: bool) -> Self {
        let mut footprint = Self::default();
        if is_speculative {
            footprint.opaque = true;
            return footprint;
        }
        let mut shadowed = Vec::new();
        footprint.visit_expr(expr, &mut shadowed);
        footprint
    }

    fn merge_from(&mut self, other: &Self) {
        self.read_locals.extend(other.read_locals.iter().cloned());
        self.written_locals
            .extend(other.written_locals.iter().cloned());
        self.event.reads |= other.event.reads;
        self.event.writes |= other.event.writes;
        self.metadata.reads |= other.metadata.reads;
        self.metadata.writes |= other.metadata.writes;
        self.opaque |= other.opaque;
        self.may_exit_with_error |= other.may_exit_with_error;
    }

    fn writes_state(&self) -> bool {
        !self.written_locals.is_empty() || self.event.writes || self.metadata.writes || self.opaque
    }

    pub(crate) fn for_expr(for_expr: &For) -> Self {
        let mut fp = Self::default();
        let mut shadowed = Vec::new();
        fp.visit_expr(&for_expr.iterable, &mut shadowed);
        fp.visit_for_body_expr(&for_expr.pattern, &for_expr.block, &mut shadowed);
        fp
    }

    fn for_block_with_pattern(pattern: &ForPattern, block: &Block) -> Self {
        let mut fp = Self::default();
        let mut shadowed = Vec::new();
        fp.visit_for_body_expr(pattern, block, &mut shadowed);
        fp
    }

    pub(crate) fn for_ast(for_stmt: &ast::ForStatement) -> Self {
        let mut fp = Self::default();
        let mut shadowed = Vec::new();
        fp.visit_ast_expr(for_stmt.iterable.inner(), &mut shadowed);
        fp.visit_for_body_ast(&for_stmt.pattern, for_stmt.block.inner(), &mut shadowed);
        fp
    }

    pub(crate) fn for_ast_body(pattern: &ForPattern, block: &ast::Block) -> Self {
        let mut fp = Self::default();
        let mut shadowed = Vec::new();
        fp.visit_for_body_ast(pattern, block, &mut shadowed);
        fp
    }

    pub(crate) fn project(&self, state: &TypeState) -> ProjectedLoopState {
        let mut locals = BTreeMap::new();
        for ident in self.read_locals.union(&self.written_locals) {
            if let Some(details) = state.local.variable(ident) {
                locals.insert(ident.clone(), details.clone());
            }
        }
        let event = self
            .event
            .touched()
            .then(|| state.external.target().clone());
        let metadata = self
            .metadata
            .touched()
            .then(|| state.external.metadata_kind().clone());
        ProjectedLoopState {
            locals,
            event,
            metadata,
        }
    }

    pub(crate) fn patch_from(&self, state: &TypeState) -> LoopStatePatch {
        let mut locals = BTreeMap::new();
        for ident in &self.written_locals {
            if let Some(details) = state.local.variable(ident) {
                locals.insert(ident.clone(), details.clone());
            }
        }
        let event = self.event.writes.then(|| state.external.target().clone());
        let metadata = self
            .metadata
            .writes
            .then(|| state.external.metadata_kind().clone());
        LoopStatePatch {
            locals,
            event,
            metadata,
        }
    }

    pub(crate) fn widen_written_state(&self, state: &mut TypeState) {
        let top = Details {
            type_def: TypeDef::any().impure(),
            value: None,
        };
        if self.opaque {
            for details in state.local.bindings.values_mut() {
                *details = top.clone();
            }
            state.external.update_target(top);
            state.external.update_metadata(Kind::any());
            canonicalize_type_state(state);
            return;
        }
        for ident in &self.written_locals {
            if let Some(details) = state.local.bindings.get_mut(ident) {
                *details = top.clone();
            }
        }
        if self.event.writes {
            state.external.update_target(top);
        }
        if self.metadata.writes {
            state.external.update_metadata(Kind::any());
        }
        canonicalize_type_state(state);
    }

    fn record_read_local(&mut self, ident: &Ident, shadowed: &[Ident]) {
        if !is_wildcard(ident) && !shadowed.contains(ident) {
            self.read_locals.insert(ident.clone());
        }
    }

    fn record_write_local(&mut self, ident: &Ident, also_read: bool, shadowed: &[Ident]) {
        if !is_wildcard(ident) && !shadowed.contains(ident) {
            self.written_locals.insert(ident.clone());
            if also_read {
                self.read_locals.insert(ident.clone());
            }
        }
    }

    fn push_pattern_shadows(pattern: &ForPattern, shadowed: &mut Vec<Ident>) -> usize {
        let saved_len = shadowed.len();
        match pattern {
            ForPattern::Single(val) => {
                if !is_wildcard(val.inner()) {
                    shadowed.push(val.inner().clone());
                }
            }
            ForPattern::KeyValue(key, val) => {
                if !is_wildcard(key.inner()) {
                    shadowed.push(key.inner().clone());
                }
                if !is_wildcard(val.inner()) {
                    shadowed.push(val.inner().clone());
                }
            }
        }
        saved_len
    }

    fn visit_for_body_expr(
        &mut self,
        pattern: &ForPattern,
        block: &Block,
        shadowed: &mut Vec<Ident>,
    ) {
        let saved_len = Self::push_pattern_shadows(pattern, shadowed);
        for expr in block.exprs() {
            self.visit_expr(expr, shadowed);
        }
        shadowed.truncate(saved_len);
    }

    fn visit_for_body_ast(
        &mut self,
        pattern: &ForPattern,
        block: &ast::Block,
        shadowed: &mut Vec<Ident>,
    ) {
        let saved_len = Self::push_pattern_shadows(pattern, shadowed);
        for expr in &block.0 {
            self.visit_ast_expr(expr.inner(), shadowed);
        }
        shadowed.truncate(saved_len);
    }

    fn visit_expr_target(
        &mut self,
        target: &crate::compiler::expression::assignment::Target,
        shadowed: &[Ident],
    ) {
        use crate::compiler::expression::assignment::Target;

        match target {
            Target::Noop => {}
            Target::Internal(ident, path) => {
                self.record_write_local(ident, !path.is_root(), shadowed);
            }
            Target::External(path) => match path.prefix {
                PathPrefix::Event => self.event.mark_read_write(),
                PathPrefix::Metadata => self.metadata.mark_read_write(),
            },
        }
    }

    fn visit_expr_function_call(
        &mut self,
        call: &crate::compiler::expression::FunctionCall,
        shadowed: &mut Vec<Ident>,
    ) {
        self.event.mark_read_write();
        self.metadata.mark_read_write();
        if call.is_speculative_placeholder() {
            self.opaque = true;
            self.may_exit_with_error = true;
            return;
        }
        if call.may_fail_on_compile() {
            self.may_exit_with_error = true;
        }
        for arg in call.arguments() {
            self.visit_expr(arg.inner().expr(), shadowed);
        }
        if let Some(closure) = call.closure() {
            self.visit_closure(closure, shadowed);
        }
    }

    fn visit_closure(
        &mut self,
        closure: &crate::compiler::function::Closure,
        shadowed: &mut Vec<Ident>,
    ) {
        let saved_len = shadowed.len();
        shadowed.extend(
            closure
                .variables
                .iter()
                .filter(|id| !is_wildcard(id))
                .cloned(),
        );
        for expr in closure.block.exprs() {
            self.visit_expr(expr, shadowed);
        }
        shadowed.truncate(saved_len);
    }

    fn visit_expr(&mut self, expr: &Expr, shadowed: &mut Vec<Ident>) {
        use crate::compiler::expression::{assignment, container::Variant, query::Target, unary};

        match expr {
            Expr::Literal(_) | Expr::Noop(_) | Expr::Break(_) | Expr::Continue(_) => {}
            Expr::Variable(var) => self.record_read_local(var.ident(), shadowed),
            Expr::For(for_expr) => {
                self.visit_expr(&for_expr.iterable, shadowed);
                self.visit_for_body_expr(&for_expr.pattern, &for_expr.block, shadowed);
            }
            Expr::Container(container) => match &container.variant {
                Variant::Group(group) => self.visit_expr(group.inner_expr(), shadowed),
                Variant::Block(block) => {
                    for e in block.exprs() {
                        self.visit_expr(e, shadowed);
                    }
                }
                Variant::Array(array) => {
                    for e in array.iter() {
                        self.visit_expr(e, shadowed);
                    }
                }
                Variant::Object(object) => {
                    for e in object.values() {
                        self.visit_expr(e, shadowed);
                    }
                }
            },
            Expr::IfStatement(if_stmt) => {
                for e in if_stmt.predicate.block().exprs() {
                    self.visit_expr(e, shadowed);
                }
                for e in if_stmt.if_block.exprs() {
                    self.visit_expr(e, shadowed);
                }
                if let Some(else_block) = &if_stmt.else_block {
                    for e in else_block.exprs() {
                        self.visit_expr(e, shadowed);
                    }
                }
            }
            Expr::Op(op) => {
                let may_exit_with_error = self.may_exit_with_error;
                self.visit_expr(&op.lhs, shadowed);
                if op.opcode == ast::Opcode::Err {
                    self.may_exit_with_error = may_exit_with_error;
                }
                self.visit_expr(&op.rhs, shadowed);
            }
            Expr::Assignment(assignment) => match assignment.variant() {
                assignment::Variant::Single { target, expr } => {
                    self.visit_expr(expr, shadowed);
                    self.visit_expr_target(target, shadowed);
                }
                assignment::Variant::Infallible { ok, err, expr, .. } => {
                    let may_exit_with_error = self.may_exit_with_error;
                    self.visit_expr(expr, shadowed);
                    self.may_exit_with_error = may_exit_with_error;
                    self.visit_expr_target(ok, shadowed);
                    self.visit_expr_target(err, shadowed);
                }
            },
            Expr::Query(query) => match query.target() {
                Target::Internal(var) => self.record_read_local(var.ident(), shadowed),
                Target::External(PathPrefix::Event) => self.event.mark_read(),
                Target::External(PathPrefix::Metadata) => self.metadata.mark_read(),
                Target::Container(container) => {
                    self.visit_expr(&Expr::Container(container.clone()), shadowed);
                }
                Target::FunctionCall(call) => self.visit_expr_function_call(call, shadowed),
            },
            Expr::FunctionCall(call) => self.visit_expr_function_call(call, shadowed),
            Expr::Unary(unary) => match unary.variant() {
                unary::Variant::Not(not) => self.visit_expr(not.inner_expr(), shadowed),
            },
            Expr::Abort(abort) => {
                self.may_exit_with_error = true;
                if let Some(msg) = abort.message() {
                    self.visit_expr(msg, shadowed);
                }
            }
            Expr::Return(ret) => {
                self.may_exit_with_error = true;
                self.visit_expr(ret.expr(), shadowed);
            }
        }
    }

    fn visit_ast_target(
        &mut self,
        target: &ast::AssignmentTarget,
        is_merge: bool,
        shadowed: &mut Vec<Ident>,
    ) {
        match target {
            ast::AssignmentTarget::Noop => {}
            ast::AssignmentTarget::Internal(ident, path) => {
                self.record_write_local(ident, is_merge || path.is_some(), shadowed);
            }
            ast::AssignmentTarget::External(path) => {
                let prefix = path
                    .as_ref()
                    .map_or(PathPrefix::Event, |target_path| target_path.prefix);
                match prefix {
                    PathPrefix::Event => self.event.mark_read_write(),
                    PathPrefix::Metadata => self.metadata.mark_read_write(),
                }
            }
            ast::AssignmentTarget::Query(query) => match query.target.inner() {
                ast::QueryTarget::Internal(ident) => {
                    self.record_write_local(ident, true, shadowed);
                }
                ast::QueryTarget::External(PathPrefix::Event) => self.event.mark_read_write(),
                ast::QueryTarget::External(PathPrefix::Metadata) => self.metadata.mark_read_write(),
                ast::QueryTarget::Container(c) => self.visit_ast_container(c, shadowed),
                ast::QueryTarget::FunctionCall(fc) => self.visit_ast_function_call(fc, shadowed),
            },
        }
    }

    fn visit_ast_container(&mut self, container: &ast::Container, shadowed: &mut Vec<Ident>) {
        match container {
            ast::Container::Group(group) => self.visit_ast_expr(group.inner().0.inner(), shadowed),
            ast::Container::Block(block) => {
                for expr in &block.inner().0 {
                    self.visit_ast_expr(expr.inner(), shadowed);
                }
            }
            ast::Container::Array(array) => {
                for expr in &array.inner().0 {
                    self.visit_ast_expr(expr.inner(), shadowed);
                }
            }
            ast::Container::Object(object) => {
                for expr in object.inner().0.values() {
                    self.visit_ast_expr(expr.inner(), shadowed);
                }
            }
        }
    }

    fn visit_ast_function_call(&mut self, call: &ast::FunctionCall, shadowed: &mut Vec<Ident>) {
        self.event.mark_read_write();
        self.metadata.mark_read_write();
        for arg in &call.arguments {
            self.visit_ast_expr(arg.inner().expr.inner(), shadowed);
        }
        if let Some(closure) = &call.closure {
            let saved_len = shadowed.len();
            for var in &closure.inner().variables {
                if !is_wildcard(var.inner()) {
                    shadowed.push(var.inner().clone());
                }
            }
            for expr in &closure.inner().block.inner().0 {
                self.visit_ast_expr(expr.inner(), shadowed);
            }
            shadowed.truncate(saved_len);
        }
    }

    fn visit_ast_expr(&mut self, expr: &ast::Expr, shadowed: &mut Vec<Ident>) {
        use crate::parser::template_string::StringSegment;

        match expr {
            ast::Expr::Literal(lit) => {
                if let ast::Literal::String(template) = lit.inner() {
                    for seg in &template.0 {
                        if let StringSegment::Template(name, _) = seg {
                            self.record_read_local(&Ident::from(name.clone()), shadowed);
                        }
                    }
                }
            }
            ast::Expr::Break(_) | ast::Expr::Continue(_) => {}
            ast::Expr::Variable(ident) => self.record_read_local(ident.inner(), shadowed),
            ast::Expr::Container(c) => self.visit_ast_container(c.inner(), shadowed),
            ast::Expr::IfStatement(if_stmt) => {
                match if_stmt.inner().predicate.inner() {
                    ast::Predicate::One(e) => self.visit_ast_expr(e.inner(), shadowed),
                    ast::Predicate::Many(es) => {
                        for e in es {
                            self.visit_ast_expr(e.inner(), shadowed);
                        }
                    }
                }
                for e in &if_stmt.inner().if_node.inner().0 {
                    self.visit_ast_expr(e.inner(), shadowed);
                }
                if let Some(else_node) = &if_stmt.inner().else_node {
                    for e in &else_node.inner().0 {
                        self.visit_ast_expr(e.inner(), shadowed);
                    }
                }
            }
            ast::Expr::For(for_stmt) => {
                self.visit_ast_expr(for_stmt.inner().iterable.inner(), shadowed);
                self.visit_for_body_ast(
                    &for_stmt.inner().pattern,
                    for_stmt.inner().block.inner(),
                    shadowed,
                );
            }
            ast::Expr::Op(op) => {
                self.visit_ast_expr(op.inner().0.inner(), shadowed);
                self.visit_ast_expr(op.inner().2.inner(), shadowed);
            }
            ast::Expr::Assignment(assign) => match assign.inner() {
                ast::Assignment::Single { target, op, expr } => {
                    self.visit_ast_expr(expr.inner(), shadowed);
                    self.visit_ast_target(
                        target.inner(),
                        *op == ast::AssignmentOp::Merge,
                        shadowed,
                    );
                }
                ast::Assignment::Infallible { ok, err, op, expr } => {
                    self.visit_ast_expr(expr.inner(), shadowed);
                    let is_merge = *op == ast::AssignmentOp::Merge;
                    self.visit_ast_target(ok.inner(), is_merge, shadowed);
                    self.visit_ast_target(err.inner(), is_merge, shadowed);
                }
            },
            ast::Expr::Query(query) => match query.inner().target.inner() {
                ast::QueryTarget::Internal(ident) => self.record_read_local(ident, shadowed),
                ast::QueryTarget::External(PathPrefix::Event) => self.event.mark_read(),
                ast::QueryTarget::External(PathPrefix::Metadata) => self.metadata.mark_read(),
                ast::QueryTarget::Container(c) => self.visit_ast_container(c, shadowed),
                ast::QueryTarget::FunctionCall(fc) => self.visit_ast_function_call(fc, shadowed),
            },
            ast::Expr::FunctionCall(fc) => self.visit_ast_function_call(fc.inner(), shadowed),
            ast::Expr::Unary(u) => match u.inner() {
                ast::Unary::Not(not) => self.visit_ast_expr(not.inner().1.inner(), shadowed),
            },
            ast::Expr::Abort(abort) => {
                if let Some(msg) = &abort.inner().message {
                    self.visit_ast_expr(msg.inner(), shadowed);
                }
            }
            ast::Expr::Return(ret) => self.visit_ast_expr(ret.inner().expr.inner(), shadowed),
        }
    }
}

pub(crate) const WIDEN_AFTER_ITERATIONS: usize = 4;
pub(crate) const FALLBACK_WIDEN_ITERATIONS: usize = 64;

fn canonicalize_kind(kind: &mut Kind) {
    if let Some(arr) = kind.as_array_mut() {
        for child in arr.known_mut().values_mut() {
            canonicalize_kind(child);
        }
    }
    if let Some(obj) = kind.as_object_mut() {
        for child in obj.known_mut().values_mut() {
            canonicalize_kind(child);
        }
    }
    *kind = kind.canonicalize();
}

pub(crate) fn canonicalize_type_state(state: &mut TypeState) {
    for details in state.local.bindings.values_mut() {
        canonicalize_kind(details.type_def.kind_mut());
    }

    let mut target_details = state.external.target().clone();
    canonicalize_kind(target_details.type_def.kind_mut());
    state.external.update_target(target_details);

    let mut canonical_metadata = state.external.metadata_kind().clone();
    canonicalize_kind(&mut canonical_metadata);
    state.external.update_metadata(canonical_metadata);
}

pub(crate) fn widen_differing_states(prev: &TypeState, next: &mut TypeState, force_top: bool) {
    for (ident, next_details) in &mut next.local.bindings {
        if let Some(prev_details) = prev.local.bindings.get(ident)
            && prev_details != next_details
        {
            if force_top {
                *next_details.type_def.kind_mut() = Kind::any();
                next_details.value = None;
            } else if prev_details.type_def.kind() != next_details.type_def.kind() {
                widen_differing_collections(
                    prev_details.type_def.kind(),
                    next_details.type_def.kind_mut(),
                    0,
                );
            }
        }
    }

    if prev.external.target() != next.external.target() {
        let mut target_details = next.external.target().clone();
        if force_top {
            *target_details.type_def.kind_mut() = Kind::any();
            target_details.value = None;
        } else if prev.external.target_kind() != next.external.target_kind() {
            widen_differing_collections(
                prev.external.target_kind(),
                target_details.type_def.kind_mut(),
                0,
            );
        }
        next.external.update_target(target_details);
    }

    if prev.external.metadata_kind() != next.external.metadata_kind() {
        if force_top {
            next.external.update_metadata(Kind::any());
        } else {
            let mut metadata_kind = next.external.metadata_kind().clone();
            widen_differing_collections(prev.external.metadata_kind(), &mut metadata_kind, 0);
            next.external.update_metadata(metadata_kind);
        }
    }

    canonicalize_type_state(next);
}

fn has_structural_collection_change(prev: &Kind, next: &Kind) -> bool {
    if (next.contains_array() && !prev.contains_array())
        || (next.contains_object() && !prev.contains_object())
    {
        return true;
    }

    if let (Some(prev_arr), Some(next_arr)) = (prev.as_array(), next.as_array())
        && prev_arr != next_arr
    {
        let same_keys = prev_arr.known().len() == next_arr.known().len()
            && prev_arr.unknown_kind() == next_arr.unknown_kind()
            && next_arr
                .known()
                .keys()
                .all(|k| prev_arr.known().contains_key(k));
        if !same_keys {
            return true;
        }
        for (k, next_child) in next_arr.known() {
            if let Some(prev_child) = prev_arr.known().get(k)
                && prev_child != next_child
                && has_structural_collection_change(prev_child, next_child)
            {
                return true;
            }
        }
    }

    if let (Some(prev_obj), Some(next_obj)) = (prev.as_object(), next.as_object())
        && prev_obj != next_obj
    {
        let same_keys = prev_obj.known().len() == next_obj.known().len()
            && prev_obj.unknown_kind() == next_obj.unknown_kind()
            && next_obj
                .known()
                .keys()
                .all(|k| prev_obj.known().contains_key(k));
        if !same_keys {
            return true;
        }
        for (k, next_child) in next_obj.known() {
            if let Some(prev_child) = prev_obj.known().get(k)
                && prev_child != next_child
                && has_structural_collection_change(prev_child, next_child)
            {
                return true;
            }
        }
    }

    false
}

const MAX_OBJECT_WIDEN_DEPTH: usize = 8;

fn widen_differing_collections(prev: &Kind, next: &mut Kind, depth: usize) {
    if !has_structural_collection_change(prev, next) {
        return;
    }

    if let Some(next_arr) = next.as_array_mut()
        && prev.as_array() != Some(next_arr)
    {
        *next_arr = Collection::any();
    }

    let mut recurred_object = false;
    if depth < MAX_OBJECT_WIDEN_DEPTH
        && let Some(prev_obj) = prev.as_object()
        && let Some(next_obj) = next.as_object_mut()
        && prev_obj != next_obj
    {
        let same_keys = prev_obj.known().len() == next_obj.known().len()
            && prev_obj.unknown_kind() == next_obj.unknown_kind()
            && next_obj
                .known()
                .keys()
                .all(|k| prev_obj.known().contains_key(k));
        if same_keys {
            recurred_object = true;
            for (k, next_child) in next_obj.known_mut() {
                if let Some(prev_child) = prev_obj.known().get(k)
                    && prev_child != next_child
                {
                    widen_differing_collections(prev_child, next_child, depth + 1);
                }
            }
        }
    }

    if !recurred_object
        && let Some(next_obj) = next.as_object_mut()
        && prev.as_object() != Some(next_obj)
    {
        *next_obj = Collection::any();
    }
}

impl fmt::Display for For {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(formatted) = self.iterable.format() {
            write!(f, "for {} in {} {}", self.pattern, formatted, self.block)
        } else {
            write!(
                f,
                "for {} in {:?} {}",
                self.pattern, self.iterable, self.block
            )
        }
    }
}

pub(crate) fn is_wildcard(ident: &Ident) -> bool {
    ident.is_empty() || ident.as_ref() == "_"
}

#[must_use]
pub(crate) fn contains_non_collection_kind(kind: &Kind) -> bool {
    kind.contains_bytes()
        || kind.contains_integer()
        || kind.contains_float()
        || kind.contains_boolean()
        || kind.contains_timestamp()
        || kind.contains_regex()
        || kind.contains_null()
        || kind.contains_undefined()
}

pub(crate) fn bind_for_pattern(
    pattern: &ForPattern,
    iterable_kind: &Kind,
    state: &mut TypeState,
) -> Vec<Ident> {
    let mut pattern_idents = Vec::new();
    match pattern {
        ForPattern::Single(val_node) => {
            let val_ident = val_node.inner();
            if !is_wildcard(val_ident) {
                pattern_idents.push(val_ident.clone());
                let val_kind = if iterable_kind.is_never() {
                    Kind::never()
                } else {
                    iterable_kind
                        .as_array()
                        .map_or_else(Kind::any, Collection::reduced_kind)
                        .without_undefined()
                };
                state.local.insert_variable(
                    val_ident.clone(),
                    crate::compiler::type_def::Details {
                        type_def: TypeDef::from(val_kind),
                        value: None,
                    },
                );
            }
        }
        ForPattern::KeyValue(key_node, val_node) => {
            let key_ident = key_node.inner();
            let val_ident = val_node.inner();

            let (key_kind, val_kind) = if iterable_kind.is_never() {
                (Kind::never(), Kind::never())
            } else {
                let has_array = iterable_kind.contains_array();
                let has_object = iterable_kind.contains_object();
                let arr_val = iterable_kind
                    .as_array()
                    .map_or_else(Kind::any, Collection::reduced_kind)
                    .without_undefined();
                let obj_val = iterable_kind
                    .as_object()
                    .map_or_else(Kind::any, Collection::reduced_kind)
                    .without_undefined();

                if has_array && has_object {
                    (Kind::integer().or_bytes(), arr_val.union(obj_val))
                } else if has_object {
                    (Kind::bytes(), obj_val)
                } else {
                    (Kind::integer(), arr_val)
                }
            };

            if !is_wildcard(key_ident) {
                pattern_idents.push(key_ident.clone());
                state.local.insert_variable(
                    key_ident.clone(),
                    crate::compiler::type_def::Details {
                        type_def: TypeDef::from(key_kind),
                        value: None,
                    },
                );
            }
            if !is_wildcard(val_ident) {
                pattern_idents.push(val_ident.clone());
                state.local.insert_variable(
                    val_ident.clone(),
                    crate::compiler::type_def::Details {
                        type_def: TypeDef::from(val_kind),
                        value: None,
                    },
                );
            }
        }
    }
    pattern_idents
}

pub(crate) fn restore_pattern_variables(
    body_state: &mut TypeState,
    pre_loop_state: &TypeState,
    pattern_idents: &[Ident],
) {
    for ident in pattern_idents {
        match pre_loop_state.local.variable(ident) {
            Some(details) => body_state
                .local
                .insert_variable(ident.clone(), details.clone()),
            None => {
                body_state.local.remove_variable(ident);
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct Error {
    variant: ErrorVariant,
    span: Span,
}

#[derive(thiserror::Error, Debug)]
pub(crate) enum ErrorVariant {
    #[error("expected array or object, got {0}")]
    NonCollection(Kind),
    #[error("iterating over an object requires a key-value pattern: 'for key, value in ...'")]
    SingleVarObject,
    #[error("duplicate variable '{0}' in loop pattern")]
    DuplicatePatternIdent(String),
}

impl Error {
    #[must_use]
    pub(crate) const fn non_collection(span: Span, kind: Kind) -> Self {
        Self {
            variant: ErrorVariant::NonCollection(kind),
            span,
        }
    }

    #[must_use]
    pub(crate) const fn single_var_object(span: Span) -> Self {
        Self {
            variant: ErrorVariant::SingleVarObject,
            span,
        }
    }

    #[must_use]
    pub(crate) fn duplicate_pattern_ident(span: Span, name: String) -> Self {
        Self {
            variant: ErrorVariant::DuplicatePatternIdent(name),
            span,
        }
    }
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
        match self.variant {
            ErrorVariant::NonCollection(_) => codes::CompilerCode::NonCollectionIterable as usize,
            ErrorVariant::SingleVarObject => codes::CompilerCode::ObjectSingleVarPattern as usize,
            ErrorVariant::DuplicatePatternIdent(_) => {
                codes::CompilerCode::DuplicatePatternIdent as usize
            }
        }
    }

    fn labels(&self) -> Vec<Label> {
        match &self.variant {
            ErrorVariant::NonCollection(_) => {
                vec![Label::primary("expected array or object", self.span)]
            }
            ErrorVariant::SingleVarObject => vec![Label::primary(
                "iterating over an object requires key-value pattern",
                self.span,
            )],
            ErrorVariant::DuplicatePatternIdent(name) => vec![Label::primary(
                format!("duplicate variable '{name}' in loop pattern"),
                self.span,
            )],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::expression::{Expr, Literal};
    use crate::compiler::parser::ast::Node;
    use crate::compiler::state::RuntimeState;
    use crate::compiler::{TargetValue, TimeZone};
    use crate::diagnostic::Span;

    fn test_ctx<'a>(
        target: &'a mut Value,
        state: &'a mut RuntimeState,
        tz: &'a TimeZone,
    ) -> Context<'a> {
        Context::new(target, state, tz)
    }

    #[test]
    fn test_scope_guard_in_place_mutation() {
        let mut target = Value::Null;
        let mut state = RuntimeState::default();
        let tz = TimeZone::default();
        let mut ctx = test_ctx(&mut target, &mut state, &tz);

        let x_id = Ident::new("x");
        let y_id = Ident::new("y");
        let mut guard = BindingScopeGuard::new(&mut ctx, Some(&x_id), Some(&y_id));

        guard.set_key_value(Value::Integer(0), Value::from("first"));
        assert_eq!(
            guard.ctx_mut().state().variable(&x_id),
            Some(&Value::Integer(0))
        );
        assert_eq!(
            guard.ctx_mut().state().variable(&y_id),
            Some(&Value::from("first"))
        );

        guard.set_key_value(Value::Integer(1), Value::from("second"));
        assert_eq!(
            guard.ctx_mut().state().variable(&x_id),
            Some(&Value::Integer(1))
        );
        assert_eq!(
            guard.ctx_mut().state().variable(&y_id),
            Some(&Value::from("second"))
        );
    }

    #[test]
    fn test_scope_guard_restores_shadowed_on_drop() {
        let mut target = Value::Null;
        let mut state = RuntimeState::default();
        let tz = TimeZone::default();
        let x_id = Ident::new("x");
        state.insert_variable(x_id.clone(), Value::from("original_x"));

        {
            let mut ctx = test_ctx(&mut target, &mut state, &tz);
            let mut guard = BindingScopeGuard::new(&mut ctx, Some(&x_id), None);
            guard.set_single(Value::from("in_loop"));
            assert_eq!(
                guard.ctx_mut().state().variable(&x_id),
                Some(&Value::from("in_loop"))
            );
        }

        assert_eq!(state.variable(&x_id), Some(&Value::from("original_x")));
    }

    #[test]
    fn test_scope_guard_removes_unshadowed_on_drop() {
        let mut target = Value::Null;
        let mut state = RuntimeState::default();
        let tz = TimeZone::default();
        let x_id = Ident::new("x");

        {
            let mut ctx = test_ctx(&mut target, &mut state, &tz);
            let mut guard = BindingScopeGuard::new(&mut ctx, Some(&x_id), None);
            guard.set_single(Value::from("in_loop"));
            assert_eq!(
                guard.ctx_mut().state().variable(&x_id),
                Some(&Value::from("in_loop"))
            );
        }

        assert!(state.variable(&x_id).is_none());
    }

    #[test]
    fn test_for_nested_loops() {
        let span = Span::new(0, 0);
        let inner_for = For::new(
            span,
            ForPattern::Single(Node::new(span, Ident::new("y"))),
            Box::new(Expr::from(Value::Array(vec![
                Value::from(10),
                Value::from(20),
            ]))),
            Block::new_inline(vec![Expr::from(Literal::from(1))]),
        );

        let outer_for = For::new(
            span,
            ForPattern::Single(Node::new(span, Ident::new("x"))),
            Box::new(Expr::from(Value::Array(vec![
                Value::from(1),
                Value::from(2),
            ]))),
            Block::new_inline(vec![Expr::For(inner_for)]),
        );

        let mut target = Value::Null;
        let mut state = RuntimeState::default();
        let tz = TimeZone::default();
        let mut ctx = test_ctx(&mut target, &mut state, &tz);

        assert_eq!(outer_for.resolve(&mut ctx), Ok(Value::Null));
        assert!(state.variable(&Ident::new("x")).is_none());
        assert!(state.variable(&Ident::new("y")).is_none());
    }

    #[test]
    fn test_for_display_and_debug() {
        let span = Span::new(0, 0);
        let for_expr = For::new(
            span,
            ForPattern::Single(Node::new(span, Ident::new("x"))),
            Box::new(Expr::from(Value::Array(vec![]))),
            Block::new_inline(vec![]),
        );

        let debug_str = format!("{for_expr:?}");
        assert!(debug_str.contains("For"));

        let display_str = format!("{for_expr}");
        assert!(display_str.starts_with("for x in"));

        // Wildcard bindings parsed from `_` become empty `Ident` and must display as `_`.
        for (src, expected_prefix) in [
            ("for _ in [1] { null }", "for _ in "),
            ("for _, value in [1] { value }", "for _, value in "),
            ("for _, _ in [1] { null }", "for _, _ in "),
        ] {
            let compiled = crate::compiler::compile(src, &[]).expect("wildcard loop compiles");
            let Expr::For(ref expr) = compiled.program.expressions.exprs()[0] else {
                panic!("expected compiled For expression");
            };
            let rendered = format!("{expr}");
            assert!(
                rendered.starts_with(expected_prefix),
                "expected `{rendered}` to start with `{expected_prefix}`"
            );
            crate::parser::parse(&rendered)
                .unwrap_or_else(|err| panic!("rendered `{rendered}` should re-parse: {err}"));
        }
    }

    #[test]
    fn test_for_type_info() {
        let span = Span::new(0, 0);
        let for_expr = For::new(
            span,
            ForPattern::Single(Node::new(span, Ident::new("x"))),
            Box::new(Expr::from(Value::Array(vec![]))),
            Block::new_inline(vec![Expr::from(Literal::from(42))]),
        );

        let state = TypeState::default();
        let info = for_expr.type_info(&state);
        assert!(info.result.is_null());
    }

    #[test]
    fn test_for_type_info_pattern_variable_binding() {
        // 1. Single pattern: array of integers
        let compilation = crate::compiler::compile("y = 0\nfor x in [1, 2] {\n  y = x\n}", &[])
            .expect("compiles");
        let for_expr = match &compilation.program.expressions.exprs()[1] {
            Expr::For(f) => f,
            other => panic!("expected for expression, got {other:?}"),
        };

        let mut state = TypeState::default();
        state.local.insert_variable(
            Ident::new("y"),
            crate::compiler::type_def::Details {
                type_def: TypeDef::integer(),
                value: None,
            },
        );

        let info = for_expr.type_info(&state);
        assert!(info.result.is_null());
        // Pattern variable must not leak into final state
        assert!(info.state.local.variable(&Ident::new("x")).is_none());
        // Body variable y must have integer kind
        assert_eq!(
            info.state
                .local
                .variable(&Ident::new("y"))
                .expect("y in state")
                .type_def
                .kind(),
            &Kind::integer()
        );

        // 2. KeyValue pattern: object with boolean values
        let compilation_kv = crate::compiler::compile(
            "v_out = false\nfor k, v in { \"a\": true, \"b\": false } {\n  v_out = v\n}",
            &[],
        )
        .expect("compiles");
        let for_kv = match &compilation_kv.program.expressions.exprs()[1] {
            Expr::For(f) => f,
            other => panic!("expected for expression, got {other:?}"),
        };

        let mut state_kv = TypeState::default();
        state_kv.local.insert_variable(
            Ident::new("v_out"),
            crate::compiler::type_def::Details {
                type_def: TypeDef::boolean(),
                value: None,
            },
        );

        let info_kv = for_kv.type_info(&state_kv);
        assert!(info_kv.result.is_null());
        assert!(info_kv.state.local.variable(&Ident::new("k")).is_none());
        assert!(info_kv.state.local.variable(&Ident::new("v")).is_none());
        assert_eq!(
            info_kv
                .state
                .local
                .variable(&Ident::new("v_out"))
                .expect("v_out in state")
                .type_def
                .kind(),
            &Kind::boolean()
        );

        // 3. Shadowing pre-existing variable
        let mut state_shadow = state.clone();
        state_shadow.local.insert_variable(
            Ident::new("x"),
            crate::compiler::type_def::Details {
                type_def: TypeDef::bytes(),
                value: None,
            },
        );
        let info_shadow = for_expr.type_info(&state_shadow);
        assert_eq!(
            info_shadow
                .state
                .local
                .variable(&Ident::new("x"))
                .expect("x restored")
                .type_def
                .kind(),
            &Kind::bytes()
        );
    }

    #[test]
    fn test_for_duplicate_pattern_ident_diagnostic() {
        let Err(err) = crate::compiler::compile("for x, x in [1, 2] { null }", &[]) else {
            panic!("duplicate pattern ident should fail");
        };
        assert_eq!(
            err[0].code,
            codes::CompilerCode::DuplicatePatternIdent as usize
        );
        assert_eq!(err[0].message, "duplicate variable 'x' in loop pattern");

        // Wildcards are allowed to be duplicated
        assert!(crate::compiler::compile("for _, _ in [1, 2] { null }", &[]).is_ok());
    }

    #[test]
    fn test_break_and_continue_diagnostics_code_and_labels() {
        let span = Span::new(42, 47);
        let break_err = ExpressionError::Break { span };
        let continue_err = ExpressionError::Continue { span };

        assert_eq!(
            break_err.code(),
            codes::CompilerCode::BreakOutsideLoop as usize
        );
        assert_eq!(
            continue_err.code(),
            codes::CompilerCode::BreakOutsideLoop as usize
        );
        assert_eq!(
            break_err.labels(),
            vec![Label::primary("break outside of loop", span)]
        );
        assert_eq!(
            continue_err.labels(),
            vec![Label::primary("continue outside of loop", span)]
        );
    }

    use crate::compiler::runtime::Runtime;

    #[test]
    fn test_scope_guard_selective_setters() {
        let mut target = Value::Null;
        let mut state = RuntimeState::default();
        let tz = TimeZone::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);

        let k_id = Ident::new("k");
        let v_id = Ident::new("v");

        // 1. Both present
        {
            let mut guard = BindingScopeGuard::new(&mut ctx, Some(&k_id), Some(&v_id));
            guard.set_first(Value::from("key1"));
            guard.set_second(Value::Integer(100));
            assert_eq!(
                guard.ctx_mut().state().variable(&k_id),
                Some(&Value::from("key1"))
            );
            assert_eq!(
                guard.ctx_mut().state().variable(&v_id),
                Some(&Value::Integer(100))
            );
        }
        assert!(ctx.state().variable(&k_id).is_none());
        assert!(ctx.state().variable(&v_id).is_none());

        // 2. Only first present (second wildcard)
        {
            let mut guard_first = BindingScopeGuard::new(&mut ctx, Some(&k_id), None);
            guard_first.set_first(Value::from("key2"));
            guard_first.set_second(Value::Integer(200)); // no-op for second
            assert_eq!(
                guard_first.ctx_mut().state().variable(&k_id),
                Some(&Value::from("key2"))
            );
            assert!(guard_first.ctx_mut().state().variable(&v_id).is_none());
        }
        assert!(ctx.state().variable(&k_id).is_none());

        // 3. Only second present (first wildcard)
        {
            let mut guard_second = BindingScopeGuard::new(&mut ctx, None, Some(&v_id));
            guard_second.set_first(Value::from("key3")); // no-op for first
            guard_second.set_second(Value::Integer(300));
            assert!(guard_second.ctx_mut().state().variable(&k_id).is_none());
            assert_eq!(
                guard_second.ctx_mut().state().variable(&v_id),
                Some(&Value::Integer(300))
            );
        }
        assert!(ctx.state().variable(&v_id).is_none());

        // 4. Neither present (both wildcards)
        {
            let mut guard_none = BindingScopeGuard::new(&mut ctx, None, None);
            guard_none.set_first(Value::from("key4")); // no-op
            guard_none.set_second(Value::Integer(400)); // no-op
            assert!(guard_none.ctx_mut().state().variable(&k_id).is_none());
            assert!(guard_none.ctx_mut().state().variable(&v_id).is_none());
        }
    }

    #[test]
    fn test_for_wildcard_iterations() {
        let run = |script: &str| -> Value {
            let mut target = Value::Object(ObjectMap::new());
            let mut runtime = Runtime::new(RuntimeState::default());
            let prog = crate::compiler::compile(script, &[])
                .expect("compiles")
                .program;
            runtime
                .resolve(&mut target, &prog, &TimeZone::default())
                .expect("resolves")
        };

        // 1. Array single wildcard: for _ in [1, 2, 3]
        let res = run("count = 0\nfor _ in [1, 2, 3] {\n  count = count + 1\n}\ncount");
        assert_eq!(res, Value::Integer(3));

        // 2. Array key-value: for _, v in [10, 20]
        let res = run("sum = 0\nfor _, v in [10, 20] {\n  sum = sum + v\n}\nsum");
        assert_eq!(res, Value::Integer(30));

        // 3. Array key-value: for i, _ in [10, 20]
        let res = run("sum_idx = 0\nfor i, _ in [10, 20] {\n  sum_idx = sum_idx + i\n}\nsum_idx");
        assert_eq!(res, Value::Integer(1));

        // 4. Array key-value: for _, _ in [10, 20]
        let res = run("c = 0\nfor _, _ in [10, 20] {\n  c = c + 1\n}\nc");
        assert_eq!(res, Value::Integer(2));

        // 5. Object key-value: for _, v in {"a": 1, "b": 2}
        let res = run(
            "obj_sum = 0\nfor _, v in { \"a\": 1, \"b\": 2 } {\n  obj_sum = obj_sum + v\n}\nobj_sum",
        );
        assert_eq!(res, Value::Integer(3));

        // 6. Object key-value: for k, _ in {"a": 1, "b": 2}
        let res = run(
            "count_k = 0\nfor k, _ in { \"a\": 1, \"b\": 2 } {\n  count_k = count_k + 1\n}\ncount_k",
        );
        assert_eq!(res, Value::Integer(2));

        // 7. Object key-value: for _, _ in {"a": 1, "b": 2}
        let res =
            run("obj_c = 0\nfor _, _ in { \"a\": 1, \"b\": 2 } {\n  obj_c = obj_c + 1\n}\nobj_c");
        assert_eq!(res, Value::Integer(2));
    }

    #[test]
    fn test_for_type_info_propagates_fallibility() {
        let span = Span::new(10, 20);
        let pattern = ForPattern::Single(Node::new(span, Ident::new("x")));
        let fallible_op = crate::compiler::expression::Op::new(
            Node::new(span, Expr::from(Value::from(1))),
            Node::new(span, crate::parser::ast::Opcode::Div),
            Node::new(span, Expr::from(Value::from(0))),
            &TypeState::default(),
        )
        .expect("valid op");
        let iterable = Box::new(Expr::Op(fallible_op));
        let block = Block::new_inline(vec![Expr::from(Literal::from(1))]);
        let for_expr = For::new(span, pattern, iterable, block);

        let state = TypeState::default();
        let info = for_expr.type_info(&state);
        assert!(info.result.is_fallible());
    }

    #[test]
    fn test_for_type_info_propagates_body_fallibility() {
        let Err(err) = crate::compiler::compile("for x in [1, 2] {\n  10 / x\n}", &[]) else {
            panic!("unhandled fallible expression should fail");
        };
        assert_eq!(err[0].code, codes::ExprCode::FallibleExpression as usize);
    }

    #[test]
    fn test_for_runtime_error_preserves_span() {
        let span = Span::new(5, 15);
        let pattern = ForPattern::Single(Node::new(span, Ident::new("x")));
        let iterable = Box::new(Expr::from(Value::from(123)));
        let block = Block::new_inline(vec![]);
        let for_expr = For::new(span, pattern, iterable, block);

        let mut target = Value::Null;
        let mut state = RuntimeState::default();
        let tz = TimeZone::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);

        let res = for_expr.resolve(&mut ctx);
        match res {
            Err(ExpressionError::Error { labels, .. }) => {
                assert_eq!(labels.len(), 1);
                assert_eq!(labels[0].span, span);
            }
            other => panic!("expected ExpressionError::Error with span, got {other:?}"),
        }
    }

    #[test]
    fn test_for_runtime_error_object_single_pattern_preserves_span() {
        let span = Span::new(7, 18);
        let pattern = ForPattern::Single(Node::new(span, Ident::new("x")));
        let mut map = ObjectMap::new();
        map.insert("key".into(), Value::from("val"));
        let iterable = Box::new(Expr::from(Value::Object(map)));
        let block = Block::new_inline(vec![]);
        let for_expr = For::new(span, pattern, iterable, block);

        let mut target = Value::Null;
        let mut state = RuntimeState::default();
        let tz = TimeZone::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);

        let res = for_expr.resolve(&mut ctx);
        match res {
            Err(ExpressionError::Error { labels, .. }) => {
                assert_eq!(labels.len(), 1);
                assert_eq!(labels[0].span, span);
            }
            other => panic!("expected ExpressionError::Error with span, got {other:?}"),
        }
    }

    #[test]
    fn test_compile_for_non_collection_union_diagnostics() {
        // array | int -> E633 NonCollectionIterable
        let Err(err_int) = crate::compiler::compile(
            "val = [1, 2]\nif true { val = 42 }\nfor x in val { x }",
            &[],
        ) else {
            panic!("array | int should fail compilation");
        };
        assert_eq!(
            err_int[0].code,
            codes::CompilerCode::NonCollectionIterable as usize
        );

        // array | null -> E633 NonCollectionIterable
        let Err(err_null) = crate::compiler::compile(
            "val = [1, 2]\nif true { val = null }\nfor x in val { x }",
            &[],
        ) else {
            panic!("array | null should fail compilation");
        };
        assert_eq!(
            err_null[0].code,
            codes::CompilerCode::NonCollectionIterable as usize
        );

        // any -> E633 NonCollectionIterable
        let Err(err_any) = crate::compiler::compile("for x in .unknown_field { x }", &[]) else {
            panic!("any should fail compilation");
        };
        assert_eq!(
            err_any[0].code,
            codes::CompilerCode::NonCollectionIterable as usize
        );

        // single var with array | object -> E634 ObjectSingleVarPattern
        let Err(err_single) = crate::compiler::compile(
            "val = [1, 2]\nif true { val = { \"a\": 1 } }\nfor x in val { x }",
            &[],
        ) else {
            panic!("single var with array | object should fail compilation");
        };
        assert_eq!(
            err_single[0].code,
            codes::CompilerCode::ObjectSingleVarPattern as usize
        );

        // key-value with array | object -> valid!
        assert!(
            crate::compiler::compile(
                "val = [1, 2]\nif true { val = { \"a\": 1 } }\nfor k, v in val { v }",
                &[],
            )
            .is_ok()
        );
    }

    #[test]
    fn test_contains_non_collection_kind() {
        assert!(!contains_non_collection_kind(&Kind::array(
            Collection::any()
        )));
        assert!(!contains_non_collection_kind(&Kind::object(
            Collection::any()
        )));
        assert!(!contains_non_collection_kind(
            &Kind::array(Collection::any()).or_object(Collection::any())
        ));

        assert!(contains_non_collection_kind(&Kind::integer()));
        assert!(contains_non_collection_kind(&Kind::bytes()));
        assert!(contains_non_collection_kind(&Kind::float()));
        assert!(contains_non_collection_kind(&Kind::boolean()));
        assert!(contains_non_collection_kind(&Kind::timestamp()));
        assert!(contains_non_collection_kind(&Kind::regex()));
        assert!(contains_non_collection_kind(&Kind::null()));
        assert!(contains_non_collection_kind(&Kind::undefined()));
        assert!(contains_non_collection_kind(&Kind::any()));
        assert!(contains_non_collection_kind(
            &Kind::array(Collection::any()).or_integer()
        ));
        assert!(contains_non_collection_kind(
            &Kind::array(Collection::any()).or_null()
        ));
    }

    #[test]
    fn control_flow_parity_between_array_and_object() {
        // Verify that break, continue, return, errors, and scope restoration
        // behave identically on arrays and objects through resolve_items
        let fns = crate::stdlib::all();
        let tz = TimeZone::default();

        let eval = |script: &str| -> (Resolved, RuntimeState) {
            let prog = crate::compiler::compile(script, &fns).unwrap();
            let mut target = TargetValue::new(Value::Null);
            let mut state = RuntimeState::default();
            let mut ctx = Context::new(&mut target, &mut state, &tz);
            let res = prog.program.resolve(&mut ctx);
            (res, state)
        };

        // 1. Break parity
        let (res_arr, _) = eval(
            "count = 0\nfor i, v in [1, 2, 3, 4] { if i == 2 { break }\ncount = count + 1 }\ncount",
        );
        let (res_obj, _) = eval(
            "count = 0\nfor k, v in { \"a\": 1, \"b\": 2, \"c\": 3, \"d\": 4 } { if v == 3 { break }\ncount = count + 1 }\ncount",
        );
        assert_eq!(res_arr.unwrap(), Value::from(2));
        assert_eq!(res_obj.unwrap(), Value::from(2));

        // 2. Continue parity
        let (res_arr, _) = eval(
            "count = 0\nfor i, v in [1, 2, 3, 4] { if i == 2 { continue }\ncount = count + 1 }\ncount",
        );
        let (res_obj, _) = eval(
            "count = 0\nfor k, v in { \"a\": 1, \"b\": 2, \"c\": 3, \"d\": 4 } { if v == 3 { continue }\ncount = count + 1 }\ncount",
        );
        assert_eq!(res_arr.unwrap(), Value::from(3));
        assert_eq!(res_obj.unwrap(), Value::from(3));

        // 3. Return parity
        let (res_arr, _) =
            eval("for v in [1, 2, 3] { if v == 2 { return \"ret_arr\" } }\n\"done\"");
        let (res_obj, _) = eval(
            "for k, v in { \"a\": 1, \"b\": 2, \"c\": 3 } { if v == 2 { return \"ret_obj\" } }\n\"done\"",
        );
        match res_arr {
            Err(ExpressionError::Return { value, .. }) => {
                assert_eq!(value, Value::from("ret_arr"));
            }
            other => panic!("expected return, got {other:?}"),
        }
        match res_obj {
            Err(ExpressionError::Return { value, .. }) => {
                assert_eq!(value, Value::from("ret_obj"));
            }
            other => panic!("expected return, got {other:?}"),
        }

        // 4. Scope restoration parity (shadowing outer variables)
        let (res_arr, _) = eval("x = \"outer\"\nfor x in [\"inner\"] { null }\nx");
        let (res_obj, _) = eval("x = \"outer\"\nfor k, x in { \"a\": \"inner\" } { null }\nx");
        assert_eq!(res_arr.unwrap(), Value::from("outer"));
        assert_eq!(res_obj.unwrap(), Value::from("outer"));

        // 5. Error propagation and scope restoration on error
        let (res_arr, state_arr) =
            eval("x = \"outer\"\nfor x in [1, 2] { if x == 2 { abort \"err\" } }");
        let (res_obj, state_obj) = eval(
            "x = \"outer\"\nfor k, x in { \"a\": 1, \"b\": 2 } { if x == 2 { abort \"err\" } }",
        );
        assert!(res_arr.is_err());
        assert_eq!(
            state_arr.variable(&Ident::new("x")),
            Some(&Value::from("outer"))
        );
        assert!(res_obj.is_err());
        assert_eq!(
            state_obj.variable(&Ident::new("x")),
            Some(&Value::from("outer"))
        );
    }

    #[test]
    fn test_for_type_info_fixed_point_widening() {
        // x mutates from integer to string. On the second iteration, x + 1 is fallible.
        // Because the compiler re-compiles the loop body against the fixed-point TypeState,
        // `y = x + 1` is caught as a fallible assignment (E103), and a bare `x + 1`
        // is caught as an unhandled fallible expression (E100).
        let assign_source = r#"
            x = 1
            for _ in [1, 2] {
                y = x + 1
                x = "s"
            }
        "#;
        let Err(err) = crate::compiler::compile(assign_source, &[]) else {
            panic!("expected fallible assignment error from mutating outer variable");
        };
        assert_eq!(err[0].code, codes::ExprCode::FallibleAssignment as usize);

        let expr_source = r#"
            x = 1
            for _ in [1, 2] {
                x + 1
                x = "s"
            }
        "#;
        let Err(err) = crate::compiler::compile(expr_source, &[]) else {
            panic!("expected fallible expression error from mutating outer variable");
        };
        assert_eq!(err[0].code, codes::ExprCode::FallibleExpression as usize);
    }

    #[test]
    fn test_for_type_info_propagates_iterable_returns() {
        let source = r#"
            for _ in { if .x == 1 { return "foo" }; [1, 2] } {
                return 1
            }
        "#;
        let Ok(info) = crate::compiler::compile(source, &[]) else {
            panic!("expected successful compilation");
        };
        let final_type_info = info.program.final_type_info();
        let returns = final_type_info.result.returns();
        assert!(returns.is_superset(&crate::value::Kind::integer()).is_ok());
        assert!(returns.is_superset(&crate::value::Kind::bytes()).is_ok());
    }

    #[test]
    fn test_for_array_element_divergence_preserves_returns() {
        let source = r#"
            for _ in [1] {
                [{ if true { return "early" }; 1 }, { break; 2 }]
            }
        "#;
        let info = crate::compiler::compile(source, &[]).expect("compiles");
        let returns = info.program.final_type_info().result.returns().clone();
        assert!(
            returns.is_superset(&crate::value::Kind::bytes()).is_ok(),
            "expected early array divergence to preserve return kind bytes, got: {returns}"
        );
    }

    #[test]
    fn test_for_type_info_recursive_type_growth_terminates() {
        // 1. Recursive local array growth terminates and preserves integer | array
        let res_arr = crate::compiler::compile("x = 1\nfor _ in [1, 2] { x = [x] }\nx", &[]);
        assert!(res_arr.is_ok());
        let kind_arr = res_arr
            .unwrap()
            .program
            .final_type_info()
            .result
            .kind()
            .clone();
        assert!(kind_arr.contains_integer());
        assert!(kind_arr.contains_array());
        assert!(!kind_arr.contains_bytes());

        // 2. Recursive local object growth terminates and preserves integer | object
        let res_obj =
            crate::compiler::compile("x = 1\nfor _ in [1, 2] { x = { \"a\": x } }\nx", &[]);
        assert!(res_obj.is_ok());
        let kind_obj = res_obj
            .unwrap()
            .program
            .final_type_info()
            .result
            .kind()
            .clone();
        assert!(kind_obj.contains_integer());
        assert!(kind_obj.contains_object());
        assert!(!kind_obj.contains_bytes());

        // 3. Recursive external target growth terminates while preserving root object and sibling fields
        let res_ext = crate::compiler::compile(
            ".host = \"web-01\"\n.x = 1\nfor _ in [1, 2] { .x = [.x] }\n. |= { \"env\": \"prod\" }\n.host",
            &[],
        );
        assert!(res_ext.is_ok());
        let kind_host = res_ext
            .unwrap()
            .program
            .final_type_info()
            .result
            .kind()
            .clone();
        assert!(kind_host.is_bytes());

        // 4. Recursive array starting as array stays purely an array (can be iterated in a follow-up for loop)
        let res_iter = crate::compiler::compile(
            "x = [1]\nfor _ in [1, 2] { x = [x] }\nfor item in x { .last = item }",
            &[],
        );
        assert!(res_iter.is_ok());
    }

    #[test]
    fn test_compile_for_multi_iteration_type_state() {
        // 1. Post-loop state reflects multi-iteration fixed-point widening (r4091390581)
        let Err(err_post_loop) = crate::compiler::compile(
            "a = 1\nb = 1\nfor _ in [1, 2] {\n    b = a\n    a = \"str\"\n}\nc = b + 1",
            &[],
        ) else {
            panic!("expected c = b + 1 after loop to fail as fallible assignment");
        };
        assert_eq!(
            err_post_loop[0].code,
            codes::ExprCode::FallibleAssignment as usize
        );

        // 2. In-loop error coalescing `??` is allowed when variable becomes fallible on iteration 2 (r4090101149)
        let res_coalesce = crate::compiler::compile(
            "x = 1\nfor _ in [1, 2] {\n    .y = (x + 1) ?? 0\n    x = \"str\"\n}",
            &[],
        );
        assert!(
            res_coalesce.is_ok(),
            "expected (x + 1) ?? 0 to compile when x widens to int|str, got: {:?}",
            res_coalesce.err()
        );

        // 3. In-loop infallible assignment `ok, err =` is allowed when variable becomes fallible on iteration 2
        let res_infallible_assign = crate::compiler::compile(
            "x = 1\nfor _ in [1, 2] {\n    .y, .err = x + 1\n    x = \"str\"\n}",
            &[],
        );
        assert!(
            res_infallible_assign.is_ok(),
            "expected .y, .err = x + 1 to compile when x widens to int|str, got: {:?}",
            res_infallible_assign.err()
        );

        // 4. In-loop merge `|=` rejects variable that becomes non-object on iteration 2 (E660)
        let Err(err_merge) = crate::compiler::compile(
            "x = {}\nfor _ in [1, 2] {\n    x |= { \"a\": 1 }\n    x = 42\n}",
            &[],
        ) else {
            panic!("expected x |= {{ \"a\": 1 }} to fail when x becomes integer on iteration 2");
        };
        assert_eq!(
            err_merge[0].code,
            codes::CompilerCode::MergeNonObjects as usize
        );

        // 5. In-loop nested `for` rejects iterable that becomes non-collection on iteration 2 (E633)
        let Err(err_nested_for) = crate::compiler::compile(
            "arr = [1]\nfor _ in [1, 2] {\n    for item in arr { .y = item }\n    arr = 42\n}",
            &[],
        ) else {
            panic!("expected inner for loop to fail when arr becomes integer on iteration 2");
        };
        assert_eq!(
            err_nested_for[0].code,
            codes::CompilerCode::NonCollectionIterable as usize
        );

        // 6. Nested loop coalescing succeeds when outer loop widens variable after inner loop
        let res_nested_coalesce = crate::compiler::compile(
            "x = 1\nfor _ in [1, 2] {\n    for _ in [1, 2] {\n        .y = (x + 1) ?? 0\n    }\n    x = \"str\"\n}",
            &[],
        );
        assert!(res_nested_coalesce.is_ok());

        // 7. Genuinely unnecessary coalesce inside a loop (when variable never widens) still fails (E651)
        let Err(err_unnecessary_coalesce) =
            crate::compiler::compile("x = 1\nfor _ in [1, 2] {\n    .y = (x + 1) ?? 0\n}", &[])
        else {
            panic!("expected unnecessary coalesce to fail when x never becomes fallible");
        };
        assert_eq!(
            err_unnecessary_coalesce[0].code,
            codes::CompilerCode::UnnecessaryCoalesce as usize
        );
    }

    #[test]
    fn test_in_as_contextual_keyword_identifier() {
        let tz = TimeZone::default();
        let eval = |script: &str| -> (Resolved, RuntimeState) {
            let prog = crate::compiler::compile(script, &[]).unwrap();
            let mut target = TargetValue::new(Value::Null);
            let mut state = RuntimeState::default();
            let mut ctx = Context::new(&mut target, &mut state, &tz);
            let res = prog.program.resolve(&mut ctx);
            (res, state)
        };

        // 1. Local variable assignment and arithmetic expression (`in = 1; in + 2`)
        let (res1, _) = eval("in = 1\nin + 2");
        assert_eq!(res1.unwrap(), Value::Integer(3));

        // 2. Internal query target (`in = { "foo": "bar" }; in.foo`)
        let (res2, _) = eval("in = { \"foo\": \"bar\" }\nin.foo");
        assert_eq!(res2.unwrap(), Value::from("bar"));

        // 3. Loop variable named `in` (`for in in [1, 2] { ... }`)
        let (res3, _) = eval("acc = 0\nfor in in [1, 2, 3] { acc = acc + in }\nacc");
        assert_eq!(res3.unwrap(), Value::Integer(6));

        // 4. Iterable variable named `in` (`for x in in { ... }`)
        let (res4, _) = eval("in = [10, 20]\nacc = 0\nfor x in in { acc = acc + x }\nacc");
        assert_eq!(res4.unwrap(), Value::Integer(30));

        // 5. Infallible assignment target named `in`
        let (res5, _) = eval("d = if true { 1 } else { 1 }\nin, err = 2 / d\nin");
        assert_eq!(
            res5.unwrap(),
            Value::Float(ordered_float::NotNan::new(2.0).unwrap())
        );
    }

    #[test]
    fn test_for_type_info_long_shift_chain_reaches_fixed_point() {
        // 1. 10-variable shift chain (> 8 iterations) must not exit early before reaching fixed point (r4328991311)
        let source = r#"
            x0 = 1; x1 = 1; x2 = 1; x3 = 1; x4 = 1; x5 = 1; x6 = 1; x7 = 1; x8 = 1; x9 = 1
            for _ in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10] {
                x9 = x8
                x8 = x7
                x7 = x6
                x6 = x5
                x5 = x4
                x4 = x3
                x3 = x2
                x2 = x1
                x1 = x0
                x0 = "str"
            }
            .out = x9 + 1
        "#;
        let Err(err) = crate::compiler::compile(source, &[]) else {
            panic!(
                "expected .out = x9 + 1 to fail as fallible assignment after 10-step propagation"
            );
        };
        assert_eq!(err[0].code, codes::ExprCode::FallibleAssignment as usize);

        // 2. Shift chain across object fields converges without destructively widening sibling fields
        let obj_shift_source = r#"
            s = { "x0": 1, "x1": 1, "x2": 1, "x3": 1, "x4": 1, "x5": 1, "keep": 42 }
            for _ in [1, 2, 3, 4, 5, 6] {
                s.x5 = s.x4
                s.x4 = s.x3
                s.x3 = s.x2
                s.x2 = s.x1
                s.x1 = s.x0
                s.x0 = "str"
            }
            .ok = s.keep + 1
            .fail = s.x5 + 1
        "#;
        let Err(err_obj) = crate::compiler::compile(obj_shift_source, &[]) else {
            panic!("expected .fail = s.x5 + 1 to fail as fallible assignment");
        };
        assert_eq!(err_obj.len(), 1);
        assert_eq!(
            err_obj[0].code,
            codes::ExprCode::FallibleAssignment as usize
        );

        // 3. Deeply nested collection widening + delayed scalar shift preserves sibling fields at depth >= 2
        let deep_nested_source = r#"
            s = {
                "a": {
                    "b": {
                        "arr": [1],
                        "keep": 42
                    }
                },
                "x0": [1], "x1": [1], "x2": [1], "x3": [1], "x4": [1]
            }
            for _ in [1, 2, 3, 4, 5, 6] {
                s.a.b.arr = if true { [s.a.b.arr] } else { s.x4 }
                s.x4 = s.x3
                s.x3 = s.x2
                s.x2 = s.x1
                s.x1 = s.x0
                s.x0 = "str"
            }
            .ok = s.a.b.keep + 1
        "#;
        let res_deep = crate::compiler::compile(deep_nested_source, &[]);
        assert!(
            res_deep.is_ok(),
            "expected s.a.b.keep to remain integer after nested array widening + delayed scalar shift, got: {:?}",
            res_deep.err()
        );
    }

    #[test]
    fn test_for_stateful_iterable_type_info_evaluated_once() {
        // Stateful iterable `{ x = x[0]; x }` must be evaluated against pre-iterable state (r4328991318)
        let source = r"
            x = [[1, 2]]
            for y in { x = x[0]; x } {
                .last = y + 1
            }
            for z in x {
                .z = z + 1
            }
        ";
        let res = crate::compiler::compile(source, &[]);
        assert!(
            res.is_ok(),
            "expected stateful iterable to compile cleanly, got: {:?}",
            res.err()
        );
    }

    #[test]
    fn test_for_multi_pass_infallible_assignment_default_widening() {
        // Pass 1 sees `x: array` (exact) so `y, err = ...` gets `default = []` (array).
        // Pass 2 sees `x: array | object` (non-exact) so `y, err = ...` gets `default = null`.
        // Pass 3 must observe that `y` is now `array | object | null` and reject `for _, item in y` (E633).
        let source = r#"
            x = [1]
            y = [1]
            d = 1
            for _ in [1, 2, 3] {
                for _, item in y {
                    .last = item
                }
                y, err = { 1 / d; x }
                x = { "a": 1 }
                d = 0
            }
        "#;
        let Err(err) = crate::compiler::compile(source, &[]) else {
            panic!(
                "expected inner for loop over `y` to fail once `y`'s error-default widens to null"
            );
        };
        assert_eq!(
            err[0].code,
            codes::CompilerCode::NonCollectionIterable as usize
        );
    }

    #[test]
    fn test_for_closure_preserves_speculative_coalesce() {
        let fns = crate::stdlib::all();

        // 1. Closure inside a loop must participate in speculative pass when outer variable widens later (r4343753072)
        let source_widens = r#"
            x = 1
            for _ in [1, 2] {
                for_each([1]) -> |_i, _v| {
                    .y = (x + 1) ?? 0
                }
                x = "s"
            }
        "#;
        let res = crate::compiler::compile(source_widens, &fns);
        assert!(
            res.is_ok(),
            "expected closure inside loop to allow speculative coalesce when x widens, got: {:?}",
            res.err()
        );

        // 2. Closure inside a loop must still reject unnecessary coalesce when variable never widens
        let source_infallible = r"
            x = 1
            for _ in [1, 2] {
                for_each([1]) -> |_i, _v| {
                    .y = (x + 1) ?? 0
                }
            }
        ";
        let Err(err) = crate::compiler::compile(source_infallible, &fns) else {
            panic!("expected unnecessary coalesce inside closure to fail when x never widens");
        };
        assert_eq!(
            err[0].code,
            codes::CompilerCode::UnnecessaryCoalesce as usize
        );
    }

    #[test]
    fn test_for_break_excluded_from_back_edge() {
        // 1. Unconditional break exits on first iteration; break state must not feed back into next iteration (r4343753074)
        let unconditional_break = r"
            x = [0, 1]
            for _ in [1, 2] {
                x = [x, 1]
                break
            }
            .y = x[1] + 1
        ";
        let res_uncond = crate::compiler::compile(unconditional_break, &[]);
        assert!(
            res_uncond.is_ok(),
            "expected unconditional break not to widen x across back edge, got: {:?}",
            res_uncond.err()
        );

        // 2. Conditional break branch must not feed back into next iteration
        let conditional_break = r"
            x = [0, 1]
            for i, _ in [1, 2] {
                if i == 1 {
                    x = [x, 1]
                    break
                }
            }
            .y = x[1] + 1
        ";
        let res_cond = crate::compiler::compile(conditional_break, &[]);
        assert!(
            res_cond.is_ok(),
            "expected conditional break not to widen x across back edge, got: {:?}",
            res_cond.err()
        );

        // 3. Break branch mutations still flow to post-loop state
        let break_flows_post_loop = r#"
            x = 1
            for i, _ in [1, 2] {
                if i == 1 {
                    x = "broken"
                    break
                }
            }
            .y = x + 1
        "#;
        let Err(err_post) = crate::compiler::compile(break_flows_post_loop, &[]) else {
            panic!("expected break mutation to be visible after the loop");
        };
        assert_eq!(
            err_post[0].code,
            codes::ExprCode::FallibleAssignment as usize
        );

        // 4. Continue branch mutations DO flow along the back edge to subsequent iterations
        let continue_flows_back_edge = r#"
            x = 1
            for i, _ in [1, 2] {
                .y = x + 1
                if i == 0 {
                    x = "continued"
                    continue
                }
            }
        "#;
        let Err(err_cont) = crate::compiler::compile(continue_flows_back_edge, &[]) else {
            panic!("expected continue mutation to flow along the back edge");
        };
        assert_eq!(
            err_cont[0].code,
            codes::ExprCode::FallibleAssignment as usize
        );

        // 5. Conditional break inside a binary operator does not leak onto the back edge
        let nested_expr_break = r"
            x = [0, 1]
            for i, _ in [1, 2] {
                .tmp2 = ({
                    if i == 1 {
                        x = [x, 1]
                        break
                    }
                    1
                }) + 2
            }
            .y = x[1] + 1
        ";
        let res_nested = crate::compiler::compile(nested_expr_break, &[]);
        assert!(
            res_nested.is_ok(),
            "expected conditional break inside op not to widen x across back edge, got: {:?}",
            res_nested.err()
        );
    }

    #[test]
    fn test_for_speculative_passes_rollback_compile_config() {
        use crate::compiler::{
            CompileConfig, Function,
            function::{ArgumentList, Compiled, FunctionCompileContext},
        };

        #[derive(Clone, Debug, PartialEq, Eq)]
        struct CompileCounter(usize);

        #[derive(Clone, Copy, Debug)]
        struct CountCompileFn;

        #[derive(Clone, Debug, PartialEq)]
        struct NoopExpr;

        impl Expression for NoopExpr {
            fn resolve(&self, _ctx: &mut Context) -> Resolved {
                Ok(Value::Null)
            }

            fn type_info(&self, state: &TypeState) -> TypeInfo {
                TypeInfo::new(state, TypeDef::null())
            }
        }

        impl Function for CountCompileFn {
            fn identifier(&self) -> &'static str {
                "count_compile"
            }

            fn description(&self) -> &'static str {
                "count_compile"
            }

            fn category(&self) -> &'static str {
                "test"
            }

            fn return_kind(&self) -> u16 {
                crate::compiler::value::kind::NULL
            }

            fn examples(&self) -> &'static [crate::compiler::function::Example] {
                &[]
            }

            fn compile(
                &self,
                _state: &TypeState,
                ctx: &mut FunctionCompileContext,
                _arguments: ArgumentList,
            ) -> Compiled {
                if let Some(counter) = ctx.get_external_context_mut::<CompileCounter>() {
                    counter.0 += 1;
                }
                Ok(Box::new(NoopExpr))
            }
        }

        let mut config = CompileConfig::default();
        config.set_custom(CompileCounter(0));
        let fns: Vec<Box<dyn Function>> = vec![Box::new(CountCompileFn)];

        let source = r#"
            x = 1
            for _ in [1, 2] {
                count_compile()
                x = "s"
            }
        "#;
        let program = crate::parser::parse(source).expect("parses");
        let res = crate::compiler::Compiler::compile(&fns, program, &TypeState::default(), config)
            .expect("compiles");

        assert_eq!(
            res.config.get_custom::<CompileCounter>(),
            Some(&CompileCounter(1)),
            "expected CompileConfig custom state from speculative pass to be rolled back"
        );
    }

    #[test]
    fn test_for_nested_loop_iterable_outer_jumps() {
        // 1. Conditional break inside nested loop's iterable exits the enclosing loop
        let outer_break_in_nested_iterable = r#"
            x = 1
            for _ in [1] {
                for _ in { if true { x = "s"; break }; x = 1; [1] } {
                    null
                }
            }
            .y = x + 1
        "#;
        let Err(err_break) = crate::compiler::compile(outer_break_in_nested_iterable, &[]) else {
            panic!("expected break in nested iterable to propagate x = \"s\" to outer loop exit");
        };
        assert_eq!(
            err_break[0].code,
            codes::ExprCode::FallibleAssignment as usize
        );

        // 2. Conditional continue inside nested loop's iterable continues the enclosing loop
        let outer_continue_in_nested_iterable = r#"
            x = 1
            for _ in [1, 2] {
                .y = x + 1
                for _ in { if true { x = "s"; continue }; x = 1; [1] } {
                    null
                }
            }
        "#;
        let Err(err_cont) = crate::compiler::compile(outer_continue_in_nested_iterable, &[]) else {
            panic!(
                "expected continue in nested iterable to propagate x = \"s\" along outer back-edge"
            );
        };
        assert_eq!(
            err_cont[0].code,
            codes::ExprCode::FallibleAssignment as usize
        );

        // 3. Unconditional break in nested iterable skips statements after the nested loop
        let unconditional_break_in_nested_iterable = r#"
            x = 1
            for _ in [1] {
                for _ in { x = "s"; break; [1] } {
                    null
                }
                x = 1
            }
            .y = x + 1
        "#;
        let Err(err_uncond) = crate::compiler::compile(unconditional_break_in_nested_iterable, &[])
        else {
            panic!(
                "expected unconditional break in nested iterable to skip trailing x = 1 in outer loop"
            );
        };
        assert_eq!(
            err_uncond[0].code,
            codes::ExprCode::FallibleAssignment as usize
        );

        // 4. Conditional break inside nested iterable where the reset `x = 1` follows the nested loop
        let break_in_iterable_before_outer_reset = r#"
            x = 1
            for _ in [1] {
                for _ in { if true { x = "s"; break }; [1] } {
                    null
                }
                x = 1
            }
            .y = x + 1
        "#;
        let Err(err_post_reset) =
            crate::compiler::compile(break_in_iterable_before_outer_reset, &[])
        else {
            panic!("expected break in nested iterable to skip trailing x = 1 in outer loop");
        };
        assert_eq!(
            err_post_reset[0].code,
            codes::ExprCode::FallibleAssignment as usize
        );

        // 5. Jumps in nested loop body are captured by the nested loop (falling through to `x = 1`),
        // while outer iterable jump is pruned from statements following the nested loop in the outer loop
        let mixed_nested = r#"
            x = 1
            z = 1
            for i, _ in [1, 2] {
                for _ in { if i == 1 { z = "outer_exit"; break }; [1, 2] } {
                    if i == 0 {
                        x = "inner_break_only"
                        break
                    }
                }
                x = 1
                .in_outer = z + 1
            }
            .after_x = x + 1
        "#;
        let res_mixed = crate::compiler::compile(mixed_nested, &[]);
        assert!(
            res_mixed.is_ok(),
            "expected inner body break to be captured by inner loop and outer iterable break to be pruned, got: {:?}",
            res_mixed.err()
        );
    }

    #[test]
    fn test_for_function_argument_loop_jump_boundary() {
        let fns = crate::stdlib::all();

        // 1. `break` inside a function argument cannot target an enclosing `for` loop
        // (prevents unsoundness with functions like `decode_punycode!` that skip arguments)
        let skipped_arg_break = r#"
            x = "a"
            for _ in [1] {
                decode_punycode!("plain", validate: { break; true })
                x = 1
            }
            snakecase(x)
        "#;
        let Err(err1) = crate::compiler::compile(skipped_arg_break, &fns) else {
            panic!("expected break in function argument to be rejected");
        };
        assert_eq!(err1[0].code, codes::CompilerCode::BreakOutsideLoop as usize);

        // 2. `continue` inside a function argument cannot target an enclosing `for` loop
        let arg_continue = r#"
            for _ in [1, 2] {
                .tmp = contains(substring: { if true { continue }; "a" }, value: "a")
            }
        "#;
        let Err(err2) = crate::compiler::compile(arg_continue, &fns) else {
            panic!("expected continue in function argument to be rejected");
        };
        assert_eq!(err2[0].code, codes::CompilerCode::BreakOutsideLoop as usize);

        // 3. `for` nested inside `for_each` does not leak `for_each`'s breakable context into
        // function arguments inside the `for` loop
        let for_in_for_each_arg_break = r"
            for_each([1, 2]) -> |_i, _v| {
                for _ in [1] {
                    .tmp = to_string({ break; 1 })
                }
            }
        ";
        let Err(err3) = crate::compiler::compile(for_in_for_each_arg_break, &fns) else {
            panic!("expected break in function argument inside nested for loop to be rejected");
        };
        assert_eq!(err3[0].code, codes::CompilerCode::BreakOutsideLoop as usize);

        // 4. `for_each` after a nested `for` loop still allows `break` in its own closure
        let for_each_after_nested_for = r"
            count = 0
            for_each([1, 2, 3]) -> |_i, v| {
                for _ in [1] {
                    count = count + 1
                }
                if v == 2 {
                    break
                }
            }
            count
        ";
        let compiled_after =
            crate::compiler::compile(for_each_after_nested_for, &fns).expect("compiles");
        let mut target = TargetValue::new(Value::Null);
        let mut state = RuntimeState::default();
        let tz = TimeZone::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert_eq!(compiled_after.program.resolve(&mut ctx), Ok(Value::from(2)));

        // 5. A `for` loop nested inside a function argument can still break/continue itself
        let nested_for_in_arg = r"
            outer = 0
            for _ in [1, 2] {
                .s = to_string({
                    sum = 0
                    for v in [1, 2, 3, 4] {
                        if v == 2 { continue }
                        if v == 4 { break }
                        sum = sum + v
                    }
                    sum
                })
                outer = outer + 1
            }
            [outer, .s]
        ";
        let compiled_nested = crate::compiler::compile(nested_for_in_arg, &fns).expect("compiles");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert_eq!(
            compiled_nested.program.resolve(&mut ctx),
            Ok(Value::from(vec![Value::from(2), Value::from("4")]))
        );
    }

    #[test]
    fn test_for_excludes_undefined_from_merged_collections_and_allows_empty_nested_iterables() {
        // 1. Merged arrays of differing lengths do not leak `undefined` into bound loop values
        let merged_arrays_single = r"
            rows = if true { [[1, 2]] } else { [] }
            for row in rows {
                for v in row {
                    .last = v + 1
                }
            }
        ";
        assert!(
            crate::compiler::compile(merged_arrays_single, &[]).is_ok(),
            "expected merged-length array iteration to exclude undefined"
        );

        // 2. Key-value iteration over merged arrays and merged objects excludes `undefined`
        let merged_kv = r#"
            rows = if true { [[1]] } else { [] }
            for _, row in rows {
                for v in row {
                    .a = v + 1
                }
            }
            objs = if true { { "k": [1] } } else { {} }
            for _, row in objs {
                for v in row {
                    .b = v + 1
                }
            }
        "#;
        assert!(
            crate::compiler::compile(merged_kv, &[]).is_ok(),
            "expected key-value iteration over merged collections to exclude undefined"
        );

        // 3. Nested iteration over elements of statically empty collections (`Kind::never()`) compiles
        let empty_nested = r"
            for xs in [] {
                for x in xs {
                    for y in x {
                        .v = y
                    }
                }
            }
            for _, xs in {} {
                for x in xs {
                    .v = x
                }
            }
        ";
        assert!(
            crate::compiler::compile(empty_nested, &[]).is_ok(),
            "expected nested iteration over statically empty collection to compile"
        );
    }

    #[test]
    fn test_for_defers_invalid_argument_kind_until_loop_widening() {
        let fns = crate::stdlib::all();

        // 1. Loop-carried variable starts as `null` and widens to `null | string`:
        // `upcase(prev) ?? ""` must compile once the loop header widens.
        let deferred_valid = r#"
            prev = null
            for v in ["a", "b"] {
                if prev != null {
                    .y = upcase(prev) ?? ""
                }
                prev = v
            }
            .y
        "#;
        let compiled = crate::compiler::compile(deferred_valid, &fns)
            .expect("expected upcase(prev) ?? \"\" to compile after loop widening");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let tz = TimeZone::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert_eq!(compiled.program.resolve(&mut ctx), Ok(Value::from("A")));

        // 2. Truly invalid argument type that never widens still reports ONLY E110 (no cascading E651).
        let truly_invalid = r#"
            prev = null
            for v in [1, 2] {
                .y = upcase(prev) ?? ""
                prev = v
            }
        "#;
        let Err(err) = crate::compiler::compile(truly_invalid, &fns) else {
            panic!("expected upcase(prev) with null | integer to fail with E110");
        };
        assert_eq!(err.len(), 1, "expected only E110 diagnostic, got: {err:?}");
        assert_eq!(err[0].code, codes::ExprCode::InvalidArgumentKind as usize);
    }

    #[test]
    fn test_for_deferred_call_preserves_return_type() {
        let fns = crate::stdlib::all();
        let tz = TimeZone::default();

        // 1. Deferred call inside a predicate (`starts_with(prev, "a") ?? false`) must preserve boolean return type
        let pred_source = r#"
            prev = null
            .hit = false
            for v in ["a", "b"] {
                if (starts_with(prev, "a") ?? false) {
                    .hit = true
                }
                prev = v
            }
            .hit
        "#;
        let compiled_pred = crate::compiler::compile(pred_source, &fns)
            .expect("expected deferred starts_with in predicate to compile after loop widening");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert_eq!(
            compiled_pred.program.resolve(&mut ctx),
            Ok(Value::from(true))
        );

        // 2. Deferred call as a query target (`parse_json(prev).a ?? 0`)
        let query_source = r#"
            prev = null
            .val = 0
            for v in ["{\"a\": 1}", "{\"a\": 2}"] {
                if prev != null {
                    .val = parse_json(prev).a ?? 0
                }
                prev = v
            }
            .val
        "#;
        let compiled_query = crate::compiler::compile(query_source, &fns)
            .expect("expected deferred parse_json query target to compile after loop widening");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert_eq!(compiled_query.program.resolve(&mut ctx), Ok(Value::from(1)));

        // 3. Truly invalid call in predicate that never widens still fails with E110 only
        let invalid_pred = r#"
            prev = null
            for v in [1, 2] {
                if (starts_with(prev, "a") ?? false) {
                    .hit = true
                }
                prev = v
            }
        "#;
        let Err(err) = crate::compiler::compile(invalid_pred, &fns) else {
            panic!("expected starts_with on null | integer to fail with E110");
        };
        assert_eq!(err.len(), 1, "expected only E110 diagnostic, got: {err:?}");
        assert_eq!(err[0].code, codes::ExprCode::InvalidArgumentKind as usize);
    }

    #[test]
    fn test_for_jump_aware_block_and_predicate_result_typing() {
        let tz = TimeZone::default();

        // 1. Block result after conditional `break` excludes the breaking branch's mutation
        let block_break = r#"
            x = 1
            for i, _ in [1, 2] {
                .y = {
                    if i == 1 {
                        x = "s"
                        break
                    }
                    x + 1
                }
            }
            .y
        "#;
        let compiled_block = crate::compiler::compile(block_break, &[])
            .expect("expected block after breaking branch to be infallible");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert_eq!(compiled_block.program.resolve(&mut ctx), Ok(Value::from(2)));

        // 2. Contrast: conditional `continue` DOES feed `x = "s"` back into the next iteration
        let block_continue = r#"
            x = 1
            for i, _ in [1, 2] {
                .y = {
                    if i == 1 {
                        x = "s"
                        continue
                    }
                    x + 1
                }
            }
        "#;
        let Err(err_cont) = crate::compiler::compile(block_continue, &[]) else {
            panic!("expected continue mutation to make x + 1 fallible on iteration 2");
        };
        assert_eq!(
            err_cont[0].code,
            codes::ExprCode::FallibleAssignment as usize
        );

        // 3. Predicate block after conditional `break` stays boolean
        let pred_break = r#"
            x = true
            .hit = false
            for i, _ in [1, 2] {
                if { if i == 1 { x = "s"; break }; x } {
                    .hit = true
                }
            }
            .hit
        "#;
        let compiled_pred = crate::compiler::compile(pred_break, &[])
            .expect("expected predicate after breaking branch to stay boolean");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert_eq!(
            compiled_pred.program.resolve(&mut ctx),
            Ok(Value::from(true))
        );

        // 4. Operator operand after conditional `break` stays infallible
        let op_break = r#"
            x = 1
            for i, _ in [1, 2] {
                .z = ({ if i == 1 { x = "s"; break }; x + 1 }) + 2
            }
            .z
        "#;
        let compiled_op = crate::compiler::compile(op_break, &[])
            .expect("expected op operand after breaking branch to stay infallible");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert_eq!(compiled_op.program.resolve(&mut ctx), Ok(Value::from(4)));

        // 5. Infallible assignment (`ok, err =`) rejects infallible block after breaking branch (E104)
        let infallible_assign = r#"
            x = 1
            for i, _ in [1, 2] {
                .ok, .err = {
                    if i == 1 {
                        x = "s"
                        break
                    }
                    x + 1
                }
            }
        "#;
        let Err(err_infallible) = crate::compiler::compile(infallible_assign, &[]) else {
            panic!("expected infallible assignment on infallible block to fail with E104");
        };
        assert_eq!(
            err_infallible[0].code,
            codes::ExprCode::InfallibleAssignment as usize
        );
    }

    #[test]
    fn test_for_jump_aware_not_abort_and_return_validation() {
        let tz = TimeZone::default();

        // 1. `!{ ... }` excludes the breaking branch's mutation from the operand type check.
        let not_break = r#"
            b = true
            for i, _ in [1, 2] {
                .y = !{
                    if i == 1 {
                        b = "s"
                        break
                    }
                    b
                }
            }
            .y
        "#;
        let compiled_not = crate::compiler::compile(not_break, &[])
            .expect("expected negation of jump-aware boolean block to compile");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert_eq!(
            compiled_not.program.resolve(&mut ctx),
            Ok(Value::from(false))
        );

        // 2. `abort { ... }` excludes the breaking branch's mutation from the message check.
        let abort_break = r#"
            msg = "err"
            for i, _ in [1, 2] {
                if i == 1 {
                    abort {
                        if i == 1 {
                            msg = 1
                            break
                        }
                        msg
                    }
                }
            }
            msg
        "#;
        let compiled_abort = crate::compiler::compile(abort_break, &[])
            .expect("expected abort with jump-aware string block to compile");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert_eq!(compiled_abort.program.resolve(&mut ctx), Ok(Value::from(1)));

        // 3. `return { ... }` excludes the breaking branch's mutation from the fallibility check.
        let return_break = r#"
            x = 1
            for i, _ in [1, 2] {
                return {
                    if i == 0 {
                        x = "s"
                        break
                    }
                    x + 1
                }
            }
            x
        "#;
        let compiled_return = crate::compiler::compile(return_break, &[])
            .expect("expected return with jump-aware infallible block to compile");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert_eq!(
            compiled_return.program.resolve(&mut ctx),
            Ok(Value::from("s"))
        );

        // 4. Negative: genuinely non-boolean negation still fails when the normal path mutates `b`.
        let invalid_not = r#"
            b = true
            for i, _ in [1, 2] {
                .y = !{
                    if i == 1 {
                        break
                    }
                    b = "s"
                    b
                }
            }
        "#;
        assert!(
            crate::compiler::compile(invalid_not, &[]).is_err(),
            "expected genuinely non-boolean negation to fail compilation"
        );
    }

    #[test]
    fn test_for_short_circuit_op_preserves_lhs_fallibility_and_returns() {
        // 1. Short-circuit `&&` on null LHS must preserve `return` types from LHS.
        let and_returns = r#"
            for i, _ in [1, 2] {
                .x = ({
                    if i == 1 {
                        break
                    }
                    if i == 0 {
                        return "hi"
                    }
                    null
                }) && true
            }
        "#;
        let compiled_and =
            crate::compiler::compile(and_returns, &[]).expect("short-circuit && compiles");
        assert_eq!(
            compiled_and.program.final_type_info().result.returns(),
            &Kind::bytes(),
            "expected short-circuit && to preserve string return type from LHS"
        );

        // 2. Short-circuit `||` on null LHS must preserve `return` types from LHS.
        let or_returns = r#"
            for i, _ in [1, 2] {
                .x = ({
                    if i == 1 {
                        break
                    }
                    if i == 0 {
                        return "hi"
                    }
                    null
                }) || 1
            }
        "#;
        let compiled_or =
            crate::compiler::compile(or_returns, &[]).expect("short-circuit || compiles");
        assert_eq!(
            compiled_or.program.final_type_info().result.returns(),
            &Kind::bytes(),
            "expected short-circuit || to preserve string return type from LHS"
        );

        // 3. Short-circuit `||` on null LHS must not swallow unhandled fallibility from LHS.
        let or_fallible_lhs = r#"
            for i, _ in [1, 2] {
                .x = ({
                    if i == 1 {
                        break
                    }
                    1 + "a"
                    null
                }) || 1
            }
        "#;
        assert!(
            crate::compiler::compile(or_fallible_lhs, &[]).is_err(),
            "expected short-circuit || to reject unhandled fallible LHS"
        );

        // 4. Short-circuit `&&` on null LHS must not swallow unhandled fallibility from LHS.
        let and_fallible_lhs = r#"
            for i, _ in [1, 2] {
                .x = ({
                    if i == 1 {
                        break
                    }
                    1 + "a"
                    null
                }) && true
            }
        "#;
        assert!(
            crate::compiler::compile(and_fallible_lhs, &[]).is_err(),
            "expected short-circuit && to reject unhandled fallible LHS"
        );
    }

    #[test]
    fn test_for_diverging_return_and_abort_excluded_from_back_edge() {
        let tz = TimeZone::default();

        // 1. Body ending in `return` cannot reach the back edge.
        let return_body = r#"
            x = 1
            for _ in [1, 2] {
                .y = x + 1
                x = "s"
                return 0
            }
        "#;
        let compiled_ret = crate::compiler::compile(return_body, &[])
            .expect("expected return-only loop body not to widen x across back edge");
        assert_eq!(
            compiled_ret.program.final_type_info().result.returns(),
            &Kind::integer()
        );
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert!(matches!(
            compiled_ret.program.resolve(&mut ctx),
            Err(ExpressionError::Return { value, .. }) if value == Value::from(0)
        ));
        assert_eq!(target.value.get(crate::path!("y")), Some(&Value::from(2)));

        // 2. Body ending in `abort` cannot reach the back edge.
        let abort_body = r#"
            x = 1
            for _ in [1, 2] {
                .y = x + 1
                x = "s"
                abort "stop"
            }
        "#;
        assert!(
            crate::compiler::compile(abort_body, &[]).is_ok(),
            "expected abort-only loop body not to widen x across back edge"
        );

        // 3. Conditional `return` branch does not leak its mutation to the normal path or back edge.
        let cond_return = r#"
            x = 1
            for i, _ in [1, 2] {
                if i == 1 {
                    x = "s"
                    return 0
                }
                .y = x + 1
            }
        "#;
        let compiled_cond = crate::compiler::compile(cond_return, &[])
            .expect("expected conditional return branch not to widen x");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert!(matches!(
            compiled_cond.program.resolve(&mut ctx),
            Err(ExpressionError::Return { value, .. }) if value == Value::from(0)
        ));
        assert_eq!(target.value.get(crate::path!("y")), Some(&Value::from(2)));

        // 4. Post-loop code after a diverging body keeps pre-loop type when iterable is empty.
        let post_loop = r#"
            x = 1
            for _ in [] {
                x = "s"
                return 0
            }
            x + 1
        "#;
        let compiled_post = crate::compiler::compile(post_loop, &[])
            .expect("expected post-loop code after diverging body to retain integer x");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert_eq!(compiled_post.program.resolve(&mut ctx), Ok(Value::from(2)));
    }

    #[test]
    fn test_for_deeply_nested_loops_bound_compile_and_analysis() {
        use std::fmt::Write as _;

        let tz = TimeZone::default();
        let depth = 20;

        // 1. Codex's exact constant-churn pattern at depth 20:
        //    must compile quickly AND preserve exact integer typing (`.out = v19 + 1` stays infallible).
        let mut const_churn = String::new();
        for i in 0..depth {
            let _ = writeln!(const_churn, "v{i} = 0\nfor _ in [1] {{");
        }
        let _ = writeln!(const_churn, "v{} = 1\n.out = v{} + 1", depth - 1, depth - 1);
        for i in (0..depth - 1).rev() {
            let _ = writeln!(const_churn, "}}\nv{i} = 1");
        }
        const_churn.push_str("}\n.out\n");

        let compiled = crate::compiler::compile(&const_churn, &[])
            .expect("depth-20 constant-churn nested loops should compile cleanly");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert_eq!(compiled.program.resolve(&mut ctx), Ok(Value::from(2)));

        // 2. Independent type-widening nested loops at depth 20.
        let mut type_widen = String::new();
        for i in 0..depth {
            let _ = writeln!(type_widen, "v{i} = 1\nfor _ in [1] {{");
        }
        let _ = writeln!(type_widen, "v{} = \"s\"", depth - 1);
        for i in (0..depth - 1).rev() {
            let _ = writeln!(type_widen, "}}\nv{i} = \"s\"");
        }
        type_widen.push_str("}\nv0\n");

        let compiled_widen = crate::compiler::compile(&type_widen, &[])
            .expect("depth-20 independent type-widening nested loops should compile cleanly");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert_eq!(
            compiled_widen.program.resolve(&mut ctx),
            Ok(Value::from("s"))
        );

        // 3. Adversarial dependent nested loops at depth 20 where the innermost body reads all outer vars.
        let mut dependent = String::new();
        for i in 0..depth {
            let _ = writeln!(dependent, "v{i} = 1\nfor _ in [1] {{");
        }
        let all_vars = (0..depth)
            .map(|i| format!("v{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(dependent, ".all = [{all_vars}]\nv{} = \"s\"", depth - 1);
        for i in (0..depth - 1).rev() {
            let _ = writeln!(dependent, "}}\nv{i} = \"s\"");
        }
        dependent.push_str("}\nv0\n");

        let compiled_dep = crate::compiler::compile(&dependent, &[])
            .expect("depth-20 dependent nested loops should compile in bounded time");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert_eq!(compiled_dep.program.resolve(&mut ctx), Ok(Value::from("s")));
    }

    #[test]
    fn test_for_budget_exhaustion_recomputes_return_types() {
        use std::fmt::Write as _;

        // A shift chain longer than `MAX_LOOP_REPASSES` exhausts the analysis budget
        // before `"s"` reaches the final variable `v_last`. After budget-triggered
        // widening, the loop body must be re-evaluated once so `returns()` includes `bytes`.
        let chain_len = MAX_LOOP_REPASSES + 8;
        let mut source = String::new();
        for i in 0..chain_len {
            let _ = writeln!(source, "v{i} = 0");
        }
        source.push_str("for _ in [1, 2] {\n");
        let _ = writeln!(
            source,
            "    if .flag == true {{ return v{} }}",
            chain_len - 1
        );
        for i in (1..chain_len).rev() {
            let _ = writeln!(source, "    v{i} = v{}", i - 1);
        }
        source.push_str("    v0 = \"s\"\n}\n");

        let compiled =
            crate::compiler::compile(&source, &[]).expect("long shift chain should compile");
        let returns = compiled.program.final_type_info().result.returns().clone();
        assert!(
            returns.is_superset(&Kind::bytes()).is_ok(),
            "expected budget-widened return type to include bytes, got: {returns}"
        );
        assert!(
            returns.is_superset(&Kind::integer()).is_ok(),
            "expected budget-widened return type to include integer, got: {returns}"
        );
    }

    #[test]
    fn test_for_speculative_recovery_allows_header_widening() {
        let fns = crate::stdlib::all();
        let tz = TimeZone::default();

        // 1. Bits #4660894136: `parse_csv(prev)` deferred call whose coarse placeholder
        //    initially gives `array<any>`, causing `.last = upcase(field)` to fail on pass 1
        //    before `prev = s` widens `prev` to `null | string`.
        let parse_csv_src = r#"
            prev = null
            .last = ""
            for s in ["a,b", "c,d"] {
                for field in (parse_csv(prev) ?? []) {
                    .last = upcase(field)
                }
                prev = s
            }
            .last
        "#;
        let compiled_csv = crate::compiler::compile(parse_csv_src, &fns)
            .expect("expected parse_csv deferred loop to compile after header widens");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert_eq!(compiled_csv.program.resolve(&mut ctx), Ok(Value::from("B")));

        // 2. Codex #4660906178: guarded field mutation `prev.a = 0` when `prev` starts as `null`
        //    and widens to `null | object` later in the loop body.
        let parent_path_src = r#"
            prev = null
            .mutated = null
            for v in [{"a": 1}, {"a": 2}] {
                if prev != null {
                    prev.a = 0
                    .mutated = prev
                }
                prev = v
            }
            .mutated.a
        "#;
        let compiled_path = crate::compiler::compile(parent_path_src, &fns)
            .expect("expected guarded prev.a = 0 to compile after prev widens to null | object");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert_eq!(compiled_path.program.resolve(&mut ctx), Ok(Value::from(0)));

        // 3. Codex #4660906180: polymorphic `slice!([10], start)` whose coarse placeholder
        //    reports `string | array`, failing inner `for` header validation on pass 1 before
        //    `start = i` widens `start` to `null | integer`.
        let slice_src = r"
            start = null
            .out = 0
            for i in [0, 1] {
                if start != null {
                    for v in slice!([10], start) {
                        .out = v
                    }
                }
                start = i
            }
            .out
        ";
        let compiled_slice = crate::compiler::compile(slice_src, &fns)
            .expect("expected slice!([10], start) loop to compile after start widens");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert_eq!(
            compiled_slice.program.resolve(&mut ctx),
            Ok(Value::from(10))
        );
    }

    #[test]
    fn test_for_speculative_recovery_preserves_real_diagnostics() {
        let fns = crate::stdlib::all();

        // 1. `prev.a = 0` when `prev` never becomes an object still fails with E642.
        let invalid_parent = r"
            prev = null
            for _ in [1, 2] {
                prev.a = 0
            }
        ";
        let Err(err_parent) = crate::compiler::compile(invalid_parent, &fns) else {
            panic!("expected prev.a = 0 on permanently-null prev to fail with E642");
        };
        assert_eq!(
            err_parent[0].code,
            codes::CompilerCode::InvalidParentPathSegment as usize
        );

        // 5. Negative: `parse_csv(prev)` when `prev` widens to `null | integer` still fails with E110.
        let invalid_csv = r"
            prev = null
            for s in [1, 2] {
                for field in (parse_csv(prev) ?? []) {
                    .last = upcase(field)
                }
                prev = s
            }
        ";
        let Err(err_csv) = crate::compiler::compile(invalid_csv, &fns) else {
            panic!("expected parse_csv on null | integer to fail with E110");
        };
        assert_eq!(
            err_csv[0].code,
            codes::ExprCode::InvalidArgumentKind as usize
        );

        // 6. Negative: `slice!("abc", 0)` as `for` iterable still fails with E633.
        let invalid_slice = r#"
            for _ in [1, 2] {
                for v in slice!("abc", 0) {
                    .out = v
                }
            }
        "#;
        let Err(err_slice) = crate::compiler::compile(invalid_slice, &fns) else {
            panic!("expected for over string slice to fail with E633");
        };
        assert_eq!(
            err_slice[0].code,
            codes::CompilerCode::NonCollectionIterable as usize
        );
    }

    #[test]
    fn test_for_aborting_function_arguments_flow_analysis() {
        let fns = crate::stdlib::all();

        // 1. Codex #4661009266: unconditional abort in function argument does not leak
        //    its mutation onto the loop back edge.
        let abort_arg = r#"
            x = 1
            for _ in [1, 2] {
                .y = x + 1
                contains({ x = "s"; abort }, "a")
            }
        "#;
        assert!(
            crate::compiler::compile(abort_arg, &fns).is_ok(),
            "expected aborting function argument not to widen x across back edge: {:?}",
            crate::compiler::compile(abort_arg, &fns).err()
        );

        // 2. Same-iteration follow-up after an aborting function argument stays integer.
        let same_iter = r#"
            x = 1
            for _ in [1, 2] {
                contains({ x = "s"; abort }, "a")
                .y = x + 1
            }
        "#;
        assert!(
            crate::compiler::compile(same_iter, &fns).is_ok(),
            "expected aborting function argument not to mutate x for subsequent statements: {:?}",
            crate::compiler::compile(same_iter, &fns).err()
        );

        // 3. Conditional abort inside a function argument excludes the aborting branch's mutation.
        let cond_abort_arg = r#"
            x = 1
            for _ in [1, 2] {
                .y = x + 1
                contains({ if .flag == true { x = "s"; abort }; "a" }, "a")
            }
        "#;
        assert!(
            crate::compiler::compile(cond_abort_arg, &fns).is_ok(),
            "expected conditional abort in function argument not to widen x: {:?}",
            crate::compiler::compile(cond_abort_arg, &fns).err()
        );

        // 4. Query target function call with aborting argument does not leak its mutation.
        let query_abort_arg = r#"
            x = 1
            for _ in [1, 2] {
                .y = x + 1
                .z = parse_json!({ x = "s"; abort }).a
            }
        "#;
        assert!(
            crate::compiler::compile(query_abort_arg, &fns).is_ok(),
            "expected aborting query-target function argument not to widen x: {:?}",
            crate::compiler::compile(query_abort_arg, &fns).err()
        );

        // 5. Bits #4661503669: `return` inside a function argument is converted to a catchable
        //    runtime error by `FunctionCall::resolve`, so its value cannot escape as an enclosing
        //    closure return type.
        let caught_arg_return_in_closure = r#"
            filter([1]) -> |_, _| {
                for _ in [1] {
                    parse_json({ return "ignored" }) ?? {}
                }
                true
            }
        "#;
        assert!(
            crate::compiler::compile(caught_arg_return_in_closure, &fns).is_ok(),
            "expected caught argument return not to pollute enclosing closure return type: {:?}",
            crate::compiler::compile(caught_arg_return_in_closure, &fns).err()
        );
    }

    #[test]
    fn test_for_ordered_arguments_do_not_apply_writes_after_abort() {
        let functions = crate::stdlib::all();
        for call in [
            r#"contains({ abort }, { x = "s"; "a" })"#,
            r#"contains(substring: { x = "s"; "a" }, value: { abort })"#,
        ] {
            let source = format!(
                r"
                    x = 1
                    for _ in [1, 2] {{
                        .y = x + 1
                        {call}
                    }}
                ",
            );
            let program = crate::compiler::compile(&source, &functions)
                .unwrap_or_else(|error| panic!("{call}: {error:?}"))
                .program;
            let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
            let result = Runtime::default().resolve(&mut target, &program, &TimeZone::default());
            assert!(matches!(
                result,
                Err(crate::compiler::runtime::Terminate::Abort(_))
            ));
            assert_eq!(target.value.get(crate::path!("y")), Some(&Value::from(2)));
        }
    }

    #[test]
    fn test_for_lazy_argument_does_not_force_abort() {
        let source = r#"
            for _ in [1] {
                .out = decode_punycode!("plain", validate: { abort })
                .finished = true
            }
        "#;
        let program = crate::compiler::compile(source, &crate::stdlib::all())
            .expect("a lazy argument may be skipped")
            .program;
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let result = Runtime::default().resolve(&mut target, &program, &TimeZone::default());
        assert_eq!(result, Ok(Value::Null));
        assert_eq!(
            target.value.get(crate::path!("out")),
            Some(&Value::from("plain"))
        );
        assert_eq!(
            target.value.get(crate::path!("finished")),
            Some(&Value::Boolean(true))
        );
    }

    fn assert_catchable_exits_widen_loop_state(cases: &[(&str, &str)]) {
        let fns = crate::stdlib::all();
        for (label, source) in cases {
            let Err(errs) = crate::compiler::compile(source, &fns) else {
                panic!("expected {label} to widen x and fail compilation");
            };
            assert!(
                errs.iter().any(|d| d.code == 103),
                "expected {label} to fail with E103 (fallible `x + 1` on integer | string), got: {errs:?}"
            );
        }
    }

    #[test]
    fn test_for_catchable_exits_inside_arguments_and_blocks_widen_loop_state() {
        // Soundness: `return` inside a function argument is converted by `FunctionCall::resolve`
        // into a catchable runtime error, so `??` can catch it and leak `x = "s"` to iteration 2
        // (and to the `??` fallback RHS). Dead code after `return` must not erase `x = "s"`,
        // and fallible expressions before `abort` caught by `??` or `ok, err =` must also widen.
        assert_catchable_exits_widen_loop_state(&[
            (
                "direct return in fallible call arg",
                r#"
                    x = 1
                    for _ in [1, 2] {
                        .y = x + 1
                        .z = parse_json({ x = "s"; return 0 }) ?? {}
                    }
                "#,
            ),
            (
                "dead assignment after return in call arg",
                r#"
                    x = 1
                    for _ in [1, 2] {
                        .y = x + 1
                        .z = parse_json({ x = "s"; return 0; x = 1 }) ?? {}
                    }
                "#,
            ),
            (
                "nested for-loop return in call arg",
                r#"
                    x = 1
                    for _ in [1, 2] {
                        .y = x + 1
                        .z = parse_json({ for _ in [1] { x = "s"; return 0 }; "{}" }) ?? {}
                    }
                "#,
            ),
            (
                "return in call arg visible in ?? rhs",
                r#"
                    x = 1
                    for _ in [1, 2] {
                        .z = parse_json({ x = "s"; return 0 }) ?? (x + 1)
                    }
                "#,
            ),
            (
                "aborting query target recovered by ??",
                r#"
                    x = 1
                    for _ in [1, 2] {
                        .y = x + 1
                        .z = parse_json({ x = "s"; abort }).a ?? 0
                    }
                "#,
            ),
            (
                "fallible expr before abort caught by ??",
                r#"
                    x = 1
                    for _ in [1, 2] {
                        .y = x + 1
                        .z = ({ x = "s"; to_int("bad"); abort }) ?? false
                    }
                "#,
            ),
            (
                "fallible expr before abort caught by ok, err =",
                r#"
                    x = 1
                    for _ in [1, 2] {
                        .y = x + 1
                        ok, err = { x = "s"; to_int("bad"); abort }
                        .z = [ok, err]
                    }
                "#,
            ),
            (
                "fallible expr before break caught by ?? resumes body",
                r#"
                    x = 1
                    {
                        for _ in [1] {
                            { 1 / 0; break } ?? null
                            x = "s"
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
            (
                "fallible expr before break caught by ok, err = resumes body",
                r#"
                    x = 1
                    for _ in [1] {
                        ok, err = { 1 / 0; break }
                        .z = [ok, err]
                        x = "s"
                    }
                    .y = x + 1
                "#,
            ),
        ]);
    }

    #[test]
    fn test_for_legacy_error_recovery_keeps_mutations_before_exit() {
        let functions = crate::stdlib::all();
        for body in [
            r#"x = "s"; abort"#,
            r#"x = "s"; abort "stop""#,
            r#"x = "s"; return 4"#,
            r#"false || { x = "s"; return 4 }"#,
            r#"for_each([1]) -> |_, _| { x = "s"; abort }"#,
        ] {
            let failing_block = format!("{{ for _ in [1] {{ {body} }}; 1 / 0 }}");
            for catch in [
                format!("{failing_block} ?? null"),
                format!("_, _err = {failing_block}"),
            ] {
                let source = format!("x = 1\n{catch}\nx");
                let compiled = crate::compiler::compile(&source, &functions)
                    .unwrap_or_else(|error| panic!("{source}: {error:?}"));
                let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
                let mut runtime = Runtime::default();
                assert_eq!(
                    runtime.resolve(&mut target, &compiled.program, &TimeZone::default()),
                    Ok(Value::from("s")),
                    "{source}"
                );

                let source = format!("x = 1\n{catch}\n.y = x + 1");
                let Err(errors) = crate::compiler::compile(&source, &functions) else {
                    panic!("expected the caught path to make arithmetic fallible: {source}");
                };
                assert!(
                    errors.iter().any(|error| error.code == 103),
                    "{source}: {errors:?}"
                );
            }
        }
    }

    #[test]
    fn test_for_intermediate_error_state_in_jump_free_sub_blocks() {
        let fns = crate::stdlib::all();

        for (label, source) in [
            (
                "intermediate error state in jump-free sub-block before break caught by ??",
                r#"
                    x = 1
                    for _ in [1] {
                        { { x = "s"; 1 / 0; x = 1 }; break } ?? null
                    }
                    .y = x + 1
                "#,
            ),
            (
                "intermediate error state in jump-free sub-block before break caught by ok, err =",
                r#"
                    x = 1
                    for _ in [1] {
                        ok, err = { { x = "s"; 1 / 0; x = 1 }; break }
                        .z = [ok, err]
                    }
                    .y = x + 1
                "#,
            ),
            (
                "bang-call failure inside loop caught by enclosing ??",
                r#"
                    x = 1
                    {
                        for _ in [1] {
                            x = "s"
                            to_int!("bad")
                            x = 1
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
            (
                "bang call propagates a return from an array closure as a catchable error",
                r#"
                    x = 1
                    {
                        for _ in [1] {
                            x = "s"
                            for_each!([1]) -> |_, _| { return 1 }
                            x = 1
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
            (
                "bang-call failure in a loop inside a return operand",
                r#"
                    x = 1
                    {
                        if true {
                            return {
                                for _ in [1] { x = "s"; to_int!("bad"); x = 1 }
                                0
                            }
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
            (
                "bang-call failure in a loop inside an abort message",
                r#"
                    x = 1
                    {
                        if true {
                            abort {
                                for _ in [1] { x = "s"; to_int!("bad"); x = 1 }
                                "stop"
                            }
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
        ] {
            let Err(errs) = crate::compiler::compile(source, &fns) else {
                panic!("expected {label} to widen x and fail compilation");
            };
            let assignment = source.rfind(".y = x + 1").expect("final assignment");
            assert!(
                errs.iter().any(|d| {
                    d.code == codes::ExprCode::FallibleAssignment as usize
                        && d.labels
                            .iter()
                            .any(|label| label.primary && label.span.start() >= assignment)
                }),
                "expected {label} to fail with E103 (fallible `x + 1` on integer | string), got: {errs:?}"
            );
        }
    }

    #[test]
    fn test_for_infallible_bang_preserves_state_after_error_recovery() {
        let source = r#"
            x = 1
            {
                for _ in [1] {
                    x = "s"
                    upcase!("a")
                    x = 1
                }
                1 / 0
            } ?? null
            .y = x + 1
        "#;
        let compiled = crate::compiler::compile(source, &crate::stdlib::all())
            .expect("redundant bang should not widen the error state");
        assert!(
            compiled
                .warnings
                .iter()
                .any(|warning| warning.code == codes::CompilerCode::AbortInfallible as usize)
        );

        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut runtime = Runtime::default();
        assert_eq!(
            runtime.resolve(&mut target, &compiled.program, &TimeZone::default()),
            Ok(Value::from(2)),
        );
    }

    #[test]
    fn test_for_coalesce_fallback_uses_recoverable_state() {
        let loop_in_lhs = r#"
            x = 1
            output = false
            {
                for _ in [1] {
                    x = "error"
                    to_int(.input)
                    x = 1
                }
                output = "normal"
            } ?? {
                output = upcase(x)
            }
            .status = upcase(output)
        "#;
        let coalesce_in_body = r#"
            output = false
            for _ in [1] {
                x = 1
                {
                    x = "error"
                    to_int(.input)
                    x = 1
                    output = "normal"
                } ?? {
                    output = upcase(x)
                }
                .status = upcase(output)
            }
            .status
        "#;
        let functions = crate::stdlib::all();
        let timezone = TimeZone::default();
        for source in [loop_in_lhs, coalesce_in_body] {
            let compiled = crate::compiler::compile(source, &functions)
                .expect("the fallback sees the string assigned before the failure");
            for (input, expected) in [("invalid", "ERROR"), ("1", "NORMAL")] {
                let mut event = ObjectMap::new();
                event.insert("input".into(), Value::from(input));
                let mut target = TargetValue::new(Value::Object(event));
                let mut state = RuntimeState::default();
                let mut ctx = Context::new(&mut target, &mut state, &timezone);
                assert_eq!(
                    compiled.program.resolve(&mut ctx),
                    Ok(Value::from(expected))
                );
            }
        }
    }

    #[test]
    fn test_for_speculative_compound_statement_widening() {
        let fns = crate::stdlib::all();

        // 1. Bits #4661276701: assignment fails E103 on pass 1 while its compound RHS widens `prev`.
        let compound_array = r#"
            prev = null
            for s in ["a,b", "c,d"] {
                .out = [join(parse_csv(prev) ?? []), { prev = s; true }]
            }
            .out
        "#;
        let compiled = crate::compiler::compile(compound_array, &fns).unwrap_or_else(|e| {
            panic!("expected compound array widening to compile: {e:?}");
        });
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut runtime = Runtime::new(RuntimeState::default());
        let resolved = runtime
            .resolve(&mut target, &compiled.program, &TimeZone::default())
            .expect("expected runtime execution to succeed");
        assert_eq!(
            resolved,
            Value::Array(vec![Value::from("ab"), Value::Boolean(true)])
        );

        // 2. Deferring E103 on pass 1 must not poison local target `y` with fallibility.
        let no_fallibility_poison = r#"
            prev = null
            y = 0
            for s in ["a,b", "c,d"] {
                y = length(join(parse_csv(prev) ?? []))
                prev = s
            }
            .z = y + 1
        "#;
        assert!(
            crate::compiler::compile(no_fallibility_poison, &fns).is_ok(),
            "expected deferred E103 not to poison y with fallibility: {:?}",
            crate::compiler::compile(no_fallibility_poison, &fns).err()
        );

        // 3. Array element recovery with clean verification pass eliminates pass-1 Noop null pollution.
        let array_elem_recovery = r#"
            arr = [1, 2]
            prev = null
            for v in [{"a": 1}, {"a": 2}] {
                .x = arr[0] + 1
                arr = [(prev.a = 0), { prev = v; 2 }]
            }
            .after = arr[0] + 1
        "#;
        assert!(
            crate::compiler::compile(array_elem_recovery, &fns).is_ok(),
            "expected array element recovery + clean verification to compile: {:?}",
            crate::compiler::compile(array_elem_recovery, &fns).err()
        );

        // 4. Object value recovery preserves sibling widening.
        let object_val_recovery = r#"
            prev = null
            for v in [{"a": 1}, {"a": 2}] {
                .obj = { "first": (prev.a = 0), "second": { prev = v; 1 } }
            }
        "#;
        assert!(
            crate::compiler::compile(object_val_recovery, &fns).is_ok(),
            "expected object value recovery to preserve sibling widening: {:?}",
            crate::compiler::compile(object_val_recovery, &fns).err()
        );

        // 5. Function call with fallible argument preserves sibling argument widening.
        let call_arg_recovery = r#"
            prev = null
            for s in ["a,b", "c,d"] {
                .out = push([join(parse_csv(prev) ?? [])], { prev = s; "ok" })
            }
        "#;
        assert!(
            crate::compiler::compile(call_arg_recovery, &fns).is_ok(),
            "expected fallible-arg function call to preserve sibling arg widening: {:?}",
            crate::compiler::compile(call_arg_recovery, &fns).err()
        );

        // 6. Nested loop containing pass-1 Noop recovery also verifies cleanly.
        let nested_clean_verify = r#"
            for _ in [1] {
                arr = [1, 2]
                prev = null
                for v in [{"a": 1}, {"a": 2}] {
                    .x = arr[0] + 1
                    arr = [(prev.a = 0), { prev = v; 2 }]
                }
            }
        "#;
        assert!(
            crate::compiler::compile(nested_clean_verify, &fns).is_ok(),
            "expected nested loop clean verification to compile: {:?}",
            crate::compiler::compile(nested_clean_verify, &fns).err()
        );
    }

    #[test]
    fn test_for_speculative_compound_recovery_preserves_real_errors() {
        let fns = crate::stdlib::all();

        // 1. Widening to incompatible type inside compound array still fails with E110.
        let invalid_csv = r"
            prev = null
            for s in [1, 2] {
                .out = [join(parse_csv(prev) ?? []), { prev = s; true }]
            }
        ";
        let Err(errs) = crate::compiler::compile(invalid_csv, &fns) else {
            panic!("expected incompatible compound widening to fail");
        };
        assert!(
            errs.iter()
                .any(|d| d.code == codes::ExprCode::InvalidArgumentKind as usize),
            "expected E110 InvalidArgumentKind, got: {errs:?}"
        );

        // 2. Permanently fallible single assignment still fails with E103.
        let perm_fallible = r#"
            for _ in [1, 2] {
                .y = to_int("bad")
            }
        "#;
        let Err(errs) = crate::compiler::compile(perm_fallible, &fns) else {
            panic!("expected permanently fallible assignment to fail");
        };
        assert!(
            errs.iter().any(|d| d.code == 103),
            "expected E103 FallibleAssignment, got: {errs:?}"
        );

        // 3. Permanently invalid parent path segment inside array element still fails with E642.
        let perm_invalid_parent = r"
            arr = [1, 2]
            prev = null
            for _ in [1, 2] {
                .x = arr[0] + 1
                arr = [(prev.a = 0), 2]
            }
        ";
        let Err(errs) = crate::compiler::compile(perm_invalid_parent, &fns) else {
            panic!("expected permanently invalid parent path segment to fail");
        };
        assert!(
            errs.iter()
                .any(|d| d.code == codes::CompilerCode::InvalidParentPathSegment as usize),
            "expected E642 InvalidParentPathSegment, got: {errs:?}"
        );
    }

    fn assert_compile_primary_diag(
        label: &str,
        source: &str,
        fns: &[Box<dyn crate::compiler::Function>],
        code: usize,
        needle: &str,
        needle_offset: usize,
    ) {
        let Err(errs) = crate::compiler::compile(source, fns) else {
            panic!("expected {label} to fail compilation");
        };
        let expected_start = source.rfind(needle).expect("diagnostic anchor") + needle_offset;
        assert!(
            errs.iter().any(|d| {
                d.code == code
                    && d.labels
                        .iter()
                        .any(|lbl| lbl.primary && lbl.span.start() == expected_start)
            }),
            "expected {label} to fail with E{code} at offset {expected_start}, got: {errs:?}"
        );
    }

    fn assert_compiles_to(
        label: &str,
        source: &str,
        fns: &[Box<dyn crate::compiler::Function>],
        expected: Value,
    ) {
        let compiled = crate::compiler::compile(source, fns)
            .unwrap_or_else(|err| panic!("expected {label} to compile: {err:?}"));
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut runtime = Runtime::default();
        assert_eq!(
            runtime.resolve(&mut target, &compiled.program, &TimeZone::default()),
            Ok(expected),
            "unexpected runtime result for {label}"
        );
    }

    fn assert_reordered_error_recovery_cases(fns: &[Box<dyn crate::compiler::Function>]) {
        for (label, source) in [
            (
                "3-arg replace intermediate sibling mutation before later arg overwrite",
                r#"
                    y = "s"
                    {
                        for _ in [1] {
                            replace(with: { to_int!("bad"); "x" }, value: { y = 1; "hello" }, pattern: { y = "s"; "a" })
                            y = "s"
                        }
                        1 / 0
                    } ?? null
                    snakecase(y)
                "#,
            ),
            (
                "2-arg unordered call bang error in arg 0 preserves arg 1 mutation",
                r#"
                    y = "s"
                    {
                        for _ in [1] {
                            replace(with: { to_int!("bad"); "x" }, value: { y = 1; "hello" }, pattern: "a")
                            y = "s"
                        }
                        1 / 0
                    } ?? null
                    snakecase(y)
                "#,
            ),
            (
                "2-arg unordered call return in arg 0 preserves arg 1 mutation",
                r#"
                    y = "s"
                    {
                        for _ in [1] {
                            replace(with: { return 0 }, value: { y = 1; "hello" }, pattern: "a")
                            y = "s"
                        }
                        1 / 0
                    } ?? null
                    snakecase(y)
                "#,
            ),
            (
                "reordered bang-call error in for-loop caught by ok, err =",
                r#"
                    y = "s"
                    ok, err = {
                        for _ in [1] {
                            replace(with: { to_int!("bad"); "x" }, value: { y = 1; "hello" }, pattern: { y = "s"; "a" })
                            y = "s"
                        }
                        1 / 0
                    }
                    .z = [ok, err]
                    snakecase(y)
                "#,
            ),
        ] {
            assert_compile_primary_diag(
                label,
                source,
                fns,
                codes::ExprCode::InvalidArgumentKind as usize,
                "snakecase(y)",
                "snakecase(".len(),
            );
        }
    }

    fn assert_ordered_call_precision_preserved(fns: &[Box<dyn crate::compiler::Function>]) {
        let ordered_abort_check = r#"
            x = 1
            for _ in [1, 2] {
                .y = x + 1
                contains({ abort }, { x = "s"; "a" })
            }
        "#;
        assert!(
            crate::compiler::compile(ordered_abort_check, fns).is_ok(),
            "expected ordered contains({{ abort }}, ...) to preserve precision: {:?}",
            crate::compiler::compile(ordered_abort_check, fns).err()
        );
        assert_compiles_to(
            "ordered contains argument error excludes later arg writes",
            r#"
                y = "s"
                {
                    for _ in [1] {
                        contains(value: { to_int!("bad"); "a" }, substring: { y = 1; "b" })
                        y = "s"
                    }
                    1 / 0
                } ?? null
                snakecase(y)
            "#,
            fns,
            Value::from("s"),
        );
    }

    #[test]
    fn test_for_reordered_error_recovery_preserves_sibling_mutations() {
        let fns = crate::stdlib::all();

        assert_reordered_error_recovery_cases(&fns);

        // Negative control: non-failing infallible call arguments preserve `y = "s"` precision.
        assert_compiles_to(
            "non-failing infallible call",
            r#"
                y = "s"
                {
                    for _ in [1] {
                        replace(with: { "x" }, value: { y = 1; "hello" }, pattern: "a")
                        y = "s"
                    }
                    1 / 0
                } ?? null
                snakecase(y)
            "#,
            &fns,
            Value::from("s"),
        );

        // Ordered-function precision checks: `Contains::evaluates_arguments_in_order() == true`
        // prevents mutations in arguments after an abort or earlier argument failure from leaking.
        assert_ordered_call_precision_preserved(&fns);
    }

    #[test]
    fn test_for_divergent_argument_soundness_invariants() {
        let fns = crate::stdlib::all();
        let tz = TimeZone::default();

        // Runtime proofs: skipped `validate: { abort }` lets subsequent statements run, and
        // reordered `value` runs even when `validate: { abort }` precedes it in source order.
        for (label, source, expected) in [
            (
                "skipped validate: { abort } allows x = 1",
                r#"
                    x = "a"
                    for _ in [1] {
                        decode_punycode!("plain", validate: { abort })
                        x = 1
                    }
                    x
                "#,
                Value::from(1),
            ),
            (
                "reordered value runs before skipped validate: { abort }",
                r#"
                    x = 1
                    for _ in [1, 2] {
                        decode_punycode!(validate: { abort }, value: { x = "s"; "plain" })
                    }
                    x
                "#,
                Value::from("s"),
            ),
        ] {
            let compiled = crate::compiler::compile(source, &fns)
                .unwrap_or_else(|err| panic!("expected {label} to compile: {err:?}"));
            let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
            let mut runtime = Runtime::default();
            assert_eq!(
                runtime.resolve(&mut target, &compiled.program, &tz),
                Ok(expected),
                "unexpected runtime result for {label}"
            );
        }

        // Compile-time E110 proof: `snakecase(x)` after skipped `validate: { abort }` + `x = 1`
        // must be rejected rather than treated as unreachable.
        let skipped_validate_then_int = r#"
            x = "a"
            for _ in [1] {
                decode_punycode!("plain", validate: { abort })
                x = 1
            }
            snakecase(x)
        "#;
        assert_compile_primary_diag(
            "snakecase(x) after skipped validate: { abort } + x = 1",
            skipped_validate_then_int,
            &fns,
            codes::ExprCode::InvalidArgumentKind as usize,
            "snakecase(x)",
            "snakecase(".len(),
        );

        // Compile-time E103 proof: reordered `validate: { abort }, value: { x = "s"; "plain" }`
        // still feeds the loop back-edge.
        let reordered_validate_value = r#"
            x = 1
            for _ in [1, 2] {
                .y = x + 1
                decode_punycode!(validate: { abort }, value: { x = "s"; "plain" })
            }
        "#;
        assert_compile_primary_diag(
            "reordered validate: { abort }, value: { x = \"s\"; \"plain\" }",
            reordered_validate_value,
            &fns,
            codes::ExprCode::FallibleAssignment as usize,
            "x + 1",
            0,
        );
    }

    #[test]
    fn test_for_divergent_argument_mutation_boundaries() {
        let fns = crate::stdlib::all();
        let tz = TimeZone::default();

        // Diverging argument's own mutation is excluded when skipped at runtime,
        // so `snakecase(x)` remains valid and returns `"a"`.
        let skipped_arg_own_mutation = r#"
            x = "a"
            for _ in [1] {
                decode_punycode!("plain", validate: { x = 1; abort })
            }
            snakecase(x)
        "#;
        let compiled_own_mut = crate::compiler::compile(skipped_arg_own_mutation, &fns)
            .expect("expected diverging argument's own mutation not to leak");
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut runtime = Runtime::default();
        assert_eq!(
            runtime.resolve(&mut target, &compiled_own_mut.program, &tz),
            Ok(Value::from("a")),
        );

        // Mutation in an earlier non-diverging argument before a skipped aborting argument
        // remains visible after the call (`snakecase(x)` rejected with E110).
        let earlier_arg_before_abort = r#"
            x = "a"
            for _ in [1] {
                decode_punycode!({ x = 1; "plain" }, validate: { abort })
            }
            snakecase(x)
        "#;
        assert_compile_primary_diag(
            "earlier non-diverging arg mutation before skipped validate: { abort }",
            earlier_arg_before_abort,
            &fns,
            codes::ExprCode::InvalidArgumentKind as usize,
            "snakecase(x)",
            "snakecase(".len(),
        );
    }

    #[test]
    fn test_for_coalesce_diverging_paths() {
        // 1. Both coalesce paths diverge via loop control: LHS error is caught and consumed.
        assert_compiles_to(
            "diverging lhs error caught by diverging rhs continue",
            "for _ in [1] { { 1 / 0; break } ?? { continue } }",
            &[],
            Value::Null,
        );

        // 2. Verify runtime actually executes the continue/break RHS path after catching LHS error.
        assert_compiles_to(
            "diverging lhs continue caught by rhs assignment and break",
            "x = 0; for _ in [1, 2] { { 1 / 0; continue } ?? { x = x + 1; break } }; x",
            &[],
            Value::from(1),
        );
        assert_compiles_to(
            "diverging lhs break caught by rhs assignment and continue across all iterations",
            "x = 0; for _ in [1, 2] { { 1 / 0; break } ?? { x = x + 1; continue } }; x",
            &[],
            Value::from(2),
        );

        // 3. Negative guard 1: RHS fallibility is NOT consumed by `??`.
        assert_compile_primary_diag(
            "rhs fallible expression in diverging coalesce",
            "for _ in [1] { { 1 / 0; break } ?? { 1 / 0; continue } }",
            &[],
            codes::ExprCode::FallibleExpression as usize,
            "1 / 0",
            0,
        );

        // 4. Negative guard 2: Non-`??` operators do NOT consume LHS fallibility.
        assert_compile_primary_diag(
            "non-coalesce || preserves lhs fallibility when both paths diverge",
            "for _ in [1] { { 1 / 0; break } || { continue } }",
            &[],
            codes::ExprCode::FallibleExpression as usize,
            "1 / 0",
            0,
        );

        // 5. Diverging LHS with no error_state (`{ break } ?? { continue }`) stays rejected as unnecessary coalesce.
        assert_compile_primary_diag(
            "infallible diverging lhs in coalesce",
            "for _ in [1] { { break } ?? { continue } }",
            &[],
            codes::CompilerCode::UnnecessaryCoalesce as usize,
            "{ break }",
            0,
        );

        // 6. Diverging return paths in coalesce also consume LHS fallibility and preserve RHS return type.
        let compiled_ret =
            crate::compiler::compile("for _ in [1] { { 1 / 0; return 1 } ?? { return 2 } }", &[])
                .expect("expected diverging return coalesce to compile");
        assert_eq!(
            compiled_ret.program.final_type_info().result.returns(),
            &Kind::integer()
        );
        let mut target = TargetValue::new(Value::Object(ObjectMap::new()));
        let mut state = RuntimeState::default();
        let tz = TimeZone::default();
        let mut ctx = Context::new(&mut target, &mut state, &tz);
        assert!(matches!(
            compiled_ret.program.resolve(&mut ctx),
            Err(ExpressionError::Return { value, .. }) if value == Value::from(2)
        ));
    }

    fn assert_unordered_cross_arg_widening_cases(fns: &[Box<dyn crate::compiler::Function>]) {
        // 1. Exact Codex #4938193855 reproducer: `replace` evaluates `value` (`y = "s"`)
        // before `with` (`x = y`), then `pattern` fails `to_int!("bad")` before the resets.
        assert_compile_primary_diag(
            "codex #4938193855 cross-arg dependency in unordered replace",
            r#"
                x = 1
                y = 1
                {
                    for _ in [1] {
                        replace(with: { x = y; "b" }, value: { y = "s"; "a" }, pattern: { to_int!("bad"); "a" })
                        x = 1
                        y = 1
                    }
                    1 / 0
                } ?? null
                .out = x + 1
            "#,
            fns,
            codes::ExprCode::FallibleAssignment as usize,
            "x + 1",
            0,
        );

        // 2. Multi-hop cross-argument dependency (3-hop chain across unordered args).
        assert_compile_primary_diag(
            "3-hop cross-arg chain in unordered replace",
            r#"
                a = 1
                b = 1
                c = 1
                {
                    for _ in [1] {
                        replace(
                            count: { a = b; 1 },
                            with: { b = c; "x" },
                            value: { c = "s"; "hello" },
                            pattern: { to_int!("bad"); "a" }
                        )
                        a = 1
                        b = 1
                        c = 1
                    }
                    1 / 0
                } ?? null
                .out = a + 1
            "#,
            fns,
            codes::ExprCode::FallibleAssignment as usize,
            "a + 1",
            0,
        );

        // 3. Sibling mutation makes an earlier argument's bang call fallible (no other failing arg).
        assert_compile_primary_diag(
            "sibling mutation makes earlier unordered arg bang call fallible",
            r#"
                x = 1
                y = 1
                {
                    for _ in [1] {
                        replace(with: { x = y; to_int!(y); "b" }, value: { y = "bad"; "a" }, pattern: "a")
                        x = 1
                        y = 1
                    }
                    1 / 0
                } ?? null
                .out = x + 1
            "#,
            fns,
            codes::ExprCode::FallibleAssignment as usize,
            "x + 1",
            0,
        );
    }

    fn assert_unordered_cross_arg_recursive_cases(fns: &[Box<dyn crate::compiler::Function>]) {
        // Recursive collection mutations inside unordered failing call must terminate and widen.
        assert_compile_primary_diag(
            "recursive array growth in unordered failing call terminates and widens",
            r#"
                x = 1
                {
                    for _ in [1] {
                        replace(with: { x = [x]; "b" }, value: { to_int!("bad"); "a" }, pattern: "a")
                        x = 1
                    }
                    1 / 0
                } ?? null
                .out = x + 1
            "#,
            fns,
            codes::ExprCode::FallibleAssignment as usize,
            "x + 1",
            0,
        );
        assert_compile_primary_diag(
            "recursive object growth in unordered failing call terminates and widens",
            r#"
                x = 1
                {
                    for _ in [1] {
                        replace(with: { x = { "k": x }; "b" }, value: { to_int!("bad"); "a" }, pattern: "a")
                        x = 1
                    }
                    1 / 0
                } ?? null
                .out = x + 1
            "#,
            fns,
            codes::ExprCode::FallibleAssignment as usize,
            "x + 1",
            0,
        );
    }

    fn assert_unordered_cross_arg_negative_controls(fns: &[Box<dyn crate::compiler::Function>]) {
        // (a) Non-failing unordered call does not widen past subsequent resets.
        assert_compiles_to(
            "non-failing unordered replace preserves post-call resets",
            r#"
                x = 1
                y = 1
                {
                    for _ in [1] {
                        replace(with: { x = y; "b" }, value: { y = "s"; "a" }, pattern: "a")
                        x = 1
                        y = 1
                    }
                    1 / 0
                } ?? null
                .out = x + 1
            "#,
            fns,
            Value::from(2),
        );

        // (b) Ordered function (`contains`) preserves parameter-order precision even when
        // a later parameter mutates `y` and a third parameter fails.
        assert_compiles_to(
            "ordered contains preserves parameter-order precision across args",
            r#"
                x = 1
                y = 1
                {
                    for _ in [1] {
                        contains(
                            value: { x = y; "a" },
                            substring: { y = "s"; "a" },
                            case_sensitive: { to_int!("bad"); true }
                        )
                        x = 1
                        y = 1
                    }
                    1 / 0
                } ?? null
                .out = x + 1
            "#,
            fns,
            Value::from(2),
        );
    }

    fn assert_unordered_cross_arg_edge_cases(fns: &[Box<dyn crate::compiler::Function>]) {
        // (a) Sibling mutation breaks an earlier parameter's type constraint at runtime (`pattern` becomes int).
        assert_compile_primary_diag(
            "sibling mutation violates earlier arg parameter type constraint",
            r#"
                x = "a"
                y = "a"
                {
                    for _ in [1] {
                        replace(pattern: { x = y; y }, value: { y = 1; "a" }, with: "b")
                        x = "a"
                        y = "a"
                    }
                    1 / 0
                } ?? null
                snakecase(x)
            "#,
            fns,
            codes::ExprCode::InvalidArgumentKind as usize,
            "snakecase(x)",
            "snakecase(".len(),
        );

        // (b) Diverging argument (`abort`) reading a sibling-mutated variable propagates widened state.
        assert_compile_primary_diag(
            "diverging unordered arg reads sibling-mutated variable",
            r#"
                x = 1
                y = 1
                {
                    for _ in [1] {
                        replace(with: { x = y; abort }, value: { y = "s"; "a" }, pattern: "a")
                        x = 1
                        y = 1
                    }
                    1 / 0
                } ?? null
                .out = x + 1
            "#,
            fns,
            codes::ExprCode::FallibleAssignment as usize,
            "x + 1",
            0,
        );

        // (c) `ok, err =` recovery also observes cross-argument dependency widening.
        assert_compile_primary_diag(
            "ok, err = catches cross-arg dependency widening",
            r#"
                x = 1
                y = 1
                ok, err = {
                    for _ in [1] {
                        replace(with: { x = y; "b" }, value: { y = "s"; "a" }, pattern: { to_int!("bad"); "a" })
                        x = 1
                        y = 1
                    }
                    1 / 0
                }
                .z = [ok, err]
                .out = x + 1
            "#,
            fns,
            codes::ExprCode::FallibleAssignment as usize,
            "x + 1",
            0,
        );

        // (d) First argument narrows a pre-existing union before second argument reads it and third restores it.
        assert_compile_primary_diag(
            "pre-existing union narrowed then read then restored across unordered args",
            r#"
                x = if is_null(.flag) { 1 } else { "s" }
                z = 1
                {
                    for _ in [1] {
                        replace(
                            with: { x = 1; "b" },
                            value: { z = x; "a" },
                            pattern: { x = "s"; to_int!("bad"); "a" }
                        )
                        x = if is_null(.flag) { 1 } else { "s" }
                        z = 1
                    }
                    1 / 0
                } ?? null
                .out = z + 1
            "#,
            fns,
            codes::ExprCode::FallibleAssignment as usize,
            "z + 1",
            0,
        );
    }

    #[test]
    fn test_for_unordered_cross_argument_dependency_widening() {
        let fns = crate::stdlib::all();

        assert_unordered_cross_arg_widening_cases(&fns);
        assert_unordered_cross_arg_recursive_cases(&fns);
        assert_unordered_cross_arg_negative_controls(&fns);
        assert_unordered_cross_arg_edge_cases(&fns);
    }

    fn assert_unordered_self_output_precision_cases(fns: &[Box<dyn crate::compiler::Function>]) {
        // Exact Datadog #4939386926 reproducer: arg 2 reads `x` via `to_int!(x)` before
        // overwriting `x = "s"`, so it must not replay against its own output state.
        assert_compiles_to(
            "dd #4939386926 single mutating arg does not self-replay",
            r#"
                x = 1
                {
                    for _ in [1] {
                        replace("a", "a", { to_int!(x); x = "s"; "b" })
                        x = 1
                    }
                    1 / 0
                } ?? null
                .out = x + 1
            "#,
            fns,
            Value::from(2),
        );

        // Same self-reading/mutating arg in first position.
        assert_compiles_to(
            "dd #4939386926 first mutating arg does not self-replay",
            r#"
                x = 1
                {
                    for _ in [1] {
                        replace(with: { to_int!(x); x = "s"; "b" }, value: "a", pattern: "a")
                        x = 1
                    }
                    1 / 0
                } ?? null
                .out = x + 1
            "#,
            fns,
            Value::from(2),
        );

        // Pure-function sibling (`to_string(x)`) must not transitively relay arg 2's write back.
        assert_compiles_to(
            "dd #4939386926 sibling function call does not relay self-output",
            r#"
                x = 1
                {
                    for _ in [1] {
                        replace("a", to_string(x), { to_int!(x); x = "s"; "b" })
                        x = 1
                    }
                    1 / 0
                } ?? null
                .out = x + 1
            "#,
            fns,
            Value::from(2),
        );

        // Self-output must not cause a spurious parameter type constraint failure either.
        assert_compiles_to(
            "dd #4939386926 arg return type does not self-replay into parameter check",
            r#"
                x = "a"
                {
                    for _ in [1] {
                        replace("a", "a", { s = x; x = 1; s })
                        x = "a"
                    }
                    1 / 0
                } ?? null
                snakecase(x)
            "#,
            fns,
            Value::from("a"),
        );

        // Mutating sibling writes an unrelated variable `y`, so arg 2 still sees integer `x`.
        assert_compiles_to(
            "dd #4939386926 mutating unrelated sibling does not relay self-output",
            r#"
                x = 1
                y = 1
                {
                    for _ in [1] {
                        replace({ y = "s"; "a" }, "a", { to_int!(x); x = "s"; "b" })
                        x = 1
                        y = 1
                    }
                    1 / 0
                } ?? null
                .out = x + 1
            "#,
            fns,
            Value::from(2),
        );

        // Sibling writes integer to `x` while arg 2 reads `to_int!(x)` before setting `x = "s"`.
        assert_compiles_to(
            "dd #4939386926 sibling integer write keeps to_int!(x) infallible",
            r#"
                x = 1
                {
                    for _ in [1] {
                        replace({ x = 2; "a" }, "a", { to_int!(x); x = "s"; "b" })
                        x = 1
                    }
                    1 / 0
                } ?? null
                .out = x + 1
            "#,
            fns,
            Value::from(2),
        );
    }

    fn assert_unordered_self_output_soundness_cases(fns: &[Box<dyn crate::compiler::Function>]) {
        // Positive soundness controls: sibling writes must still reach other arguments and fail with E103.
        assert_compile_primary_diag(
            "sibling string mutation still makes other arg to_int!(x) fallible",
            r#"
                x = 1
                {
                    for _ in [1] {
                        replace({ x = "s"; "a" }, "a", { to_int!(x); "b" })
                        x = 1
                    }
                    1 / 0
                } ?? null
                .out = x + 1
            "#,
            fns,
            codes::ExprCode::FallibleAssignment as usize,
            "x + 1",
            0,
        );

        assert_compile_primary_diag(
            "later sibling string mutation still makes earlier arg to_int!(x) fallible",
            r#"
                x = 1
                {
                    for _ in [1] {
                        replace({ to_int!(x); "b" }, "a", { x = "s"; "a" })
                        x = 1
                    }
                    1 / 0
                } ?? null
                .out = x + 1
            "#,
            fns,
            codes::ExprCode::FallibleAssignment as usize,
            "x + 1",
            0,
        );

        assert_compile_primary_diag(
            "mutual recursive collection growth across 2 mutating args terminates and fails E103",
            r#"
                x = 1
                {
                    for _ in [1] {
                        replace(with: { x = [x]; "b" }, value: { x = [x]; "a" }, pattern: { to_int!("bad"); "a" })
                        x = 1
                    }
                    1 / 0
                } ?? null
                .out = x + 1
            "#,
            fns,
            codes::ExprCode::FallibleAssignment as usize,
            "x + 1",
            0,
        );
    }

    #[test]
    fn test_for_unordered_arguments_exclude_self_output_feedback() {
        let fns = crate::stdlib::all();

        assert_unordered_self_output_precision_cases(&fns);
        assert_unordered_self_output_soundness_cases(&fns);
    }

    #[test]
    fn test_eval_function_call_with_ctx_exhausted_budget_terminates_and_widens() {
        let fns = crate::stdlib::all();
        let compiled = crate::compiler::compile(
            r#"
                x = 1
                y = 1
                replace(with: { x = y; "b" }, value: { y = "s"; "a" }, pattern: { to_int!("bad"); "a" })
            "#,
            &fns,
        )
        .expect("compiles");
        let Expr::FunctionCall(ref call) = compiled.program.expressions.exprs()[2] else {
            panic!("expected FunctionCall");
        };

        let mut state = TypeState::default();
        state.local.insert_variable(
            Ident::new("x"),
            crate::compiler::type_def::Details {
                type_def: TypeDef::integer(),
                value: Some(Value::from(1)),
            },
        );
        state.local.insert_variable(
            Ident::new("y"),
            crate::compiler::type_def::Details {
                type_def: TypeDef::integer(),
                value: Some(Value::from(1)),
            },
        );

        let mut ctx = LoopEvalContext::with_budget(0);
        let flow = eval_function_call_with_ctx(call, &state, &mut ctx, true);
        let err_state = flow.error_state.expect("expected error_state");
        assert_eq!(
            err_state
                .local
                .variable(&Ident::new("x"))
                .expect("x in error_state")
                .type_def
                .kind(),
            &Kind::any()
        );
    }

    fn assert_callback_failure_cases(fns: &[Box<dyn crate::compiler::Function>]) {
        for (label, source) in [
            (
                "codex #4938193868 direct bang call inside callback",
                r#"
                    x = 1
                    {
                        for _ in [1] {
                            x = "s"
                            for_each([1]) -> |_, _| { to_int!("bad") }
                            x = 1
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
            (
                "nested closure bang call inside callback",
                r#"
                    x = 1
                    {
                        for _ in [1] {
                            x = "s"
                            for_each([1]) -> |_, _| {
                                for_each([1]) -> |_, _| { to_int!("bad") }
                            }
                            x = 1
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
            (
                "non-bang for_each with return inside callback",
                r#"
                    x = 1
                    {
                        for _ in [1] {
                            x = "s"
                            for_each([1]) -> |_, _| { return 1 }
                            x = 1
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
            (
                "callback bang call failing due to mixed element kind",
                r#"
                    x = 1
                    {
                        for _ in [1] {
                            x = "s"
                            for_each([1, "a"]) -> |_, v| { upcase!(v) }
                            x = 1
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
            (
                "callback bang call failing after loop widens outer variable",
                r#"
                    v = "a"
                    x = 1
                    {
                        for _ in [1, 2] {
                            x = "s"
                            for_each([1]) -> |_, _| { upcase!(v) }
                            x = 1
                            v = 1
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
        ] {
            assert_compile_primary_diag(
                label,
                source,
                fns,
                codes::ExprCode::FallibleAssignment as usize,
                "x + 1",
                0,
            );
        }
    }

    fn assert_callback_nested_loop_and_variant_failures(
        fns: &[Box<dyn crate::compiler::Function>],
    ) {
        for (label, source) in [
            (
                "bang call inside for loop inside callback",
                r#"
                    x = 1
                    {
                        for_each([1]) -> |_, _| {
                            for _ in [1] {
                                x = "s"
                                to_int!("bad")
                                x = 1
                            }
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
            (
                "filter callback with failing bang call",
                r#"
                    x = 1
                    {
                        for _ in [1] {
                            x = "s"
                            filter([1]) -> |_, _| { to_int!("bad") == 1 }
                            x = 1
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
            (
                "non-bang map_values callback with return",
                r#"
                    x = 1
                    {
                        for _ in [1] {
                            x = "s"
                            map_values([1]) -> |_v| { return 1 }
                            x = 1
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
        ] {
            assert_compile_primary_diag(
                label,
                source,
                fns,
                codes::ExprCode::FallibleAssignment as usize,
                "x + 1",
                0,
            );
        }
    }

    fn assert_callback_infallible_controls(fns: &[Box<dyn crate::compiler::Function>]) {
        for (label, source) in [
            (
                "statically infallible bang call in callback",
                r#"
                    x = 1
                    {
                        for _ in [1] {
                            x = "s"
                            for_each([1]) -> |_, _| { upcase!("a") }
                            x = 1
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
            (
                "nested statically infallible bang call in callback",
                r#"
                    x = 1
                    {
                        for _ in [1] {
                            x = "s"
                            for_each([1]) -> |_, _| {
                                for_each([1]) -> |_, _| { upcase!("a") }
                            }
                            x = 1
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
        ] {
            assert_compiles_to(label, source, fns, Value::from(2));
        }
    }

    fn assert_callback_caught_controls(fns: &[Box<dyn crate::compiler::Function>]) {
        for (label, source) in [
            (
                "coalesced fallible call in callback",
                r#"
                    x = 1
                    {
                        for _ in [1] {
                            x = "s"
                            for_each([1]) -> |_, _| { to_int("bad") ?? 0 }
                            x = 1
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
            (
                "infallible-assigned fallible call in callback",
                r#"
                    x = 1
                    {
                        for _ in [1] {
                            x = "s"
                            for_each([1]) -> |_, _| { _, _err = to_int("bad") }
                            x = 1
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
            (
                "coalesced bang call in callback",
                r#"
                    x = 1
                    {
                        for _ in [1] {
                            x = "s"
                            for_each([1]) -> |_, _| { { if is_null(.flag) { to_int!("bad") } else { 1 / 0 } } ?? 0 }
                            x = 1
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
            (
                "infallible-assigned bang call in callback",
                r#"
                    x = 1
                    {
                        for _ in [1] {
                            x = "s"
                            for_each([1]) -> |_, _| { _, _err = { if is_null(.flag) { to_int!("bad") } else { 1 / 0 } } }
                            x = 1
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
            (
                "coalesced return in callback",
                r#"
                    x = 1
                    {
                        for _ in [1] {
                            x = "s"
                            for_each([1]) -> |_, _| { { if is_null(.flag) { return 1 } else { 1 / 0 } } ?? 0 }
                            x = 1
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
            (
                "infallible-assigned return in callback",
                r#"
                    x = 1
                    {
                        for _ in [1] {
                            x = "s"
                            for_each([1]) -> |_, _| { _, _err = { if is_null(.flag) { return 1 } else { 1 / 0 } } }
                            x = 1
                        }
                        1 / 0
                    } ?? null
                    .y = x + 1
                "#,
            ),
        ] {
            assert_compiles_to(label, source, fns, Value::from(2));
        }
    }

    #[test]
    fn test_for_callback_nested_failures_and_returns_error_recovery() {
        let fns = crate::stdlib::all();

        assert_callback_failure_cases(&fns);
        assert_callback_nested_loop_and_variant_failures(&fns);
        assert_callback_infallible_controls(&fns);
        assert_callback_caught_controls(&fns);
    }

    fn assert_callback_written_state_final_type_info(fns: &[Box<dyn crate::compiler::Function>]) {
        use crate::compiler::{CompileConfig, compile, compile_with_state};
        use crate::owned_value_path;

        for (label, source) in [
            (
                "callback mutates .foo before nested bang call inside for",
                r#".foo = "a"; for _ in [1] { for_each([1]) -> |_, _| { .foo = 2; to_int!("bad"); .foo = "a" } }"#,
            ),
            (
                "callback mutates .foo before non-bang closure return inside for",
                r#".foo = "a"; for _ in [1] { for_each([1]) -> |_, _| { .foo = 2; return 1; .foo = "a" } }"#,
            ),
            (
                "bang callback mutates .foo before unhandled fallible call inside coalesce",
                r#".foo = "a"; { for _ in [1] { for_each!([1]) -> |_, _| { .foo = 2; to_int("bad"); .foo = "a" } }; 1 / 0 } ?? null"#,
            ),
            (
                "bang callback mutates .foo before unhandled division inside coalesce",
                r#".foo = "a"; { for _ in [1] { for_each!([1]) -> |_, _| { .foo = 2; 1 / 0; .foo = "a" } }; 1 / 0 } ?? null"#,
            ),
            (
                "nested callback mutates .foo before nested bang call inside for",
                r#".foo = "a"; for _ in [1] { for_each([1]) -> |_, _| { for_each([1]) -> |_, _| { .foo = 2; to_int!("bad"); .foo = "a" } } }"#,
            ),
            (
                "callback mutates .foo before failing element-type bang call inside for",
                r#".foo = "a"; for _ in [1] { for_each([1, "a"]) -> |_, v| { .foo = 2; upcase!(v); .foo = "a" } }"#,
            ),
        ] {
            let compiled = compile(source, fns)
                .unwrap_or_else(|err| panic!("{label}: expected compile success, got: {err:?}"));
            let final_info = compiled.program.final_type_info();
            let Err(errs) = compile_with_state(
                "snakecase(.foo)",
                fns,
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

        for (label, source) in [
            (
                "statically infallible bang call in callback",
                r#".foo = "a"; for _ in [1] { for_each([1]) -> |_, _| { .foo = 2; upcase!("a"); .foo = "a" } }"#,
            ),
            (
                "caught fallible call in callback",
                r#".foo = "a"; for _ in [1] { for_each([1]) -> |_, _| { { .foo = 2; to_int("bad") } ?? 0; .foo = "a" } }"#,
            ),
        ] {
            let compiled = compile(source, fns)
                .unwrap_or_else(|err| panic!("{label}: expected compile success, got: {err:?}"));
            let foo_kind = compiled
                .program
                .final_type_info()
                .state
                .external
                .target_kind()
                .at_path(&owned_value_path!("foo"));
            assert_eq!(foo_kind, Kind::bytes(), "{label}");
        }
    }

    #[test]
    fn test_for_callback_written_state_widened_on_nested_failure_or_return() {
        let fns = crate::stdlib::all();

        assert_callback_written_state_final_type_info(&fns);

        // Enclosing `??` and `ok, err =` also observe widened `.foo` and outer locals from callback failure.
        for (label, source) in [
            (
                "enclosing coalesce sees widened .foo from nested bang call",
                r#"
                    .foo = "a"
                    {
                        for _ in [1] {
                            for_each([1]) -> |_, _| { .foo = 2; to_int!("bad"); .foo = "a" }
                        }
                        1 / 0
                    } ?? null
                    snakecase(.foo)
                "#,
            ),
            (
                "enclosing coalesce sees widened .foo from bang callback fallible expr",
                r#"
                    .foo = "a"
                    {
                        for _ in [1] {
                            for_each!([1]) -> |_, _| { .foo = 2; to_int("bad"); .foo = "a" }
                        }
                        1 / 0
                    } ?? null
                    snakecase(.foo)
                "#,
            ),
            (
                "enclosing infallible assignment sees widened .foo from callback return",
                r#"
                    .foo = "a"
                    ok, err = {
                        for _ in [1] {
                            for_each([1]) -> |_, _| { .foo = 2; return 1; .foo = "a" }
                        }
                        1 / 0
                    }
                    .z = [ok, err]
                    snakecase(.foo)
                "#,
            ),
        ] {
            assert_compile_primary_diag(
                label,
                source,
                &fns,
                codes::ExprCode::InvalidArgumentKind as usize,
                "snakecase(.foo)",
                "snakecase(".len(),
            );
        }

        assert_compile_primary_diag(
            "enclosing coalesce sees widened local variable from nested bang call",
            r#"
                v = "a"
                {
                    for _ in [1] {
                        for_each([1]) -> |_, _| { v = 2; to_int!("bad"); v = "a" }
                    }
                    1 / 0
                } ?? null
                snakecase(v)
            "#,
            &fns,
            codes::ExprCode::InvalidArgumentKind as usize,
            "snakecase(v)",
            "snakecase(".len(),
        );
    }
}
