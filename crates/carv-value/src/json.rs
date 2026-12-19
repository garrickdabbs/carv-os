//! JSON output for values (P6.2): what `--json` and `describe --json` print.
//!
//! JSON has fewer kinds than [`Value`], so the mapping loses the kind of some values; it is for
//! people and other tools to read, while pipelines keep the [`cbor`](crate::cbor) form:
//!
//! | Value | JSON |
//! |---|---|
//! | null, bool, int, str | the same |
//! | float | a number; NaN and infinities become `null` |
//! | time | an RFC 3339 string in UTC (`"2026-12-18T23:09:40.123Z"`) |
//! | duration | nanoseconds, a number |
//! | size | bytes, a number |
//! | path | a string |
//! | bytes | an array of numbers 0–255 |
//! | cap | `{"cap": N}` |
//! | list | an array |
//! | record | an object, fields in order |
//! | table | an array of objects, one per row |

use alloc::string::String;
use core::fmt::Write;

use crate::Value;

/// `v` as compact JSON, with no spaces or newlines.
pub fn to_json(v: &Value) -> String {
    let mut out = String::new();
    write_value(v, None, 0, &mut out);
    out
}

/// `v` as JSON indented by two spaces per level, ending in a newline.
pub fn to_json_pretty(v: &Value) -> String {
    let mut out = String::new();
    write_value(v, Some(2), 0, &mut out);
    out.push('\n');
    out
}

fn write_value(v: &Value, indent: Option<usize>, level: usize, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Int(n) => {
            let _ = write!(out, "{n}");
        }
        Value::Float(f) if f.is_finite() => {
            let _ = write!(out, "{f}");
        }
        Value::Float(_) => out.push_str("null"),
        Value::Str(s) | Value::Path(s) => string(s, out),
        Value::Time(ns) => time(*ns, out),
        Value::Duration(ns) => {
            let _ = write!(out, "{ns}");
        }
        Value::Size(n) => {
            let _ = write!(out, "{n}");
        }
        Value::Bytes(b) => {
            out.push('[');
            for (i, byte) in b.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                let _ = write!(out, "{byte}");
            }
            out.push(']');
        }
        Value::CapRef(n) => {
            let _ = write!(
                out,
                "{{\"cap\":{}{n}}}",
                if indent.is_some() { " " } else { "" }
            );
        }
        Value::List(items) => array(items.iter().map(Item::Value), indent, level, out),
        Value::Record(fields) => object(
            fields.iter().map(|(k, v)| (k.as_str(), v)),
            indent,
            level,
            out,
        ),
        Value::Table(t) => array(t.records().map(Item::Row), indent, level, out),
    }
}

/// An element of a JSON array: a value, or a table row written as an object.
enum Item<'a> {
    Value(&'a Value),
    Row(alloc::vec::Vec<(&'a str, &'a Value)>),
}

fn newline(indent: Option<usize>, level: usize, out: &mut String) {
    if let Some(width) = indent {
        out.push('\n');
        for _ in 0..width * level {
            out.push(' ');
        }
    }
}

fn array<'a>(
    items: impl Iterator<Item = Item<'a>>,
    indent: Option<usize>,
    level: usize,
    out: &mut String,
) {
    out.push('[');
    let mut empty = true;
    for item in items {
        if !empty {
            out.push(',');
        }
        empty = false;
        newline(indent, level + 1, out);
        match item {
            Item::Value(v) => write_value(v, indent, level + 1, out),
            Item::Row(fields) => object(fields.into_iter(), indent, level + 1, out),
        }
    }
    if !empty {
        newline(indent, level, out);
    }
    out.push(']');
}

fn object<'a>(
    fields: impl Iterator<Item = (&'a str, &'a Value)>,
    indent: Option<usize>,
    level: usize,
    out: &mut String,
) {
    out.push('{');
    let mut empty = true;
    for (key, v) in fields {
        if !empty {
            out.push(',');
        }
        empty = false;
        newline(indent, level + 1, out);
        string(key, out);
        out.push(':');
        if indent.is_some() {
            out.push(' ');
        }
        write_value(v, indent, level + 1, out);
    }
    if !empty {
        newline(indent, level, out);
    }
    out.push('}');
}

/// A JSON string literal (RFC 8259): quotes, backslashes and control characters escaped.
fn string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// RFC 3339 in UTC, with the fraction of a second trimmed of trailing zeros.
fn time(ns: i64, out: &mut String) {
    let secs = ns.div_euclid(1_000_000_000);
    let frac = ns.rem_euclid(1_000_000_000);
    let Some(t) = carv_rtc::DateTime::from_unix(secs) else {
        // Unreachable: every i64 of nanoseconds lies within years 1677–2262.
        let _ = write!(out, "{ns}");
        return;
    };
    let _ = write!(
        out,
        "\"{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        t.year, t.month, t.day, t.hour, t.minute, t.second
    );
    if frac != 0 {
        let mut digits = alloc::format!("{frac:09}");
        while digits.ends_with('0') {
            digits.pop();
        }
        let _ = write!(out, ".{digits}");
    }
    out.push_str("Z\"");
}
