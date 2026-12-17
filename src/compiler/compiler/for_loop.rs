use std::{collections::HashMap, mem};

use crate::compiler::expression::{For, for_loop::Error};
use crate::compiler::state::{ExternalEnv, TypeState};
use crate::compiler::type_def::Details;
use crate::compiler::{Span, value::Kind};
use crate::parser::ast::{ForPattern, ForStatement, Ident};
use crate::value::kind::{Collection, EmptyState};

use super::{Block, Compiler, Expr, Expression, IfStatement, Node, Predicate, TypeDef, ast};

#[derive(Default)]
pub(super) struct LoopFlow {
    pub(super) reachable: bool,
    pub(super) branch_merges: usize,
    pub(super) may_iterate: bool,
    breaks: Option<TypeState>,
    continues: Option<TypeState>,
    returns: Option<ExternalEnv>,
}

impl LoopFlow {
    pub(super) fn record_return(&mut self, state: ExternalEnv) {
        join_return(&mut self.returns, state);
    }

    pub(super) fn jump(&mut self, state: &TypeState, is_break: bool) {
        if self.reachable {
            let exit = if is_break {
                &mut self.breaks
            } else {
                &mut self.continues
            };
            *exit = Some(merge_state(state.clone(), exit.take()));
            self.reachable = false;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    Initial,
    Joined,
    Final,
}

pub(super) struct LoopAnalysis {
    pass: Pass,
    headers: HashMap<Span, TypeState>,
    changed: bool,
}

// Recompilation only keeps diagnostics and program metadata from the retained pass.
struct Checkpoint {
    diagnostics: usize,
    fallibilities: usize,
    queries: usize,
    assignments: usize,
    missing: usize,
    fallible: bool,
    abortable: bool,
    loop_returns: Option<ExternalEnv>,
}

impl Checkpoint {
    fn new(compiler: &Compiler<'_>) -> Self {
        Self {
            diagnostics: compiler.diagnostics.len(),
            fallibilities: compiler.pending_fallibilities.len(),
            queries: compiler.external_queries.len(),
            assignments: compiler.external_assignments.len(),
            missing: compiler.skip_missing_query_target.len(),
            fallible: compiler.fallible,
            abortable: compiler.abortable,
            loop_returns: compiler.loop_returns.clone(),
        }
    }

    fn restore(&self, compiler: &mut Compiler<'_>) {
        compiler.diagnostics.truncate(self.diagnostics);
        compiler.pending_fallibilities.truncate(self.fallibilities);
        compiler.external_queries.truncate(self.queries);
        compiler.external_assignments.truncate(self.assignments);
        compiler.skip_missing_query_target.truncate(self.missing);
        compiler.fallible = self.fallible;
        compiler.abortable = self.abortable;
        compiler.loop_returns.clone_from(&self.loop_returns);
    }
}

impl Compiler<'_> {
    pub(super) fn exploring_loop(&self) -> bool {
        self.loop_analysis
            .as_ref()
            .is_some_and(|analysis| analysis.pass != Pass::Final)
    }

    #[inline(never)]
    pub(super) fn compile_loop_if_branches(
        &mut self,
        predicate: Predicate,
        if_node: Node<ast::Block>,
        else_node: Option<Node<ast::Block>>,
        state: &mut TypeState,
        original_state: TypeState,
    ) -> Option<IfStatement> {
        let after_predicate = state.clone();
        let prior_merges = self.loop_flow.as_ref().expect("loop flow").branch_merges;
        let if_block = self.compile_block(if_node, state, true)?;
        let if_state = mem::replace(state, after_predicate);
        let flow = self.loop_flow.as_mut().expect("loop flow");
        let if_reachable = mem::replace(&mut flow.reachable, true);
        let else_block = else_node.map(|node| self.compile_block(node, state, true));
        let else_block = match else_block {
            Some(block) => Some(block?),
            None => None,
        };
        let flow = self.loop_flow.as_mut().expect("loop flow");
        let else_reachable = flow.reachable;
        flow.reachable = if_reachable || else_reachable;

        let if_statement = IfStatement {
            predicate,
            if_block,
            else_block,
        };
        match (if_reachable, else_reachable) {
            (true, false) => *state = if_state,
            (false, true) => {}
            (true, true) if flow.branch_merges != prior_merges => {
                *state = if_state.merge(mem::take(state));
            }
            _ => {
                *state = original_state;
                if_statement.apply_type_info(state);
            }
        }
        if if_reachable != else_reachable {
            flow.branch_merges += 1;
        }
        Some(if_statement)
    }

    pub(super) fn compile_for(
        &mut self,
        node: Node<ForStatement>,
        state: &mut TypeState,
    ) -> Option<Expr> {
        let (
            span,
            ForStatement {
                pattern,
                iterable,
                block,
            },
        ) = node.take();
        let before_iterable = state.clone();
        let iterable_span = iterable.span();
        let iterable = self.compile_expr(*iterable, state, false)?;
        *state = before_iterable;
        let ty = iterable.apply_type_info(state);
        let kind = ty.kind();
        let array = kind.as_array();
        let object = kind.as_object();
        let unreachable_iterable = kind.is_never()
            && self
                .loop_flow
                .as_ref()
                .is_some_and(|flow| !flow.may_iterate || !flow.reachable);
        if !unreachable_iterable
            && ((array.is_none() && object.is_none())
                || Kind::array(Collection::any())
                    .or_object(Collection::any())
                    .is_superset(kind)
                    .is_err())
        {
            self.diagnostics
                .push(Box::new(Error::Iterable(iterable_span)));
            return None;
        }
        let bindings = match &pattern {
            ForPattern::Single(value) => {
                if object.is_some() {
                    self.diagnostics
                        .push(Box::new(Error::ObjectPattern(value.span())));
                    return None;
                }
                [None, Some(value.inner())]
            }
            ForPattern::KeyValue(key, value) => {
                if !key.inner().is_empty() && key.inner() == value.inner() {
                    self.diagnostics
                        .push(Box::new(Error::DuplicateBinding(value.span())));
                    return None;
                }
                [Some(key.inner()), Some(value.inner())]
            }
        };
        let bindings = bindings.map(|ident| ident.filter(|id| !id.is_empty()));
        let mut keys = Kind::never();
        let mut values = Kind::never();
        let mut empty = true;
        if let Some(array) = array {
            keys.add_integer();
            values = values.union(array.reduced_kind());
            empty &= matches!(array.is_empty(), EmptyState::Always);
        }
        if let Some(object) = object {
            keys.add_bytes();
            values = values.union(object.reduced_kind());
            empty &= matches!(object.is_empty(), EmptyState::Always);
        }
        let entry = state.clone();
        let types = LoopTypes {
            span,
            entry: &entry,
            bindings,
            keys,
            values: values.without_undefined(),
            empty,
        };
        let (body, exit, result) = if self.loop_analysis.is_some() || types.empty {
            self.compile_loop_body(block, &types)?
        } else {
            self.compile_loop_subtree(block, &types)?
        };
        *state = exit.clone();
        Some(Expr::For(Box::new(For {
            pattern,
            iterable,
            body,
            entry,
            exit,
            result,
        })))
    }

    #[inline(never)]
    fn compile_loop_subtree(
        &mut self,
        block: Node<ast::Block>,
        types: &LoopTypes<'_>,
    ) -> Option<(Block, TypeState, TypeDef)> {
        let checkpoint = Checkpoint::new(self);
        let mut body = Some(block);
        self.loop_analysis = Some(Box::new(LoopAnalysis {
            pass: Pass::Initial,
            headers: HashMap::new(),
            changed: false,
        }));

        // Nested loops participate in the current pass. Re-solving each nested
        // loop during every parent pass would multiply the work at each level.
        let result = (|| {
            for pass in [Pass::Initial, Pass::Joined, Pass::Final] {
                let analysis = self.loop_analysis.as_mut().expect("loop analysis");
                analysis.pass = pass;
                analysis.changed = false;
                let block = if pass == Pass::Final {
                    body.take().expect("loop body")
                } else {
                    body.as_ref().expect("loop body").clone()
                };
                let result = self.compile_loop_body(block, types)?;
                if pass == Pass::Final
                    || !self.loop_analysis.as_ref().expect("loop analysis").changed
                {
                    return Some(result);
                }
                checkpoint.restore(self);
            }
            unreachable!("the final loop pass returns its checked body")
        })();

        self.loop_analysis = None;
        result
    }

    fn compile_loop_body(
        &mut self,
        block: Node<ast::Block>,
        types: &LoopTypes<'_>,
    ) -> Option<(Block, TypeState, TypeDef)> {
        let LoopTypes {
            span,
            entry,
            bindings,
            keys,
            values,
            empty,
        } = types;
        let header = self
            .loop_analysis
            .as_mut()
            .and_then(|analysis| analysis.headers.remove(span))
            .map_or_else(
                || (*entry).clone(),
                |planned| (*entry).clone().merge(planned),
            );

        let mut state = header.clone();
        for (ident, kind) in bindings.iter().zip([keys, values]) {
            if let Some(ident) = ident {
                state.local.insert_variable(
                    (*ident).clone(),
                    Details {
                        type_def: kind.clone().into(),
                        value: None,
                    },
                );
            }
        }
        let old_flow = self.loop_flow.replace(Box::new(LoopFlow {
            reachable: true,
            may_iterate: !*empty,
            ..LoopFlow::default()
        }));
        let old_breakable = mem::replace(&mut self.in_breakable_context, false);
        let before = Checkpoint::new(self);
        let compiled = self.compile_block_with_type(block, &mut state, true);
        self.in_breakable_context = old_breakable;
        let flow = mem::replace(&mut self.loop_flow, old_flow).expect("loop flow");
        let (body, body_type) = compiled?;

        if *empty {
            self.pending_fallibilities.truncate(before.fallibilities);
            self.fallible = before.fallible;
            self.abortable = before.abortable;
            return Some((body, (*entry).clone(), TypeDef::null()));
        }

        if let Some(returned) = flow.returns {
            if let Some(enclosing) = &mut self.loop_flow {
                if enclosing.reachable && enclosing.may_iterate {
                    enclosing.record_return(returned);
                }
            } else {
                join_return(&mut self.loop_returns, returned);
            }
        }
        let back_edge = project_exit(flow.reachable.then_some(state), &header, bindings);
        let continues = project_exit(flow.continues, &header, bindings);
        let breaks = project_exit(flow.breaks, &header, bindings);
        let next = merge_state(merge_state(header.clone(), back_edge), continues);
        if let Some(analysis) = self.loop_analysis.as_mut() {
            let changed = !covers(&header, &next);
            match analysis.pass {
                Pass::Initial => {
                    analysis.changed |= changed;
                    analysis.headers.insert(*span, next.clone());
                }
                Pass::Joined => {
                    analysis.changed |= changed;
                    analysis
                        .headers
                        .insert(*span, widen_changes(&header, &next));
                }
                Pass::Final if changed => {
                    self.diagnostics.push(Box::new(Error::UnstableTypes(*span)));
                    return None;
                }
                Pass::Final => {}
            }
        }

        let result = TypeDef::null()
            .maybe_fallible(self.pending_fallibilities.len() > before.fallibilities)
            .with_returns(body_type.returns().clone());
        Some((body, merge_state(next, breaks), result))
    }
}

struct LoopTypes<'a> {
    span: Span,
    entry: &'a TypeState,
    bindings: [Option<&'a Ident>; 2],
    keys: Kind,
    values: Kind,
    empty: bool,
}

fn project_exit(
    state: Option<TypeState>,
    header: &TypeState,
    bindings: &[Option<&Ident>; 2],
) -> Option<TypeState> {
    state.map(|mut state| {
        for ident in bindings.iter().flatten() {
            state.local.remove_variable(ident);
        }
        state.local = header.local.clone().apply_child_scope(state.local);
        state
    })
}

fn join_return(existing: &mut Option<ExternalEnv>, returned: ExternalEnv) {
    *existing = Some(match existing.take() {
        Some(existing) => existing.merge(returned),
        None => returned,
    });
}

fn merge_state(state: TypeState, other: Option<TypeState>) -> TypeState {
    match other {
        Some(other) => state.merge(other),
        None => state,
    }
}

fn covers(header: &TypeState, next: &TypeState) -> bool {
    let covers_details = |before: &Details, after: &Details| {
        before
            .type_def
            .kind()
            .is_superset(after.type_def.kind())
            .is_ok()
            && (before.value.is_none() || before.value == after.value)
    };
    header.local.bindings.iter().all(|(ident, details)| {
        next.local
            .variable(ident)
            .is_some_and(|after| covers_details(details, after))
    }) && covers_details(header.external.target(), next.external.target())
        && header
            .external
            .metadata_kind()
            .is_superset(next.external.metadata_kind())
            .is_ok()
}

fn widen_changes(header: &TypeState, next: &TypeState) -> TypeState {
    let widen = |before: &Details, after: &mut Details| {
        if before
            .type_def
            .kind()
            .is_superset(after.type_def.kind())
            .is_err()
        {
            *after = Details {
                type_def: TypeDef::any(),
                value: None,
            };
        }
    };
    let mut widened = next.clone();
    for (ident, after) in &mut widened.local.bindings {
        if let Some(before) = header.local.variable(ident) {
            widen(before, after);
        }
    }
    let mut target = next.external.target().clone();
    widen(header.external.target(), &mut target);
    widened.external.update_target(target);
    if header
        .external
        .metadata_kind()
        .is_superset(next.external.metadata_kind())
        .is_err()
    {
        widened.external.update_metadata(Kind::any());
    }
    widened
}
