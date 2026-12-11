//! YAML reading and writing, through the `serde-saphyr` library.
//!
//! Typed documents are read into serde structs. Legacy pointers that are
//! inspected or edited in place are read into [`Value`], which keeps unknown
//! keys and the order of keys.
use std::fmt;

use serde::de::{DeserializeOwned, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub(crate) type Error = serde_saphyr::Error;

/// Reads one YAML document with the scalar rules of YAML 1.2 that earlier
/// releases applied: only `true` and `false` are booleans, an integer with a
/// leading zero or an underscore is a string, a string field takes any scalar
/// as its text, and `<<` is an ordinary key.
pub(crate) fn from_str<T: DeserializeOwned>(raw: &str) -> Result<T, Error> {
    let mut raw = std::borrow::Cow::Borrowed(raw);
    // Each pass quotes one such number; a document made of them is refused.
    for _ in 0..64 {
        match serde_saphyr::from_str_with_options(&raw, read_options()) {
            Err(Error::NonFiniteFloat { value, location }) => {
                // Earlier releases wrote a string such as the checksum
                // `1234567890123456e789012345678901` without quotes and read
                // it back as a string. Quote it in the text and read again.
                let Some(range) = overflowing_number(&raw, &value, &location) else {
                    return Err(Error::NonFiniteFloat { value, location });
                };
                raw.to_mut().replace_range(range, &format!("'{value}'"));
            }
            result => return result,
        }
    }
    serde_saphyr::from_str_with_options(&raw, read_options())
}

/// Where in `raw` the plain scalar `value` stands, when it is a number too
/// large for a float rather than `.inf` or `.nan`.
fn overflowing_number(
    raw: &str,
    value: &str,
    location: &serde_saphyr::Location,
) -> Option<std::ops::Range<usize>> {
    let start = usize::try_from(location.span().byte_offset()?).ok()?;
    let range = start..start.checked_add(value.len())?;
    let digits = value.trim_start_matches(['+', '-']);
    (digits.starts_with(|first: char| first.is_ascii_digit())
        && raw.get(range.clone()) == Some(value))
    .then_some(range)
}

fn read_options() -> serde_saphyr::Options {
    serde_saphyr::options! {
        // A directory pointer lists every file, so the size limits meant for
        // small configuration files do not apply. The input is already in
        // memory; nesting depth and alias expansion stay limited.
        budget: serde_saphyr::budget! {
            max_events: usize::MAX,
            max_nodes: usize::MAX,
            max_total_scalar_bytes: usize::MAX,
        },
        strict_booleans: true,
        leading_zero_numbers_as_strings: true,
        allow_numeric_underscores: false,
        lowercase_radix_prefixes_only: true,
        null_as_string: true,
        ignore_binary_tag_for_string: true,
        merge_keys: serde_saphyr::options::MergeKeyPolicy::AsOrdinary,
        // `.inf` and `.nan` are refused where any value is accepted: no
        // pointer has them, and a checksum must never be rewritten as one.
        non_finite_float_policy: serde_saphyr::options::NonFiniteFloatPolicy::Reject,
        reject_tagged_field_names: false,
        // One-line messages: they are embedded in this program's own errors.
        with_snippet: false,
    }
}

/// Writes one YAML document for a file. A string that a YAML 1.1 or 1.2
/// reader would take for a boolean, a number or null is quoted, and a string
/// with a line break is written on one line with escapes.
pub(crate) fn to_string<T: Serialize>(value: &T) -> Result<String, serde_saphyr::ser::Error> {
    let options = serde_saphyr::ser_options! { prefer_block_scalars: false };
    serde_saphyr::to_string_with_options(value, options)
}

/// Writes one YAML document for a person to read: as [`to_string`], except
/// that a string with line breaks is written as a block of lines.
pub(crate) fn to_report<T: Serialize>(value: &T) -> Result<String, serde_saphyr::ser::Error> {
    let options = serde_saphyr::ser_options! { folded_wrap_chars: usize::MAX };
    serde_saphyr::to_string_with_options(value, options)
}

/// A YAML document of any shape.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    Null,
    Bool(bool),
    Unsigned(u64),
    Signed(i64),
    Float(f64),
    String(String),
    Sequence(Vec<Value>),
    /// Entries in document order.
    Mapping(Vec<(Value, Value)>),
}

