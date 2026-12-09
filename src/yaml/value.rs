//! The dynamic YAML value: what a document is read into when no Rust type
//! describes it, and what is edited before a document is written back.
//!
//! The model follows `serde_yaml` 0.9: integers are `u64` or negative `i64`,
//! every other number is an `f64`, mappings keep insertion order, and a local
//! tag wraps the value it is applied to.

use std::collections::HashMap;
use std::fmt;

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, VariantAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, Serializer};

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    Sequence(Vec<Value>),
    Mapping(Mapping),
    Tagged(Box<TaggedValue>),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Number(N);

#[derive(Clone, Copy, Debug)]
enum N {
    PosInt(u64),
    /// Always below zero.
    NegInt(i64),
    Float(f64),
}

impl Number {
    pub(crate) fn as_u64(&self) -> Option<u64> {
        match self.0 {
            N::PosInt(value) => Some(value),
            N::NegInt(_) | N::Float(_) => None,
        }
    }
}

impl PartialEq for Number {
    fn eq(&self, other: &Number) -> bool {
        match (self.0, other.0) {
            (N::PosInt(a), N::PosInt(b)) => a == b,
            (N::NegInt(a), N::NegInt(b)) => a == b,
            (N::Float(a), N::Float(b)) => (a.is_nan() && b.is_nan()) || a == b,
            _ => false,
        }
    }
}

impl fmt::Display for Number {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        match self.0 {
            N::PosInt(value) => write!(formatter, "{value}"),
            N::NegInt(value) => write!(formatter, "{value}"),
            N::Float(value) => formatter.write_str(&super::ser::float_text(value)),
        }
    }
}

impl From<u64> for Number {
    fn from(value: u64) -> Self {
        Number(N::PosInt(value))
    }
}

impl From<i64> for Number {
    fn from(value: i64) -> Self {
        match u64::try_from(value) {
            Ok(value) => Number(N::PosInt(value)),
            Err(_) => Number(N::NegInt(value)),
        }
    }
}

impl From<f64> for Number {
    fn from(value: f64) -> Self {
        Number(N::Float(value))
    }
}

impl From<usize> for Number {
    fn from(value: usize) -> Self {
        Number(N::PosInt(value as u64))
    }
}

impl Serialize for Number {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            N::PosInt(value) => serializer.serialize_u64(value),
            N::NegInt(value) => serializer.serialize_i64(value),
            N::Float(value) => serializer.serialize_f64(value),
        }
    }
}

/// A local tag. The leading `!` is not part of its identity.
#[derive(Clone)]
pub(crate) struct Tag {
    string: String,
}

impl Tag {
    pub(crate) fn new(string: impl Into<String>) -> Self {
        let string: String = string.into();
        assert!(!string.is_empty(), "empty YAML tag is not allowed");
        Tag { string }
    }
}

fn nobang(maybe_banged: &str) -> &str {
    match maybe_banged.strip_prefix('!') {
        Some("") | None => maybe_banged,
        Some(unbanged) => unbanged,
    }
}

impl PartialEq for Tag {
    fn eq(&self, other: &Tag) -> bool {
        nobang(&self.string) == nobang(&other.string)
    }
}

impl fmt::Display for Tag {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        write!(formatter, "!{}", nobang(&self.string))
    }
}

impl fmt::Debug for Tag {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TaggedValue {
    pub(crate) tag: Tag,
    pub(crate) value: Value,
}

/// The serializer recognizes a one-entry map whose key is displayed as `!`
/// followed by a name as a tagged value.
impl Serialize for TaggedValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        struct SerializeTag<'a>(&'a Tag);

        impl Serialize for SerializeTag<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self.0)
            }
        }

        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry(&SerializeTag(&self.tag), &self.value)?;
        map.end()
    }
}

/// A mapping in insertion order.
///
/// A small mapping is searched entry by entry. From [`INDEXED_FROM`] entries
/// on, the positions of scalar keys are also kept in hash tables, so that
/// reading a mapping of many keys (each key is looked up for a duplicate)
/// stays linear in its size. Keys that are sequences, mappings or tagged
/// values are still compared one by one.
#[derive(Clone, Default)]
pub(crate) struct Mapping {
    entries: Vec<(Value, Value)>,
    index: Option<Box<KeyIndex>>,
}

