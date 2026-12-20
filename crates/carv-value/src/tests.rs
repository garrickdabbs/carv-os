extern crate std;

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use proptest::prelude::*;

use crate::cbor::{self, DecodeError, ErrorKind, decode, encode};
use crate::render::{duration, size, time};
use crate::schema::{Arg, ArgKind, Schema, SchemaError, Type};
use crate::{ShapeError, Table, Value};

fn s(x: &str) -> String {
    String::from(x)
}

// ---------------------------------------------------------------- CBOR

#[test]
fn scalars_encode_to_the_expected_bytes() {
    let cases: Vec<(Value, Vec<u8>)> = vec![
        (Value::Null, vec![0xf6]),
        (Value::Bool(false), vec![0xf4]),
        (Value::Bool(true), vec![0xf5]),
        (Value::Int(0), vec![0x00]),
        (Value::Int(23), vec![0x17]),
        (Value::Int(24), vec![0x18, 24]),
        (Value::Int(256), vec![0x19, 0x01, 0x00]),
        (Value::Int(-1), vec![0x20]),
        (Value::Int(-500), vec![0x39, 0x01, 0xf3]),
        (
            Value::Int(i64::MIN),
            vec![0x3b, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
        ),
        (Value::Float(1.5), vec![0xfb, 0x3f, 0xf8, 0, 0, 0, 0, 0, 0]),
        (
            Value::Float(f64::from_bits(0x7ff0_0000_0000_0001)),
            vec![0xfb, 0x7f, 0xf8, 0, 0, 0, 0, 0, 0],
        ),
        (Value::from("hi"), vec![0x62, b'h', b'i']),
        (Value::Bytes(vec![1, 2]), vec![0x42, 1, 2]),
        (
            Value::Size(1536),
            vec![0xda, 0x43, 0x41, 0x52, 0x03, 0x19, 0x06, 0x00],
        ),
        (Value::CapRef(2), vec![0xda, 0x43, 0x41, 0x52, 0x05, 0x02]),
        (
            Value::Path(s("a")),
            vec![0xda, 0x43, 0x41, 0x52, 0x04, 0x61, b'a'],
        ),
        (Value::Time(-1), vec![0xda, 0x43, 0x41, 0x52, 0x01, 0x20]),
        (Value::Duration(5), vec![0xda, 0x43, 0x41, 0x52, 0x02, 0x05]),
    ];
    for (v, bytes) in cases {
        assert_eq!(encode(&v), bytes, "{v:?}");
        assert_eq!(decode(&bytes).unwrap(), v, "{bytes:02x?}");
    }
}

#[test]
fn containers_encode_in_order() {
    let rec = Value::record([("b", Value::Int(1)), ("a", Value::Null)]).unwrap();
    assert_eq!(encode(&rec), [0xa2, 0x61, b'b', 0x01, 0x61, b'a', 0xf6]);
    let table = Value::table(["n"], [[Value::Int(7)]]).unwrap();
    assert_eq!(
        encode(&table),
        [
            0xda, 0x43, 0x41, 0x52, 0x06, 0x82, 0x81, 0x61, b'n', 0x81, 0x81, 0x07
        ]
    );
    assert_eq!(decode(&encode(&table)).unwrap(), table);
    let list = Value::List(vec![Value::Int(1), Value::List(vec![])]);
    assert_eq!(encode(&list), [0x82, 0x01, 0x80]);
}

fn kind_of(bytes: &[u8]) -> ErrorKind {
    decode(bytes).unwrap_err().kind
}

#[test]
fn the_decoder_accepts_only_the_one_encoding() {
    // Longer heads than needed.
    assert_eq!(kind_of(&[0x18, 0x05]), ErrorKind::NotShortest);
    assert_eq!(kind_of(&[0x19, 0x00, 0xff]), ErrorKind::NotShortest);
    assert_eq!(
        kind_of(&[0x61 + 0x1f - 0x1f, b'a', 0x00]),
        ErrorKind::Trailing
    );
    assert_eq!(kind_of(&[0x78, 0x01, b'a']), ErrorKind::NotShortest);
    // Indefinite lengths, other simple values and float widths, reserved information.
    assert_eq!(kind_of(&[0x9f, 0xff]), ErrorKind::Unsupported);
    assert_eq!(kind_of(&[0x5f, 0xff]), ErrorKind::Unsupported);
    assert_eq!(kind_of(&[0xf7]), ErrorKind::Unsupported);
    assert_eq!(kind_of(&[0xf8, 0x20]), ErrorKind::Unsupported);
    assert_eq!(kind_of(&[0xf9, 0x3c, 0x00]), ErrorKind::Unsupported);
    assert_eq!(kind_of(&[0xfa, 0x3f, 0xc0, 0, 0]), ErrorKind::Unsupported);
    assert_eq!(kind_of(&[0x1c]), ErrorKind::Unsupported);
    // A NaN other than the canonical one.
    assert_eq!(
        kind_of(&[0xfb, 0x7f, 0xf0, 0, 0, 0, 0, 0, 1]),
        ErrorKind::OutOfRange
    );
    // Integers beyond i64, capability indexes beyond u32.
    assert_eq!(
        kind_of(&[0x1b, 0x80, 0, 0, 0, 0, 0, 0, 0]),
        ErrorKind::OutOfRange
    );
    assert_eq!(
        kind_of(&[0x3b, 0x80, 0, 0, 0, 0, 0, 0, 0]),
        ErrorKind::OutOfRange
    );
    assert_eq!(
        kind_of(&[0xda, 0x43, 0x41, 0x52, 0x05, 0x1b, 0, 0, 0, 1, 0, 0, 0, 0]),
        ErrorKind::OutOfRange
    );
    // Unknown tags and tags around the wrong item.
    assert_eq!(kind_of(&[0xc1, 0x00]), ErrorKind::BadTag);
    assert_eq!(
        kind_of(&[0xda, 0x43, 0x41, 0x52, 0x03, 0x20]),
        ErrorKind::BadTag
    );
    assert_eq!(
        kind_of(&[0xda, 0x43, 0x41, 0x52, 0x04, 0x01]),
        ErrorKind::BadTag
    );
    // Text that is not UTF-8; keys that are not text or repeat.
    assert_eq!(kind_of(&[0x61, 0xff]), ErrorKind::InvalidUtf8);
    assert_eq!(kind_of(&[0xa1, 0x01, 0x01]), ErrorKind::KeyNotText);
    assert_eq!(
        kind_of(&[0xa2, 0x61, b'a', 0x01, 0x61, b'a', 0x02]),
        ErrorKind::DuplicateName
    );
    // Ragged tables, repeated columns.
    let tag = [0xda, 0x43, 0x41, 0x52, 0x06];
    let with = |body: &[u8]| [&tag[..], body].concat();
    assert_eq!(
        kind_of(&with(&[0x82, 0x81, 0x61, b'n', 0x81, 0x82, 0x01, 0x02])),
        ErrorKind::BadTable
    );
    assert_eq!(
        kind_of(&with(&[0x82, 0x82, 0x61, b'n', 0x61, b'n', 0x80])),
        ErrorKind::DuplicateName
    );
    assert_eq!(kind_of(&with(&[0x81, 0x80])), ErrorKind::BadTable);
    // Truncation and trailing bytes.
    assert_eq!(kind_of(&[]), ErrorKind::Truncated);
    assert_eq!(kind_of(&[0x62, b'a']), ErrorKind::Truncated);
    assert_eq!(kind_of(&[0x00, 0x00]), ErrorKind::Trailing);
    // A huge claimed length costs nothing: it is refused before anything is allocated.
    assert_eq!(
        kind_of(&[0x9b, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]),
        ErrorKind::Truncated
    );
}

#[test]
fn nesting_is_limited() {
    let mut v = Value::Null;
    for _ in 0..cbor::MAX_DEPTH {
        v = Value::List(vec![v]);
    }
    assert_eq!(decode(&encode(&v)).unwrap(), v);
    let deeper = Value::List(vec![v]);
    assert_eq!(
        decode(&encode(&deeper)),
        Err(DecodeError {
            at: cbor::MAX_DEPTH,
            kind: ErrorKind::TooDeep
        })
    );
}

#[test]
fn shapes_are_checked_when_built() {
    assert_eq!(
        Value::record([("a", Value::Null), ("a", Value::Null)]),
        Err(ShapeError::DuplicateName(s("a")))
    );
    assert_eq!(
        Table::new(vec![s("a"), s("b")], vec![vec![Value::Null]]),
        Err(ShapeError::RowLength { row: 0, len: 1 })
    );
    assert_eq!(
        Table::new(vec![s("a"), s("a")], vec![]),
        Err(ShapeError::DuplicateName(s("a")))
    );
    let t = Table::new(vec![s("a")], vec![vec![Value::Int(1)]]).unwrap();
    let rec: Vec<Vec<(&str, &Value)>> = t.records().collect();
    assert_eq!(rec, [vec![("a", &Value::Int(1))]]);
}

#[test]
fn nans_are_equal_and_signed_zeroes_are_not() {
    assert_eq!(Value::Float(f64::NAN), Value::Float(-f64::NAN));
    assert_ne!(Value::Float(0.0), Value::Float(-0.0));
    assert_ne!(Value::Int(1), Value::Size(1));
    assert_ne!(Value::Str(s("a")), Value::Path(s("a")));
}

fn arb_name() -> impl Strategy<Value = String> {
    "[a-z]{1,6}"
}

fn arb_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::Int),
        any::<f64>().prop_map(Value::Float),
        ".{0,12}".prop_map(Value::Str),
        proptest::collection::vec(any::<u8>(), 0..16).prop_map(Value::Bytes),
        any::<i64>().prop_map(Value::Time),
        any::<i64>().prop_map(Value::Duration),
        any::<u64>().prop_map(Value::Size),
        "[a-z/]{0,12}".prop_map(Value::Path),
        any::<u32>().prop_map(Value::CapRef),
    ];
    leaf.prop_recursive(4, 48, 6, |inner| {
        prop_oneof![
            proptest::collection::vec(inner.clone(), 0..6).prop_map(Value::List),
            proptest::collection::btree_map(arb_name(), inner.clone(), 0..5)
                .prop_map(|m| Value::Record(m.into_iter().collect())),
            (1usize..4, 0usize..4).prop_flat_map(move |(cols, rows)| {
                (
                    proptest::collection::btree_set(arb_name(), cols),
                    proptest::collection::vec(
                        proptest::collection::vec(inner.clone(), cols..=cols),
                        rows,
                    ),
                )
                    .prop_map(|(names, rows)| {
                        let names: Vec<String> = names.into_iter().collect();
                        // The set may have fewer names than asked for: cut rows to fit.
                        let rows = rows
                            .into_iter()
                            .map(|mut r| {
                                r.truncate(names.len());
                                r
                            })
                            .collect();
                        Value::Table(Table::new(names, rows).unwrap())
                    })
            }),
        ]
    })
}

