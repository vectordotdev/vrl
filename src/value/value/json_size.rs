//! Estimated size of a [`Value`] once encoded as JSON.
//!
//! Each [`ObjectMap`](super::ObjectMap) caches its own size, so re-estimating a
//! value after a local change only walks the objects that changed.

// Sizes are bounded by the memory the value occupies, so this arithmetic cannot
// overflow, nor underflow while the cache is consistent.
#![allow(clippy::arithmetic_side_effects)]

use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{DateTime, Timelike, Utc};

use super::Value;

const NULL_SIZE: usize = 4;
const TRUE_SIZE: usize = 4;
const FALSE_SIZE: usize = 5;

const BRACES_SIZE: usize = 2;
const BRACKETS_SIZE: usize = 2;
const QUOTES_SIZE: usize = 2;
const COMMA_SIZE: usize = 1;
const COLON_SIZE: usize = 1;

const EPOCH_RFC3339_0: &str = "1970-01-01T00:00:00Z";
const EPOCH_RFC3339_3: &str = "1970-01-01T00:00:00.000Z";
const EPOCH_RFC3339_6: &str = "1970-01-01T00:00:00.000000Z";
const EPOCH_RFC3339_9: &str = "1970-01-01T00:00:00.000000000Z";

impl Value {
    /// Returns the estimated size in bytes of this value once encoded as JSON.
    ///
    /// Strings are not checked for escape sequences or invalid UTF-8, so the
    /// result is an estimate.
    #[must_use]
    pub fn estimated_json_encoded_size(&self) -> usize {
        match self {
            Self::Bytes(v) => QUOTES_SIZE + v.len(),
            Self::String(v) => QUOTES_SIZE + v.len(),
            Self::Regex(v) => QUOTES_SIZE + v.as_str().len(),
            Self::Integer(v) => integer_size(*v),
            // JSON has no infinity: serde_json encodes it as `null`.
            Self::Float(v) if v.is_infinite() => NULL_SIZE,
            Self::Float(v) => zmij::Buffer::new().format_finite(v.into_inner()).len(),
            Self::Boolean(true) => TRUE_SIZE,
            Self::Boolean(false) => FALSE_SIZE,
            Self::Timestamp(v) => timestamp_size(v),
            Self::Null => NULL_SIZE,
            Self::Object(map) => map.estimated_json_encoded_size(),
            Self::Array(array) => {
                let elements: usize = array.iter().map(Self::estimated_json_encoded_size).sum();
                BRACKETS_SIZE + elements + array.len().saturating_sub(1) * COMMA_SIZE
            }
        }
    }

    /// Returns the estimated JSON size if it can be computed in constant time:
    /// for scalars, and for objects whose size is already cached.
    pub(super) fn cheap_json_size(&self) -> Option<usize> {
        match self {
            Self::Object(map) => map.cached_json_size(),
            Self::Array(_) => None,
            _ => Some(self.estimated_json_encoded_size()),
        }
    }
}

/// Size of one `"key":value` object entry, without the separating comma.
fn entry_size(key_len: usize, value_size: usize) -> usize {
    QUOTES_SIZE + key_len + COLON_SIZE + value_size
}

/// Size of an object made of `(key length, value size)` entries.
pub(super) fn object_size(entries: impl Iterator<Item = (usize, usize)>) -> usize {
    let (count, sum) = entries.fold((0, 0), |(count, sum), (key_len, value_size)| {
        (count + 1, sum + entry_size(key_len, value_size))
    });
    BRACES_SIZE + sum + usize::saturating_sub(count, 1) * COMMA_SIZE
}

/// Object size after adding an entry to an object of size `size`.
pub(super) fn with_entry(size: usize, key_len: usize, value_size: usize, was_empty: bool) -> usize {
    let comma = if was_empty { 0 } else { COMMA_SIZE };
    size + entry_size(key_len, value_size) + comma
}

/// Object size after removing an entry from an object of size `size`.
pub(super) fn without_entry(
    size: usize,
    key_len: usize,
    value_size: usize,
    is_empty: bool,
) -> usize {
    let comma = if is_empty { 0 } else { COMMA_SIZE };
    size - entry_size(key_len, value_size) - comma
}

/// Object size after replacing a value of size `old` with one of size `new`.
pub(super) fn with_replaced(size: usize, old: usize, new: usize) -> usize {
    size - old + new
}

pub(super) fn empty_object_size() -> usize {
    BRACES_SIZE
}

fn integer_size(v: i64) -> usize {
    let digits = v
        .unsigned_abs()
        .checked_ilog10()
        .map_or(1, |d| d as usize + 1);
    digits + usize::from(v < 0)
}

