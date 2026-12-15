/// # Unused Expression Checker
///
/// This module provides functionality for traversing VRL (Vector Remap Language) Abstract Syntax Trees (AST).
/// It's designed to detect and report unused expressions, helping users clean up and optimize their VRL scripts.
/// Initially, it will generate warnings for unused expressions. These warnings might be escalated to errors
/// in future versions, once the module has been battle-tested.
///
/// ## How it works
///
/// - **Traversal**: Recursively explores each node of the AST. This process begins after the program has
///   been successfully compiled.
/// - **Stateful Context**: Builds context on the fly to determine whether an expression is unused. The context
///   takes into account variable scopes, assignments, and the flow of the program.
/// - **Detection**: Identifies and reports expressions that do not contribute to assignments,
///   affect external events, or influence the outcome of function calls.
/// - **Ignored Variables**: Variable names prefixed with '_' are ignored.
///
/// ## Caveats
/// - **Closures**: Closure support is minimal. For now, we are only ensuring that there are no false positives.
/// - **Variable Shadowing**: Variable shadowing is not supported. Unused variables will not be detected in this case.
use crate::compiler::parser::{Ident, Node};
use crate::compiler::{Function, codes};
use crate::diagnostic::{Diagnostic, DiagnosticList, Label, Note, Severity};
use crate::parser::ast::{
    Array, Assignment, AssignmentOp, AssignmentTarget, Block, Container, Expr, ForPattern,
    ForStatement, FunctionCall, IfStatement, Object, Predicate, QueryTarget, Return, RootExpr,
    Unary,
};
use crate::parser::template_string::StringSegment;
use crate::parser::{Literal, Program, Span};
use std::collections::{BTreeMap, HashMap};
use tracing::warn;

#[must_use]
pub fn check_for_unused_results(ast: &Program, functions: &[Box<dyn Function>]) -> DiagnosticList {
    let expression_visitor = AstVisitor { ast, functions };
    expression_visitor.check_for_unused_results()
}

pub struct AstVisitor<'a> {
    ast: &'a Program,
    functions: &'a [Box<dyn Function>],
}

#[derive(Default, Debug, Clone)]
struct IdentState {
    span: Span,
    pending_usage: bool,
    used_in_closure: bool,
}

#[derive(Default, Debug, Clone)]
struct VisitorState {
    level: usize,
    expecting_result: HashMap<usize, bool>,
    within_block_expression: HashMap<usize, bool>,
    ident_to_state: BTreeMap<Ident, IdentState>,
    visiting_closure: bool,
    diagnostics: DiagnosticList,
}

impl VisitorState {
    fn is_unused(&self) -> bool {
        let pending_result = self
            .expecting_result
            .get(&self.level)
            .is_some_and(|active| *active);
        !pending_result
    }

    fn is_within_block(&self) -> bool {
        self.within_block_expression
            .get(&self.level)
            .is_some_and(|within_block| *within_block)
    }

    fn increase_level(&mut self) {
        self.level += 1;
    }

    fn decrease_level(&mut self) {
        self.level -= 1;
    }

    fn enter_block(&mut self) {
        self.increase_level();
        self.within_block_expression.insert(self.level, true);
    }

    fn exiting_block(&mut self) {
        self.within_block_expression.insert(self.level, false);
        self.decrease_level();
    }

    fn mark_level_as_expecting_result(&mut self) {
        self.expecting_result.insert(self.level, true);
    }

    fn mark_level_as_not_expecting_result(&mut self) {
        self.expecting_result.insert(self.level, false);
    }

    fn mark_identifier_pending_usage(&mut self, ident: &Ident, span: &Span) {
        if ident.is_empty() || ident.starts_with('_') {
            return;
        }

        // Shadowing is not supported yet (https://github.com/vectordotdev/vrl/issues/1216).
        // Only the first assignment of an identifier is tracked; subsequent re-assignments
        // are ignored so a variable used before being shadowed is not incorrectly flagged as
        // unused (https://github.com/vectordotdev/vrl/issues/1742).
        self.ident_to_state
            .entry(ident.clone())
            .or_insert(IdentState {
                span: *span,
                pending_usage: true,
                used_in_closure: self.visiting_closure,
            });
    }