proptest! {
    #[test]
    fn every_value_round_trips(v in arb_value()) {
        let bytes = encode(&v);
        prop_assert_eq!(decode(&bytes).unwrap(), v.clone());
        // And the encoding is the only one: re-encoding the decoded value gives the same bytes.
        prop_assert_eq!(encode(&decode(&bytes).unwrap()), bytes);
    }

    #[test]
    fn whatever_decodes_re_encodes_to_the_same_bytes(
        bytes in proptest::collection::vec(any::<u8>(), 0..64),
    ) {
        if let Ok(v) = decode(&bytes) {
            prop_assert_eq!(encode(&v), bytes);
        }
    }

    #[test]
    fn damaged_encodings_never_panic(v in arb_value(), at in any::<usize>(), byte in any::<u8>()) {
        let mut bytes = encode(&v);
        let i = at % bytes.len();
        bytes[i] = byte;
        let _ = decode(&bytes);
        let _ = decode(&bytes[..i]);
    }
}

// ---------------------------------------------------------------- schema

fn ls_schema() -> Schema {
    Schema {
        name: s("ls"),
        summary: s("List a directory"),
        args: vec![
            Arg {
                name: s("path"),
                kind: ArgKind::Positional,
                ty: Type::Optional(Box::new(Type::Path)),
                required: false,
                doc: s("Directory to list (default: the current one)"),
            },
            Arg {
                name: s("all"),
                kind: ArgKind::Switch,
                ty: Type::Bool,
                required: false,
                doc: s("Include names starting with a dot"),
            },
        ],
        input: Type::Null,
        output: Type::Table(vec![
            (s("name"), Type::Str),
            (s("kind"), Type::Str),
            (s("size"), Type::Size),
            (s("modified"), Type::Time),
        ]),
        caps: vec![s("vstore:read")],
    }
}

