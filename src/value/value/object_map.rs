//! The `ObjectMap` type: storage for [`Value::Object`].
//!
//! Entries are stored inline in a single `Vec`, sorted by key. Typical event
//! objects are small, so this is more compact and cache friendly than a tree,
//! and iteration order stays sorted by key.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::hash::{Hash, Hasher};

use super::json_size::{
    self, JsonSizeCache, object_size, with_entry, with_replaced, without_entry,
};
use super::{KeyString, Value};

type Entry = (KeyString, Value);

/// Binary search narrows lookups down to at most this many entries, then
/// finishes with a linear `==` scan (length-checked first and prefetcher
/// friendly).
const LINEAR_SCAN_MAX: usize = 12;

/// Binary search narrows `search()` (used by `insert` / `entry`) down to at
/// most this many entries before finishing with a linear `cmp` scan.
const SEARCH_LINEAR_MAX: usize = 8;

/// Bulk-built and cloned maps of at least this size get spare capacity for a
/// few inserts.
const SLACK_MIN_LEN: usize = 16;

/// Capacity for a bulk-built or cloned map of `len` entries. Exact capacity would
/// make the first added field (e.g. source metadata on a decoded event, or a
/// remap after fan-out) double the allocation and copy every entry.
#[inline]
fn capacity_with_slack(len: usize) -> usize {
    if len >= SLACK_MIN_LEN {
        len + (len / 32).max(4)
    } else {
        len
    }
}

/// The storage mapping for the `Object` variant.
///
/// Entries are kept sorted by key, so iteration order is sorted.
///
/// The map caches its estimated JSON size. Every method that changes the map
/// must either update that cache in place or invalidate it; in particular, any
/// method handing out `&mut Value` must invalidate it, since the caller can
/// change the value arbitrarily.
#[derive(Default)]
pub struct ObjectMap {
    entries: Vec<Entry>,
    json_size: JsonSizeCache,
}

impl Clone for ObjectMap {
    fn clone(&self) -> Self {
        let mut entries = Vec::with_capacity(capacity_with_slack(self.entries.len()));
        entries.extend_from_slice(&self.entries);
        Self {
            entries,
            json_size: self.json_size.clone(),
        }
    }
}