/// The number of entries from which a mapping keeps a [`KeyIndex`].
const INDEXED_FROM: usize = 16;

/// From each key of a mapping to its position in `entries`.
#[derive(Clone, Default)]
struct KeyIndex {
    strings: HashMap<String, usize>,
    scalars: HashMap<ScalarKey, usize>,
    /// The positions of the keys that are not scalars.
    others: Vec<usize>,
}

/// A null, boolean or number key, equal exactly when the values are.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ScalarKey {
    Null,
    Bool(bool),
    PosInt(u64),
    NegInt(i64),
    /// The bits of the float, one pattern for every NaN and one for zero.
    Float(u64),
}

enum KeyRef<'a> {
    String(&'a str),
    Scalar(ScalarKey),
    Other,
}

fn key_ref(key: &Value) -> KeyRef<'_> {
    match key {
        Value::String(string) => KeyRef::String(string),
        Value::Null => KeyRef::Scalar(ScalarKey::Null),
        Value::Bool(boolean) => KeyRef::Scalar(ScalarKey::Bool(*boolean)),
        Value::Number(Number(N::PosInt(value))) => KeyRef::Scalar(ScalarKey::PosInt(*value)),
        Value::Number(Number(N::NegInt(value))) => KeyRef::Scalar(ScalarKey::NegInt(*value)),
        Value::Number(Number(N::Float(value))) => {
            let value = if value.is_nan() {
                f64::NAN
            } else if *value == 0.0 {
                0.0
            } else {
                *value
            };
            KeyRef::Scalar(ScalarKey::Float(value.to_bits()))
        }
        Value::Sequence(_) | Value::Mapping(_) | Value::Tagged(_) => KeyRef::Other,
    }
}

impl KeyIndex {
    fn add(&mut self, key: &Value, position: usize) {
        match key_ref(key) {
            KeyRef::String(string) => {
                self.strings.insert(string.to_owned(), position);
            }
            KeyRef::Scalar(scalar) => {
                self.scalars.insert(scalar, position);
            }
            KeyRef::Other => self.others.push(position),
        }
    }

    fn forget(&mut self, key: &Value, position: usize) {
        match key_ref(key) {
            KeyRef::String(string) => {
                self.strings.remove(string);
            }
            KeyRef::Scalar(scalar) => {
                self.scalars.remove(&scalar);
            }
            KeyRef::Other => self.others.retain(|other| *other != position),
        }
    }

    /// Records that the entry at `from` is now at `to`.
    fn moved(&mut self, key: &Value, from: usize, to: usize) {
        self.forget(key, from);
        self.add(key, to);
    }
}

impl fmt::Debug for Mapping {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter
            .debug_struct("Mapping")
            .field("entries", &self.entries)
            .finish()
    }
}

impl Mapping {
    pub(crate) fn new() -> Self {
        Mapping::default()
    }

    /// Replaces the value of an existing key in place, or appends the entry.
    pub(crate) fn insert(&mut self, key: Value, value: Value) -> Option<Value> {
        match self.position(&key) {
            Some(index) => Some(std::mem::replace(&mut self.entries[index].1, value)),
            None => {
                self.push(key, value);
                None
            }
        }
    }

    pub(crate) fn contains_key<I: Index>(&self, index: I) -> bool {
        index.position_in(self).is_some()
    }

    pub(crate) fn get<I: Index>(&self, index: I) -> Option<&Value> {
        index
            .position_in(self)
            .map(|position| &self.entries[position].1)
    }

    pub(crate) fn get_mut<I: Index>(&mut self, index: I) -> Option<&mut Value> {
        index
            .position_in(self)
            .map(|position| &mut self.entries[position].1)
    }

