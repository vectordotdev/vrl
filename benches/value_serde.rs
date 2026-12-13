//! Benchmarks for JSON serialization and deserialization of [`Value`].

use std::hint::black_box;
use std::time::Duration;

use chrono::{DateTime, Utc};
use criterion::{Criterion, criterion_group, criterion_main};
use serde_json::{Value as JsonValue, json};
use vrl::value::{KeyString, ObjectMap, Value};

/// Timestamps covering each subsecond precision of RFC 3339 `AutoSi` output.
fn timestamps() -> [DateTime<Utc>; 4] {
    [
        DateTime::from_timestamp(1_699_999_999, 0).unwrap(),
        DateTime::from_timestamp(1_699_999_999, 123_000_000).unwrap(),
        DateTime::from_timestamp(1_699_999_999, 123_456_000).unwrap(),
        DateTime::from_timestamp(1_699_999_999, 123_456_789).unwrap(),
    ]
}

/// A realistic log event: strings, bytes, timestamps, numbers, booleans, a nested object and an array.
fn log_event() -> Value {
    let [seconds, millis, micros, nanos] = timestamps();

    let mut resource = ObjectMap::new();
    resource.insert(KeyString::from("service"), Value::from("checkout"));
    resource.insert(KeyString::from("version"), Value::from(3));
    resource.insert(KeyString::from("region"), Value::from("eu-west-1"));

    let mut object = ObjectMap::new();
    object.insert(
        KeyString::from("message"),
        Value::from("upstream request failed"),
    );
    object.insert(
        KeyString::from("raw"),
        Value::from(b"upstream request failed".as_slice()),
    );
    object.insert(KeyString::from("level"), Value::from("error"));
    object.insert(KeyString::from("created_at"), Value::Timestamp(seconds));
    object.insert(KeyString::from("timestamp"), Value::Timestamp(millis));
    object.insert(KeyString::from("observed_at"), Value::Timestamp(micros));
    object.insert(KeyString::from("expires_at"), Value::Timestamp(nanos));
    object.insert(KeyString::from("status"), Value::from(503));
    // `From<f64>` is test-only, so go through `serde_json` like real payloads do.
    object.insert(KeyString::from("duration_ms"), Value::from(json!(12.345)));
    object.insert(KeyString::from("sampled"), Value::Boolean(true));
    object.insert(KeyString::from("resource"), Value::Object(resource));
    object.insert(
        KeyString::from("tags"),
        Value::Array(vec![
            Value::from("http"),
            Value::from(200),
            Value::Boolean(false),
            Value::Null,
        ]),
    );

    Value::Object(object)
}

/// A payload made almost entirely of timestamps, isolating the RFC 3339 formatter.
fn timestamp_heavy() -> Value {
    let variants = timestamps();

    let series = (0..128)
        .map(|index| Value::Timestamp(variants[index % variants.len()]))
        .collect::<Vec<_>>();
    let spans = (0..32)
        .map(|_| {
            let mut span = ObjectMap::new();
            span.insert(KeyString::from("start"), Value::Timestamp(variants[1]));
            span.insert(KeyString::from("end"), Value::Timestamp(variants[3]));
            Value::Object(span)
        })
        .collect::<Vec<_>>();

    let mut object = ObjectMap::new();
    object.insert(KeyString::from("timestamps"), Value::Array(series));
    object.insert(KeyString::from("spans"), Value::Array(spans));

    Value::Object(object)
}

/// A deeply nested object/array payload without timestamps.
fn nested_payload(depth: i64) -> Value {
    let mut object = ObjectMap::new();
    object.insert(KeyString::from("level"), Value::from(depth));
    object.insert(
        KeyString::from("name"),
        Value::from(format!("level-{depth}")),
    );
    object.insert(
        KeyString::from("values"),
        Value::Array(vec![
            Value::from(1),
            Value::from("two"),
            Value::from(json!(3.5)),
            Value::Boolean(true),
        ]),
    );
    object.insert(
        KeyString::from("samples"),
        Value::Array((0..8).map(Value::from).collect::<Vec<_>>()),
    );
    object.insert(
        KeyString::from("child"),
        if depth > 0 {
            nested_payload(depth - 1)
        } else {
            Value::Null
        },
    );

    Value::Object(object)
}