impl ObjectMap {
    #[inline]
    fn from_entries(entries: Vec<Entry>) -> Self {
        Self {
            entries,
            json_size: JsonSizeCache::default(),
        }
    }

    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self::from_entries(Vec::new())
    }

    #[inline]
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self::from_entries(Vec::with_capacity(capacity))
    }

    /// Build from entries in arbitrary order. Later duplicates win, matching
    /// repeated `insert`.
    fn from_unsorted(mut entries: Vec<Entry>) -> Self {
        if !entries.windows(2).all(|w| w[0].0 < w[1].0) {
            // Stable sort keeps duplicates in insertion order, so keep the last one.
            entries.sort_by(|(a, _), (b, _)| a.cmp(b));
            let mut write = 0;
            for read in 1..entries.len() {
                if entries[read].0 != entries[write].0 {
                    write += 1;
                }
                entries.swap(read, write);
            }
            entries.truncate(write + 1);
        }
        Self::from_entries(entries)
    }

    /// Find `key` or its sorted insertion point in `self.entries`.
    ///
    /// Binary-searches down to a small window, then finishes linearly to avoid
    /// the most branch-mispredicted final probes.
    #[inline]
    fn search(&self, key: &str) -> Result<usize, usize> {
        let mut base = 0;
        let mut slice = self.entries.as_slice();
        while slice.len() > SEARCH_LINEAR_MAX {
            let mid = slice.len() / 2;
            if slice[mid].0.as_str() < key {
                base += mid + 1;
                slice = &slice[mid + 1..];
            } else {
                slice = &slice[..=mid];
            }
        }
        for (i, (k, _)) in slice.iter().enumerate() {
            match k.as_str().cmp(key) {
                Ordering::Less => {}
                Ordering::Equal => return Ok(base + i),
                Ordering::Greater => return Err(base + i),
            }
        }
        Err(base + slice.len())
    }

    /// Find the position of `key` for lookups.
    ///
    /// Binary-searches down to `LINEAR_SCAN_MAX` entries, then finishes with a
    /// linear `==` scan so mismatches reject on length without `cmp`.
    #[inline]
    fn position(&self, key: &str) -> Option<usize> {
        let mut base = 0;
        let mut slice = self.entries.as_slice();
        while slice.len() > LINEAR_SCAN_MAX {
            let mid = slice.len() / 2;
            if slice[mid].0.as_str() < key {
                base += mid + 1;
                slice = &slice[mid + 1..];
            } else {
                slice = &slice[..=mid];
            }
        }
        slice
            .iter()
            .position(|(k, _)| k.as_str() == key)
            .map(|i| base + i)
    }

    #[inline]
    fn insert_inner(&mut self, key: KeyString, value: Value) -> Option<Value> {
        match self.search(key.as_str()) {
            Ok(pos) => Some(std::mem::replace(&mut self.entries[pos].1, value)),
            Err(pos) => {
                self.entries.insert(pos, (key, value));
                None
            }
        }
    }

    #[inline]
    pub fn insert(&mut self, key: KeyString, value: Value) -> Option<Value> {
        match self.json_size.get() {
            None => self.insert_inner(key, value),
            Some(size) => self.insert_sized(size, key, value),
        }
    }

    /// Kept out of line so that `insert` stays small on maps that were never
    /// measured, such as those being built by a decoder.
    #[inline(never)]
    fn insert_sized(&mut self, size: usize, key: KeyString, value: Value) -> Option<Value> {
        let key_len = key.len();
        let new_size = value.cheap_json_size();
        let was_empty = self.entries.is_empty();
        let old = self.insert_inner(key, value);
        let size = new_size.and_then(|new_size| match &old {
            None => Some(with_entry(size, key_len, new_size, was_empty)),
            Some(old) => old
                .cheap_json_size()
                .map(|old_size| with_replaced(size, old_size, new_size)),
        });
        self.json_size.set(size);
        old
    }

    #[inline]
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.position(key).map(|pos| &self.entries[pos].1)
    }

    #[inline]
    pub fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        let pos = self.position(key)?;
        self.json_size.invalidate();
        Some(&mut self.entries[pos].1)
    }

    #[inline]
    pub fn remove(&mut self, key: &str) -> Option<Value> {
        let Some(size) = self.json_size.get() else {
            let pos = self.position(key)?;
            return Some(self.entries.remove(pos).1);
        };
        let pos = self.position(key)?;
        let old = self.entries.remove(pos).1;
        let size = old
            .cheap_json_size()
            .map(|old_size| without_entry(size, key.len(), old_size, self.entries.is_empty()));
        self.json_size.set(size);
        Some(old)
    }

    /// Returns the estimated size in bytes of this object once encoded as
    /// JSON, computing and caching it if needed.
    ///
    /// See [`Value::estimated_json_encoded_size`].
    #[must_use]
    pub fn estimated_json_encoded_size(&self) -> usize {
        if let Some(size) = self.json_size.load() {
            return size;
        }
        let size = object_size(
            self.entries
                .iter()
                .map(|(key, value)| (key.len(), value.estimated_json_encoded_size())),
        );
        self.json_size.store(size);
        size
    }

    #[inline]
    pub(super) fn cached_json_size(&self) -> Option<usize> {
        self.json_size.load()
    }

    #[inline]
    #[must_use]
    pub fn contains_key(&self, key: &str) -> bool {
        self.position(key).is_some()
    }

    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    pub fn clear(&mut self) {
        self.entries.clear();
        self.json_size.set(Some(json_size::empty_object_size()));
    }

    #[must_use]
    pub fn keys(&self) -> ObjectMapKeys<'_> {
        ObjectMapKeys(self.entries.iter())
    }

    #[must_use]
    pub fn values(&self) -> ObjectMapValues<'_> {
        ObjectMapValues(self.entries.iter())
    }

    pub fn values_mut(&mut self) -> ObjectMapValuesMut<'_> {
        self.json_size.invalidate();
        ObjectMapValuesMut(self.entries.iter_mut())
    }

    #[must_use]
    pub fn iter(&self) -> ObjectMapIter<'_> {
        ObjectMapIter(self.entries.iter())
    }

    pub fn iter_mut(&mut self) -> ObjectMapIterMut<'_> {
        self.json_size.invalidate();
        ObjectMapIterMut(self.entries.iter_mut())
    }

    #[must_use]
    pub fn into_keys(self) -> ObjectMapIntoKeys {
        ObjectMapIntoKeys(self.entries.into_iter())
    }

    #[must_use]
    pub fn into_values(self) -> ObjectMapIntoValues {
        ObjectMapIntoValues(self.entries.into_iter())
    }

    #[inline]
    pub fn entry(&mut self, key: KeyString) -> ObjectMapEntry<'_> {
        self.json_size.invalidate();
        match self.search(key.as_str()) {
            Ok(index) => ObjectMapEntry::Occupied(ObjectMapOccupiedEntry {
                entries: &mut self.entries,
                index,
            }),
            Err(index) => ObjectMapEntry::Vacant(ObjectMapVacantEntry {
                entries: &mut self.entries,
                index,
                key,
            }),
        }
    }

    pub fn retain<F>(&mut self, mut f: F)
    where
        F: FnMut(&KeyString, &mut Value) -> bool,
    {
        self.json_size.invalidate();
        self.entries.retain_mut(|(k, v)| f(k, v));
    }

    /// Removes and yields, in key order, the entries for which `pred` returns
    /// `true`.
    ///
    /// Entries the iterator does not reach stay in the map, so dropping it early
    /// keeps them, as with [`BTreeMap::extract_if`].
    #[inline]
    pub fn extract_if<F>(&mut self, pred: F) -> ObjectMapExtractIf<'_, F>
    where
        F: FnMut(&KeyString, &mut Value) -> bool,
    {
        self.json_size.invalidate();
        let old_len = self.entries.len();
        // SAFETY: `Drop` restores `entries` to `old_len - del` valid elements.
        // Setting len to 0 prevents double-drops if the iterator is forgotten.
        unsafe {
            self.entries.set_len(0);
        }
        ObjectMapExtractIf {
            entries: &mut self.entries,
            idx: 0,
            del: 0,
            old_len,
            pred,
        }
    }

    /// Insert a new empty child `ObjectMap` at the given key and return a
    /// mutable reference to it.
    ///
    /// # Panics
    ///
    /// Panics if the inserted child value is unexpectedly not an object. This
    /// should be unreachable because the value is constructed immediately before
    /// insertion.
    pub fn insert_child(&mut self, key: KeyString) -> &mut ObjectMap {
        self.json_size.invalidate();
        let child = Value::Object(ObjectMap::new());
        let index = match self.search(key.as_str()) {
            Ok(index) => {
                self.entries[index].1 = child;
                index
            }
            Err(index) => {
                self.entries.insert(index, (key, child));
                index
            }
        };
        match &mut self.entries[index].1 {
            Value::Object(map) => map,
            _ => unreachable!("inserted child value must be an object"),
        }
    }
}