    /// Removes an entry; the last entry takes its place.
    pub(crate) fn remove<I: Index>(&mut self, index: I) -> Option<Value> {
        let position = index.position_in(self)?;
        let (key, value) = self.entries.swap_remove(position);
        if let Some(index) = &mut self.index {
            index.forget(&key, position);
            if let Some((moved, _)) = self.entries.get(position) {
                index.moved(moved, self.entries.len(), position);
            }
        }
        Some(value)
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&Value, &Value)> {
        self.entries.iter().map(|(key, value)| (key, value))
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &Value> {
        self.entries.iter().map(|(key, _)| key)
    }

    /// Appends an entry whose key is not in the mapping.
    fn push(&mut self, key: Value, value: Value) {
        let position = self.entries.len();
        match &mut self.index {
            Some(index) => index.add(&key, position),
            None if position + 1 >= INDEXED_FROM => {
                let mut index = Box::<KeyIndex>::default();
                for (position, (existing, _)) in self.entries.iter().enumerate() {
                    index.add(existing, position);
                }
                index.add(&key, position);
                self.index = Some(index);
            }
            None => {}
        }
        self.entries.push((key, value));
    }

    fn position(&self, key: &Value) -> Option<usize> {
        let Some(index) = &self.index else {
            return self
                .entries
                .iter()
                .position(|(existing, _)| existing == key);
        };
        match key_ref(key) {
            KeyRef::String(string) => index.strings.get(string).copied(),
            KeyRef::Scalar(scalar) => index.scalars.get(&scalar).copied(),
            KeyRef::Other => index
                .others
                .iter()
                .copied()
                .find(|position| self.entries[*position].0 == *key),
        }
    }

    fn position_of_str(&self, key: &str) -> Option<usize> {
        match &self.index {
            Some(index) => index.strings.get(key).copied(),
            None => self.entries.iter().position(
                |(existing, _)| matches!(existing, Value::String(existing) if existing == key),
            ),
        }
    }

    fn entry_or_null(&mut self, key: Value) -> &mut Value {
        let position = match self.position(&key) {
            Some(position) => position,
            None => {
                self.push(key, Value::Null);
                self.entries.len() - 1
            }
        };
        &mut self.entries[position].1
    }
}

/// Two mappings are equal when they hold the same entries, in any order.
impl PartialEq for Mapping {
    fn eq(&self, other: &Mapping) -> bool {
        self.len() == other.len()
            && self
                .iter()
                .all(|(key, value)| other.get(key) == Some(value))
    }
}

impl Serialize for Mapping {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.len()))?;
        for (key, value) in self.iter() {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Mapping {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MappingVisitor;

        impl<'de> Visitor<'de> for MappingVisitor {
            type Value = Mapping;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a YAML mapping")
            }

            fn visit_unit<E: de::Error>(self) -> Result<Mapping, E> {
                Ok(Mapping::new())
            }

            fn visit_map<A: MapAccess<'de>>(self, mut data: A) -> Result<Mapping, A::Error> {
                let mut mapping = Mapping::new();
                while let Some(key) = data.next_key::<Value>()? {
                    if mapping.position(&key).is_some() {
                        return Err(de::Error::custom(DuplicateKey(&key)));
                    }
                    let value = data.next_value()?;
                    mapping.push(key, value);
                }
                Ok(mapping)
            }
        }

        deserializer.deserialize_map(MappingVisitor)
    }
}

struct DuplicateKey<'a>(&'a Value);

impl fmt::Display for DuplicateKey<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("duplicate entry ")?;
        match self.0 {
            Value::Null => formatter.write_str("with null key"),
            Value::Bool(boolean) => write!(formatter, "with key `{boolean}`"),
            Value::Number(number) => write!(formatter, "with key {number}"),
            Value::String(string) => write!(formatter, "with key {string:?}"),
            Value::Sequence(_) | Value::Mapping(_) | Value::Tagged(_) => {
                formatter.write_str("in YAML map")
            }
        }
    }
}

/// What a value or a mapping can be indexed by.
pub(crate) trait Index {
    fn position_in(&self, mapping: &Mapping) -> Option<usize>;
    fn index_into<'v>(&self, value: &'v Value) -> Option<&'v Value>;
    fn index_into_mut<'v>(&self, value: &'v mut Value) -> Option<&'v mut Value>;
    fn index_or_insert<'v>(&self, value: &'v mut Value) -> &'v mut Value;
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Sequence(_) => "sequence",
        Value::Mapping(_) => "mapping",
        Value::Tagged(_) => unreachable!("tags are looked through"),
    }
}

impl Index for usize {
    fn position_in(&self, mapping: &Mapping) -> Option<usize> {
        mapping.position(&Value::Number((*self).into()))
    }