    fn mark_identifier_used(&mut self, ident: &Ident) {
        if ident.is_empty() || ident.starts_with('_') {
            return;
        }

        if let Some(entry) = self.ident_to_state.get_mut(ident) {
            entry.pending_usage = false;
            if self.visiting_closure {
                entry.used_in_closure = true;
            }
        } else {
            warn!("unexpected identifier `{}` reported as used", ident);
        }
    }

    fn mark_query_target_pending_usage(&mut self, query_target: &Node<QueryTarget>) {
        match &query_target.node {
            QueryTarget::Internal(ident) => {
                self.mark_identifier_pending_usage(ident, &query_target.span);
            }
            QueryTarget::External(_) | QueryTarget::FunctionCall(_) | QueryTarget::Container(_) => {
            }
        }
    }

    fn mark_visiting_closure(&mut self) {
        self.visiting_closure = true;
    }

    fn mark_not_visiting_closure(&mut self) {
        self.visiting_closure = false;
    }

    fn append_diagnostic(&mut self, message: String, span: &Span) {
        self.diagnostics.push(Diagnostic {
            severity: Severity::Warning,
            code: codes::WarningCode::UnusedCode as usize,
            message,
            labels: Vec::from([Label::primary(
                "help: use the result of this expression or remove it",
                span,
            )]),
            notes: Vec::from([Note::Basic(
                "this expression has no side-effects".to_owned(),
            )]),
        });
    }

    fn extend_diagnostics_for_unused_variables(&mut self) {
        for (ident, state) in self.ident_to_state.clone() {
            // Remove the closure check after https://github.com/vectordotdev/vrl/issues/1216 is resolved.
            if state.pending_usage && !state.used_in_closure {
                self.append_diagnostic(format!("unused variable `{ident}`"), &state.span);
            }
        }
    }
}

fn scoped_visit(state: &mut VisitorState, f: impl FnOnce(&mut VisitorState)) {
    state.increase_level();
    state.mark_level_as_expecting_result();
    f(state);
    state.mark_level_as_not_expecting_result();
    state.decrease_level();
}