/// Upper bound on the initial allocation of an `UnsortedBuilder`. Kept small
/// because each level of a nested map can reserve this much before any of its
/// entries are read.
const MAX_PREALLOC_BYTES: usize = 16 * 1024;

/// Collects entries in arbitrary order for bulk construction.
pub(crate) struct UnsortedBuilder(Vec<Entry>);

impl UnsortedBuilder {
    /// `capacity` may come from untrusted input (e.g. a deserializer's size hint
    /// read from a CBOR map header), so the initial allocation is capped and
    /// larger maps grow as entries are pushed.
    #[inline]
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        let capacity = capacity.min(MAX_PREALLOC_BYTES / size_of::<Entry>());
        Self(Vec::with_capacity(capacity_with_slack(capacity)))
    }

    #[inline]
    pub(crate) fn push(&mut self, key: KeyString, value: Value) {
        self.0.push((key, value));
    }

    #[inline]
    pub(crate) fn finish(self) -> ObjectMap {
        ObjectMap::from_unsorted(self.0)
    }
}

// --- Iterators ---

pub struct ObjectMapKeys<'a>(std::slice::Iter<'a, Entry>);

impl<'a> Iterator for ObjectMapKeys<'a> {
    type Item = &'a KeyString;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, _)| k)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

pub struct ObjectMapValues<'a>(std::slice::Iter<'a, Entry>);

