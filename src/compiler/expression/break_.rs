use std::fmt;

use crate::compiler::{
    Context, Expression, Span, TypeDef, codes,
    expression::Resolved,
    state::{TypeInfo, TypeState},
};
use crate::diagnostic::{DiagnosticMessage, Label, Note};

use super::ExpressionError;

#[derive(Debug, Clone, PartialEq)]
pub struct Break {
    span: Span,
}

impl Break {
    #[must_use]
    pub fn new(span: Span) -> Self {
        Self { span }
    }
}

impl Expression for Break {
    fn resolve(&self, _ctx: &mut Context) -> Resolved {
        Err(ExpressionError::Break { span: self.span })
    }

    fn type_info(&self, state: &TypeState) -> TypeInfo {
        TypeInfo::new(state, TypeDef::never())
    }
}

impl fmt::Display for Break {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "break")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Continue {
    span: Span,
}

impl Continue {
    #[must_use]
    pub fn new(span: Span) -> Self {
        Self { span }
    }
}

impl Expression for Continue {
    fn resolve(&self, _ctx: &mut Context) -> Resolved {
        Err(ExpressionError::Continue { span: self.span })
    }

    fn type_info(&self, state: &TypeState) -> TypeInfo {
        TypeInfo::new(state, TypeDef::never())
    }
}

impl fmt::Display for Continue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("continue")
    }
}

// -----------------------------------------------------------------------------

#[derive(Debug)]
pub struct Error {
    span: Span,
    jump: &'static str,
}

impl Error {
    #[must_use]
    pub fn new(span: Span) -> Self {
        Self {
            span,
            jump: "break",
        }
    }

    pub(crate) fn continue_(span: Span) -> Self {
        Self {
            span,
            jump: "continue",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.jump == "break" {
            f.write_str("break outside of loop or iterator")
        } else {
            f.write_str("continue outside of loop")
        }
    }
}

impl std::error::Error for Error {}

impl DiagnosticMessage for Error {
    fn code(&self) -> usize {
        codes::CompilerCode::BreakOutsideLoop as usize
    }

    fn labels(&self) -> Vec<Label> {
        vec![Label::primary(
            if self.jump == "break" {
                "break can only be used inside a loop or iterator"
            } else {
                "continue can only be used as a loop body statement"
            },
            self.span,
        )]
    }

    fn notes(&self) -> Vec<Note> {
        vec![Note::SeeErrorDocs]
    }
}
