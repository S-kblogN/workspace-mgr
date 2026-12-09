//! Serialization of any `Serialize` value to YAML text.
//!
//! This is the serializer of `serde_yaml` 0.9.34 (David Tolnay, MIT OR
//! Apache-2.0), kept rule for rule: `None` and `()` are `null`, a string that
//! would read back as something else is single-quoted, a string with a line
//! break is a literal block, an enum variant with content is a `!Variant`
//! tag, and a float is written in its shortest form that reads back the same.

use std::fmt::{self, Display};

use serde::ser::{self, Serialize};

use super::de::{Plain, plain_kind};
use super::emitter::{Emitter, Event, ScalarStyle};
use super::error::Error;

type Result<T> = std::result::Result<T, Error>;

pub(crate) fn to_string<T: ?Sized + Serialize>(value: &T) -> Result<String> {
    let mut serializer = Serializer {
        depth: 0,
        state: State::NothingInParticular,
        emitter: Emitter::new(),
    };
    value.serialize(&mut serializer)?;
    Ok(serializer.emitter.into_output())
}

/// A finite float as `ryu` prints it: the shortest digits that read back the
/// same, in decimal notation while the decimal point stays within
/// `decimal_limit` digits, with an exponent otherwise.
fn finite_text(scientific: &str, decimal_limit: i32, zeros_limit: i32) -> String {
    // `{:e}` gives `-d.ddde-x`; `d` alone when there is one digit.
    let (mantissa, exponent) = scientific.split_once('e').expect("an exponent");
    let (sign, mantissa) = match mantissa.strip_prefix('-') {
        Some(mantissa) => ("-", mantissa),
        None => ("", mantissa),
    };
    let digits: String = mantissa.chars().filter(|ch| *ch != '.').collect();
    let exponent: i32 = exponent.parse().expect("a decimal exponent");
    if digits == "0" {
        return format!("{sign}0.0");
    }
    let length = digits.len() as i32;
    // The value is 0.digits * 10^kk.
    let kk = exponent + 1;
    let k = kk - length;
    if 0 <= k && kk <= decimal_limit {
        format!("{sign}{digits}{}.0", "0".repeat(k as usize))
    } else if 0 < kk && kk <= decimal_limit {
        let (whole, fraction) = digits.split_at(kk as usize);
        format!("{sign}{whole}.{fraction}")
    } else if zeros_limit < kk && kk <= 0 {
        format!("{sign}0.{}{digits}", "0".repeat((-kk) as usize))
    } else if length == 1 {
        format!("{sign}{digits}e{}", kk - 1)
    } else {
        let (first, rest) = digits.split_at(1);
        format!("{sign}{first}.{rest}e{}", kk - 1)
    }
}

/// The shortest scientific form of a float as `ryu` chooses it.
///
/// `shortest` is Rust's shortest form that reads back the same and `exact`
/// the value's full decimal expansion, both as `{:e}` prints them. The two
/// libraries choose the same digits except when the value lies exactly
/// halfway between two candidates of the shortest length: Rust then rounds
/// away from zero and `ryu` to the even digit. `reads_back` tells whether a
/// text parses to the value.
fn ryu_scientific(shortest: String, exact: &str, reads_back: impl Fn(&str) -> bool) -> String {
    let digits_of = |text: &str| -> (String, i32) {
        let (mantissa, exponent) = text.split_once('e').expect("an exponent");
        let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
        (digits, exponent.parse().expect("a decimal exponent"))
    };
    let (short_digits, _) = digits_of(&shortest);
    let (exact_digits, exponent) = digits_of(exact);
    let exact_digits = exact_digits.trim_end_matches('0');
    let length = short_digits.len();
    if exact_digits.len() != length + 1 || !exact_digits.ends_with('5') {
        return shortest;
    }
    let down = &exact_digits[..length];
    if (down.as_bytes()[length - 1] - b'0') % 2 == 1 {
        // Rounding up gives the even digit, which is what Rust printed.
        return shortest;
    }
    let sign = if shortest.starts_with('-') { "-" } else { "" };
    let (first, rest) = down.split_at(1);
    let rest = rest.trim_end_matches('0');
    let candidate = if rest.is_empty() {
        format!("{sign}{first}e{exponent}")
    } else {
        format!("{sign}{first}.{rest}e{exponent}")
    };
    if reads_back(&candidate) {
        candidate
    } else {
        shortest
    }
}