impl<'a> Iterator for ObjectMapValues<'a> {
    type Item = &'a Value;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(_, v)| v)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

pub struct ObjectMapValuesMut<'a>(std::slice::IterMut<'a, Entry>);

impl<'a> Iterator for ObjectMapValuesMut<'a> {
    type Item = &'a mut Value;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(_, v)| v)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

#[derive(Clone, Debug)]
pub struct ObjectMapIter<'a>(std::slice::Iter<'a, Entry>);

impl<'a> Iterator for ObjectMapIter<'a> {
    type Item = (&'a KeyString, &'a Value);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, v)| (k, v))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl DoubleEndedIterator for ObjectMapIter<'_> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.0.next_back().map(|(k, v)| (k, v))
    }
}

impl ExactSizeIterator for ObjectMapIter<'_> {}

pub struct ObjectMapIterMut<'a>(std::slice::IterMut<'a, Entry>);

impl<'a> Iterator for ObjectMapIterMut<'a> {
    type Item = (&'a KeyString, &'a mut Value);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, v)| (&*k, v))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

pub struct ObjectMapIntoKeys(std::vec::IntoIter<Entry>);

impl Iterator for ObjectMapIntoKeys {
    type Item = KeyString;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, _)| k)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

pub struct ObjectMapIntoValues(std::vec::IntoIter<Entry>);

impl Iterator for ObjectMapIntoValues {
    type Item = Value;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(_, v)| v)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

pub struct ObjectMapIntoIter(std::vec::IntoIter<Entry>);

impl Iterator for ObjectMapIntoIter {
    type Item = (KeyString, Value);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next()
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

pub struct ObjectMapExtractIf<'a, F> {
    entries: &'a mut Vec<Entry>,
    idx: usize,
    del: usize,
    old_len: usize,
    pred: F,
}

impl<F> Iterator for ObjectMapExtractIf<'_, F>
where
    F: FnMut(&KeyString, &mut Value) -> bool,
{
    type Item = (KeyString, Value);

    fn next(&mut self) -> Option<Self::Item> {
        while self.idx < self.old_len {
            let i = self.idx;
            // SAFETY: `i < old_len` and `i >= idx`, so slot `i` is initialized.
            let entry = unsafe { &mut *self.entries.as_mut_ptr().add(i) };
            let drained = (self.pred)(&entry.0, &mut entry.1);
            // Advance `idx` after `pred` returns so that if `pred` panics,
            // `Drop` treats slot `i` as unvisited and preserves it.
            self.idx += 1;
            if drained {
                self.del += 1;
                // SAFETY: slot `i` is initialized and is now part of the hole.
                return Some(unsafe { std::ptr::read(self.entries.as_ptr().add(i)) });
            } else if self.del > 0 {
                // SAFETY: `i - del` is in the hole (uninitialized), `i` is
                // initialized, and `del > 0` so the slots do not overlap.
                unsafe {
                    let ptr = self.entries.as_mut_ptr();
                    std::ptr::copy_nonoverlapping(ptr.add(i), ptr.add(i - self.del), 1);
                }
            }
        }
        None
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, Some(self.old_len - self.idx))
    }
}

impl<F> Drop for ObjectMapExtractIf<'_, F> {
    fn drop(&mut self) {
        // SAFETY: `0..(idx - del)` are kept initialized elements,
        // `(idx - del)..idx` is the hole of size `del`, and `idx..old_len`
        // are unvisited initialized elements.
        unsafe {
            let ptr = self.entries.as_mut_ptr();
            if self.del > 0 && self.idx < self.old_len {
                std::ptr::copy(
                    ptr.add(self.idx),
                    ptr.add(self.idx - self.del),
                    self.old_len - self.idx,
                );
            }
            self.entries.set_len(self.old_len - self.del);
        }
    }
}

// --- Entry API ---

pub enum ObjectMapEntry<'a> {
    Occupied(ObjectMapOccupiedEntry<'a>),
    Vacant(ObjectMapVacantEntry<'a>),
}

pub struct ObjectMapOccupiedEntry<'a> {
    entries: &'a mut Vec<Entry>,
    index: usize,
}

