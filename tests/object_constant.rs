use vrl::btreemap;
use vrl::compiler::{TargetValue, TimeZone, compile, runtime::Runtime};
use vrl::value::{Secrets, Value};

fn run(source: &str, event: Value) -> Value {
    let program = compile(source, &vrl::stdlib::all())
        .expect("program compiles")
        .program;
    let mut target = TargetValue {
        value: event,
        metadata: Value::from(btreemap! {}),
        secrets: Secrets::new(),
    };
    let mut runtime = Runtime::default();
    runtime
        .resolve(&mut target, &program, &TimeZone::default())
        .expect("program resolves")
}

/// A constant object literal resolves to the same value, cached or not.
#[test]
fn constant_object_literal_resolves() {
    let source = r#"
        map = { "emerg": 21, "alert": 19, "info": 9 }
        get(map, ["info"]) ?? null
    "#;
    let result = run(source, Value::from(btreemap! {}));
    assert_eq!(result, Value::from(9));
}

/// Mixed constant/dynamic literals resolve correctly, without the fast path.
#[test]
fn mixed_object_literal_resolves() {
    let source = r#"
        map = { "static": 1, "dynamic": .field }
        map
    "#;
    let event = Value::from(btreemap! { "field" => 42 });
    let result = run(source, event);
    assert_eq!(
        result,
        Value::from(btreemap! { "static" => 1, "dynamic" => 42 })
    );
}

/// Resolving the same program repeatedly yields identical results.
#[test]
fn constant_object_literal_resolves_repeatedly() {
    let source = r#"
        map = { "a": 1, "b": 2 }
        map
    "#;
    let program = compile(source, &vrl::stdlib::all())
        .expect("program compiles")
        .program;
    let mut runtime = Runtime::default();
    for _ in 0..3 {
        let mut target = TargetValue {
            value: Value::from(btreemap! {}),
            metadata: Value::from(btreemap! {}),
            secrets: Secrets::new(),
        };
        let result = runtime
            .resolve(&mut target, &program, &TimeZone::default())
            .expect("program resolves");
        assert_eq!(result, Value::from(btreemap! { "a" => 1, "b" => 2 }));
    }
}