pub(super) fn float_text(value: f64) -> String {
    if value.is_nan() {
        ".nan".to_owned()
    } else if value.is_infinite() {
        if value.is_sign_positive() {
            ".inf"
        } else {
            "-.inf"
        }
        .to_owned()
    } else {
        // An `f64` has at most 767 significant decimal digits.
        let scientific = ryu_scientific(format!("{value:e}"), &format!("{value:.770e}"), |text| {
            text.parse::<f64>().ok() == Some(value)
        });
        finite_text(&scientific, 16, -5)
    }
}

fn single_float_text(value: f32) -> String {
    if value.is_nan() {
        ".nan".to_owned()
    } else if value.is_infinite() {
        if value.is_sign_positive() {
            ".inf"
        } else {
            "-.inf"
        }
        .to_owned()
    } else {
        // An `f32` has at most 112 significant decimal digits.
        let scientific = ryu_scientific(format!("{value:e}"), &format!("{value:.115e}"), |text| {
            text.parse::<f32>().ok() == Some(value)
        });
        finite_text(&scientific, 13, -6)
    }
}

struct Serializer {
    /// How many values are open; a document starts and ends at zero.
    depth: usize,
    state: State,
    emitter: Emitter,
}

/// A map of one entry whose key is displayed as `!name` is a tagged value:
/// the tag is held back until the value it applies to is written.
enum State {
    NothingInParticular,
    CheckForTag,
    CheckForDuplicateTag,
    FoundTag(String),
    AlreadyTagged,
}

fn nested_enum() -> Error {
    Error::new("serializing nested enums in YAML is not supported yet")
}

impl Serializer {
    fn emit_scalar(&mut self, value: &str, style: ScalarStyle) -> Result<()> {
        self.flush_mapping_start()?;
        let tag = self.take_tag();
        self.value_start()?;
        self.emitter.emit(Event::Scalar {
            tag,
            value: value.to_owned(),
            style,
        })?;
        self.value_end()
    }

    fn emit_sequence_start(&mut self) -> Result<()> {
        self.flush_mapping_start()?;
        self.value_start()?;
        let tag = self.take_tag();
        self.emitter.emit(Event::SequenceStart { tag })
    }

    fn emit_sequence_end(&mut self) -> Result<()> {
        self.emitter.emit(Event::SequenceEnd)?;
        self.value_end()
    }

    fn emit_mapping_start(&mut self) -> Result<()> {
        self.flush_mapping_start()?;
        self.value_start()?;
        let tag = self.take_tag();
        self.emitter.emit(Event::MappingStart { tag })
    }

    fn emit_mapping_end(&mut self) -> Result<()> {
        self.emitter.emit(Event::MappingEnd)?;
        self.value_end()
    }

    fn value_start(&mut self) -> Result<()> {
        if self.depth == 0 {
            self.emitter.emit(Event::DocumentStart)?;
        }
        self.depth += 1;
        Ok(())
    }

    fn value_end(&mut self) -> Result<()> {
        self.depth -= 1;
        if self.depth == 0 {
            self.emitter.emit(Event::DocumentEnd)?;
        }
        Ok(())
    }

    fn take_tag(&mut self) -> Option<String> {
        let state = std::mem::replace(&mut self.state, State::NothingInParticular);
        if let State::FoundTag(mut tag) = state {
            if !tag.starts_with('!') {
                tag.insert(0, '!');
            }
            Some(tag)
        } else {
            self.state = state;
            None
        }
    }

    fn flush_mapping_start(&mut self) -> Result<()> {
        if let State::CheckForTag = self.state {
            self.state = State::NothingInParticular;
            self.emit_mapping_start()?;
        } else if let State::CheckForDuplicateTag = self.state {
            self.state = State::NothingInParticular;
        }
        Ok(())
    }

    fn start_variant(&mut self, variant: &'static str) -> Result<()> {
        if let State::FoundTag(_) = self.state {
            return Err(nested_enum());
        }
        self.state = State::FoundTag(variant.to_owned());
        Ok(())
    }
}