#[test]
fn schemas_round_trip_through_values_and_bytes() {
    let schema = ls_schema();
    assert_eq!(Schema::from_value(&schema.to_value()).unwrap(), schema);
    assert_eq!(Schema::decode(&schema.encode()).unwrap(), schema);
    assert_eq!(
        schema.output.to_string(),
        "table{name: str, kind: str, size: size, modified: time}"
    );
    assert_eq!(schema.args[0].ty.to_string(), "path?");
    assert_eq!(
        Type::List(Box::new(Type::Record(vec![(s("a"), Type::Int)]))).to_string(),
        "list<record{a: int}>"
    );
}

#[test]
fn malformed_schemas_are_refused() {
    let mut v = ls_schema().to_value();
    if let Value::Record(fields) = &mut v {
        fields.retain(|(n, _)| n != "caps");
    }
    assert_eq!(Schema::from_value(&v), Err(SchemaError::Field("caps")));
    assert_eq!(
        Type::from_value(&Value::from("integer")),
        Err(SchemaError::UnknownType(s("integer")))
    );
    assert!(Type::from_value(&Value::Int(1)).is_err());
    assert!(matches!(
        Schema::decode(&[0xff]),
        Err(SchemaError::Decode(_))
    ));
    assert!(Schema::from_value(&Value::Null).is_err());
}

