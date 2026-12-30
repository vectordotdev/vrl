use crate::path::PathPrefix;
use crate::value::{Kind, Value};
use std::collections::HashMap;
use std::sync::Arc;

use super::{TypeDef, parser::ast::Ident, type_def::Details, value::Collection};

#[derive(Debug, Clone)]
pub struct TypeInfo {
    pub state: TypeState,
    pub result: TypeDef,
}

impl TypeInfo {
    #[must_use]
    pub fn new(state: impl Into<TypeState>, result: TypeDef) -> Self {
        Self {
            state: state.into(),
            result,
        }
    }

    #[must_use]
    pub fn map_result(self, f: impl FnOnce(TypeDef) -> TypeDef) -> Self {
        Self {
            state: self.state,
            result: f(self.result),
        }
    }
}

impl From<&TypeState> for TypeState {
    fn from(state: &TypeState) -> Self {
        state.clone()
    }
}

#[allow(clippy::module_name_repetitions)]
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TypeState {
    pub local: LocalEnv,
    pub external: ExternalEnv,
}

impl TypeState {
    #[must_use]
    pub fn merge(self, other: Self) -> Self {
        Self {
            local: self.local.merge(other.local),
            external: self.external.merge(other.external),
        }
    }
}

/// Local environment, limited to a given scope.
#[derive(Debug, Default, Clone)]
pub struct LocalEnv {
    pub(crate) bindings: HashMap<Ident, Details>,

    /// Runtime slot of every variable name known so far, indexed by slot.
    ///
    /// Carried here so a program compiled from this state (e.g. the next REPL
    /// line) keeps the numbering of the previous one.
    pub(crate) slot_names: Arc<[Ident]>,
}

// `slot_names` is compiler bookkeeping carried between programs, not type
// information: two environments with the same bindings are equal.
impl PartialEq for LocalEnv {
    fn eq(&self, other: &Self) -> bool {
        self.bindings == other.bindings
    }
}

impl LocalEnv {
    pub(crate) fn variable_idents(&self) -> impl Iterator<Item = &Ident> + '_ {
        self.bindings.keys()
    }

    pub(crate) fn variable(&self, ident: &Ident) -> Option<&Details> {
        self.bindings.get(ident)
    }

    pub(crate) fn insert_variable(&mut self, ident: Ident, details: Details) {
        self.bindings.insert(ident, details);
    }

    pub(crate) fn remove_variable(&mut self, ident: &Ident) -> Option<Details> {
        self.bindings.remove(ident)
    }

    /// Any state the child scope modified that was part of the parent is copied to the parent scope
    pub(crate) fn apply_child_scope(mut self, child: Self) -> Self {
        for (ident, child_details) in child.bindings {
            if let Some(self_details) = self.bindings.get_mut(&ident) {
                *self_details = child_details;
            }
        }

        self
    }

    /// Merges two local envs together. This is useful in cases such as if statements
    /// where different `LocalEnv`'s can be created, and the result is decided at runtime.
    /// The compile-time type must be the union of the options.
    pub(crate) fn merge(mut self, other: Self) -> Self {
        for (ident, other_details) in other.bindings {
            if let Some(self_details) = self.bindings.get_mut(&ident) {
                *self_details = self_details.clone().merge(other_details);
            } else {
                self.bindings.insert(ident, other_details);
            }
        }
        self
    }
}

/// A lexical scope within the program.
#[derive(Debug, Clone, PartialEq)]
pub struct ExternalEnv {
    /// The external target of the program.
    target: Details,

    /// The type of metadata
    metadata: Kind,
}

impl Default for ExternalEnv {
    fn default() -> Self {
        Self::new_with_kind(
            Kind::object(Collection::any()),
            Kind::object(Collection::any()),
        )
    }
}

impl ExternalEnv {
    #[must_use]
    pub fn merge(self, other: Self) -> Self {
        Self {
            target: self.target.merge(other.target),
            metadata: self.metadata.union(other.metadata),
        }
    }

    /// Creates a new external environment that starts with an initial given
    /// [`Kind`].
    #[must_use]
    pub fn new_with_kind(target: Kind, metadata: Kind) -> Self {
        Self {
            target: Details {
                type_def: target.into(),
                value: None,
            },
            metadata,
        }
    }

    pub(crate) fn target(&self) -> &Details {
        &self.target
    }

    pub fn target_kind(&self) -> &Kind {
        self.target().type_def.kind()
    }

    pub fn kind(&self, prefix: PathPrefix) -> Kind {
        match prefix {
            PathPrefix::Event => self.target_kind(),
            PathPrefix::Metadata => self.metadata_kind(),
        }
        .clone()
    }

