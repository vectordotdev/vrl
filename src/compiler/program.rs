use std::sync::Arc;

use crate::parser::ast::Ident;
use crate::path::OwnedTargetPath;

use super::state::{TypeInfo, TypeState};
use super::{Context, Expression, Resolved, expression::Block};

#[derive(Debug, Clone)]
pub struct Program {
    /// The initial state that the program was compiled with.
    pub(crate) initial_state: TypeState,
    pub(crate) expressions: Block,
    pub(crate) info: ProgramInfo,
    /// Variable name of each runtime slot.
    pub(crate) slot_names: Arc<[Ident]>,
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
        let mut info = self.expressions.type_info(&self.initial_state);
        info.state.local.slot_names = Arc::clone(&self.slot_names);
        info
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
        // The state may have last run another program, with another slot
        // numbering. A no-op when it's this program again.
        ctx.state_mut().sync_slots(&self.slot_names);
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