    fn index_into<'v>(&self, value: &'v Value) -> Option<&'v Value> {
        match value.untag_ref() {
            Value::Sequence(items) => items.get(*self),
            Value::Mapping(mapping) => mapping.get(*self),
            _ => None,
        }
    }

    fn index_into_mut<'v>(&self, value: &'v mut Value) -> Option<&'v mut Value> {
        match value.untag_mut() {
            Value::Sequence(items) => items.get_mut(*self),
            Value::Mapping(mapping) => mapping.get_mut(*self),
            _ => None,
        }
    }

    fn index_or_insert<'v>(&self, value: &'v mut Value) -> &'v mut Value {
        match value.untag_mut() {
            Value::Sequence(items) => {
                let len = items.len();
                items.get_mut(*self).unwrap_or_else(|| {
                    panic!("cannot access index {self} of YAML sequence of length {len}")
                })
            }
            Value::Mapping(mapping) => mapping.entry_or_null(Value::Number((*self).into())),
            other => panic!("cannot access index {self} of YAML {}", kind(other)),
        }
    }
}

impl Index for str {
    fn position_in(&self, mapping: &Mapping) -> Option<usize> {
        mapping.position_of_str(self)
    }

    fn index_into<'v>(&self, value: &'v Value) -> Option<&'v Value> {
        match value.untag_ref() {
            Value::Mapping(mapping) => mapping.get(self),
            _ => None,
        }
    }

    fn index_into_mut<'v>(&self, value: &'v mut Value) -> Option<&'v mut Value> {
        match value.untag_mut() {
            Value::Mapping(mapping) => mapping.get_mut(self),
            _ => None,
        }
    }

    /// A null becomes a mapping; a tag on a null is not looked through.
    fn index_or_insert<'v>(&self, value: &'v mut Value) -> &'v mut Value {
        if let Value::Null = value {
            *value = Value::Mapping(Mapping::new());
        }
        match value.untag_mut() {
            Value::Mapping(mapping) => mapping.entry_or_null(Value::String(self.to_owned())),
            other => panic!("cannot access key {self:?} in YAML {}", kind(other)),
        }
    }
}

impl Index for Value {
    fn position_in(&self, mapping: &Mapping) -> Option<usize> {
        mapping.position(self)
    }

    fn index_into<'v>(&self, value: &'v Value) -> Option<&'v Value> {
        match value.untag_ref() {
            Value::Mapping(mapping) => mapping.get(self),
            _ => None,
        }
    }

    fn index_into_mut<'v>(&self, value: &'v mut Value) -> Option<&'v mut Value> {
        match value.untag_mut() {
            Value::Mapping(mapping) => mapping.get_mut(self),
            _ => None,
        }
    }

    fn index_or_insert<'v>(&self, value: &'v mut Value) -> &'v mut Value {
        if let Value::Null = value {
            *value = Value::Mapping(Mapping::new());
        }
        match value.untag_mut() {
            Value::Mapping(mapping) => mapping.entry_or_null(self.clone()),
            other => panic!("cannot access key {self:?} in YAML {}", kind(other)),
        }
    }
}

impl<T: ?Sized + Index> Index for &T {
    fn position_in(&self, mapping: &Mapping) -> Option<usize> {
        (**self).position_in(mapping)
    }

    fn index_into<'v>(&self, value: &'v Value) -> Option<&'v Value> {
        (**self).index_into(value)
    }

    fn index_into_mut<'v>(&self, value: &'v mut Value) -> Option<&'v mut Value> {
        (**self).index_into_mut(value)
    }

    fn index_or_insert<'v>(&self, value: &'v mut Value) -> &'v mut Value {
        (**self).index_or_insert(value)
    }
}

/// An absent key or index reads as null.
impl<I: Index> std::ops::Index<I> for Value {
    type Output = Value;

    fn index(&self, index: I) -> &Value {
        static NULL: Value = Value::Null;
        index.index_into(self).unwrap_or(&NULL)
    }
}

/// An absent key is inserted as null; indexing anything but a mapping by key
/// or a sequence by position panics.
impl<I: Index> std::ops::IndexMut<I> for Value {
    fn index_mut(&mut self, index: I) -> &mut Value {
        index.index_or_insert(self)
    }
}

impl Value {
    fn untag_ref(&self) -> &Value {
        let mut current = self;
        while let Value::Tagged(tagged) = current {
            current = &tagged.value;
        }
        current
    }

