//! JSON for values: what `--json`, `describe --json` and `to-json` print (P6.2), and what
//! `from-json` reads ([`from_json`], P6.4).
//!
//! JSON has fewer kinds than [`Value`], so the mapping loses the kind of some values; it is for
//! people and other tools to read, while pipelines keep the [`cbor`](crate::cbor) form:
//!
//! | Value | JSON |
//! |---|---|
//! | null, bool, int, str | the same |
//! | float | a number, with a `.0` if it is whole (so it reads back as a float); NaN and infinities become `null` |
//! | time | an RFC 3339 string in UTC (`"2026-12-18T23:09:40.123Z"`) |
//! | duration | nanoseconds, a number |
//! | size | bytes, a number |
//! | path | a string |
//! | bytes | an array of numbers 0–255 |
//! | cap | `{"cap": N}` |
//! | list | an array |
//! | record | an object, fields in order |
//! | table | an array of objects, one per row |
//!
//! [`from_json`] reads strict RFC 8259 JSON back: `null`, booleans and strings as themselves,
//! numbers without a fraction or exponent that fit an `i64` as ints and other numbers as
//! floats, arrays as lists and objects as records (a key given twice is an error). So a value
//! made only of null, bool, int, float, str, list and record (finite floats, no repeated field
//! names) reads back equal to itself.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::{self, Write};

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
            let start = out.len();
            let _ = write!(out, "{f}");
            if !out[start..].contains(['.', 'e', 'E']) {
                out.push_str(".0");
            }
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

/// Most nested arrays and objects [`from_json`] reads.
pub const MAX_DEPTH: usize = 64;

/// Why text is not JSON [`from_json`] reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonError {
    /// Byte offset where reading stopped.
    pub at: usize,
    /// What was wrong there.
    pub reason: &'static str,
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at byte {}", self.reason, self.at)
    }
}

/// Reads one JSON value (RFC 8259; whitespace around it allowed).
pub fn from_json(text: &str) -> Result<Value, JsonError> {
    let mut p = Parser {
        bytes: text.as_bytes(),
        at: 0,
    };
    p.space();
    let v = p.value(0)?;
    p.space();
    if p.at != p.bytes.len() {
        return Err(p.error("text after the value"));
    }
    Ok(v)
}