/// What `value` displays as, and whether that is `!` followed by one more
/// piece of text: a tag.
fn check_for_tag<T: ?Sized + Display>(value: &T) -> std::result::Result<String, String> {
    enum CheckForTag {
        Empty,
        Bang,
        Tag(String),
        NotTag(String),
    }

    impl fmt::Write for CheckForTag {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            if s.is_empty() {
                return Ok(());
            }
            match self {
                CheckForTag::Empty => {
                    if s == "!" {
                        *self = CheckForTag::Bang;
                    } else {
                        *self = CheckForTag::NotTag(s.to_owned());
                    }
                }
                CheckForTag::Bang => {
                    *self = CheckForTag::Tag(s.to_owned());
                }
                CheckForTag::Tag(string) => {
                    let mut string = std::mem::take(string);
                    string.push_str(s);
                    *self = CheckForTag::NotTag(string);
                }
                CheckForTag::NotTag(string) => {
                    string.push_str(s);
                }
            }
            Ok(())
        }
    }

    let mut check_for_tag = CheckForTag::Empty;
    fmt::write(&mut check_for_tag, format_args!("{value}")).unwrap();
    match check_for_tag {
        CheckForTag::Empty => Err(String::new()),
        CheckForTag::Bang => Err("!".to_owned()),
        CheckForTag::Tag(string) => Ok(string),
        CheckForTag::NotTag(string) => Err(string),
    }
}

macro_rules! serialize_integers {
    ($($method:ident: $type:ty,)*) => {
        $(
            fn $method(self, v: $type) -> Result<()> {
                self.emit_scalar(&v.to_string(), ScalarStyle::Plain)
            }
        )*
    };
}

impl ser::Serializer for &mut Serializer {
    type Ok = ();
    type Error = Error;

    type SerializeSeq = Self;
    type SerializeTuple = Self;
    type SerializeTupleStruct = Self;
    type SerializeTupleVariant = Self;
    type SerializeMap = Self;
    type SerializeStruct = Self;
    type SerializeStructVariant = Self;

    fn serialize_bool(self, v: bool) -> Result<()> {
        self.emit_scalar(if v { "true" } else { "false" }, ScalarStyle::Plain)
    }

    serialize_integers! {
        serialize_i8: i8,
        serialize_i16: i16,
        serialize_i32: i32,
        serialize_i64: i64,
        serialize_i128: i128,
        serialize_u8: u8,
        serialize_u16: u16,
        serialize_u32: u32,
        serialize_u64: u64,
        serialize_u128: u128,
    }

    fn serialize_f32(self, v: f32) -> Result<()> {
        self.emit_scalar(&single_float_text(v), ScalarStyle::Plain)
    }

    fn serialize_f64(self, v: f64) -> Result<()> {
        self.emit_scalar(&float_text(v), ScalarStyle::Plain)
    }

    fn serialize_char(self, value: char) -> Result<()> {
        self.emit_scalar(value.encode_utf8(&mut [0u8; 4]), ScalarStyle::SingleQuoted)
    }

    fn serialize_str(self, value: &str) -> Result<()> {
        let style = if value.contains('\n') {
            ScalarStyle::Literal
        } else if plain_kind(value) == Plain::String {
            ScalarStyle::Any
        } else {
            ScalarStyle::SingleQuoted
        };
        self.emit_scalar(value, style)
    }

    fn serialize_bytes(self, _value: &[u8]) -> Result<()> {
        Err(Error::bytes_unsupported())
    }

