#![cfg(feature = "compiler")]

use vrl::value::Value;

#[test]
fn value_conversions_and_expr_macro_work_without_a_prelude_import() {
    assert_eq!(Value::from(42).try_integer(), Ok(42));

    let expression = vrl::expr!({"answer": [42, null]});
    assert_eq!(
        expression.resolve_constant(&Default::default()),
        Some(vrl::value!({"answer": [42, null]}))
    );
}