static NULL: Value = Value::Null;

impl Value {
    pub(crate) fn get(&self, key: &str) -> Option<&Value> {
        self.as_mapping()?
            .iter()
            .find(|(name, _)| name.as_str() == Some(key))
            .map(|(_, value)| value)
    }

    pub(crate) fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        self.as_mapping_mut()?
            .iter_mut()
            .find(|(name, _)| name.as_str() == Some(key))
            .map(|(_, value)| value)
    }

    /// The value under `key`, added as null when the key is absent. A null
    /// becomes a mapping; any other value that is not a mapping gives `None`.
    pub(crate) fn entry(&mut self, key: &str) -> Option<&mut Value> {
        if matches!(self, Value::Null) {
            *self = Value::Mapping(Vec::new());
        }
        let entries = self.as_mapping_mut()?;
        let position = entries
            .iter()
            .position(|(name, _)| name.as_str() == Some(key))
            .unwrap_or_else(|| {
                entries.push((Value::String(key.to_owned()), Value::Null));
                entries.len() - 1
            });
        Some(&mut entries[position].1)
    }

    /// The keys of a mapping, in document order; nothing for another value.
    pub(crate) fn keys(&self) -> impl Iterator<Item = &Value> {
        self.as_mapping()
            .into_iter()
            .flatten()
            .map(|(name, _)| name)
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(text) => Some(text),
            _ => None,
        }
    }

    pub(crate) fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(value) => Some(*value),
            _ => None,
        }
    }

    pub(crate) fn as_u64(&self) -> Option<u64> {
        match self {
            Value::Unsigned(value) => Some(*value),
            _ => None,
        }
    }

    /// The text of a number, for a field that is a string in principle but
    /// was written without quotes.
    pub(crate) fn number_text(&self) -> Option<String> {
        match self {
            Value::Unsigned(value) => Some(value.to_string()),
            Value::Signed(value) => Some(value.to_string()),
            Value::Float(value) => Some(format!("{value:?}")),
            _ => None,
        }
    }

    pub(crate) fn as_sequence(&self) -> Option<&Vec<Value>> {
        match self {
            Value::Sequence(items) => Some(items),
            _ => None,
        }
    }

    pub(crate) fn as_sequence_mut(&mut self) -> Option<&mut Vec<Value>> {
        match self {
            Value::Sequence(items) => Some(items),
            _ => None,
        }
    }

    pub(crate) fn as_mapping(&self) -> Option<&Vec<(Value, Value)>> {
        match self {
            Value::Mapping(entries) => Some(entries),
            _ => None,
        }
    }

    pub(crate) fn as_mapping_mut(&mut self) -> Option<&mut Vec<(Value, Value)>> {
        match self {
            Value::Mapping(entries) => Some(entries),
            _ => None,
        }
    }
}

/// `value["key"]` is null when the key is absent or the value is not a mapping.
impl std::ops::Index<&str> for Value {
    type Output = Value;

    fn index(&self, key: &str) -> &Value {
        self.get(key).unwrap_or(&NULL)
    }
}

/// `value[0]` is null when the item is absent or the value is not a sequence.
impl std::ops::Index<usize> for Value {
    type Output = Value;

    fn index(&self, index: usize) -> &Value {
        self.as_sequence()
            .and_then(|items| items.get(index))
            .unwrap_or(&NULL)
    }
}