    fn serialize_unit(self) -> Result<()> {
        self.emit_scalar("null", ScalarStyle::Plain)
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<()> {
        self.serialize_unit()
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> Result<()> {
        self.serialize_str(variant)
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<()> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<()> {
        self.start_variant(variant)?;
        value.serialize(&mut *self)
    }

    fn serialize_none(self) -> Result<()> {
        self.serialize_unit()
    }

    fn serialize_some<V: ?Sized + Serialize>(self, value: &V) -> Result<()> {
        value.serialize(self)
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Self> {
        self.emit_sequence_start()?;
        Ok(self)
    }

    fn serialize_tuple(self, _len: usize) -> Result<Self> {
        self.emit_sequence_start()?;
        Ok(self)
    }

    fn serialize_tuple_struct(self, _name: &'static str, _len: usize) -> Result<Self> {
        self.emit_sequence_start()?;
        Ok(self)
    }

    fn serialize_tuple_variant(
        self,
        _enm: &'static str,
        _idx: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self> {
        self.start_variant(variant)?;
        self.emit_sequence_start()?;
        Ok(self)
    }

    fn serialize_map(self, len: Option<usize>) -> Result<Self> {
        if len == Some(1) {
            self.state = if let State::FoundTag(_) = self.state {
                self.emit_mapping_start()?;
                State::CheckForDuplicateTag
            } else {
                State::CheckForTag
            };
        } else {
            self.emit_mapping_start()?;
        }
        Ok(self)
    }

    fn serialize_struct(self, _name: &'static str, _len: usize) -> Result<Self> {
        self.emit_mapping_start()?;
        Ok(self)
    }

    fn serialize_struct_variant(
        self,
        _enm: &'static str,
        _idx: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self> {
        self.start_variant(variant)?;
        self.emit_mapping_start()?;
        Ok(self)
    }

    fn collect_str<T: ?Sized + Display>(self, value: &T) -> Result<()> {
        let string = if let State::CheckForTag | State::CheckForDuplicateTag = self.state {
            match check_for_tag(value) {
                Err(string) => string,
                Ok(tag) => {
                    return if let State::CheckForDuplicateTag = self.state {
                        Err(nested_enum())
                    } else {
                        self.state = State::FoundTag(tag);
                        Ok(())
                    };
                }
            }
        } else {
            value.to_string()
        };
        self.serialize_str(&string)
    }
}

impl ser::SerializeSeq for &mut Serializer {
    type Ok = ();
    type Error = Error;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, elem: &T) -> Result<()> {
        elem.serialize(&mut **self)
    }

    fn end(self) -> Result<()> {
        self.emit_sequence_end()
    }
}

impl ser::SerializeTuple for &mut Serializer {
    type Ok = ();
    type Error = Error;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, elem: &T) -> Result<()> {
        elem.serialize(&mut **self)
    }

    fn end(self) -> Result<()> {
        self.emit_sequence_end()
    }
}

impl ser::SerializeTupleStruct for &mut Serializer {
    type Ok = ();
    type Error = Error;

    fn serialize_field<V: ?Sized + Serialize>(&mut self, value: &V) -> Result<()> {
        value.serialize(&mut **self)
    }

    fn end(self) -> Result<()> {
        self.emit_sequence_end()
    }
}

impl ser::SerializeTupleVariant for &mut Serializer {
    type Ok = ();
    type Error = Error;

    fn serialize_field<V: ?Sized + Serialize>(&mut self, v: &V) -> Result<()> {
        v.serialize(&mut **self)
    }

    fn end(self) -> Result<()> {
        self.emit_sequence_end()
    }
}

impl ser::SerializeMap for &mut Serializer {
    type Ok = ();
    type Error = Error;

    fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<()> {
        self.flush_mapping_start()?;
        key.serialize(&mut **self)
    }

    fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<()> {
        value.serialize(&mut **self)
    }

    fn serialize_entry<K: ?Sized + Serialize, V: ?Sized + Serialize>(
        &mut self,
        key: &K,
        value: &V,
    ) -> Result<()> {
        key.serialize(&mut **self)?;
        let tagged = matches!(self.state, State::FoundTag(_));
        value.serialize(&mut **self)?;
        if tagged {
            self.state = State::AlreadyTagged;
        }
        Ok(())
    }

    fn end(self) -> Result<()> {
        if let State::CheckForTag = self.state {
            self.emit_mapping_start()?;
        }
        if !matches!(self.state, State::AlreadyTagged) {
            self.emit_mapping_end()?;
        }
        self.state = State::NothingInParticular;
        Ok(())
    }
}

impl ser::SerializeStruct for &mut Serializer {
    type Ok = ();
    type Error = Error;

    fn serialize_field<V: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &V,
    ) -> Result<()> {
        ser::Serializer::serialize_str(&mut **self, key)?;
        value.serialize(&mut **self)
    }

    fn end(self) -> Result<()> {
        self.emit_mapping_end()
    }
}

impl ser::SerializeStructVariant for &mut Serializer {
    type Ok = ();
    type Error = Error;

    fn serialize_field<V: ?Sized + Serialize>(&mut self, field: &'static str, v: &V) -> Result<()> {
        ser::Serializer::serialize_str(&mut **self, field)?;
        v.serialize(&mut **self)
    }

    fn end(self) -> Result<()> {
        self.emit_mapping_end()
    }
}