/// Mixed objects and scalars: strings, integers (deserialized through `visit_u64`), floats,
/// booleans, nulls and nested arrays.
fn mixed_json_values(count: u32) -> Vec<JsonValue> {
    (0..count)
        .map(|index| {
            let score = f64::from(index) / 7.0;
            let active = index % 2 == 0;
            let next = index + 1;
            let after_next = index + 2;
            json!({
                "id": index,
                "name": format!("item-{index}"),
                "score": score,
                "active": active,
                "tags": ["bench", "serde"],
                "nested": { "x": index, "y": [index, next, after_next] },
                "error": null,
            })
        })
        .collect()
}

/// A flat log object: 16 fields of strings, numbers, booleans and nulls, including empties.
fn flat_log_json() -> String {
    json!({
        "timestamp": "2024-02-29T12:34:56.789012345Z",
        "message": "request completed",
        "level": "info",
        "source_type": "file",
        "service": "checkout",
        "environment": "production",
        "trace_id": "4bf92f3577b34da6a3ce929d0e0e4736",
        "span_id": "00f067aa0ba902b7",
        "http.method": "GET",
        "http.path": "/api/v1/items",
        "http.status_code": 200,
        "duration_ms": 12.345,
        "sampled": true,
        "retries": 0,
        "error": null,
        "empty": "",
    })
    .to_string()
}

/// Arrays of 16, 64 and 256 elements, plus arrays nested inside arrays.
fn nested_arrays_json() -> String {
    let sixteen: Vec<u32> = (0..16).collect();
    let sixty_four: Vec<String> = (0..64).map(|index| format!("value-{index}")).collect();
    let two_fifty_six = mixed_json_values(256);
    let nested: Vec<Vec<u32>> = (0..8).map(|index| (0..=index).collect()).collect();

    json!({
        "sixteen": sixteen,
        "sixty_four": sixty_four,
        "two_fifty_six": two_fifty_six,
        "nested": nested,
    })
    .to_string()
}

fn benchmark_serialize(c: &mut Criterion) {
    let log = log_event();
    let timestamps = timestamp_heavy();
    let nested = nested_payload(6);

    let mut group = c.benchmark_group("serialize");
    group.bench_function("log_with_timestamps", |b| {
        b.iter(|| serde_json::to_string(black_box(&log)).unwrap());
    });
    group.bench_function("timestamp_heavy", |b| {
        b.iter(|| serde_json::to_string(black_box(&timestamps)).unwrap());
    });
    group.bench_function("nested_strings_and_numbers", |b| {
        b.iter(|| serde_json::to_string(black_box(&nested)).unwrap());
    });
    group.finish();
}

fn benchmark_deserialize(c: &mut Criterion) {
    let flat_log = flat_log_json();
    let nested_arrays = nested_arrays_json();
    let large_array = JsonValue::Array(mixed_json_values(256)).to_string();

    let mut group = c.benchmark_group("deserialize");
    group.bench_function("flat_log", |b| {
        b.iter(|| serde_json::from_str::<Value>(black_box(flat_log.as_str())).unwrap());
    });
    group.bench_function("nested_arrays", |b| {
        b.iter(|| serde_json::from_str::<Value>(black_box(nested_arrays.as_str())).unwrap());
    });
    group.bench_function("large_array_256", |b| {
        b.iter(|| serde_json::from_str::<Value>(black_box(large_array.as_str())).unwrap());
    });
    group.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(3));
    targets = benchmark_serialize, benchmark_deserialize
}
criterion_main!(benches);