/// Matches `to_rfc3339_opts(SecondsFormat::AutoSi, true)`.
fn timestamp_size(v: &DateTime<Utc>) -> usize {
    let ns = v.nanosecond() % 1_000_000_000;
    let epoch = if ns == 0 {
        EPOCH_RFC3339_0
    } else if ns.is_multiple_of(1_000_000) {
        EPOCH_RFC3339_3
    } else if ns.is_multiple_of(1_000) {
        EPOCH_RFC3339_6
    } else {
        EPOCH_RFC3339_9
    };
    QUOTES_SIZE + epoch.len()
}

/// Lazily computed JSON size of an object. `0` means unknown, which is never a
/// valid size since an object takes at least two bytes (`{}`).
///
/// Readers fill it through `&self`, possibly from several threads at once, but
/// they all store the same value and writers hold `&mut`, so `Relaxed` is
/// enough.
#[derive(Default)]
pub(super) struct JsonSizeCache(AtomicUsize);

impl JsonSizeCache {
    #[inline]
    pub(super) fn load(&self) -> Option<usize> {
        match self.0.load(Ordering::Relaxed) {
            0 => None,
            size => Some(size),
        }
    }

    #[inline]
    pub(super) fn store(&self, size: usize) {
        self.0.store(size, Ordering::Relaxed);
    }

    #[inline]
    pub(super) fn get(&mut self) -> Option<usize> {
        match *self.0.get_mut() {
            0 => None,
            size => Some(size),
        }
    }

    #[inline]
    pub(super) fn set(&mut self, size: Option<usize>) {
        *self.0.get_mut() = size.unwrap_or(0);
    }

    #[inline]
    pub(super) fn invalidate(&mut self) {
        self.set(None);
    }
}

