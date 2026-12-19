//! Golden-file tests for the renderer (P6.1): each case renders a value and compares it with
//! `tests/golden/<case>.txt`. To accept a deliberate change, run with `UPDATE_GOLDEN=1` and
//! review the diff of the files.

use std::path::PathBuf;

use carv_value::render::render;
use carv_value::{Table, Value};

/// 2026-12-18 18:23:05 UTC, in nanoseconds.
const T: i64 = 1_797_618_185_000_000_000;
const MIN: i64 = 60_000_000_000;

fn check(case: &str, v: &Value) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(format!("{case}.txt"));
    let got = render(v);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &got).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e} (run with UPDATE_GOLDEN=1)", path.display()));
    assert_eq!(
        got, want,
        "{case}: rendering changed (UPDATE_GOLDEN=1 to accept)"
    );
}

fn s(x: &str) -> Value {
    Value::from(x)
}

#[test]
fn a_directory_listing() {
    let row = |name: &str, kind: &str, size: Option<u64>, ago: i64| {
        [
            s(name),
            s(kind),
            size.map_or(Value::Null, Value::Size),
            Value::Time(T - ago * MIN),
        ]
    };
    let v = Value::table(
        ["name", "kind", "size", "modified"],
        [
            row("notes.txt", "file", Some(1_536), 5),
            row("photos", "dir", None, 60 * 24),
            row("kernel.elf", "file", Some(271_360), 0),
            row("big.iso", "file", Some(5_905_580_032), 60 * 24 * 40),
        ],
    )
    .unwrap();
    check("ls", &v);
}

#[test]
fn a_list_of_records_becomes_a_table() {
    let rec = |fields: Vec<(&str, Value)>| Value::record(fields).unwrap();
    let v = Value::List(vec![
        rec(vec![
            ("pid", Value::Int(1)),
            ("name", s("init")),
            ("cpu", Value::Float(0.5)),
        ]),
        rec(vec![
            ("pid", Value::Int(12)),
            ("name", s("vstore")),
            ("cpu", Value::Float(12.25)),
            ("budget", Value::Size(16 << 20)),
        ]),
        rec(vec![("pid", Value::Int(7)), ("name", s("cons"))]),
    ]);
    check("ps", &v);
}

#[test]
fn a_record_of_every_kind() {
    let v = Value::record([
        ("path", Value::Path("/home/alice/notes.txt".into())),
        ("size", Value::Size(1_536)),
        ("modified", Value::Time(T)),
        ("age", Value::Duration(3 * 60 * MIN + 2 * MIN)),
        ("tags", Value::List(vec![s("draft"), s("todo")])),
        ("owner", Value::record([("uid", Value::Int(1000))]).unwrap()),
        (
            "history",
            Value::Table(Table::new(vec!["commit".into()], vec![vec![s("ab12")]]).unwrap()),
        ),
        ("bytes", Value::Bytes(vec![0; 42])),
        ("cap", Value::CapRef(3)),
        ("note", s("line one\nline two\ttabbed\u{1b}[0m")),
        ("pinned", Value::Bool(true)),
        ("ratio", Value::Float(-0.125)),
        ("parent", Value::Null),
    ])
    .unwrap();
    check("record", &v);
}

#[test]
fn a_list_of_scalars() {
    let v = Value::List(vec![
        Value::Int(1),
        Value::Int(-2),
        s("three"),
        Value::Null,
        Value::Duration(250_000_000),
        Value::Float(f64::INFINITY),
    ]);
    check("list", &v);
}

#[test]
fn bytes_are_written_as_text_when_they_are_text() {
    check(
        "cat",
        &Value::Bytes(b"hello, CarvOS\nsecond line\n".to_vec()),
    );
    check("binary", &Value::Bytes(vec![0xff, 0xfe, 0x00]));
}

#[test]
fn empty_and_unicode_tables() {
    check(
        "empty",
        &Value::table(["name", "size"], Vec::<[Value; 2]>::new()).unwrap(),
    );
    let v = Value::table(
        ["name", "size"],
        [
            [s("café.txt"), Value::Size(10)],
            [s("naïve résumé.md"), Value::Size(2_048)],
        ],
    )
    .unwrap();
    check("unicode", &v);
}

#[test]
fn scalars_alone() {
    check("scalar-size", &Value::Size(3 << 20));
    check("scalar-time", &Value::Time(T));
    check("empty-list", &Value::List(vec![]));
}