    pub fn metadata_kind(&self) -> &Kind {
        &self.metadata
    }

    pub(crate) fn update_target(&mut self, details: Details) {
        self.target = details;
    }

    pub fn update_metadata(&mut self, kind: Kind) {
        self.metadata = kind;
    }
}

/// The state used at runtime to track changes as they happen.
///
/// Variables are stored in a vector indexed by the slot the compiler assigned
/// to each variable name (see `Program::slot_names`), so compiled expressions
/// read and write them without hashing. A name to slot map is kept for callers
/// that only know the variable name (embedders, tests, closures built outside
/// the compiler).
#[allow(clippy::module_name_repetitions)]
#[derive(Debug, Default)]
pub struct RuntimeState {
    /// The [`Value`] stored in each slot.
    ///
    /// `None` means the variable is unset, which differs from being set to
    /// `null`: closures restore outer variables to exactly this state.
    values: Vec<Option<Value>>,

    /// The variable name of each slot. Empty for placeholder slots, created
    /// when a slot is written before any name was attached to it. They never
    /// hold a value.
    names: Vec<Ident>,

    /// The slot of each variable name.
    slots: HashMap<Ident, usize>,

    /// The slot table of the last program this state was synced with, to skip
    /// syncing again when running the same program.
    synced: Option<Arc<[Ident]>>,
}