#[test]
fn types_accept_matching_values() {
    let row = |n: &str, sz: u64| [Value::from(n), Value::Size(sz)];
    let table = Value::table(["name", "size"], [row("a", 1), row("b", 2)]).unwrap();
    let t = Type::Table(vec![(s("size"), Type::Size)]);
    assert!(t.accepts(&table));
    assert!(!Type::Table(vec![(s("size"), Type::Int)]).accepts(&table));
    assert!(!Type::Table(vec![(s("owner"), Type::Str)]).accepts(&table));
    let rec = Value::record([("a", Value::Int(1)), ("b", Value::Null)]).unwrap();
    assert!(Type::Record(vec![(s("a"), Type::Int)]).accepts(&rec));
    assert!(!Type::Record(vec![(s("c"), Type::Int)]).accepts(&rec));
    assert!(Type::Optional(Box::new(Type::Int)).accepts(&Value::Null));
    assert!(Type::Optional(Box::new(Type::Int)).accepts(&Value::Int(3)));
    assert!(!Type::Int.accepts(&Value::Size(3)));
    assert!(Type::List(Box::new(Type::Int)).accepts(&Value::List(vec![Value::Int(1)])));
    assert!(!Type::List(Box::new(Type::Int)).accepts(&Value::List(vec![Value::Null])));
    assert!(Type::Any.accepts(&table));
    assert!(Type::Cap.accepts(&Value::CapRef(0)));
}

proptest! {
    #[test]
    fn every_value_has_the_type_of_its_kind(v in arb_value()) {
        let t = Type::from_value(&Value::from(v.kind()));
        // Containers have no plain-name type; scalars do, and accept their own values.
        if let Ok(t) = t {
            prop_assert!(t.accepts(&v));
        }
        prop_assert!(Type::Any.accepts(&v));
    }
}

// ---------------------------------------------------------------- units

#[test]
fn sizes_durations_and_times_read_like_a_person_would_write_them() {
    assert_eq!(size(0), "0 B");
    assert_eq!(size(1023), "1023 B");
    assert_eq!(size(1024), "1.0 KiB");
    assert_eq!(size(1536), "1.5 KiB");
    assert_eq!(size(1024 * 1024 - 1), "1.0 MiB");
    assert_eq!(size(5 << 30), "5.0 GiB");
    assert_eq!(size(u64::MAX), "16.0 EiB");
    assert_eq!(duration(0), "0ns");
    assert_eq!(duration(999), "999ns");
    assert_eq!(duration(1_500), "1µs");
    assert_eq!(duration(250_000_000), "250ms");
    assert_eq!(duration(3_723_000_000_000), "1h 2m 3s");
    assert_eq!(duration(86_400_000_000_000 + 5_000_000_000), "1d 5s");
    assert_eq!(duration(-300_000_000_000), "-5m");
    assert_eq!(duration(i64::MIN), "-106751d 23h 47m 16s");
    assert_eq!(time(0), "1970-01-01 00:00:00");
    assert_eq!(time(1_797_635_380_123_000_000), "2026-12-18 23:09:40");
    assert_eq!(time(-1), "1969-12-31 23:59:59");
    assert_eq!(time(i64::MAX), "2262-04-11 23:47:16");
}

// ---------------------------------------------------------------- JSON

