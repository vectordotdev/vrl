use crate::compiler::state::{TypeInfo, TypeState};
use crate::compiler::{Context, Expression, Resolved, TypeDef};
use crate::value::Value;
use dyn_clone::DynClone;
use std::fmt;
use std::fmt::Debug;

/// A trait similar to `Expression`, but simplified specifically for functions.
/// The main difference is this trait prevents mutation of variables both at runtime
/// and compile time.
#[allow(clippy::module_name_repetitions)]
pub trait FunctionExpression: Send + Sync + fmt::Debug + DynClone + Clone + 'static {
    /// Resolves the function expression to a concrete [`Value`].
    /// This method is executed at runtime.
    /// An expression is allowed to fail, which aborts the running program.
    // This should be a read-only reference to `Context`, but function args
    // are resolved in the function themselves, which can theoretically mutate
    // see: https://github.com/vectordotdev/vector/issues/13752
    ///
    /// # Arguments
    /// * `ctx` - The context in which to resolve the expression.
    ///
    /// # Returns
    /// A `Result` containing the resolved value or an error.
    ///
    /// # Errors
    /// Returns an error if the resolution fails.
    fn resolve(&self, ctx: &mut Context) -> Resolved;

    /// The resulting type that the function resolves to.
    fn type_def(&self, state: &TypeState) -> TypeDef;

    /// Resolves values at compile-time for constant functions.
    ///
    /// This returns `Some` for constant expressions, or `None` otherwise.
    fn as_value(&self) -> Option<Value> {
        None
    }
}

impl<T: FunctionExpression> From<T> for Box<dyn Expression> {
    fn from(function: T) -> Self {
        Box::new(FunctionExpressionAdapter { inner: function })
    }
}

#[derive(Debug, Clone)]
struct FunctionExpressionAdapter<T> {
    inner: T,
}

impl<T: FunctionExpression + Debug + Clone> Expression for FunctionExpressionAdapter<T> {
    fn resolve(&self, ctx: &mut Context) -> Resolved {
        self.inner.resolve(ctx)
    }

    fn resolve_constant(&self, _state: &TypeState) -> Option<Value> {
        self.inner.as_value()
    }

    fn type_info(&self, state: &TypeState) -> TypeInfo {
        let result = self.inner.type_def(state);
        TypeInfo::new(state, result)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;

    #[derive(Debug)]
    struct CountClones(Arc<AtomicUsize>);

    impl Clone for CountClones {
        fn clone(&self) -> Self {
            self.0.fetch_add(1, Ordering::Relaxed);
            Self(Arc::clone(&self.0))
        }
    }

    impl FunctionExpression for CountClones {
        fn resolve(&self, _ctx: &mut Context) -> Resolved {
            Ok(Value::Null)
        }

        fn type_def(&self, _state: &TypeState) -> TypeDef {
            TypeDef::null()
        }
    }

    #[test]
    fn conversion_only_clones_on_request() {
        let clones = Arc::new(AtomicUsize::new(0));
        let expr: Box<dyn Expression> = CountClones(Arc::clone(&clones)).into();
        assert_eq!(clones.load(Ordering::Relaxed), 0);

        let _cloned_expr = dyn_clone::clone_box(expr.as_ref());
        assert_eq!(clones.load(Ordering::Relaxed), 1);
    }
}