impl<'a> ObjectMapOccupiedEntry<'a> {
    #[inline]
    #[must_use]
    pub fn get(&self) -> &Value {
        &self.entries[self.index].1
    }

    #[inline]
    pub fn get_mut(&mut self) -> &mut Value {
        &mut self.entries[self.index].1
    }

    #[inline]
    pub fn insert(&mut self, value: Value) -> Value {
        std::mem::replace(self.get_mut(), value)
    }

    #[inline]
    #[must_use]
    pub fn into_mut(self) -> &'a mut Value {
        &mut self.entries[self.index].1
    }

    #[inline]
    #[must_use]
    pub fn remove_entry(self) -> (KeyString, Value) {
        self.entries.remove(self.index)
    }
}

pub struct ObjectMapVacantEntry<'a> {
    entries: &'a mut Vec<Entry>,
    index: usize,
    key: KeyString,
}

impl<'a> ObjectMapVacantEntry<'a> {
    #[inline]
    pub fn insert(self, value: Value) -> &'a mut Value {
        self.entries.insert(self.index, (self.key, value));
        &mut self.entries[self.index].1
    }
}

impl<'a> ObjectMapEntry<'a> {
    #[inline]
    #[must_use]
    pub fn and_modify<F>(self, f: F) -> Self
    where
        F: FnOnce(&mut Value),
    {
        match self {
            Self::Occupied(mut entry) => {
                f(entry.get_mut());
                Self::Occupied(entry)
            }
            Self::Vacant(entry) => Self::Vacant(entry),
        }
    }

    #[inline]
    pub fn or_insert(self, default: Value) -> &'a mut Value {
        match self {
            Self::Occupied(entry) => entry.into_mut(),
            Self::Vacant(entry) => entry.insert(default),
        }
    }

    #[inline]
    pub fn or_insert_with<F>(self, default: F) -> &'a mut Value
    where
        F: FnOnce() -> Value,
    {
        match self {
            Self::Occupied(entry) => entry.into_mut(),
            Self::Vacant(entry) => entry.insert(default()),
        }
    }
}

// --- Trait implementations ---

impl fmt::Debug for ObjectMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

// Entries are sorted by key, so comparing, hashing, and ordering entry-wise
// matches the semantics of a sorted map.

impl PartialEq for ObjectMap {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl Eq for ObjectMap {}

impl Hash for ObjectMap {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Length prefix, like `BTreeMap`, so nested collections hash prefix-free.
        state.write_usize(self.entries.len());
        for (key, value) in &self.entries {
            key.hash(state);
            value.hash(state);
        }
    }
}

impl PartialOrd for ObjectMap {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        self.iter().partial_cmp(other.iter())
    }
}

impl IntoIterator for ObjectMap {
    type Item = (KeyString, Value);
    type IntoIter = ObjectMapIntoIter;

    fn into_iter(self) -> Self::IntoIter {
        ObjectMapIntoIter(self.entries.into_iter())
    }
}

impl<'a> IntoIterator for &'a ObjectMap {
    type Item = (&'a KeyString, &'a Value);
    type IntoIter = ObjectMapIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for &'a mut ObjectMap {
    type Item = (&'a KeyString, &'a mut Value);
    type IntoIter = ObjectMapIterMut<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

impl FromIterator<(KeyString, Value)> for ObjectMap {
    fn from_iter<I: IntoIterator<Item = (KeyString, Value)>>(iter: I) -> Self {
        let iter = iter.into_iter();
        let mut entries = Vec::with_capacity(capacity_with_slack(iter.size_hint().0));
        entries.extend(iter);
        Self::from_unsorted(entries)
    }
}

/// Extending by at most this many entries inserts them one at a time; larger
/// batches are appended and the whole map is re-sorted once.
const EXTEND_INSERT_MAX: usize = 16;

impl Extend<(KeyString, Value)> for ObjectMap {
    fn extend<I: IntoIterator<Item = (KeyString, Value)>>(&mut self, iter: I) {
        self.json_size.invalidate();
        if self.entries.is_empty() {
            *self = iter.into_iter().collect();
            return;
        }
        let start = self.entries.len();
        self.entries.extend(iter);
        if self.entries.len() - start <= EXTEND_INSERT_MAX {
            // Each insert shifts at most the existing entries, which is cheaper
            // than a sort for a few new entries.
            for (key, value) in self.entries.split_off(start) {
                self.insert(key, value);
            }
        } else {
            // Inserting each entry would shift the vector every time. The
            // existing entries and a sorted batch are two runs, which the
            // stable sort merges in linear time; later duplicates win.
            *self = Self::from_unsorted(std::mem::take(&mut self.entries));
        }
    }
}

impl<const N: usize> From<[(KeyString, Value); N]> for ObjectMap {
    #[inline]
    fn from(arr: [(KeyString, Value); N]) -> Self {
        arr.into_iter().collect()
    }
}

impl From<BTreeMap<KeyString, Value>> for ObjectMap {
    #[inline]
    fn from(map: BTreeMap<KeyString, Value>) -> Self {
        // BTreeMap iterates in sorted order without duplicates.
        Self::from_entries(map.into_iter().collect())
    }
}

impl std::ops::Index<&str> for ObjectMap {
    type Output = Value;