impl Clone for JsonSizeCache {
    fn clone(&self) -> Self {
        Self(AtomicUsize::new(self.0.load(Ordering::Relaxed)))
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use ordered_float::NotNan;
    use quickcheck::{Arbitrary, Gen, QuickCheck};

    use super::*;
    use crate::path::BorrowedSegment;
    use crate::value::ObjectMap;

    /// Size computed from scratch, ignoring every cache.
    fn uncached_size(value: &Value) -> usize {
        match value {
            Value::Object(map) => object_size(map.iter().map(|(k, v)| (k.len(), uncached_size(v)))),
            Value::Array(array) => {
                let elements: usize = array.iter().map(uncached_size).sum();
                BRACKETS_SIZE + elements + array.len().saturating_sub(1) * COMMA_SIZE
            }
            _ => value.cheap_json_size().unwrap(),
        }
    }

    /// Asserts that every object holding a cached size, at any depth, holds the
    /// right one.
    fn assert_caches_consistent(value: &Value) {
        match value {
            Value::Object(map) => {
                if let Some(cached) = map.cached_json_size() {
                    assert_eq!(cached, uncached_size(value), "stale cache in {value:?}");
                }
                map.values().for_each(assert_caches_consistent);
            }
            Value::Array(array) => array.iter().for_each(assert_caches_consistent),
            _ => {}
        }
    }

    const KEYS: &[&str] = &["a", "bb", "ccc"];

    #[derive(Clone, Debug)]
    enum Op {
        Measure,
        Insert(Vec<&'static str>, Value),
        InsertObject(Vec<&'static str>),
        Remove(Vec<&'static str>, bool),
        ReplaceThroughGetMut(Vec<&'static str>, Value),
        ClearThroughGetMut(Vec<&'static str>),
        EntryOrInsert(&'static str, Value),
        RetainShortKeys,
        ReplaceAllThroughIterMut(Value),
        CloneRoot,
    }

    fn path(g: &mut Gen) -> Vec<&'static str> {
        let len = *g.choose(&[1, 1, 2, 3]).unwrap();
        (0..len).map(|_| *g.choose(KEYS).unwrap()).collect()
    }

    fn segments(path: &[&'static str]) -> Vec<BorrowedSegment<'static>> {
        path.iter()
            .map(|k| BorrowedSegment::Field((*k).into()))
            .collect()
    }

    impl Arbitrary for Op {
        fn arbitrary(g: &mut Gen) -> Self {
            match g.choose(&[0, 0, 1, 1, 1, 2, 3, 4, 5, 6, 7, 8, 9]).unwrap() {
                0 => Self::Measure,
                1 => Self::Insert(path(g), Value::arbitrary(g)),
                2 => Self::InsertObject(path(g)),
                3 => Self::Remove(path(g), bool::arbitrary(g)),
                4 => Self::ReplaceThroughGetMut(path(g), Value::arbitrary(g)),
                5 => Self::ClearThroughGetMut(path(g)),
                6 => Self::EntryOrInsert(g.choose(KEYS).unwrap(), Value::arbitrary(g)),
                7 => Self::RetainShortKeys,
                8 => Self::ReplaceAllThroughIterMut(Value::arbitrary(g)),
                _ => Self::CloneRoot,
            }
        }
    }

    fn apply(root: &mut Value, op: Op) {
        match op {
            Op::Measure => {
                assert_eq!(root.estimated_json_encoded_size(), uncached_size(root));
            }
            Op::Insert(path, value) => {
                root.insert(&segments(&path), value);
            }
            Op::InsertObject(path) => {
                root.insert(&segments(&path), Value::Object(ObjectMap::new()));
            }
            Op::Remove(path, prune) => {
                root.remove(&segments(&path), prune);
            }
            Op::ReplaceThroughGetMut(path, value) => {
                if let Some(slot) = root.get_mut(&segments(&path)) {
                    *slot = value;
                }
            }
            Op::ClearThroughGetMut(path) => {
                if let Some(Value::Object(map)) = root.get_mut(&segments(&path)) {
                    map.clear();
                }
            }
            Op::EntryOrInsert(key, value) => {
                if let Value::Object(map) = root {
                    *map.entry(key.into()).or_insert(Value::Null) = value;
                }
            }
            Op::RetainShortKeys => {
                if let Value::Object(map) = root {
                    map.retain(|k, _| k.len() < 3);
                }
            }
            Op::ReplaceAllThroughIterMut(value) => {
                if let Value::Object(map) = root {
                    for (_, v) in map.iter_mut() {
                        *v = value.clone();
                    }
                }
            }
            Op::CloneRoot => *root = root.clone(),
        }
    }

    #[test]
    fn cached_sizes_stay_consistent_under_mutation() {
        fn prop(initial: Vec<(u8, Value)>, ops: Vec<Op>) -> bool {
            let initial = initial
                .into_iter()
                .map(|(k, v)| (KEYS[usize::from(k) % KEYS.len()].into(), v))
                .collect();
            let mut root = Value::Object(initial);
            for op in ops {
                apply(&mut root, op);
                assert_caches_consistent(&root);
            }
            assert_eq!(root.estimated_json_encoded_size(), uncached_size(&root));
            true
        }
        QuickCheck::new()
            .tests(2_000)
            .quickcheck(prop as fn(Vec<(u8, Value)>, Vec<Op>) -> bool);
    }

    #[test]
    fn scalar_insert_into_measured_object_keeps_cache() {
        let mut map = ObjectMap::from([("a".into(), Value::from(1))]);
        let _ = map.estimated_json_encoded_size();
        map.insert("b".into(), Value::from("x"));
        map.remove("a");
        assert_eq!(map.cached_json_size(), Some(r#"{"b":"x"}"#.len()));
    }

    #[test]
    fn nested_path_insert_keeps_child_cache() {
        let mut root = Value::from(serde_json::json!({"a": {"b": 1}, "c": {"d": 2}}));
        let _ = root.estimated_json_encoded_size();
        root.insert(&segments(&["a", "e"]), Value::from(3));

        let Value::Object(map) = &root else {
            unreachable!()
        };
        assert_eq!(map.cached_json_size(), None);
        let Some(Value::Object(a)) = map.get("a") else {
            unreachable!()
        };
        assert_eq!(a.cached_json_size(), Some(r#"{"b":1,"e":3}"#.len()));
        let Some(Value::Object(c)) = map.get("c") else {
            unreachable!()
        };
        assert_eq!(c.cached_json_size(), Some(r#"{"d":2}"#.len()));
    }

    #[test]
    fn integer_size_matches_display() {
        for v in [
            0,
            1,
            -1,
            9,
            10,
            -10,
            99,
            100,
            i64::MAX,
            i64::MIN,
            i64::MAX / 10,
            i64::MIN / 10,
        ] {
            assert_eq!(integer_size(v), v.to_string().len(), "{v}");
        }
    }

    #[test]
    fn scalar_sizes_match_serde_json() {
        let values = [
            Value::from("hello"),
            Value::Integer(-1234),
            Value::Float(NotNan::new(1.5).unwrap()),
            Value::Float(NotNan::new(-0.000_1).unwrap()),
            Value::Float(NotNan::new(f64::INFINITY).unwrap()),
            Value::Float(NotNan::new(f64::NEG_INFINITY).unwrap()),
            Value::Boolean(true),
            Value::Boolean(false),
            Value::Null,
            Value::Timestamp(Utc.timestamp_opt(1, 0).unwrap()),
            Value::Timestamp(Utc.timestamp_opt(1, 1_000_000).unwrap()),
            Value::Timestamp(Utc.timestamp_opt(1, 1_000).unwrap()),
            Value::Timestamp(Utc.timestamp_opt(1, 1).unwrap()),
        ];
        for v in values {
            let want = serde_json::to_string(&v).unwrap().len();
            assert_eq!(v.estimated_json_encoded_size(), want, "{v:?}");
        }
    }
}