    fn untag_mut(&mut self) -> &mut Value {
        let mut current = self;
        while let Value::Tagged(tagged) = current {
            current = &mut tagged.value;
        }
        current
    }

    pub(crate) fn get<I: Index>(&self, index: I) -> Option<&Value> {
        index.index_into(self)
    }

    pub(crate) fn get_mut<I: Index>(&mut self, index: I) -> Option<&mut Value> {
        index.index_into_mut(self)
    }

    pub(crate) fn as_bool(&self) -> Option<bool> {
        match self.untag_ref() {
            Value::Bool(value) => Some(*value),
            _ => None,
        }
    }

    pub(crate) fn as_u64(&self) -> Option<u64> {
        match self.untag_ref() {
            Value::Number(number) => number.as_u64(),
            _ => None,
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match self.untag_ref() {
            Value::String(value) => Some(value),
            _ => None,
        }
    }

    pub(crate) fn as_sequence(&self) -> Option<&Vec<Value>> {
        match self.untag_ref() {
            Value::Sequence(items) => Some(items),
            _ => None,
        }
    }

    pub(crate) fn as_sequence_mut(&mut self) -> Option<&mut Vec<Value>> {
        match self.untag_mut() {
            Value::Sequence(items) => Some(items),
            _ => None,
        }
    }

    pub(crate) fn as_mapping(&self) -> Option<&Mapping> {
        match self.untag_ref() {
            Value::Mapping(mapping) => Some(mapping),
            _ => None,
        }
    }

    pub(crate) fn as_mapping_mut(&mut self) -> Option<&mut Mapping> {
        match self.untag_mut() {
            Value::Mapping(mapping) => Some(mapping),
            _ => None,
        }
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Value::String(value.to_owned())
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Value::String(value)
    }
}

impl From<u64> for Value {
    fn from(value: u64) -> Self {
        Value::Number(value.into())
    }
}

impl Serialize for Value {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Value::Null => serializer.serialize_unit(),
            Value::Bool(value) => serializer.serialize_bool(*value),
            Value::Number(number) => number.serialize(serializer),
            Value::String(value) => serializer.serialize_str(value),
            Value::Sequence(items) => items.serialize(serializer),
            Value::Mapping(mapping) => mapping.serialize(serializer),
            Value::Tagged(tagged) => tagged.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Value {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ValueVisitor;

        impl<'de> Visitor<'de> for ValueVisitor {
            type Value = Value;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("any YAML value")
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Value, E> {
                Ok(Value::Bool(value))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Value, E> {
                Ok(Value::Number(value.into()))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
                Ok(Value::Number(value.into()))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
                Ok(Value::Number(value.into()))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Value, E> {
                Ok(Value::String(value.to_owned()))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Value, E> {
                Ok(Value::String(value))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }

            fn visit_none<E: de::Error>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }

            fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
                Deserialize::deserialize(deserializer)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut data: A) -> Result<Value, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = data.next_element()? {
                    items.push(item);
                }
                Ok(Value::Sequence(items))
            }

            fn visit_map<A: MapAccess<'de>>(self, data: A) -> Result<Value, A::Error> {
                let mapping = Mapping::deserialize(de::value::MapAccessDeserializer::new(data))?;
                Ok(Value::Mapping(mapping))
            }

            fn visit_enum<A: de::EnumAccess<'de>>(self, data: A) -> Result<Value, A::Error> {
                let (tag, contents) = data.variant_seed(TagSeed)?;
                let value = contents.newtype_variant()?;
                Ok(Value::Tagged(Box::new(TaggedValue { tag, value })))
            }
        }

        deserializer.deserialize_any(ValueVisitor)
    }
}

struct TagSeed;

impl<'de> de::DeserializeSeed<'de> for TagSeed {
    type Value = Tag;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Tag, D::Error> {
        deserializer.deserialize_string(self)
    }
}

impl Visitor<'_> for TagSeed {
    type Value = Tag;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a YAML tag string")
    }

    fn visit_str<E: de::Error>(self, string: &str) -> Result<Tag, E> {
        if string.is_empty() {
            return Err(E::custom("empty YAML tag is not allowed"));
        }
        Ok(Tag::new(string))
    }
}