    #[inline]
    fn index(&self, key: &str) -> &Value {
        self.get(key).expect("key not found")
    }
}

impl std::ops::Index<&KeyString> for ObjectMap {
    type Output = Value;

    #[inline]
    fn index(&self, key: &KeyString) -> &Value {
        self.get(key.as_ref()).expect("key not found")
    }
}

#[cfg(any(test, feature = "test"))]
impl PartialEq<BTreeMap<KeyString, Value>> for ObjectMap {
    #[inline]
    fn eq(&self, other: &BTreeMap<KeyString, Value>) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

#[cfg(any(test, feature = "test"))]
impl PartialEq<ObjectMap> for BTreeMap<KeyString, Value> {
    #[inline]
    fn eq(&self, other: &ObjectMap) -> bool {
        other == self
    }
}

impl ::serde::Serialize for ObjectMap {
    fn serialize<S: ::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter())
    }
}

impl<'de> ::serde::Deserialize<'de> for ObjectMap {
    fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MapVisitor;

        impl<'de> ::serde::de::Visitor<'de> for MapVisitor {
            type Value = ObjectMap;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map")
            }

            fn visit_map<A: ::serde::de::MapAccess<'de>>(
                self,
                mut access: A,
            ) -> Result<ObjectMap, A::Error> {
                let mut builder = UnsortedBuilder::with_capacity(access.size_hint().unwrap_or(0));
                while let Some((key, value)) = access.next_entry()? {
                    builder.push(key, value);
                }
                Ok(builder.finish())
            }
        }

        deserializer.deserialize_map(MapVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(map: &ObjectMap) -> Vec<&str> {
        map.keys().map(KeyString::as_str).collect()
    }

    #[test]
    fn insert_keeps_keys_sorted() {
        let mut map = ObjectMap::new();
        for key in ["delta", "alpha", "charlie", "bravo"] {
            assert!(map.insert(key.into(), Value::from(key)).is_none());
        }
        assert_eq!(keys(&map), ["alpha", "bravo", "charlie", "delta"]);
        assert_eq!(
            map.insert("bravo".into(), Value::from(2)),
            Some(Value::from("bravo"))
        );
        assert_eq!(map.get("bravo"), Some(&Value::from(2)));
    }

    #[test]
    fn from_iter_sorts_and_keeps_last_duplicate() {
        let map: ObjectMap = [
            ("b".into(), Value::from(1)),
            ("a".into(), Value::from(2)),
            ("b".into(), Value::from(3)),
            ("c".into(), Value::from(4)),
            ("a".into(), Value::from(5)),
        ]
        .into_iter()
        .collect();
        assert_eq!(keys(&map), ["a", "b", "c"]);
        assert_eq!(map["a"], Value::from(5));
        assert_eq!(map["b"], Value::from(3));
        assert_eq!(map["c"], Value::from(4));
    }

    #[test]
    fn lookups_use_binary_search_for_large_maps() {
        let n = LINEAR_SCAN_MAX * 4;
        let map: ObjectMap = (0..n)
            .rev()
            .map(|i| (KeyString::from(format!("key{i:03}")), Value::from(i as i64)))
            .collect();
        assert_eq!(map.len(), n);
        for i in 0..n {
            assert_eq!(map.get(&format!("key{i:03}")), Some(&Value::from(i as i64)));
        }
        assert_eq!(map.get("missing"), None);
    }

    #[test]
    fn extend_matches_insert_semantics() {
        // Below and above EXTEND_INSERT_MAX, with keys that overlap the map,
        // fall between its keys, and repeat within the batch.
        for (len, added) in [(10, 5), (100, 50), (100, 300)] {
            let mut map: ObjectMap = (0..len)
                .map(|i| (KeyString::from(format!("key{:04}", i * 2)), Value::from(0)))
                .collect();
            let mut expected = map.clone();
            let batch: Vec<(KeyString, Value)> = (0..added)
                .map(|i| {
                    (
                        KeyString::from(format!("key{:04}", i % 150)),
                        Value::from(i64::from(i)),
                    )
                })
                .collect();
            for (key, value) in batch.clone() {
                expected.insert(key, value);
            }
            map.extend(batch);
            assert!(map.entries.windows(2).all(|w| w[0].0 < w[1].0));
            assert_eq!(map, expected);
        }
    }

    #[test]
    fn deserialize_matches_insert_semantics() {
        let map: ObjectMap = serde_json::from_str(r#"{"b": 1, "a": 2, "b": 3}"#).unwrap();
        assert_eq!(keys(&map), ["a", "b"]);
        assert_eq!(map["b"], Value::from(3));
    }

    fn extract_sample() -> ObjectMap {
        ObjectMap::from([
            ("a".into(), Value::from(1)),
            ("b.c".into(), Value::from(2)),
            ("d".into(), Value::from(3)),
            ("e.f".into(), Value::from(4)),
        ])
    }

    #[test]
    fn from_array_matches_collect_with_duplicate_keys() {
        let entries = || {
            [
                ("b".into(), Value::from(1)),
                ("a".into(), Value::from(2)),
                ("b".into(), Value::from(3)),
            ]
        };

        let map = ObjectMap::from(entries());

        assert_eq!(map, entries().into_iter().collect::<ObjectMap>());
        assert_eq!(map.get("b"), Some(&Value::from(3)));
    }

    #[test]
    fn extract_if_removes_matching_entries_in_key_order() {
        let mut map = extract_sample();

        let extracted: Vec<_> = map.extract_if(|key, _| key.contains('.')).collect();

        assert_eq!(
            extracted,
            vec![
                ("b.c".into(), Value::from(2)),
                ("e.f".into(), Value::from(4))
            ]
        );
        assert_eq!(
            map,
            ObjectMap::from([("a".into(), Value::from(1)), ("d".into(), Value::from(3))])
        );
    }

    #[test]
    fn extract_if_keeps_unvisited_entries_when_dropped_early() {
        let mut map = extract_sample();

        let first = map.extract_if(|key, _| key.contains('.')).next();

        assert_eq!(first, Some(("b.c".into(), Value::from(2))));
        assert_eq!(map.len(), 3);
        assert!(map.contains_key("e.f"));
    }

    #[test]
    fn extract_if_predicate_can_mutate_kept_values() {
        let mut map = extract_sample();

        let extracted: Vec<_> = map
            .extract_if(|_, value| {
                *value = Value::from(value.as_integer().unwrap() * 10);
                false
            })
            .collect();

        assert_eq!(extracted, vec![]);
        assert_eq!(map.get("d"), Some(&Value::from(30)));
    }

    #[test]
    fn search_and_position_match_binary_search() {
        for n in 0..=64 {
            let map: ObjectMap = (0..n)
                .map(|i| {
                    (
                        KeyString::from(format!("k{:03}", i * 2 + 1)),
                        Value::from(i64::from(i)),
                    )
                })
                .collect();

            // Check every present key and every gap before, between, and after keys.
            for probe in 0..=(n * 2 + 2) {
                let key = format!("k{probe:03}");
                let expected = map
                    .entries
                    .binary_search_by(|(k, _)| k.as_str().cmp(key.as_str()));
                assert_eq!(
                    map.search(&key),
                    expected,
                    "search mismatch at n={n}, key={key}"
                );
                assert_eq!(
                    map.position(&key),
                    expected.ok(),
                    "position mismatch at n={n}, key={key}"
                );
            }
        }
    }
}
