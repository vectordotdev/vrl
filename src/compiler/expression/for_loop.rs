use std::fmt;

use crate::compiler::parser::ast::{ForPattern, Ident};
use crate::compiler::state::{TypeInfo, TypeState};
use crate::compiler::{Context, Expression, ExpressionError, Span, TypeDef, codes};
use crate::diagnostic::{DiagnosticMessage, Label};
use crate::value::Value;

use super::{Block, Expr, Resolved};

#[derive(Debug, Clone, PartialEq)]
pub struct For {
    pub(crate) pattern: ForPattern,
    pub(crate) iterable: Expr,
    pub(crate) body: Block,
    /// The checked transfer for the body, excluding evaluation of the iterable.
    pub(crate) entry: TypeState,
    pub(crate) exit: TypeState,
    pub(crate) result: TypeDef,
}

impl For {
    fn resolve_items(
        &self,
        ctx: &mut Context,
        items: impl IntoIterator<Item = (Option<Value>, Value)>,
    ) -> Resolved {
        let (key, value) = match &self.pattern {
            ForPattern::Single(value) => (None, value.inner()),
            ForPattern::KeyValue(key, value) => (Some(key.inner()), value.inner()),
        };
        let bindings = [
            key.filter(|key| !key.is_empty()),
            Some(value).filter(|v| !v.is_empty()),
        ];
        let saved =
            bindings.map(|binding| binding.and_then(|id| ctx.state_mut().remove_variable(id)));

        let result = self.run_iterations(ctx, bindings, items);

        // Restore shadowed bindings even when the loop returns, aborts or is interrupted.
        for (binding, old) in bindings.into_iter().zip(saved) {
            if let Some(id) = binding {
                if let Some(value) = old {
                    ctx.state_mut().insert_variable(id.clone(), value);
                } else {
                    ctx.state_mut().remove_variable(id);
                }
            }
        }

        result
    }

    fn run_iterations(
        &self,
        ctx: &mut Context,
        [key, value]: [Option<&Ident>; 2],
        items: impl IntoIterator<Item = (Option<Value>, Value)>,
    ) -> Resolved {
        for (item_key, item_value) in items {
            ctx.checkpoint()?;
            if let (Some(id), Some(key)) = (key, item_key) {
                ctx.state_mut().set_or_insert_variable(id, key);
            }
            if let Some(id) = value {
                ctx.state_mut().set_or_insert_variable(id, item_value);
            }
            match self.body.resolve_unused(ctx) {
                Ok(()) | Err(ExpressionError::Continue { .. }) => {}
                Err(ExpressionError::Break { .. }) => break,
                Err(error) => return Err(error),
            }
        }
        Ok(Value::Null)
    }
}

impl Expression for For {
    fn resolve(&self, ctx: &mut Context) -> Resolved {
        let keyed =
            matches!(&self.pattern, ForPattern::KeyValue(key, _) if !key.inner().is_empty());
        match self.iterable.resolve(ctx)? {
            Value::Array(items) => self.resolve_items(
                ctx,
                items.into_iter().enumerate().map(|(index, value)| {
                    // An allocated Vec<Value> cannot have indices larger than i64::MAX.
                    let key =
                        keyed.then(|| Value::Integer(i64::try_from(index).expect("array index")));
                    (key, value)
                }),
            ),
            Value::Object(items) if matches!(self.pattern, ForPattern::KeyValue(_, _)) => self
                .resolve_items(
                    ctx,
                    items
                        .into_iter()
                        .map(|(key, value)| (keyed.then(|| key.into()), value)),
                ),
            _ => Err("for loop iterable does not match its binding pattern".into()),
        }
    }

    fn type_info(&self, state: &TypeState) -> TypeInfo {
        let TypeInfo { mut state, result } = self.iterable.type_info(state);
        if state == self.entry {
            state = self.exit.clone();
        } else {
            // Type information can be requested again by a parent expression. Preserve
            // its incoming state for variables and targets that the loop did not change.
            for (ident, outgoing) in &self.exit.local.bindings {
                if let Some(entry) = self.entry.local.variable(ident)
                    && entry != outgoing
                    && let Some(incoming) = state.local.bindings.get_mut(ident)
                {
                    *incoming = incoming.clone().merge(outgoing.clone());
                }
            }
            if self.entry.external.target() != self.exit.external.target() {
                let target = state
                    .external
                    .target()
                    .clone()
                    .merge(self.exit.external.target().clone());
                state.external.update_target(target);
            }
            if self.entry.external.metadata_kind() != self.exit.external.metadata_kind() {
                state.external.update_metadata(
                    state
                        .external
                        .metadata_kind()
                        .clone()
                        .union(self.exit.external.metadata_kind().clone()),
                );
            }
        }

        TypeInfo::new(
            state,
            self.result
                .clone()
                .maybe_fallible(result.is_fallible() || self.result.is_fallible())
                .with_returns(
                    result
                        .returns()
                        .clone()
                        .union(self.result.returns().clone()),
                ),
        )
    }
}

impl fmt::Display for For {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "for {} in {} {}", self.pattern, self.iterable, self.body)
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("for loop requires an array or object")]
    Iterable(Span),
    #[error("iterating over an object requires a key-value pattern")]
    ObjectPattern(Span),
    #[error("loop pattern contains a duplicate binding")]
    DuplicateBinding(Span),
    #[error("cannot infer a stable type for this loop")]
    UnstableTypes(Span),
}

impl DiagnosticMessage for Error {
    fn code(&self) -> usize {
        match self {
            Self::Iterable(_) => codes::CompilerCode::NonCollectionIterable as usize,
            Self::ObjectPattern(_) => codes::CompilerCode::ObjectSingleVarPattern as usize,
            Self::DuplicateBinding(_) => codes::CompilerCode::DuplicatePatternIdent as usize,
            Self::UnstableTypes(_) => codes::ExprCode::FallibleExpression as usize,
        }
    }

    fn labels(&self) -> Vec<Label> {
        let span = match self {
            Self::Iterable(span)
            | Self::ObjectPattern(span)
            | Self::DuplicateBinding(span)
            | Self::UnstableTypes(span) => span,
        };
        vec![Label::primary(self.to_string(), span)]
    }
}