struct Parser<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn error(&self, reason: &'static str) -> JsonError {
        JsonError {
            at: self.at,
            reason,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn word(&mut self, word: &[u8], v: Value) -> Result<Value, JsonError> {
        if self.bytes[self.at..].starts_with(word) {
            self.at += word.len();
            Ok(v)
        } else {
            Err(self.error("not a JSON value"))
        }
    }

    fn value(&mut self, depth: usize) -> Result<Value, JsonError> {
        if depth > MAX_DEPTH {
            return Err(self.error("nested too deeply"));
        }
        match self.peek() {
            None => Err(self.error("unexpected end")),
            Some(b'n') => self.word(b"null", Value::Null),
            Some(b't') => self.word(b"true", Value::Bool(true)),
            Some(b'f') => self.word(b"false", Value::Bool(false)),
            Some(b'"') => self.string().map(Value::Str),
            Some(b'[') => {
                self.at += 1;
                let mut items = Vec::new();
                self.space();
                if self.peek() == Some(b']') {
                    self.at += 1;
                    return Ok(Value::List(items));
                }
                loop {
                    self.space();
                    items.push(self.value(depth + 1)?);
                    self.space();
                    match self.peek() {
                        Some(b',') => self.at += 1,
                        Some(b']') => {
                            self.at += 1;
                            return Ok(Value::List(items));
                        }
                        _ => return Err(self.error("expected , or ]")),
                    }
                }
            }
            Some(b'{') => {
                self.at += 1;
                let mut fields: Vec<(String, Value)> = Vec::new();
                self.space();
                if self.peek() == Some(b'}') {
                    self.at += 1;
                    return Ok(Value::Record(fields));
                }
                loop {
                    self.space();
                    if self.peek() != Some(b'"') {
                        return Err(self.error("expected a string key"));
                    }
                    let key_at = self.at;
                    let key = self.string()?;
                    if fields.iter().any(|(k, _)| *k == key) {
                        return Err(JsonError {
                            at: key_at,
                            reason: "a key given twice",
                        });
                    }
                    self.space();
                    if self.peek() != Some(b':') {
                        return Err(self.error("expected :"));
                    }
                    self.at += 1;
                    self.space();
                    let v = self.value(depth + 1)?;
                    fields.push((key, v));
                    self.space();
                    match self.peek() {
                        Some(b',') => self.at += 1,
                        Some(b'}') => {
                            self.at += 1;
                            return Ok(Value::Record(fields));
                        }
                        _ => return Err(self.error("expected , or }")),
                    }
                }
            }
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => Err(self.error("not a JSON value")),
        }
    }

    fn digits(&mut self) -> usize {
        let start = self.at;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
        self.at - start
    }

    fn number(&mut self) -> Result<Value, JsonError> {
        let start = self.at;
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        let int_start = self.at;
        match self.digits() {
            0 => return Err(self.error("a number needs digits")),
            n if n > 1 && self.bytes[int_start] == b'0' => {
                return Err(JsonError {
                    at: int_start,
                    reason: "a number has a leading zero",
                });
            }
            _ => {}
        }
        let mut float = false;
        if self.peek() == Some(b'.') {
            self.at += 1;
            float = true;
            if self.digits() == 0 {
                return Err(self.error("a fraction needs digits"));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.at += 1;
            float = true;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if self.digits() == 0 {
                return Err(self.error("an exponent needs digits"));
            }
        }
        // Only ASCII digits, signs, '.' and 'e' were consumed.
        let text = core::str::from_utf8(&self.bytes[start..self.at]).unwrap_or("");
        if !float && let Ok(n) = text.parse::<i64>() {
            return Ok(Value::Int(n));
        }
        match text.parse::<f64>() {
            Ok(f) if f.is_finite() => Ok(Value::Float(f)),
            _ => Err(JsonError {
                at: start,
                reason: "a number too large",
            }),
        }
    }

    fn hex4(&mut self) -> Result<u32, JsonError> {
        let digits = self
            .bytes
            .get(self.at..self.at + 4)
            .ok_or_else(|| self.error("unexpected end"))?;
        let mut n = 0;
        for &d in digits {
            n = n * 16
                + char::from(d)
                    .to_digit(16)
                    .ok_or_else(|| self.error("bad \\u escape"))?;
        }
        self.at += 4;
        Ok(n)
    }

    fn string(&mut self) -> Result<String, JsonError> {
        self.at += 1; // the opening quote
        let mut out = String::new();
        loop {
            let start = self.at;
            while let Some(b) = self.peek() {
                if b == b'"' || b == b'\\' || b < 0x20 {
                    break;
                }
                self.at += 1;
            }
            // The input is a &str and we stopped at an ASCII byte, so this is whole characters.
            out.push_str(core::str::from_utf8(&self.bytes[start..self.at]).unwrap_or(""));
            match self.peek() {
                None => return Err(self.error("a string is not closed")),
                Some(b'"') => {
                    self.at += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.at += 1;
                    let escape = self.peek().ok_or_else(|| self.error("unexpected end"))?;
                    self.at += 1;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            let code = if (0xd800..0xdc00).contains(&hi) {
                                if !self.bytes[self.at..].starts_with(b"\\u") {
                                    return Err(self.error("a lone surrogate"));
                                }
                                self.at += 2;
                                let lo = self.hex4()?;
                                if !(0xdc00..0xe000).contains(&lo) {
                                    return Err(self.error("a lone surrogate"));
                                }
                                0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00)
                            } else {
                                hi
                            };
                            out.push(
                                char::from_u32(code)
                                    .ok_or_else(|| self.error("a lone surrogate"))?,
                            );
                        }
                        _ => return Err(self.error("bad escape")),
                    }
                }
                Some(_) => return Err(self.error("a control character in a string")),
            }
        }
    }
}