#[test]
fn json_maps_every_kind() {
    let big = alloc::format!("1{}.0", "0".repeat(300));
    use crate::json::to_json;
    let cases: &[(Value, &str)] = &[
        (Value::Null, "null"),
        (Value::Bool(true), "true"),
        (Value::Int(-42), "-42"),
        (Value::Float(1.5), "1.5"),
        (Value::Float(2.0), "2.0"),
        (Value::Float(-0.0), "-0.0"),
        (Value::Float(1e300), big.as_str()),
        (Value::Float(f64::NAN), "null"),
        (Value::Float(f64::NEG_INFINITY), "null"),
        (Value::Str(s("a\"b\\c\n\u{1}é")), r#""a\"b\\c\n\u0001é""#),
        (Value::Path(s("/home/alice")), r#""/home/alice""#),
        (Value::Bytes(vec![0, 255]), "[0,255]"),
        (
            Value::Time(1_797_635_380_123_000_000),
            r#""2026-12-18T23:09:40.123Z""#,
        ),
        (Value::Time(0), r#""1970-01-01T00:00:00Z""#),
        (Value::Time(i64::MAX), r#""2262-04-11T23:47:16.854775807Z""#),
        (Value::Time(-1), r#""1969-12-31T23:59:59.999999999Z""#),
        (Value::Duration(1_500), "1500"),
        (Value::Size(4096), "4096"),
        (Value::CapRef(3), r#"{"cap":3}"#),
        (Value::List(vec![]), "[]"),
        (Value::Record(vec![]), "{}"),
        (
            Value::record([("a", Value::Int(1)), ("b", Value::List(vec![Value::Null]))]).unwrap(),
            r#"{"a":1,"b":[null]}"#,
        ),
        (
            Value::table(["n", "x"], [[Value::Int(1), Value::Bool(false)]]).unwrap(),
            r#"[{"n":1,"x":false}]"#,
        ),
    ];
    for (v, want) in cases {
        assert_eq!(to_json(v), *want, "{v:?}");
    }
}

#[test]
fn json_pretty_indents_by_two() {
    let v = Value::record([
        ("name", Value::from("ls")),
        (
            "args",
            Value::List(vec![Value::record([("a", Value::Int(1))]).unwrap()]),
        ),
        ("caps", Value::List(vec![])),
        ("cap", Value::CapRef(0)),
    ])
    .unwrap();
    assert_eq!(
        crate::json::to_json_pretty(&v),
        "{\n  \"name\": \"ls\",\n  \"args\": [\n    {\n      \"a\": 1\n    }\n  ],\n  \
         \"caps\": [],\n  \"cap\": {\"cap\": 0}\n}\n"
    );
}

proptest! {
    #[test]
    fn json_is_always_valid(v in arb_value()) {
        for text in [crate::json::to_json(&v), crate::json::to_json_pretty(&v)] {
            let parsed: Result<serde_json::Value, _> = serde_json::from_str(&text);
            prop_assert!(parsed.is_ok(), "{text}");
        }
    }

    #[test]
    fn json_keeps_strings(text in any::<String>()) {
        let json = crate::json::to_json(&Value::Str(text.clone()));
        prop_assert_eq!(serde_json::from_str::<serde_json::Value>(&json).unwrap(), serde_json::Value::String(text));
    }
}

#[test]
fn schema_builders_fill_every_field() {
    let schema = Schema::new("ls", "List a directory")
        .with_arg(Arg::positional("path", Type::Path, "Directory").required())
        .with_arg(Arg::switch("all", "Hidden too"))
        .with_arg(Arg::named("depth", Type::Int, "Levels"))
        .with_input(Type::Null)
        .with_output(Type::List(Box::new(Type::Str)))
        .with_cap("vstore:read");
    assert_eq!(schema.args.len(), 3);
    assert!(schema.args[0].required && !schema.args[1].required);
    assert_eq!(schema.args[1].kind, ArgKind::Switch);
    assert_eq!(schema.args[1].ty, Type::Bool);
    assert_eq!(schema.args[2].kind, ArgKind::Named);
    assert_eq!(schema.caps, vec![s("vstore:read")]);
    assert_eq!(Schema::decode(&schema.encode()), Ok(schema));
}

#[test]
fn help_shows_usage_arguments_and_types() {
    let ls = Schema::new("ls", "List a directory")
        .with_arg(Arg::positional("path", Type::Path, "Directory to list").required())
        .with_arg(Arg::switch("all", "Include hidden entries"))
        .with_arg(Arg::named("depth", Type::Int, "Levels"))
        .with_output(Type::Table(vec![
            (s("name"), Type::Str),
            (s("size"), Type::Size),
        ]))
        .with_cap("vstore:read");
    assert_eq!(
        crate::render::help(&ls),
        "ls: List a directory\n\n\
         usage: ls <path> [--all] [--depth <int>]\n\n\
         \x20 path     path  Directory to list\n\
         \x20 --all          Include hidden entries\n\
         \x20 --depth  int   Levels\n\n\
         input   null\n\
         output  table{name: str, size: size}\n\
         caps    vstore:read\n"
    );
    let date = Schema::new("date", "Print the\x1b[2J time").with_cap("time");
    assert_eq!(
        crate::render::help(&date),
        "date: Print the\\u{1b}[2J time\n\nusage: date\n\ninput   null\noutput  null\ncaps    time\n"
    );
    assert!(crate::render::help(&Schema::new("x", "y")).ends_with("caps    none\n"));
}

#[test]
fn a_string_on_its_own_renders_as_text() {
    use crate::render::render;
    assert_eq!(render(&Value::from("a\n\tb\n")), "a\n\tb\n");
    assert_eq!(render(&Value::from("one line")), "one line\n");
    assert_eq!(render(&Value::from("x\x1b[2J\r")), "x\\u{1b}[2J\\r\n");
    assert_eq!(render(&Value::from("")), "\n");
    // Inside a list it stays on one line.
    assert_eq!(render(&Value::List(vec![Value::from("a\nb")])), "a\\nb\n");
}

#[test]
fn json_reads_back() {
    use crate::json::{JsonError, from_json};
    let ok = |t: &str| from_json(t).unwrap();
    assert_eq!(ok(" null "), Value::Null);
    assert_eq!(
        ok("[true,false]"),
        Value::List(vec![Value::Bool(true), Value::Bool(false)])
    );
    assert_eq!(ok("-12"), Value::Int(-12));
    assert_eq!(ok("1.0"), Value::Float(1.0));
    assert_eq!(ok("1e2"), Value::Float(100.0));
    assert_eq!(
        ok("9223372036854775808"),
        Value::Float(9223372036854775808.0)
    );
    assert_eq!(
        ok(r#""a\"\\\/\b\f\n\r\t\u00e9\ud83d\ude00""#),
        Value::from("a\"\\/\u{8}\u{c}\n\r\té😀")
    );
    assert_eq!(
        ok(r#"{"b": 1, "a": [ {} ]}"#),
        Value::record([
            ("b", Value::Int(1)),
            ("a", Value::List(vec![Value::Record(vec![])]))
        ])
        .unwrap()
    );
    let err = |t: &str| from_json(t).unwrap_err().reason;
    for (text, reason) in [
        ("", "unexpected end"),
        ("nul", "not a JSON value"),
        ("01", "a number has a leading zero"),
        ("1.", "a fraction needs digits"),
        ("1e", "an exponent needs digits"),
        ("-", "a number needs digits"),
        ("1e999", "a number too large"),
        ("[1,]", "not a JSON value"),
        ("[1 2]", "expected , or ]"),
        ("{1:2}", "expected a string key"),
        ("{\"a\" 1}", "expected :"),
        ("{\"a\":1,\"a\":2}", "a key given twice"),
        ("\"abc", "a string is not closed"),
        ("\"\t\"", "a control character in a string"),
        ("\"\\x\"", "bad escape"),
        ("\"\\ud800\"", "a lone surrogate"),
        ("\"\\ud800\\u0041\"", "a lone surrogate"),
        ("\"\\uzzzz\"", "bad \\u escape"),
        ("1 2", "text after the value"),
        ("'a'", "not a JSON value"),
    ] {
        assert_eq!(err(text), reason, "{text}");
    }
    let deep = "[".repeat(crate::json::MAX_DEPTH + 2);
    assert_eq!(
        from_json(&deep).unwrap_err(),
        JsonError {
            at: crate::json::MAX_DEPTH + 1,
            reason: "nested too deeply"
        }
    );
}

/// Values made only of the kinds JSON has.
fn arb_json_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::Int),
        any::<f64>()
            .prop_filter("finite", |f| f.is_finite())
            .prop_map(Value::Float),
        any::<String>().prop_map(Value::Str),
    ];
    leaf.prop_recursive(4, 32, 6, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(Value::List),
            prop::collection::btree_map(any::<String>(), inner, 0..6)
                .prop_map(|m| Value::Record(m.into_iter().collect())),
        ]
    })
}

proptest! {
    #[test]
    fn json_round_trips_json_kinds(v in arb_json_value()) {
        for text in [crate::json::to_json(&v), crate::json::to_json_pretty(&v)] {
            prop_assert_eq!(crate::json::from_json(&text), Ok(v.clone()));
        }
    }

    #[test]
    fn json_reader_never_panics(text in any::<String>()) {
        let _ = crate::json::from_json(&text);
    }
}
