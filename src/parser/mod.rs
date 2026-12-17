#![deny(
    clippy::all,
    unreachable_pub,
    unused_allocation,
    unused_extern_crates,
    unused_assignments,
    unused_comparisons
)]
use std::borrow::ToOwned;

use lalrpop_util::lalrpop_mod;
lalrpop_mod!(
    #[allow(
        warnings,
        clippy::all,
        clippy::pedantic,
        unreachable_pub,
        unused_allocation,
        unused_extern_crates,
        unused_assignments,
        unused_comparisons
    )]
    parser,
    "/parser/parser.rs"
);

pub mod ast;
mod lex;
pub mod template_string;

pub use crate::diagnostic::Span;
pub use ast::{Literal, Program};
pub use lex::{Error, Token};

/// Parses a VRL program.
///
/// # Errors
///
/// Returns a parser or lexer error when the input is not a valid VRL program.
pub fn parse(input: impl AsRef<str>) -> Result<Program, Error> {
    let lexer = lex::Lexer::new(input.as_ref());

    parser::ProgramParser::new()
        .parse(input.as_ref(), lexer)
        .map_err(|source| match source {
            lalrpop_util::ParseError::User { error } => error,
            source => Error::ParseError {
                span: Span::new(0, input.as_ref().len()),
                source: source
                    .map_token(|t| t.map(ToOwned::to_owned))
                    .map_error(|err| err.to_string()),
                dropped_tokens: vec![],
            },
        })
}

/// Parses a single VRL literal.
///
/// # Errors
///
/// Returns a parser or lexer error when the input is not a valid VRL literal.
pub fn parse_literal(input: impl AsRef<str>) -> Result<Literal, Error> {
    let lexer = lex::Lexer::new(input.as_ref());

    parser::LiteralParser::new()
        .parse(input.as_ref(), lexer)
        .map_err(|source| Error::ParseError {
            span: Span::new(0, input.as_ref().len()),
            source: source
                .map_token(|t| t.map(ToOwned::to_owned))
                .map_error(|err| err.to_string()),
            dropped_tokens: vec![],
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn for_header_accepts_contextual_in_and_empty_body() {
        let program = parse("for _, in in in\n{}").unwrap();
        let [statement] = &program[..] else {
            panic!("expected one statement");
        };
        let ast::RootExpr::Expr(expr) = statement.inner() else {
            panic!("expected a root expression");
        };
        let ast::Expr::For(statement) = expr.inner() else {
            panic!("expected a for statement");
        };
        assert_eq!(statement.pattern.to_string(), "_, in");
        assert!(matches!(
            statement.iterable.inner(),
            ast::Expr::Variable(ident) if ident.as_deref() == "in"
        ));
        assert!(matches!(
            &statement.block.0[..],
            [expr] if matches!(expr.inner(), ast::Expr::Literal(lit) if *lit.inner() == Literal::Null)
        ));
    }

    #[test]
    fn for_and_continue_remain_reserved_as_identifiers() {
        for keyword in ["for", "continue"] {
            for operator in ["=", "+"] {
                let program = parse(format!("{keyword} {operator} 1")).unwrap();
                assert!(matches!(
                    program[0].inner(),
                    ast::RootExpr::Error(Error::ReservedKeyword { start: 0, keyword: name, end })
                        if name == keyword && *end == keyword.len()
                ));
            }
            let program = parse(format!("f({keyword})")).unwrap();
            assert!(matches!(
                program[0].inner(),
                ast::RootExpr::Error(Error::ParseError { .. })
            ));
        }
    }

    #[test]
    fn contextual_in_and_keyword_fields_remain_ordinary_names() {
        let program =
            parse("in = [1]\n.for = .in\n.break = .continue\nfor_each(in) -> |_, in| { %in = in }")
                .unwrap();
        assert_eq!(program.len(), 4);
        assert!(
            program
                .iter()
                .all(|statement| matches!(statement.inner(), ast::RootExpr::Expr(_)))
        );
    }
}
