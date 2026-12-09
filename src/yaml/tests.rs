//! What this module reads and writes, pinned against `serde_yaml` 0.9.34.
//!
//! `golden.jsonl` was captured by running the functions below with
//! `serde_yaml` as the YAML library, over a corpus of documents (the pointer
//! fixtures of the test suite and edge cases of scalar resolution, quoting,
//! structure, tags, anchors, streams and syntax errors) and of values to
//! write. The same functions now run with this module and must give the
//! recorded results. The few documents that the new parser reads differently
//! carry both results and the reason, and a test counts them.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::yaml::{self, Value};

/// A value written so that every distinction the model makes is visible.
pub(crate) fn dump(value: &Value) -> String {
    let mut out = String::new();
    dump_into(value, &mut out);
    out
}

fn dump_into(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push('~'),
        Value::Bool(value) => write!(out, "{value}").unwrap(),
        Value::Number(number) => {
            // An integer is digits alone; a float always shows a point, an
            // exponent or a name.
            if number.as_u64().is_some() {
                write!(out, "u{number}").unwrap();
            } else {
                write!(out, "n{number}").unwrap();
            }
        }
        Value::String(value) => write!(out, "{value:?}").unwrap(),
        Value::Sequence(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                dump_into(item, out);
            }
            out.push(']');
        }
        Value::Mapping(mapping) => {
            out.push('{');
            for (index, (key, value)) in mapping.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                dump_into(key, out);
                out.push_str(" => ");
                dump_into(value, out);
            }
            out.push('}');
        }
        Value::Tagged(tagged) => {
            write!(out, "<{}>(", tagged.tag).unwrap();
            dump_into(&tagged.value, out);
            out.push(')');
        }
    }
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct Doc {
    #[serde(default)]
    outs: Vec<Out>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct Out {
    path: String,
    #[serde(default)]
    md5: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    cloud: Option<Dumped>,
    #[serde(default)]
    files: Option<Vec<FileRow>>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct FileRow {
    relpath: String,
    #[serde(default)]
    md5: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    cloud: Option<Dumped>,
}

struct Dumped(String);

impl std::fmt::Debug for Dumped {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Dumped {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Value::deserialize(deserializer).map(|value| Dumped(dump(&value)))
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
enum Kind {
    Unit,
    #[serde(rename = "lower")]
    Lower,
    Newtype(String),
    Tuple(u8, String),
    Struct {
        a: u8,
        b: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct Probe<T> {
    k: T,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct Strict {
    #[serde(default)]
    k: Option<Dumped>,
    #[serde(default)]
    a: Option<Dumped>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct Denying {
    #[serde(default)]
    k: Option<Dumped>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct Unit;

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct Wrapper(Vec<Option<bool>>);

fn typed<T: for<'de> Deserialize<'de> + std::fmt::Debug>(input: &str) -> String {
    match yaml::from_str::<T>(input) {
        Ok(value) => format!("{value:?}"),
        Err(_) => "<error>".to_owned(),
    }
}

pub(crate) const PARSE_COLUMNS: [&str; 25] = [
    "value",
    "emitted",
    "doc",
    "bool",
    "i64",
    "u64",
    "i128",
    "u128",
    "f64",
    "f32",
    "string",
    "char",
    "option",
    "unit",
    "seq",
    "tuple",
    "map",
    "enum",
    "strict",
    "denying",
    "unitstruct",
    "wrapper",
    "ignored",
    "top-string",
    "top-seq",
];

/// The columns recorded for a document: every field type for `k: ...`, and
/// the readings of the whole document otherwise.
pub(crate) fn recorded(input: &str) -> &'static [&'static str] {
    if input.starts_with("k:") {
        &[
            "value",
            "emitted",
            "doc",
            "bool",
            "i64",
            "u64",
            "i128",
            "u128",
            "f64",
            "f32",
            "string",
            "char",
            "option",
            "unit",
            "seq",
            "tuple",
            "map",
            "enum",
            "unitstruct",
            "wrapper",
        ]
    } else {
        &[
            "value",
            "emitted",
            "doc",
            "strict",
            "denying",
            "ignored",
            "top-string",
            "top-seq",
        ]
    }
}

/// Everything a document is read as, in the order of [`PARSE_COLUMNS`].
pub(crate) fn parse_case(input: &str) -> Vec<String> {
    let (value, emitted) = match yaml::from_str::<Value>(input) {
        Ok(value) => (
            dump(&value),
            yaml::to_string(&value).unwrap_or_else(|_| "<error>".to_owned()),
        ),
        Err(_) => ("<error>".to_owned(), String::new()),
    };
    vec![
        value,
        emitted,
        typed::<Doc>(input),
        typed::<Probe<bool>>(input),
        typed::<Probe<i64>>(input),
        typed::<Probe<u64>>(input),
        typed::<Probe<i128>>(input),
        typed::<Probe<u128>>(input),
        typed::<Probe<f64>>(input),
        typed::<Probe<f32>>(input),
        typed::<Probe<String>>(input),
        typed::<Probe<char>>(input),
        typed::<Probe<Option<String>>>(input),
        typed::<Probe<()>>(input),
        typed::<Probe<Vec<String>>>(input),
        typed::<Probe<(u8, String)>>(input),
        typed::<Probe<BTreeMap<String, Option<i64>>>>(input),
        typed::<Probe<Kind>>(input),
        typed::<Strict>(input),
        typed::<Denying>(input),
        typed::<Probe<Unit>>(input),
        typed::<Probe<Wrapper>>(input),
        typed::<serde::de::IgnoredAny>(input),
        typed::<String>(input),
        typed::<Vec<Dumped>>(input),
    ]
}

fn written<T: Serialize + ?Sized>(value: &T) -> String {
    yaml::to_string(value).unwrap_or_else(|_| "<error>".to_owned())
}

/// One string written as a mapping value, a sequence item, a mapping key, a
/// nested item, a document, and a character sequence.
pub(crate) fn string_case(text: &str) -> Vec<String> {
    let mut value = BTreeMap::new();
    value.insert("k", text);
    let mut key = BTreeMap::new();
    key.insert(text, 1);
    let mut nested = BTreeMap::new();
    nested.insert("outer", vec![BTreeMap::from([("inner", vec![text, text])])]);
    vec![
        written(&value),
        written(&[text]),
        written(&key),
        written(&nested),
        written(text),
        written(&text.chars().collect::<Vec<char>>()),
    ]
}

#[derive(Serialize)]
struct Report<'a> {
    repo: std::path::PathBuf,
    name: &'a str,
    count: u64,
    signed: i64,
    ratio: f64,
    flag: bool,
    none: Option<String>,
    some: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skipped: Option<u8>,
    unit: (),
    kinds: Vec<Kind>,
    nested: Nested<'a>,
    empty_list: Vec<String>,
    empty_map: BTreeMap<String, String>,
    list_of_lists: Vec<Vec<u32>>,
    list_of_maps: Vec<BTreeMap<&'a str, Option<&'a str>>>,
    map_of_lists: BTreeMap<&'a str, Vec<&'a str>>,
    tuple: (u8, &'a str, bool),
    json: serde_json::Value,
    #[serde(flatten)]
    flat: BTreeMap<&'a str, u8>,
}

#[derive(Serialize)]
struct Nested<'a> {
    message: &'a str,
    lines: &'a str,
    paths: Vec<std::path::PathBuf>,
    deep: BTreeMap<u32, BTreeMap<bool, Vec<Option<()>>>>,
}

#[derive(Serialize)]
struct NewtypeStruct(u64);
#[derive(Serialize)]
struct TupleStruct(u8, &'static str);
#[derive(Serialize)]
struct UnitStruct;
#[derive(Serialize)]
enum Outer {
    Wrap(Kind),
    Seq(Vec<Kind>),
    Map(BTreeMap<String, Kind>),
}
#[derive(Serialize)]
#[serde(tag = "type")]
enum Internally {
    A { x: u8 },
    B,
}
#[derive(Serialize)]
#[serde(untagged)]
enum Untagged {
    N(u8),
    S(&'static str),
}
struct Bytes;
impl Serialize for Bytes {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(b"abc")
    }
}
struct Shown(&'static str);
impl std::fmt::Display for Shown {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}
impl Serialize for Shown {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}
struct Pieces;
impl std::fmt::Display for Pieces {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("!")?;
        formatter.write_str("tag")
    }
}
impl Serialize for Pieces {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}
struct OneEntry<K, V>(K, V);
impl<K: Serialize, V: Serialize> Serialize for OneEntry<K, V> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry(&self.0, &self.1)?;
        map.end()
    }
}
struct KeyThenValue<K, V>(K, V);
impl<K: Serialize, V: Serialize> Serialize for KeyThenValue<K, V> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_key(&self.0)?;
        map.serialize_value(&self.1)?;
        map.end()
    }
}

/// Reports of every shape the serializer accepts or refuses, by name.
pub(crate) fn report_cases() -> Vec<(String, String)> {
    let mut cases: Vec<(String, String)> = Vec::new();
    let mut case = |name: &str, text: String| cases.push((name.to_owned(), text));
    let kinds = vec![
        Kind::Unit,
        Kind::Lower,
        Kind::Newtype("text".into()),
        Kind::Tuple(7, "seven".into()),
        Kind::Struct { a: 1, b: None },
        Kind::Struct {
            a: 2,
            b: Some("two".into()),
        },
    ];
    let report = Report {
        repo: "/tmp/some repo/路径".into(),
        name: "20261206-161338-pulse-cell",
        count: u64::MAX,
        signed: i64::MIN,
        ratio: 0.1,
        flag: true,
        none: None,
        some: Some("yes"),
        skipped: None,
        unit: (),
        kinds: kinds.clone(),
        nested: Nested {
            message: "cannot open the Git repository at /x: fatal: bad config",
            lines: "first line\nsecond line\n  indented\n\nlast",
            paths: vec!["a/b.bin".into(), "with space/c d.bin".into(), "".into()],
            deep: BTreeMap::from([
                (
                    1,
                    BTreeMap::from([(true, vec![None, Some(())]), (false, vec![])]),
                ),
                (2, BTreeMap::new()),
            ]),
        },
        empty_list: vec![],
        empty_map: BTreeMap::new(),
        list_of_lists: vec![vec![1, 2], vec![], vec![3]],
        list_of_maps: vec![
            BTreeMap::from([("a", Some("1")), ("b", None)]),
            BTreeMap::new(),
            BTreeMap::from([("only", Some("one"))]),
        ],
        map_of_lists: BTreeMap::from([("x", vec!["1", "true", "null"]), ("y", vec![])]),
        tuple: (1, "two", false),
        json: serde_json::json!({
            "repo": "/r", "task": {"id": "20261206-161338-pulse-cell", "branch": "codex/analysis",
            "path": "2026/12/x", "archived": false, "size": 12345678901u64, "ratio": 1.5,
            "tags": ["a", "b"], "none": null, "empty": {}, "list": [], "neg": -3,
            "big": 1e300, "nested": [[1, [2, [3]]], {"k": [{"z": 1, "a": 2}]}]}
        }),
        flat: BTreeMap::from([("flat_a", 1), ("flat_b", 2)]),
    };
    case("report", written(&report));
    case("json-scalar-string", written(&serde_json::json!("text")));
    case("json-scalar-number", written(&serde_json::json!(12)));
    case("json-null", written(&serde_json::Value::Null));
    case("json-empty-object", written(&serde_json::json!({})));
    case("json-empty-array", written(&serde_json::json!([])));
    case(
        "json-array",
        written(&serde_json::json!([1, "two", [3, 4], {"five": 6}, [], {}, null])),
    );
    case(
        "json-nested-arrays",
        written(&serde_json::json!([[[["deep"]]], [[], [[]]]])),
    );
    case(
        "json-array-in-map-in-array",
        written(&serde_json::json!([{"a": [{"b": [1]}], "c": 2}])),
    );
    case("kinds", written(&kinds));
    for (index, kind) in kinds.iter().enumerate() {
        case(&format!("kind-{index}"), written(kind));
        case(
            &format!("kind-{index}-in-map"),
            written(&BTreeMap::from([("k", kind)])),
        );
        case(&format!("kind-{index}-option"), written(&Some(kind)));
    }
    case("nested-enum-wrap-unit", written(&Outer::Wrap(Kind::Unit)));
    case(
        "nested-enum-wrap-newtype",
        written(&Outer::Wrap(Kind::Newtype("x".into()))),
    );
    case(
        "nested-enum-wrap-struct",
        written(&Outer::Wrap(Kind::Struct { a: 1, b: None })),
    );
    case(
        "nested-enum-seq",
        written(&Outer::Seq(vec![Kind::Unit, Kind::Newtype("x".into())])),
    );
    case("nested-enum-seq-empty", written(&Outer::Seq(vec![])));
    case(
        "nested-enum-map",
        written(&Outer::Map(BTreeMap::from([(
            "a".to_owned(),
            Kind::Tuple(1, "x".into()),
        )]))),
    );
    case("internally-a", written(&Internally::A { x: 1 }));
    case("internally-b", written(&Internally::B));
    case("untagged", written(&vec![Untagged::N(1), Untagged::S("s")]));
    case("newtype-struct", written(&NewtypeStruct(5)));
    case("tuple-struct", written(&TupleStruct(5, "x")));
    case("unit-struct", written(&UnitStruct));
    case("unit", written(&()));
    case("none", written(&None::<u8>));
    case("some-none", written(&Some(None::<u8>)));
    case("bool", written(&true));
    case("char", written(&'c'));
    case("char-quote", written(&'\''));
    case("char-newline", written(&'\n'));
    case("char-digit", written(&'1'));
    case("char-space", written(&' '));
    case("char-tab", written(&'\t'));
    case("char-nul", written(&'\0'));
    case("char-wide", written(&'😀'));
    case("bytes", written(&Bytes));
    case("bytes-in-map", written(&BTreeMap::from([("k", Bytes)])));
    case("bytes-after-content", written(&(1u8, Bytes)));
    case("empty-string", written(""));
    case("empty-seq", written(&Vec::<u8>::new()));
    case("empty-map", written(&BTreeMap::<u8, u8>::new()));
    case(
        "seq-of-empty",
        written(&(Vec::<u8>::new(), BTreeMap::<u8, u8>::new(), "")),
    );
    case("map-empty-key", written(&BTreeMap::from([("", "")])));
    case("map-seq-key", written(&BTreeMap::from([(vec![1, 2], "v")])));
    case(
        "map-empty-seq-key",
        written(&BTreeMap::from([(Vec::<u8>::new(), "v")])),
    );
    case(
        "map-map-key",
        written(&BTreeMap::from([(BTreeMap::from([("a", 1)]), "v")])),
    );
    case(
        "map-empty-map-key",
        written(&BTreeMap::from([(BTreeMap::<u8, u8>::new(), "v")])),
    );
    case(
        "map-none-key",
        written(&BTreeMap::from([(None::<u8>, "v")])),
    );
    case(
        "map-bool-key",
        written(&BTreeMap::from([(true, 1), (false, 0)])),
    );
    case(
        "map-int-key",
        written(&BTreeMap::from([(-1, "a"), (1, "b")])),
    );
    case(
        "map-tuple-key",
        written(&BTreeMap::from([((1, "x"), (2, "y"))])),
    );
    case(
        "map-enum-key",
        written(
            &vec![(Kind::Unit, 1)]
                .into_iter()
                .map(|(k, v)| OneEntry(k, v))
                .collect::<Vec<_>>(),
        ),
    );
    case(
        "map-newtype-enum-key",
        written(&OneEntry(Kind::Newtype("x".into()), 1)),
    );
    case(
        "map-seq-value-nested",
        written(&BTreeMap::from([("a", vec![vec![vec![1]]])])),
    );
    case(
        "seq-in-seq-in-map-in-seq",
        written(&vec![BTreeMap::from([("a", vec![vec![1, 2], vec![3]])])]),
    );
    case(
        "seq-of-seq-of-map",
        written(&vec![vec![BTreeMap::from([("a", 1), ("b", 2)])]]),
    );
    case(
        "seq-of-map-of-map",
        written(&vec![BTreeMap::from([("a", BTreeMap::from([("b", 1)]))])]),
    );
    case("seq-multiline", written(&vec!["a\nb", "c"]));
    case("seq-seq-multiline", written(&vec![vec!["a\nb\n"]]));
    case(
        "map-multiline-deep",
        written(&BTreeMap::from([(
            "a",
            BTreeMap::from([("b", "x\ny\n\n")]),
        )])),
    );
    case("multiline-key", written(&BTreeMap::from([("a\nb", 1)])));
    case("long-key", written(&BTreeMap::from([("k".repeat(129), 1)])));
    case(
        "long-key-128",
        written(&BTreeMap::from([("k".repeat(128), 1)])),
    );
    case(
        "long-wide-key",
        written(&BTreeMap::from([("é".repeat(65), 1)])),
    );
    case(
        "long-key-nested",
        written(&vec![BTreeMap::from([("k".repeat(200), vec![1])])]),
    );
    case(
        "complex-key-then-more",
        written(&BTreeMap::from([
            (vec!["a"], vec!["b"]),
            (vec!["c"], vec![]),
        ])),
    );
    case("root-multiline", written("a\nb\n"));
    case("root-multiline-keep", written("a\n\n"));
    case("root-multiline-lead", written(" a\nb"));
    case("i8", written(&[i8::MIN, i8::MAX]));
    case("i16", written(&[i16::MIN, i16::MAX]));
    case("i32", written(&[i32::MIN, i32::MAX]));
    case("i64", written(&[i64::MIN, i64::MAX]));
    case("i128", written(&[i128::MIN, i128::MAX, 0]));
    case("u8", written(&[u8::MIN, u8::MAX]));
    case("u16", written(&[u16::MAX]));
    case("u32", written(&[u32::MAX]));
    case("u64", written(&[u64::MAX]));
    case("u128", written(&[u128::MAX]));
    let floats = [
        0.0,
        -0.0,
        1.0,
        -1.0,
        0.1,
        1.5,
        1e15,
        1e16,
        1e17,
        1.5e16,
        123456789012345680.0,
        1e20,
        1e21,
        1e22,
        1e-4,
        1e-5,
        1.5e-5,
        1e-6,
        1.5e-6,
        1e-7,
        0.3,
        2.0 / 3.0,
        1e100,
        1e300,
        f64::MAX,
        f64::MIN_POSITIVE,
        5e-324,
        f64::EPSILON,
        9007199254740993.0,
        0.000123456,
        123456.789,
        1234567890123456.7,
        12345678901234567.0,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        -f64::NAN,
        100.0,
        1e2,
        4.35,
        0.1 + 0.2,
    ];
    case("f64", written(&floats[..]));
    let singles = [
        0.0f32,
        -0.0,
        1.0,
        0.1,
        1.5,
        1e12,
        1e13,
        1e14,
        1.5e13,
        1e-5,
        1e-6,
        1e-7,
        1.5e-6,
        16777216.0,
        f32::MAX,
        f32::MIN_POSITIVE,
        1e-45,
        f32::EPSILON,
        3.4e38,
        123456.79,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
        0.3,
    ];
    case("f32", written(&singles[..]));
    case("shown", written(&Shown("display text")));
    case("shown-number", written(&Shown("12")));
    case("shown-bang", written(&Shown("!bang")));
    case(
        "shown-bang-in-map",
        written(&BTreeMap::from([("k", Shown("!bang"))])),
    );
    case("one-entry-plain", written(&OneEntry("key", "value")));
    case("one-entry-bang-str", written(&OneEntry("!key", "value")));
    case("one-entry-shown", written(&OneEntry(Shown("key"), "value")));
    case(
        "one-entry-shown-bang",
        written(&OneEntry(Shown("!"), "value")),
    );
    case(
        "one-entry-shown-bang-tag",
        written(&OneEntry(Shown("!tag"), "value")),
    );
    case("one-entry-pieces", written(&OneEntry(Pieces, "value")));
    case(
        "one-entry-pieces-seq",
        written(&OneEntry(Pieces, vec![1, 2])),
    );
    case(
        "one-entry-pieces-map",
        written(&OneEntry(Pieces, BTreeMap::from([("a", 1)]))),
    );
    case(
        "one-entry-pieces-empty",
        written(&OneEntry(Pieces, Vec::<u8>::new())),
    );
    case("one-entry-pieces-null", written(&OneEntry(Pieces, ())));
    case(
        "one-entry-pieces-nested",
        written(&OneEntry(Pieces, OneEntry(Pieces, 1))),
    );
    case(
        "one-entry-pieces-enum",
        written(&OneEntry(Pieces, Kind::Newtype("x".into()))),
    );
    case(
        "one-entry-pieces-multiline",
        written(&OneEntry(Pieces, "a\nb")),
    );
    case(
        "one-entry-pieces-in-seq",
        written(&vec![OneEntry(Pieces, 1), OneEntry(Pieces, 2)]),
    );
    case(
        "one-entry-pieces-in-map",
        written(&BTreeMap::from([("k", OneEntry(Pieces, "v"))])),
    );
    case(
        "one-entry-pieces-as-key",
        written(&OneEntry(OneEntry(Pieces, "k"), "v")),
    );
    case("key-value-plain", written(&KeyThenValue("key", "value")));
    case("key-value-pieces", written(&KeyThenValue(Pieces, "value")));
    case(
        "key-value-pieces-seq",
        written(&KeyThenValue(Pieces, vec![1])),
    );
    case("one-entry-int-key", written(&OneEntry(1, 2)));
    case("one-entry-seq-key", written(&OneEntry(vec![1], 2)));
    case(
        "one-entry-map-key",
        written(&OneEntry(OneEntry("a", "b"), "c")),
    );
    case(
        "one-entry-nested-plain",
        written(&OneEntry("a", OneEntry("b", OneEntry("c", 1)))),
    );
    case("newtype-of-newtype", written(&Outer::Wrap(Kind::Lower)));
    cases
}

/// A tagged value built directly, written as a document.
pub(crate) fn tagged_cases() -> Vec<(String, String)> {
    let mut cases = Vec::new();
    for tag in [
        "x",
        "!x",
        "!!x",
        "!",
        "!!",
        "a b",
        "a/b",
        "é",
        "a%b",
        "a!b",
        "tag:yaml.org,2002:str",
        "!tag:yaml.org,2002:str",
        "<x>",
        "a,b[c]",
        "a{b}",
        "a#b",
        "a'b",
        "a\"b",
        "a\\b",
    ] {
        for (label, inner) in [
            ("scalar", Value::String("text".into())),
            ("number", yaml::from_str::<Value>("12").unwrap()),
            ("null", Value::Null),
            ("empty", Value::String(String::new())),
            ("multiline", Value::String("a\nb".into())),
            ("seq", yaml::from_str::<Value>("[1, 2]").unwrap()),
            ("map", yaml::from_str::<Value>("{a: 1}").unwrap()),
            ("empty-seq", yaml::from_str::<Value>("[]").unwrap()),
            ("empty-map", yaml::from_str::<Value>("{}").unwrap()),
        ] {
            let tagged = Value::Tagged(Box::new(yaml::value::TaggedValue {
                tag: yaml::value::Tag::new(tag),
                value: inner,
            }));
            let mut in_map = yaml::Mapping::new();
            in_map.insert(Value::String("k".into()), tagged.clone());
            let mut as_key = yaml::Mapping::new();
            as_key.insert(tagged.clone(), Value::String("v".into()));
            cases.push((
                format!("{tag:?}-{label}"),
                [
                    written(&tagged),
                    written(&Value::Mapping(in_map)),
                    written(&Value::Sequence(vec![tagged.clone()])),
                    written(&Value::Mapping(as_key)),
                ]
                .join("\u{1}"),
            ));
        }
    }
    cases
}

/// Why a document is read otherwise than `serde_yaml` read it, and how many
/// recorded documents each reason covers.
const EXPECTED_DIFFERENCES: [(&str, usize); 9] = [
    ("a block scalar header no more indented than its parent", 4),
    ("a byte order mark", 3),
    ("a comment directly after a quoted scalar", 3),
    ("a document end marker alone is an empty document", 2),
    ("a tab where indentation or a token is expected", 12),
    ("an anchor name may contain a colon", 1),
    ("an indicator character alone or leading a plain scalar", 27),
    ("an unescaped U+2028 or U+2029 is refused", 7),
    ("an unknown or malformed directive is ignored", 4),
];

const GOLDEN: &str = include_str!("golden.jsonl");

/// The recorded lines of one kind.
fn golden(kind: &str) -> Vec<serde_json::Value> {
    let lines: Vec<serde_json::Value> = GOLDEN
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|line| line["kind"] == kind)
        .collect();
    assert!(!lines.is_empty(), "{kind}");
    lines
}

#[test]
fn documents_are_read_as_recorded() {
    let mut failures = Vec::new();
    for line in golden("parse") {
        let input = line["input"].as_str().unwrap();
        let actual = parse_case(input);
        for column in recorded(input) {
            let index = PARSE_COLUMNS
                .iter()
                .position(|name| name == column)
                .unwrap();
            let expected = line["read"][column].as_str().unwrap_or("<error>");
            // What a document is written back as is recorded when it is read.
            if *column == "emitted" && line["read"]["value"].is_null() {
                continue;
            }
            if actual[index] != expected {
                failures.push(format!(
                    "{column} of {input:?}: expected {expected:?}, read {:?}",
                    actual[index]
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn strings_are_written_as_recorded() {
    for line in golden("string") {
        let text = line["text"].as_str().unwrap();
        let expected: Vec<&str> = line["written"]
            .as_array()
            .unwrap()
            .iter()
            .map(|written| written.as_str().unwrap())
            .collect();
        assert_eq!(string_case(text), expected, "{text:?}");
    }
}

#[test]
fn reports_and_tagged_values_are_written_as_recorded() {
    for (kind, actual) in [("report", report_cases()), ("tagged", tagged_cases())] {
        let recorded = golden(kind);
        assert_eq!(recorded.len(), actual.len(), "{kind}");
        for (line, (name, written)) in recorded.iter().zip(actual) {
            assert_eq!(line["name"], name.as_str(), "{kind}");
            assert_eq!(
                line["written"].as_str().unwrap_or("<error>"),
                written,
                "{kind} {name}"
            );
        }
    }
}

/// The documents `serde_yaml` read otherwise are syntax that libyaml (YAML
/// 1.1) and the parser used now (YAML 1.2) scan differently. None is written
/// by DVC or by this program. A change of this list is a change of behaviour.
#[test]
fn documents_read_differently_from_serde_yaml_are_the_recorded_ones() {
    let mut reasons = BTreeMap::<String, usize>::new();
    for line in golden("parse") {
        if !line["serde_yaml"].is_null() {
            *reasons
                .entry(line["why"].as_str().unwrap().to_owned())
                .or_default() += 1;
        }
    }
    let expected = BTreeMap::from(EXPECTED_DIFFERENCES.map(|(why, count)| (why.to_owned(), count)));
    assert_eq!(reasons, expected);
}

#[test]
fn a_read_error_names_the_place_and_the_position() {
    let error = yaml::from_str::<Doc>("outs:\n- path: a\n  size: many\n").unwrap_err();
    assert_eq!(
        error.to_string(),
        "outs[0].size: invalid type: string \"many\", expected u64 at line 3 column 9"
    );
    let error = yaml::from_str::<Value>("a: [1,\n").unwrap_err();
    assert_eq!(error.to_string(), "unclosed bracket '[' at line 1 column 4");
    let error = yaml::from_str::<Value>("a: 1\na: 2\n").unwrap_err();
    assert_eq!(
        error.to_string(),
        "duplicate entry with key \"a\" at line 1 column 1"
    );
}

#[test]
fn a_value_is_edited_in_place_and_absent_keys_read_as_null() {
    let mut value: Value = yaml::from_str("outs:\n- path: a\n  cloud: ~\n").unwrap();
    assert_eq!(value["outs"][0]["path"].as_str(), Some("a"));
    assert_eq!(value["outs"][1]["path"], Value::Null);
    assert_eq!(value["missing"]["deeper"], Value::Null);
    assert!(value.get("missing").is_none());
    value["outs"][0]["cloud"]["workspace-mgr"]["version_id"] = "v1".into();
    value["outs"][0]["size"] = 3u64.into();
    value["outs"][0]["path"] = "b".into();
    assert_eq!(
        yaml::to_string(&value).unwrap(),
        "outs:\n- path: b\n  cloud:\n    workspace-mgr:\n      version_id: v1\n  size: 3\n"
    );
    let cloud = value["outs"][0]["cloud"].as_mapping_mut().unwrap();
    let binding = cloud.remove("workspace-mgr").unwrap();
    assert!(cloud.is_empty());
    cloud.insert(Value::String("other".into()), binding);
    assert!(cloud.contains_key("other"));
    assert_eq!(cloud.len(), 1);
    assert_eq!(
        dump(&value["outs"][0]["cloud"]),
        "{\"other\" => {\"version_id\" => \"v1\"}}"
    );
}

#[test]
#[should_panic(expected = "cannot access key \"b\" in YAML string")]
fn a_key_of_a_scalar_cannot_be_assigned() {
    let mut value: Value = yaml::from_str("a: text\n").unwrap();
    value["a"]["b"] = "c".into();
}

#[test]
fn mappings_compare_without_regard_to_order_and_numbers_by_kind() {
    let read = |text: &str| yaml::from_str::<Value>(text).unwrap();
    assert_eq!(read("{a: 1, b: 2}"), read("{b: 2, a: 1}"));
    assert_ne!(read("[1, 2]"), read("[2, 1]"));
    assert_ne!(read("1"), read("1.0"));
    assert_ne!(read("1"), read("'1'"));
    assert_eq!(read(".nan"), read(".NaN"));
    assert_eq!(read("!a 1"), read("!a 1"));
    assert_ne!(read("!a 1"), read("!b 1"));
}

/// Rust and `ryu`, which `serde_yaml` used, print the same shortest digits
/// except for a value exactly halfway between two candidates.
#[test]
fn a_float_halfway_between_two_shortest_forms_is_written_as_ryu_wrote_it() {
    let written = |value: f64| yaml::to_string(&value).unwrap();
    let single = |value: f32| yaml::to_string(&value).unwrap();
    // Halfway: Rust prints -522429.13, 360073.13, 44348.313 and
    // -730.3811645507813.
    assert_eq!(single(-(522_429.0 + 0.125)), "-522429.12\n");
    assert_eq!(single(360_073.0 + 0.125), "360073.12\n");
    assert_eq!(single(44_348.0 + 0.3125), "44348.312\n");
    assert_eq!(written(-(730.0 + 6245.0 / 16384.0)), "-730.3811645507812\n");
    // Where the notation changes.
    assert_eq!(written(0.5), "0.5\n");
    assert_eq!(written(-0.0), "-0.0\n");
    assert_eq!(written(1e15), "1000000000000000.0\n");
    assert_eq!(written(1e16), "1e16\n");
    assert_eq!(written(1.5e-5), "0.000015\n");
    assert_eq!(written(1.5e-6), "1.5e-6\n");
    assert_eq!(written(f64::MIN_POSITIVE), "2.2250738585072014e-308\n");
    assert_eq!(written(5e-324), "5e-324\n");
    assert_eq!(single(f32::MAX), "3.4028235e38\n");
    assert_eq!(single(1e12), "1000000000000.0\n");
    assert_eq!(single(1e13), "1e13\n");
    assert_eq!(single(1e-6), "0.000001\n");
    assert_eq!(single(1e-7), "1e-7\n");
}

/// libyaml ended a line at U+2028 and U+2029 and kept them in a scalar that
/// ran over them; the parser used now reads them as text. Such a document is
/// refused, so that no scalar is read with another value than before.
#[test]
fn an_unescaped_line_or_paragraph_separator_is_refused() {
    for text in [
        "k: 'a\u{2028}  b'\n",
        "k: a\u{2029}b\n",
        "a: 1\u{2028}b: 2\n",
    ] {
        let error = yaml::from_str::<Value>(text).unwrap_err().to_string();
        assert!(error.contains("is not supported unescaped"), "{error}");
    }
    let read: Value = yaml::from_str("k: \"a\\u2028b\\Lc\\Pd\"\n").unwrap();
    assert_eq!(read["k"].as_str(), Some("a\u{2028}b\u{2028}c\u{2029}d"));
    // What is written for such a string is unchanged, and is refused when
    // read back.
    let written = yaml::to_string(&["a\u{2028}b"]).unwrap();
    assert_eq!(written, "- 'a\u{2028}  b'\n");
    assert!(yaml::from_str::<Value>(&written).is_err());
}

/// libyaml also ended a line at U+0085 and read it as a line feed.
#[test]
fn a_next_line_character_ends_a_line() {
    let read: Value = yaml::from_str("a: 1\u{85}b: 'x\u{85}  y'\u{85}").unwrap();
    assert_eq!(dump(&read), "{\"a\" => u1, \"b\" => \"x y\"}");
}