impl AstVisitor<'_> {
    fn visit_node(&self, node: &Node<Expr>, state: &mut VisitorState) {
        let expression = node.inner();

        match expression {
            Expr::Literal(literal) => {
                if let Literal::String(template) = &literal.node {
                    for segment in &template.0 {
                        if let StringSegment::Template(ident, _) = segment {
                            state.mark_identifier_used(&Ident::from(ident.clone()));
                        }
                    }
                }
                if state.is_unused() {
                    state.append_diagnostic(format!("unused literal `{literal}`"), &node.span());
                }
            }
            Expr::Container(container) => {
                self.visit_container(container, state);
            }
            Expr::IfStatement(if_statement) => {
                scoped_visit(state, |state| {
                    self.visit_if_statement(if_statement, state);
                });
            }
            Expr::Op(op) => {
                self.visit_node(&op.0, state);
                scoped_visit(state, |state| {
                    self.visit_node(&op.2, state);
                });
            }
            Expr::Unary(unary) => match &unary.node {
                Unary::Not(not) => {
                    self.visit_node(&not.1, state);
                }
            },
            Expr::Assignment(assignment) => {
                self.visit_assignment(assignment, state);
            }
            Expr::Query(query) => match &query.node.target.node {
                QueryTarget::Internal(ident) => {
                    if !state.is_unused() {
                        state.mark_identifier_used(ident);
                    }
                }
                QueryTarget::External(_) | QueryTarget::Container(_) => {}
                QueryTarget::FunctionCall(function_call) => {
                    self.visit_function_call(function_call, &query.node.target.span, state);
                }
            },
            Expr::FunctionCall(function_call) => {
                self.visit_function_call(function_call, &function_call.span, state);
            }
            Expr::Variable(variable) => {
                state.mark_identifier_used(&variable.node);
            }
            Expr::For(for_stmt) => self.visit_for_statement(for_stmt, state),
            Expr::Break(_) | Expr::Continue(_) | Expr::Abort(_) => {}
            Expr::Return(r#return) => self.visit_return(r#return, state),
        }
    }

    fn visit_container(&self, node: &Node<Container>, state: &mut VisitorState) {
        match &node.node {
            Container::Group(group) => self.visit_node(&group.node.0, state),
            Container::Block(block) => self.visit_block(block, state),
            Container::Array(array) => self.visit_array(array, state),
            Container::Object(object) => self.visit_object(object, state),
        }
    }

    fn visit_array(&self, array: &Node<Array>, state: &mut VisitorState) {
        for expr in &array.0 {
            self.visit_node(expr, state);
        }
    }

    fn visit_block(&self, block: &Node<Block>, state: &mut VisitorState) {
        let block_expressions = &block.node.0;
        if block_expressions.is_empty() {
            return;
        }
        state.enter_block();

        for (i, expr) in block_expressions.iter().enumerate() {
            if i == block_expressions.len() - 1 {
                state.exiting_block();
            }
            self.visit_node(expr, state);
        }
    }

    fn visit_object(&self, object: &Node<Object>, state: &mut VisitorState) {
        if state.is_unused() {
            state.append_diagnostic(format!("unused object `{object}`"), &object.span);
        }
        for value in object.0.values() {
            scoped_visit(state, |state| {
                self.visit_node(value, state);
            });
        }
    }

    fn visit_if_statement(&self, if_statement: &Node<IfStatement>, state: &mut VisitorState) {
        match &if_statement.predicate.node {
            Predicate::One(expr) => self.visit_node(expr, state),
            Predicate::Many(exprs) => {
                for expr in exprs {
                    self.visit_node(expr, state);
                }
            }
        }

        scoped_visit(state, |state| {
            self.visit_block(&if_statement.if_node, state);
        });

        if let Some(else_block) = &if_statement.else_node {
            scoped_visit(state, |state| {
                self.visit_block(else_block, state);
            });
        }
    }

    fn visit_for_statement(&self, for_statement: &Node<ForStatement>, state: &mut VisitorState) {
        scoped_visit(state, |state| {
            self.visit_node(&for_statement.iterable, state);
        });

        let mut shadowed_variables = HashMap::new();
        let mut bind_pattern = |ident: &Node<Ident>, state: &mut VisitorState| {
            if let Some(existing) = state.ident_to_state.remove(&ident.node) {
                shadowed_variables.insert(ident.node.clone(), existing);
            }
            state.mark_identifier_pending_usage(&ident.node, &ident.span);
        };

        match &for_statement.pattern {
            ForPattern::Single(val) => {
                bind_pattern(val, state);
            }
            ForPattern::KeyValue(key, val) => {
                bind_pattern(key, state);
                bind_pattern(val, state);
            }
        }

        scoped_visit(state, |state| {
            self.visit_block(&for_statement.block, state);
        });

        let mut restore_pattern = |ident: &Node<Ident>, state: &mut VisitorState| {
            if let Some(ident_state) = state.ident_to_state.remove(&ident.node)
                && ident_state.pending_usage
                && !ident_state.used_in_closure
            {
                state.append_diagnostic(
                    format!("unused variable `{}`", ident.node),
                    &ident_state.span,
                );
            }
            if let Some(existing) = shadowed_variables.remove(&ident.node) {
                state.ident_to_state.insert(ident.node.clone(), existing);
            }
        };

        match &for_statement.pattern {
            ForPattern::Single(val) => {
                restore_pattern(val, state);
            }
            ForPattern::KeyValue(key, val) => {
                restore_pattern(key, state);
                restore_pattern(val, state);
            }
        }
    }

    fn visit_assignment(&self, assignment: &Node<Assignment>, state: &mut VisitorState) {
        state.increase_level();
        let level = state.level;
        state.expecting_result.insert(level, true);

        // All targets needs to be used later.
        let (op, targets): (&AssignmentOp, &[_]) = match &assignment.node {
            Assignment::Single { target, op, .. } => (op, &[target]),
            Assignment::Infallible { ok, err, op, .. } => (op, &[ok, err]),
        };
        for target in targets {
            match &target.node {
                AssignmentTarget::Noop => {}
                AssignmentTarget::Query(query) => {
                    state.mark_query_target_pending_usage(&query.target);
                }
                AssignmentTarget::Internal(ident, path) => {
                    if *op == AssignmentOp::Assign && path.is_none() {
                        state.mark_identifier_pending_usage(ident, &target.span);
                    } else if *op == AssignmentOp::Merge {
                        // The following example: `x |= {}` falls under shadowing and is not handled.
                        state.mark_identifier_used(ident);
                    }
                }
                AssignmentTarget::External(_path) => {}
            }
        }

        // Visit the assignment right hand side.
        match &assignment.node {
            Assignment::Infallible { expr, .. } | Assignment::Single { expr, .. } => {
                self.visit_node(expr, state);
            }
        }
        state.expecting_result.insert(level, false);
        state.decrease_level();
    }

    fn visit_function_call(
        &self,
        function_call: &FunctionCall,
        span: &Span,
        state: &mut VisitorState,
    ) {
        for argument in &function_call.arguments {
            state.increase_level();
            state.mark_level_as_expecting_result();
            self.visit_node(&argument.node.expr, state);
            state.mark_level_as_not_expecting_result();
            state.decrease_level();
        }

        // This function call might be part of fallible block.
        if !function_call.abort_on_error && state.is_within_block() {
            state.mark_level_as_expecting_result();
        }

        if let Some(closure) = &function_call.closure {
            state.mark_visiting_closure();
            for variable in &closure.variables {
                state.mark_identifier_pending_usage(&variable.node, &variable.span);
            }
            state.mark_level_as_expecting_result();
            self.visit_block(&closure.block, state);
            state.mark_level_as_not_expecting_result();
            state.mark_not_visiting_closure();
        } else {
            let result_is_unused = state.is_unused();
            // The policy also controls whether the call clears active closure tracking.
            if (result_is_unused || state.visiting_closure)
                && self
                    .functions
                    .iter()
                    .find(|function| function.identifier() == function_call.ident.0.as_str())
                    .is_none_or(|function| function.warn_on_unused_result())
            {
                if result_is_unused {
                    state.append_diagnostic(
                        format!("unused result for function call `{function_call}`"),
                        span,
                    );
                }
                state.mark_not_visiting_closure();
            }
        }

        if !function_call.abort_on_error && state.is_within_block() {
            state.mark_level_as_not_expecting_result();
        }
    }

    fn visit_return(&self, r#return: &Node<Return>, state: &mut VisitorState) {
        state.increase_level();
        let level = state.level;
        state.expecting_result.insert(level, true);
        self.visit_node(&r#return.node.expr, state);
        state.expecting_result.insert(level, false);
        state.decrease_level();
    }

    /// This function traverses the VRL AST and detects unused results.
    /// An expression might have side-effects, in that case we do not except its result to be used.
    ///
    /// We want to detect the following cases:
    /// * Unused Variables: a variable which is assigned a value but never used in any expression
    /// * Unused Expressions: an expression without side-effects with an unused result
    fn check_for_unused_results(&self) -> DiagnosticList {
        let mut unused_warnings = DiagnosticList::default();
        let mut state = VisitorState::default();
        let root_expressions = &self.ast.0;
        for (i, root_node) in root_expressions.iter().enumerate() {
            let is_last = i == root_expressions.len() - 1;
            if is_last {
                state.increase_level();
                state.mark_level_as_expecting_result();
            }
            match root_node.inner() {
                RootExpr::Expr(node) => self.visit_node(node, &mut state),
                RootExpr::Error(_) => {}
            }
            if is_last {
                state.decrease_level();
                state.mark_level_as_not_expecting_result();
            }
        }
        state.extend_diagnostics_for_unused_variables();
        unused_warnings.extend(state.diagnostics);
        unused_warnings
    }
}

#[cfg(test)]
mod test {
    use crate::compiler::codes;
    use crate::compiler::expression::Expr;
    use crate::prelude::{
        ArgumentList, Compiled, Example, Function, FunctionCompileContext, TypeState, Value, kind,
    };
    use crate::stdlib;
    use indoc::indoc;

    #[derive(Debug)]
    struct CustomFunction {
        warn_on_unused_result: bool,
        identifier: fn() -> &'static str,
    }

    impl Function for CustomFunction {
        fn identifier(&self) -> &'static str {
            (self.identifier)()
        }

        fn description(&self) -> &'static str {
            "Test function with configurable unused-result warnings."
        }

        fn category(&self) -> &'static str {
            "test"
        }

        fn return_kind(&self) -> u16 {
            kind::NULL
        }

        fn examples(&self) -> &'static [Example] {
            &[]
        }

        fn warn_on_unused_result(&self) -> bool {
            self.warn_on_unused_result
        }

        fn compile(
            &self,
            _: &TypeState,
            _: &mut FunctionCompileContext,
            _: ArgumentList,
        ) -> Compiled {
            Ok(Box::new(Expr::from(Value::Null)))
        }
    }

    fn unused_test(source: &str, expected_warnings: &[String]) {
        let warnings = crate::compiler::compile(source, &stdlib::all())
            .unwrap()
            .warnings;
        assert_eq!(warnings.len(), expected_warnings.len());

        for (i, content) in expected_warnings.iter().enumerate() {
            let warning = warnings.get(i).unwrap();
            assert_eq!(warning.code, codes::WarningCode::UnusedCode as usize);
            assert!(
                warning.message.contains(content),
                "expected message `{}` to contain `{content}`",
                warning.message
            );
        }
    }

    #[test]
    fn unused_top_level_literal() {
        let source = indoc! {r#"
            "foo"
            "program result"
        "#};
        unused_test(source, &[r#"unused literal `"foo"`"#.to_string()]);
    }

    #[test]
    fn unused_variable_in_assignment() {
        let source = indoc! {"
            foo = 5
        "};
        unused_test(source, &["unused variable `foo`".to_string()]);
    }

    #[test]
    fn unused_literal() {
        let source = indoc! {r#"
            . = {
                "unused"
                "a"
            }
        "#};
        unused_test(source, &[r#"unused literal `"unused"`"#.to_string()]);
    }

    #[test]
    fn unused_top_level_variable() {
        let source = indoc! {r#"
            x = "bar"
        "#};
        unused_test(source, &["unused variable `x`".to_string()]);
    }

    #[test]
    fn test_nested_blocks() {
        let source = indoc! {r#"
            . = {
                "1"
                {
                    "2"
                    {
                        "3"
                    }
                }

                . = {{{ x = 42; x }}}

                "4"
                "5"
            }
        "#};

        let expected_warnings: Vec<String> = (1..5)
            .map(|i| format!("unused literal `\"{i}\"`"))
            .collect();
        unused_test(source, &expected_warnings);
    }

    #[test]
    fn unused_object() {
        let source = indoc! {r#"
            .o = { "key": 1 }
            { "array": [{"a": "b"}], "b": 2}
            "program result"
        "#};
        unused_test(
            source,
            &[r#"unused object `{ "array": [{ "a": "b" }], "b": 2 }`"#.to_string()],
        );
    }

    #[test]
    fn unused_variables() {
        let source = indoc! {r#"
            a = "1"
            b = {
                c = "2"
                "3"
            }
            d = random_bool()
            . = d
        "#};

        let expected_warnings: Vec<String> = ('a'..'d')
            .map(|ident| format!("unused variable `{ident}`"))
            .collect();
        unused_test(source, &expected_warnings);
    }

    #[test]
    fn unused_function_result() {
        let source = indoc! {r#"
            .r = random_int(0,1)
            random_bool()
            "program result"
        "#};
        unused_test(
            source,
            &["unused result for function call `random_bool()`".to_string()],
        );
    }

    #[test]
    fn builtin_functions_can_be_called_for_effects() {
        let source = indoc! {r#"
            del(.field)
            log("started")
            assert!(true)
            assert_eq!(1, 1)
            true
        "#};
        unused_test(source, &[]);
    }

    #[test]
    fn uses_the_registered_functions_unused_result_policy() {
        let identifier = || "custom_function";
        for warn in [false, true] {
            let functions: Vec<Box<dyn Function>> = vec![
                Box::new(CustomFunction {
                    warn_on_unused_result: warn,
                    identifier,
                }),
                Box::new(CustomFunction {
                    warn_on_unused_result: !warn,
                    identifier,
                }),
            ];
            let warnings = crate::compiler::compile("custom_function()\ntrue", &functions)
                .unwrap()
                .warnings;

            assert_eq!(warnings.len(), usize::from(warn));
            if warn {
                assert_eq!(
                    warnings.first().unwrap().code,
                    codes::WarningCode::UnusedCode as usize
                );
            }
        }
    }

    #[test]
    fn used_function_result_skips_registry_lookup() {
        let ast = crate::parser::parse(".field = custom_function()\ntrue").unwrap();
        let functions: [Box<dyn Function>; 1] = [Box::new(CustomFunction {
            warn_on_unused_result: true,
            identifier: || panic!("the checker looked up a function whose result was used"),
        })];

        assert!(super::check_for_unused_results(&ast, &functions).is_empty());
    }

    #[test]
    fn unused_ident_with_path() {
        let source = indoc! {"
            x = {}
            .f1 = x
            y = {}
            y.a = 1
        "};
        unused_test(source, &["unused variable `y`".to_string()]);
    }

    #[test]
    fn used_queries() {
        let source = indoc! {r#"
            _i_am_ignored = 42
            x = {}
            x.foo = 1
            x.bar = 2
            .bar = remove!(x, ["foo"]).bar

            y = {"foo": 3}.foo
        "#};
        unused_test(source, &["unused variable `y`".to_string()]);
    }

    #[test]
    fn used_in_if_condition() {
        let source = indoc! {r#"
            if starts_with!(.a, "foo") {
                .a = "foo"
            } else if starts_with!(.a, "bar") {
                .a = "bar"
            }

            x = 1
            .b = if (x < 1) { 0 } else { 1 }

            y = 2
            z = 3
            if (y < 2 && random_int(0, 4) < 3 ) { 0 } else { .c = z }

            x = {}
            x.a = 1
            .d = if (x.a < 1) { 0 } else { 1 }
        "#};
        unused_test(source, &[]);
    }

    #[test]
    fn used_in_function_arguments() {
        let source = indoc! {"
            x = {}
            x.foo = 1
            .r = random_int!({x.foo}, x.foo + 1)

            x.bar = 2
            exists(field: x.bar)
            del(x.bar, compact: false)
        "};
        unused_test(
            source,
            &["unused result for function call `exists(field: xbar)`".to_string()],
        );
    }

    #[test]
    fn closure_shadows_unused_variable() {
        let source = indoc! {r#"
            count = 0;
            value = 42
            for_each({ "a": 1, "b": 2 }) -> |_key, value| { count = count + value };
            count
        "#};
        // Note that the `value` outside of the closure block is unused but not detected.
        unused_test(source, &[]);
    }

    #[test]
    fn used_closure_result() {
        let source = indoc! {"
            patterns = [r'foo', r'bar']
            matched = false
            for_each(patterns) -> |_, pattern| {
              if !matched && match!(.message, pattern) {
                matched = true
              }
            }
            matched
        "};
        // Note that the `value` outside of the closure block is unused but not detected.
        unused_test(source, &[]);
    }

    #[test]
    fn used_function_result_in_fallible_block() {
        let source = indoc! {r#"
            {
              parse_json("invalid")
              2
            } ?? 1
        "#};
        unused_test(source, &[]);
    }

    #[test]
    fn unused_shadow_variable_not_detected() {
        // TODO: Support variable shadowing. A potential solution is to introduce the following type:
        // type IdentState = HashMap<usize, (bool, Span)>;
        let source = indoc! {"
            x = 1
            x = 2
            {
                x = {
                    x = {
                        x = 3
                        4
                    }
                    x
                }
                x
            }
        "};
        unused_test(source, &[]);
    }

    #[test]
    fn undetected_merge_assignment() {
        // `x` is not used after the merging operation. This case is not detected.
        let source = indoc! {r#"
            x = {}
            x |= { "a" : 1}
            .
        "#};
        unused_test(source, &[]);
    }

    #[test]
    fn reassignment_after_use_is_not_flagged() {
        // Regression test for https://github.com/vectordotdev/vrl/issues/1742
        let source = indoc! {r#"
            p, err = to_float(.message)
            .p = p
            .e = err
            err = ""
        "#};
        unused_test(source, &[]);
    }

    #[test]
    fn false_closure_variable_unused_warning() {
        let source = indoc! {r"
           done = false
            for_each([1]) -> |_i, _v| {
                if !done {
                    done = true
                }
            }
        "};
        unused_test(source, &[]);
    }

    #[test]
    fn for_loop_used_variable() {
        let source = indoc! {r"
            for x in [1, 2] {
                .foo = x
            }
        "};
        unused_test(source, &[]);
    }

    #[test]
    fn for_loop_unused_variable() {
        let source = indoc! {r"
            for x in [1, 2] {
                .foo = 1
            }
        "};
        unused_test(source, &["unused variable `x`".to_string()]);
    }

    #[test]
    fn for_loop_wildcard_variable_ignored() {
        let source = indoc! {r"
            for _ in [1, 2] {
                .foo = 1
            }
            for _x in [1, 2] {
                .bar = 2
            }
        "};
        unused_test(source, &[]);
    }

    #[test]
    fn for_loop_key_value() {
        let source = indoc! {r#"
            for k, v in { "a": 1 } {
                .foo = k
                .bar = v
            }
        "#};
        unused_test(source, &[]);
    }

    #[test]
    fn for_loop_key_value_partial_unused() {
        let source = indoc! {r#"
            for k, v in { "a": 1 } {
                .foo = k
            }
        "#};
        unused_test(source, &["unused variable `v`".to_string()]);
    }

    #[test]
    fn for_loop_control_flow() {
        let source = indoc! {r"
            for x in [1, 2, 3] {
                if x == 2 {
                    continue
                }
                if x == 3 {
                    break
                }
                .foo = x
            }
        "};
        unused_test(source, &[]);
    }

    #[test]
    fn for_loop_shadowing_unused_outer() {
        let source = indoc! {r"
            x = 1
            for x in [1, 2] {
                .foo = x
            }
        "};
        // Outer x is unused, inner x is used. We should get a warning for the outer x.
        unused_test(source, &["unused variable `x`".to_string()]);
    }

    #[test]
    fn for_loop_shadowing_used_outer() {
        let source = indoc! {r"
            x = 1
            for x in [1, 2] {
                .foo = 1
            }
            .bar = x
        "};
        // Inner x is unused, outer x is used. We should get a warning for the inner x.
        unused_test(source, &["unused variable `x`".to_string()]);
    }
}