impl Serialize for Value {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Value::Null => serializer.serialize_unit(),
            Value::Bool(value) => serializer.serialize_bool(*value),
            Value::Unsigned(value) => serializer.serialize_u64(*value),
            Value::Signed(value) => serializer.serialize_i64(*value),
            Value::Float(value) => serializer.serialize_f64(*value),
            Value::String(text) => serializer.serialize_str(text),
            Value::Sequence(items) => {
                let mut sequence = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    sequence.serialize_element(item)?;
                }
                sequence.end()
            }
            Value::Mapping(entries) => {
                let mut mapping = serializer.serialize_map(Some(entries.len()))?;
                for (key, value) in entries {
                    mapping.serialize_entry(key, value)?;
                }
                mapping.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Value {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ValueVisitor)
    }
}

struct ValueVisitor;

impl<'de> Visitor<'de> for ValueVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a YAML value")
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        Value::deserialize(deserializer)
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(Value::Unsigned(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(match u64::try_from(value) {
            Ok(value) => Value::Unsigned(value),
            Err(_) => Value::Signed(value),
        })
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(Value::Float(value))
    }

    fn visit_str<E>(self, text: &str) -> Result<Value, E> {
        Ok(Value::String(text.to_owned()))
    }

    fn visit_string<E>(self, text: String) -> Result<Value, E> {
        Ok(Value::String(text))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut access: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = access.next_element()? {
            items.push(item);
        }
        Ok(Value::Sequence(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Value, A::Error> {
        let mut entries = Vec::new();
        while let Some(entry) = access.next_entry()? {
            entries.push(entry);
        }
        Ok(Value::Mapping(entries))
    }
}

#[cfg(test)]
mod tests {
    use super::Value::{Bool, Float, Mapping, Null, Sequence, Signed, Unsigned};
    use super::*;

    fn text(value: &str) -> Value {
        Value::String(value.to_owned())
    }

    fn read(raw: &str) -> Value {
        from_str(raw).unwrap_or_else(|error| panic!("{raw:?}: {error}"))
    }

    #[test]
    fn plain_scalars_resolve_as_yaml_1_2() {
        let cases = [
            ("true", Bool(true)),
            ("False", Bool(false)),
            ("yes", text("yes")),
            ("No", text("No")),
            ("on", text("on")),
            ("off", text("off")),
            ("y", text("y")),
            ("null", Null),
            ("~", Null),
            ("", Null),
            ("nul", text("nul")),
            ("0", Unsigned(0)),
            ("123", Unsigned(123)),
            ("+7", Unsigned(7)),
            ("-5", Signed(-5)),
            ("5000000000", Unsigned(5_000_000_000)),
            ("18446744073709551615", Unsigned(u64::MAX)),
            ("-9223372036854775808", Signed(i64::MIN)),
            ("0x1f", Unsigned(31)),
            ("0o17", Unsigned(15)),
            ("0123", text("0123")),
            ("-0123", text("-0123")),
            ("1_000", text("1_000")),
            ("1.5", Float(1.5)),
            ("1e3", Float(1000.0)),
            (".5", Float(0.5)),
            ("1e400", text("1e400")),
            ("-1.5e999", text("-1.5e999")),
            (
                "1234567890123456e789012345678901",
                text("1234567890123456e789012345678901"),
            ),
            ("1.2.3", text("1.2.3")),
            ("12:30:45", text("12:30:45")),
            ("2026-12-08", text("2026-12-08")),
            (
                "0123456789abcdef0123456789abcdef",
                text("0123456789abcdef0123456789abcdef"),
            ),
            (
                "01234567890123456789012345678901",
                text("01234567890123456789012345678901"),
            ),
            (
                "d41d8cd98f00b204e9800998ecf8427e.dir",
                text("d41d8cd98f00b204e9800998ecf8427e.dir"),
            ),
            ("'123'", text("123")),
            ("\"1e5\"", text("1e5")),
            ("'null'", text("null")),
            ("'~'", text("~")),
            ("\"yes\"", text("yes")),
            ("''", text("")),
            ("'it''s'", text("it's")),
            ("\"a\\tb\\n\\u00e9\"", text("a\tb\n\u{e9}")),
            (
                "data/sub dir/file (1).bin",
                text("data/sub dir/file (1).bin"),
            ),
            (
                "\u{65e5}\u{672c}\u{8a9e}/\u{30c7}.bin",
                text("\u{65e5}\u{672c}\u{8a9e}/\u{30c7}.bin"),
            ),
        ];
        for (scalar, expected) in cases {
            assert_eq!(read(&format!("k: {scalar}\n"))["k"], expected, "{scalar:?}");
            assert_eq!(read(&format!("- {scalar}\n"))[0], expected, "{scalar:?}");
        }
        assert_eq!(
            read("[1e400, &a 2e400, *a, '3e400', 1e5]  # 4e400\n"),
            Sequence(vec![
                text("1e400"),
                text("2e400"),
                text("2e400"),
                text("3e400"),
                Float(1e5)
            ])
        );
        // Infinity and not-a-number are refused rather than kept.
        for scalar in [".inf", "-.inf", "+.Inf", ".nan", ".NaN", "!!float 1e400"] {
            assert!(
                from_str::<Value>(&format!("k: {scalar}\n")).is_err(),
                "{scalar:?}"
            );
        }
        // An integer beyond 64 bits has no exact value here, and an MD5 of 32
        // digits must not be rewritten as a rounded number.
        assert!(from_str::<Value>("md5: 12345678901234567890123456789012\n").is_err());
    }

    #[test]
    fn a_string_field_takes_any_scalar_as_its_text() {
        #[derive(Debug, PartialEq, Deserialize)]
        struct Row {
            path: String,
            #[serde(default)]
            md5: Option<String>,
            #[serde(default)]
            size: Option<u64>,
        }
        let row = |path: &str, md5: Option<&str>, size| Row {
            path: path.to_owned(),
            md5: md5.map(str::to_owned),
            size,
        };
        let cases = [
            (
                "path: yes\nmd5: 1e5\nsize: 5000000000\n",
                row("yes", Some("1e5"), Some(5_000_000_000)),
            ),
            ("path: null\nmd5: 0123\n", row("null", Some("0123"), None)),
            ("path: ~\nmd5: ~\nsize: ~\n", row("~", None, None)),
            (
                "path: 123\nmd5: null\nsize: 18446744073709551615\n",
                row("123", None, Some(u64::MAX)),
            ),
            ("path: true\nmd5:\nsize:\n", row("true", None, None)),
            (
                "path: 1.50\nmd5: '1.50'\nsize: 0\n",
                row("1.50", Some("1.50"), Some(0)),
            ),
            (
                "{\"path\": \"a b\", \"md5\": \"00\", \"size\": 7}",
                row("a b", Some("00"), Some(7)),
            ),
        ];
        for (raw, expected) in cases {
            let parsed: Row = from_str(raw).unwrap_or_else(|error| panic!("{raw:?}: {error}"));
            assert_eq!(parsed, expected, "{raw:?}");
        }
        for raw in [
            "path: a\nsize: -1\n",
            "path: a\nsize: 1.5\n",
            "path: a\nsize: x\n",
            "md5: a\n",
        ] {
            assert!(from_str::<Row>(raw).is_err(), "{raw:?}");
        }
    }

    #[test]
    fn documents_keep_their_shape_and_key_order() {
        let raw = "# comment\n---\nzeta: 1\nalpha:\n- b: [1, two, ~]\n  a: {y: -1, x: 1.5}\n<<: merged\n3: three\n";
        let expected = Mapping(vec![
            (text("zeta"), Unsigned(1)),
            (
                text("alpha"),
                Sequence(vec![Mapping(vec![
                    (text("b"), Sequence(vec![Unsigned(1), text("two"), Null])),
                    (
                        text("a"),
                        Mapping(vec![(text("y"), Signed(-1)), (text("x"), Float(1.5))]),
                    ),
                ])]),
            ),
            (text("<<"), text("merged")),
            (Unsigned(3), text("three")),
        ]);
        assert_eq!(read(raw), expected);
        assert_eq!(read(&raw.replace('\n', "\r\n")), expected);
        assert_eq!(read(&to_string(&expected).unwrap()), expected);
    }

    #[test]
    fn written_strings_are_read_back_as_strings() {
        // Strings that a YAML 1.1 or 1.2 reader takes for another type when
        // they are written plain.
        let ambiguous = [
            "yes",
            "no",
            "Yes",
            "NO",
            "on",
            "off",
            "y",
            "n",
            "true",
            "False",
            "null",
            "Null",
            "~",
            "",
            "0",
            "123",
            "-5",
            "+7",
            "0123",
            "1_000",
            "1.5",
            "1e5",
            "1E5",
            ".5",
            "5.",
            "0x1f",
            "0o17",
            "0b101",
            ".inf",
            "-.inf",
            ".nan",
            "1:30",
            "12:30:45",
            "2026-12-08",
            "2026-12-08T10:00:00Z",
            "<<",
            "=",
            "01234567890123456789012345678901",
            "12345678901234567890123456789012",
            "1234567890123456e789012345678901",
        ];
        for value in ambiguous {
            for written in [
                to_string(&Sequence(vec![text(value)])).unwrap(),
                to_report(&Sequence(vec![text(value)])).unwrap(),
            ] {
                assert_ne!(
                    written,
                    format!("- {value}\n"),
                    "{value:?} is written plain"
                );
                assert_eq!(read(&written), Sequence(vec![text(value)]), "{written:?}");
            }
        }
        let other = [
            "a",
            "a b",
            " lead",
            "trail ",
            "a: b",
            "a #b",
            "#a",
            "- a",
            "-",
            "?",
            ":",
            "a,b",
            "[a]",
            "{a}",
            "&a",
            "*a",
            "!a",
            "|",
            ">",
            "%a",
            "@a",
            "`a",
            "'a'",
            "\"a\"",
            "it's",
            "a\nb",
            "a\nb\n",
            "\na",
            "\ta\nb",
            "a\r\nb",
            "tab\there",
            "back\\slash",
            "nul\0x",
            "\u{e9}t\u{e9}",
            "\u{65e5}\u{672c}\u{8a9e}",
            "\u{1f600}",
            "a\u{85}b",
            "a\u{2028}b",
            "\u{feff}",
            "---",
            "...",
            "d41d8cd98f00b204e9800998ecf8427e.dir",
            "s3://bucket/key",
            "data/sub dir/file (1).bin",
            "C:\\Users\\x",
            &"long word ".repeat(30),
            &"x".repeat(200),
        ];
        for value in ambiguous.iter().chain(&other) {
            let document = Mapping(vec![
                (
                    text("outs"),
                    Sequence(vec![Mapping(vec![(text("path"), text(value))])]),
                ),
                (text(value), text(value)),
            ]);
            for written in [to_string(&document).unwrap(), to_report(&document).unwrap()] {
                assert_eq!(read(&written), document, "{written:?}");
            }
        }
    }

    #[test]
    fn written_values_keep_their_type_and_order() {
        let document = Mapping(vec![
            (text("size"), Unsigned(u64::MAX)),
            (text("offset"), Signed(i64::MIN)),
            (text("ratio"), Float(0.1)),
            (text("large"), Float(1e300)),
            (text("flag"), Bool(true)),
            (text("nothing"), Null),
            (text("empty list"), Sequence(Vec::new())),
            (text("empty map"), Mapping(Vec::new())),
            (
                text("nested"),
                Sequence(vec![
                    Sequence(vec![Unsigned(1)]),
                    Mapping(vec![(Bool(false), Null)]),
                ]),
            ),
        ]);
        assert_eq!(read(&to_string(&document).unwrap()), document);
        assert_eq!(read(&to_report(&document).unwrap()), document);
        assert_eq!(
            to_report(&Mapping(vec![(text("log"), text("one\ntwo\n"))])).unwrap(),
            "log: |\n  one\n  two\n"
        );
    }

    #[test]
    fn a_long_list_is_not_limited() {
        let mut raw = String::from("outs:\n- path: data\n  files:\n");
        for index in 0..30_000 {
            raw.push_str(&format!(
                "  - relpath: file-{index}.bin\n    md5: d41d8cd98f00b204e9800998ecf8427e\n    size: {index}\n    cloud:\n      workspace-mgr:\n        etag: d41d8cd98f00b204e9800998ecf8427e\n        version_id: v{index}\n"
            ));
        }
        let document = read(&raw);
        let files = document["outs"][0]["files"].as_sequence().unwrap();
        assert_eq!(files.len(), 30_000);
        assert_eq!(
            files[29_999]["cloud"]["workspace-mgr"]["version_id"],
            text("v29999")
        );
    }

    #[test]
    fn malformed_input_is_an_error() {
        let bomb = format!(
            "a: &a [x,x,x,x,x,x,x,x,x]\n{}",
            (b'b'..=b'z')
                .map(|name| {
                    let (name, previous) = (name as char, (name - 1) as char);
                    format!(
                        "{name}: &{name} [{}]\n",
                        vec![format!("*{previous}"); 9].join(",")
                    )
                })
                .collect::<String>()
        );
        let cases = [
            "k: [1, 2".to_owned(),
            "k: 'open".to_owned(),
            "k: \"bad \\q escape\"".to_owned(),
            "a: 1\n b: 2\n".to_owned(),
            "a: 1\na: 2\n".to_owned(),
            "k: *missing\n".to_owned(),
            "k: &a [*a]\n".to_owned(),
            "a: 1\n---\nb: 2\n".to_owned(),
            "k: @at\n".to_owned(),
            "k: .inf\n".to_owned(),
            "- 1e400\n".repeat(100),
            "\0".to_owned(),
            "[".repeat(100_000),
            "{a: ".repeat(100_000),
            (0..300)
                .map(|depth| format!("{}a:\n", " ".repeat(depth)))
                .collect(),
            (0..300)
                .map(|depth| format!("{}- \n", " ".repeat(depth)))
                .collect(),
            bomb,
        ];
        for raw in cases {
            let shown: String = raw.chars().take(40).collect();
            assert!(from_str::<Value>(&raw).is_err(), "{shown:?}");
        }
    }

    #[test]
    fn values_are_edited_in_place() {
        let mut document = read("outs:\n- path: a\n  cloud: {}\n  size: 1\n");
        let out = &mut document.get_mut("outs").unwrap().as_sequence_mut().unwrap()[0];
        *out.entry("size").unwrap() = Unsigned(2);
        *out.entry("cloud")
            .unwrap()
            .entry("remote")
            .unwrap()
            .entry("etag")
            .unwrap() = text("e");
        assert!(out.entry("path").unwrap().entry("x").is_none());
        assert_eq!(
            document,
            read("outs:\n- path: a\n  cloud: {remote: {etag: e}}\n  size: 2\n")
        );
        assert_eq!(
            document["outs"][0].keys().collect::<Vec<_>>(),
            [&text("path"), &text("cloud"), &text("size")]
        );
        assert_eq!(document["missing"][3]["x"], Null);
        assert_eq!(Float(1.5).number_text().as_deref(), Some("1.5"));
        assert_eq!(Unsigned(7).number_text().as_deref(), Some("7"));
        assert_eq!(text("7").number_text(), None);
    }
}