impl RuntimeState {
    /// Returns `true` if no variable is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.iter().all(Option::is_none)
    }

    /// Unsets every variable, keeping the slots (and their allocation) for the
    /// next run.
    pub fn clear(&mut self) {
        self.values.fill(None);
    }

    /// Adopts the slot numbering of a program before running it.
    pub(crate) fn sync_slots(&mut self, slot_names: &Arc<[Ident]>) {
        // Same program as the previous run: nothing to do. This is the common
        // case, one program run on every event.
        if self
            .synced
            .as_ref()
            .is_some_and(|synced| Arc::ptr_eq(synced, slot_names))
        {
            return;
        }

        let is_prefix = self.names.len() <= slot_names.len()
            && self
                .names
                .iter()
                .zip(slot_names.iter())
                .all(|(a, b)| a == b);

        if is_prefix {
            // The program extends the current numbering, e.g. the next REPL
            // line, compiled from the previous line's type state. Existing
            // values stay where they are, new slots start unset.
            for ident in &slot_names[self.names.len()..] {
                self.push(ident.clone(), None);
            }
        } else {
            // Unrelated numbering, e.g. a state reused for another program,
            // or filled by name before the first run. Move set values to the
            // program's slots by name, and keep set variables the program
            // doesn't know after them so they stay readable by name. Unset
            // ones are dropped, so the table doesn't grow with every program.
            let mut old: HashMap<Ident, Value> = self
                .names
                .drain(..)
                .zip(self.values.drain(..))
                .filter_map(|(ident, value)| Some((ident, value?)))
                .collect();
            self.slots.clear();
            for ident in slot_names.iter() {
                let value = old.remove(ident);
                self.push(ident.clone(), value);
            }
            for (ident, value) in old {
                self.push(ident, Some(value));
            }
        }

        self.synced = Some(Arc::clone(slot_names));
    }

    /// Adds a slot for `ident` after the existing ones.
    fn push(&mut self, ident: Ident, value: Option<Value>) -> usize {
        let slot = self.names.len();
        self.slots.insert(ident.clone(), slot);
        self.names.push(ident);
        self.values.push(value);
        slot
    }

    fn slot_of(&self, ident: &Ident) -> Option<usize> {
        self.slots.get(ident).copied()
    }

    fn slot_or_insert(&mut self, ident: &Ident) -> usize {
        match self.slot_of(ident) {
            Some(slot) => slot,
            None => self.push(ident.clone(), None),
        }
    }

    /// Makes sure `slot` exists and is named `ident` before writing to it.
    ///
    /// After a program sync this is a bounds check. Without one (a state used
    /// directly, e.g. in unit tests), the slot is created on first write,
    /// with placeholder slots filling any gap before it.
    #[inline]
    fn ensure_slot(&mut self, slot: usize, ident: &Ident) {
        if slot >= self.names.len() || self.names[slot].is_empty() {
            self.claim_slot(slot, ident);
        }
        debug_assert_eq!(&self.names[slot], ident, "slot {slot} name mismatch");
    }

    #[cold]
    fn claim_slot(&mut self, slot: usize, ident: &Ident) {
        if slot >= self.names.len() {
            self.names.resize(slot + 1, Ident::new(""));
            self.values.resize(slot + 1, None);
        }
        self.names[slot] = ident.clone();
        self.slots.insert(ident.clone(), slot);
    }

    // ---- slot access, used by compiled expressions ----
    //
    // `ident` is the name the compiler attached to `slot`. It's only used to
    // check, in debug builds, that the state was synced with the program.

    /// Returns the value of the variable in `slot`, `None` if unset.
    #[inline]
    #[must_use]
    pub(crate) fn slot(&self, slot: usize, ident: &Ident) -> Option<&Value> {
        debug_assert!(
            self.names
                .get(slot)
                .is_none_or(|name| name.is_empty() || name == ident),
            "slot {slot} name mismatch"
        );
        self.values.get(slot).and_then(Option::as_ref)
    }

    /// Returns the value of the variable in `slot` mutably, `None` if unset.
    #[inline]
    pub(crate) fn slot_mut(&mut self, slot: usize, ident: &Ident) -> Option<&mut Value> {
        debug_assert!(
            self.names
                .get(slot)
                .is_none_or(|name| name.is_empty() || name == ident),
            "slot {slot} name mismatch"
        );
        self.values.get_mut(slot).and_then(Option::as_mut)
    }

    /// Sets the variable in `slot`.
    #[inline]
    pub(crate) fn set_slot(&mut self, slot: usize, ident: &Ident, value: Value) {
        self.ensure_slot(slot, ident);
        self.values[slot] = Some(value);
    }

    /// Replaces the content of `slot` (`None` unsets it), returning the
    /// previous one.
    #[inline]
    pub(crate) fn replace_slot(
        &mut self,
        slot: usize,
        ident: &Ident,
        value: Option<Value>,
    ) -> Option<Value> {
        self.ensure_slot(slot, ident);
        std::mem::replace(&mut self.values[slot], value)
    }

    // ---- name access, one hash lookup to find the slot ----

    /// Returns the value of a variable, `None` if unset.
    #[must_use]
    pub fn variable(&self, ident: &Ident) -> Option<&Value> {
        self.slot_of(ident)
            .and_then(|slot| self.values[slot].as_ref())
    }

    /// Returns the value of a variable mutably, `None` if unset.
    pub fn variable_mut(&mut self, ident: &Ident) -> Option<&mut Value> {
        self.slot_of(ident)
            .and_then(|slot| self.values[slot].as_mut())
    }

    /// Sets a variable, adding a slot for it if needed.
    #[cfg(test)]
    pub(crate) fn insert_variable(&mut self, ident: Ident, value: Value) {
        match self.slot_of(&ident) {
            Some(slot) => self.values[slot] = Some(value),
            None => {
                self.push(ident, Some(value));
            }
        }
    }

    /// Unsets a variable, returning its value.
    pub(crate) fn remove_variable(&mut self, ident: &Ident) -> Option<Value> {
        self.slot_of(ident)
            .and_then(|slot| self.values[slot].take())
    }

    /// Sets a variable, returning its previous value.
    pub(crate) fn swap_variable(&mut self, ident: &Ident, value: Value) -> Option<Value> {
        let slot = self.slot_or_insert(ident);
        self.values[slot].replace(value)
    }

    /// Sets a variable, adding a slot for it if needed.
    pub(crate) fn set_or_insert_variable(&mut self, ident: &Ident, value: Value) {
        let slot = self.slot_or_insert(ident);
        self.values[slot] = Some(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ident(name: &str) -> Ident {
        Ident::new(name)
    }

    fn names(names: &[&str]) -> Arc<[Ident]> {
        names.iter().map(|name| ident(name)).collect()
    }

    #[test]
    fn sync_with_same_table_is_a_noop() {
        let table = names(&["a", "b"]);
        let mut state = RuntimeState::default();
        state.sync_slots(&table);
        state.set_slot(1, &ident("b"), Value::from(2));

        state.sync_slots(&table);

        assert_eq!(state.slot(1, &ident("b")), Some(&Value::from(2)));
        assert_eq!(state.names, table.to_vec());
    }

    #[test]
    fn sync_with_extended_table_keeps_values_in_place() {
        let mut state = RuntimeState::default();
        state.sync_slots(&names(&["a"]));
        state.set_slot(0, &ident("a"), Value::from(1));

        state.sync_slots(&names(&["a", "b"]));

        assert_eq!(state.slot(0, &ident("a")), Some(&Value::from(1)));
        assert_eq!(state.slot(1, &ident("b")), None);
        assert_eq!(state.variable(&ident("b")), None);
        state.set_slot(1, &ident("b"), Value::from(2));
        assert_eq!(state.variable(&ident("b")), Some(&Value::from(2)));
    }

    #[test]
    fn sync_with_other_table_moves_values_by_name() {
        let mut state = RuntimeState::default();
        state.sync_slots(&names(&["a", "b", "c"]));
        state.set_slot(0, &ident("a"), Value::from(1));
        state.set_slot(2, &ident("c"), Value::from(3));

        state.sync_slots(&names(&["c", "d"]));

        assert_eq!(state.slot(0, &ident("c")), Some(&Value::from(3)));
        assert_eq!(state.slot(1, &ident("d")), None);
        // Names unknown to the program stay readable by name.
        assert_eq!(state.variable(&ident("a")), Some(&Value::from(1)));
        assert_eq!(state.variable(&ident("b")), None);
    }

    #[test]
    fn sync_with_other_table_drops_unset_variables() {
        let mut state = RuntimeState::default();
        for name in ["a", "b", "c"] {
            state.sync_slots(&names(&[name]));
            state.set_slot(0, &ident(name), Value::from(1));
            state.clear();
        }

        assert_eq!(state.names, vec![ident("c")]);
    }

    #[test]
    fn sync_after_name_access_moves_values_by_name() {
        let mut state = RuntimeState::default();
        state.insert_variable(ident("b"), Value::from(2));

        state.sync_slots(&names(&["a", "b"]));

        assert_eq!(state.slot(1, &ident("b")), Some(&Value::from(2)));
        assert_eq!(state.slot(0, &ident("a")), None);
    }

    #[test]
    fn sync_drops_placeholder_slots() {
        let mut state = RuntimeState::default();
        state.set_slot(2, &ident("c"), Value::from(3));

        state.sync_slots(&names(&["c"]));

        assert_eq!(state.names, vec![ident("c")]);
        assert_eq!(state.slot(0, &ident("c")), Some(&Value::from(3)));
    }

    #[test]
    fn slot_write_without_sync_creates_the_slot() {
        let mut state = RuntimeState::default();
        state.set_slot(2, &ident("c"), Value::from(3));
        // A placeholder slot is claimed by the first name written to it.
        state.set_slot(0, &ident("a"), Value::from(1));

        assert_eq!(state.variable(&ident("c")), Some(&Value::from(3)));
        assert_eq!(state.variable(&ident("a")), Some(&Value::from(1)));
        assert_eq!(state.slot(1, &ident("b")), None);
    }

    #[test]
    fn clear_unsets_every_variable_and_keeps_slots() {
        let mut state = RuntimeState::default();
        assert!(state.is_empty());
        state.sync_slots(&names(&["a", "b"]));
        assert!(state.is_empty());
        state.set_slot(1, &ident("b"), Value::from(2));
        assert!(!state.is_empty());

        state.clear();

        assert!(state.is_empty());
        assert_eq!(state.variable(&ident("b")), None);
        assert_eq!(state.names.len(), 2);
    }

    #[test]
    fn name_and_slot_access_see_the_same_values() {
        let mut state = RuntimeState::default();
        state.sync_slots(&names(&["a", "b"]));

        state.set_slot(0, &ident("a"), Value::from(1));
        assert_eq!(state.variable(&ident("a")), Some(&Value::from(1)));

        state.set_or_insert_variable(&ident("b"), Value::from(2));
        assert_eq!(state.slot(1, &ident("b")), Some(&Value::from(2)));

        *state.variable_mut(&ident("a")).unwrap() = Value::from(10);
        assert_eq!(state.slot(0, &ident("a")), Some(&Value::from(10)));

        *state.slot_mut(1, &ident("b")).unwrap() = Value::from(20);
        assert_eq!(state.variable(&ident("b")), Some(&Value::from(20)));

        assert_eq!(
            state.swap_variable(&ident("a"), Value::from(100)),
            Some(Value::from(10))
        );
        assert_eq!(state.remove_variable(&ident("b")), Some(Value::from(20)));
        assert_eq!(state.slot(1, &ident("b")), None);
    }

    #[test]
    fn unset_differs_from_null() {
        let mut state = RuntimeState::default();
        state.sync_slots(&names(&["a"]));
        assert_eq!(state.slot(0, &ident("a")), None);

        state.set_slot(0, &ident("a"), Value::Null);
        assert_eq!(state.slot(0, &ident("a")), Some(&Value::Null));
        assert!(!state.is_empty());

        assert_eq!(state.replace_slot(0, &ident("a"), None), Some(Value::Null));
        assert_eq!(state.slot(0, &ident("a")), None);
        assert!(state.is_empty());
    }
}
