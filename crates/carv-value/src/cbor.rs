//! The wire form of a [`Value`]: a strict, deterministic subset of CBOR (RFC 8949).
//!
//! | Value | CBOR |
//! |---|---|
//! | `Null`, `Bool` | simple values 22, 20/21 |
//! | `Int` | major type 0 (≥ 0) or 1 (< 0) |
//! | `Float` | always a 64-bit float (`0xfb`); every NaN is written as `0x7ff8000000000000` |
//! | `Str`, `Bytes` | major types 3 and 2 |
//! | `List` | major type 4 |
//! | `Record` | major type 5 with text keys, in field order, never repeated |
//! | `Time`, `Duration` | tag [`TAG_TIME`] / [`TAG_DURATION`] around an integer (nanoseconds) |
//! | `Size` | tag [`TAG_SIZE`] around an unsigned integer (bytes) |
//! | `Path` | tag [`TAG_PATH`] around text |
//! | `CapRef` | tag [`TAG_CAP`] around an unsigned integer below 2³² |
//! | `Table` | tag [`TAG_TABLE`] around `[[column, …], [[value, …], …]]` |
//!
//! Every head uses its shortest form and every length is definite, so each value has exactly
//! one encoding: the decoder refuses anything else (longer heads, indefinite lengths, other
//! simple values or float widths, unknown tags, duplicate keys, ragged tables, invalid UTF-8,
//! trailing bytes, nesting deeper than [`MAX_DEPTH`]). It never allocates more than the input
//! could describe, so hostile input costs at most its own size.
//!
//! The tags are CarvOS's own, from the first-come-first-served range (`0x4341_52xx`, "CAR");
//! they are not registered with IANA.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use crate::{Table, Value};

/// Base of CarvOS's private CBOR tags.
pub const TAG_BASE: u64 = 0x4341_5200;
/// Tag of [`Value::Time`].
pub const TAG_TIME: u64 = TAG_BASE + 1;
/// Tag of [`Value::Duration`].
pub const TAG_DURATION: u64 = TAG_BASE + 2;
/// Tag of [`Value::Size`].
pub const TAG_SIZE: u64 = TAG_BASE + 3;
/// Tag of [`Value::Path`].
pub const TAG_PATH: u64 = TAG_BASE + 4;
/// Tag of [`Value::CapRef`].
pub const TAG_CAP: u64 = TAG_BASE + 5;
/// Tag of [`Value::Table`].
pub const TAG_TABLE: u64 = TAG_BASE + 6;
/// Deepest nesting of lists, records and tables the decoder accepts (encoding has no limit,
/// but such a value cannot be decoded).
pub const MAX_DEPTH: usize = 64;

const UINT: u8 = 0;
const NINT: u8 = 1;
const BYTES: u8 = 2;
const TEXT: u8 = 3;
const ARRAY: u8 = 4;
const MAP: u8 = 5;
const TAG: u8 = 6;
const SIMPLE: u8 = 7;
const FALSE: u8 = 0xf4;
const TRUE: u8 = 0xf5;
const NULL: u8 = 0xf6;
const FLOAT64: u8 = 0xfb;
const CANONICAL_NAN: u64 = 0x7ff8_0000_0000_0000;

/// `v` encoded.
pub fn encode(v: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    encode_into(v, &mut out);
    out
}

/// Appends `v`, encoded, to `out`.
pub fn encode_into(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Null => out.push(NULL),
        Value::Bool(false) => out.push(FALSE),
        Value::Bool(true) => out.push(TRUE),
        Value::Int(n) => int(*n, out),
        Value::Float(f) => {
            let bits = if f.is_nan() {
                CANONICAL_NAN
            } else {
                f.to_bits()
            };
            out.push(FLOAT64);
            out.extend_from_slice(&bits.to_be_bytes());
        }
        Value::Str(s) => text(s, out),
        Value::Bytes(b) => {
            head(BYTES, b.len() as u64, out);
            out.extend_from_slice(b);
        }
        Value::Time(t) => {
            head(TAG, TAG_TIME, out);
            int(*t, out);
        }
        Value::Duration(d) => {
            head(TAG, TAG_DURATION, out);
            int(*d, out);
        }
        Value::Size(s) => {
            head(TAG, TAG_SIZE, out);
            head(UINT, *s, out);
        }
        Value::Path(p) => {
            head(TAG, TAG_PATH, out);
            text(p, out);
        }
        Value::CapRef(i) => {
            head(TAG, TAG_CAP, out);
            head(UINT, u64::from(*i), out);
        }
        Value::List(items) => {
            head(ARRAY, items.len() as u64, out);
            for item in items {
                encode_into(item, out);
            }
        }
        Value::Record(fields) => {
            head(MAP, fields.len() as u64, out);
            for (name, value) in fields {
                text(name, out);
                encode_into(value, out);
            }
        }
        Value::Table(t) => {
            head(TAG, TAG_TABLE, out);
            head(ARRAY, 2, out);
            head(ARRAY, t.columns.len() as u64, out);
            for c in &t.columns {
                text(c, out);
            }
            head(ARRAY, t.rows.len() as u64, out);
            for row in &t.rows {
                head(ARRAY, row.len() as u64, out);
                for v in row {
                    encode_into(v, out);
                }
            }
        }
    }
}

/// A head in its shortest form.
fn head(major: u8, arg: u64, out: &mut Vec<u8>) {
    let m = major << 5;
    match arg {
        0..=23 => out.push(m | arg as u8),
        24..=0xff => out.extend_from_slice(&[m | 24, arg as u8]),
        0x100..=0xffff => {
            out.push(m | 25);
            out.extend_from_slice(&(arg as u16).to_be_bytes());
        }
        0x1_0000..=0xffff_ffff => {
            out.push(m | 26);
            out.extend_from_slice(&(arg as u32).to_be_bytes());
        }
        _ => {
            out.push(m | 27);
            out.extend_from_slice(&arg.to_be_bytes());
        }
    }
}

fn int(n: i64, out: &mut Vec<u8>) {
    if n >= 0 {
        head(UINT, n as u64, out);
    } else {
        // -1 - n, which is never negative and never overflows.
        head(NINT, !(n as u64), out);
    }
}

fn text(s: &str, out: &mut Vec<u8>) {
    head(TEXT, s.len() as u64, out);
    out.extend_from_slice(s.as_bytes());
}

/// Why bytes are not a value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodeError {
    /// Offset of the byte where decoding failed.
    pub at: usize,
    /// What was wrong.
    pub kind: ErrorKind,
}

/// What was wrong with the bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The input ends inside a value.
    Truncated,
    /// A head is longer than it needs to be.
    NotShortest,
    /// An indefinite length, reserved additional information, or a simple value or float
    /// width this encoding never writes.
    Unsupported,
    /// A tag this encoding does not define, or one around the wrong kind of item.
    BadTag,
    /// Text that is not UTF-8.
    InvalidUtf8,
    /// A record key that is not text.
    KeyNotText,
    /// A record key or table column that repeats.
    DuplicateName,
    /// A table that is not `[[columns], [rows]]` with one value per column in every row.
    BadTable,
    /// A number too large for its value (an integer beyond `i64`, a capability index beyond
    /// `u32`, a non-canonical NaN).
    OutOfRange,
    /// More nesting than [`MAX_DEPTH`].
    TooDeep,
    /// Bytes after the value.
    Trailing,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match self.kind {
            ErrorKind::Truncated => "input ends inside a value",
            ErrorKind::NotShortest => "head not in its shortest form",
            ErrorKind::Unsupported => "unsupported CBOR item",
            ErrorKind::BadTag => "unknown or misplaced tag",
            ErrorKind::InvalidUtf8 => "text is not UTF-8",
            ErrorKind::KeyNotText => "record key is not text",
            ErrorKind::DuplicateName => "repeated record key or table column",
            ErrorKind::BadTable => "malformed table",
            ErrorKind::OutOfRange => "number out of range",
            ErrorKind::TooDeep => "nested too deeply",
            ErrorKind::Trailing => "bytes after the value",
        };
        write!(f, "{what} at byte {}", self.at)
    }
}

/// The one value `bytes` encodes.
pub fn decode(bytes: &[u8]) -> Result<Value, DecodeError> {
    let mut r = Reader { bytes, at: 0 };
    let v = r.value(0)?;
    if r.at != bytes.len() {
        return Err(r.err(ErrorKind::Trailing));
    }
    Ok(v)
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn err(&self, kind: ErrorKind) -> DecodeError {
        DecodeError { at: self.at, kind }
    }

    fn take(&mut self, n: usize) -> Result<&[u8], DecodeError> {
        let end = self
            .at
            .checked_add(n)
            .filter(|&e| e <= self.bytes.len())
            .ok_or(self.err(ErrorKind::Truncated))?;
        let s = &self.bytes[self.at..end];
        self.at = end;
        Ok(s)
    }

    fn remaining(&self) -> usize {
        self.bytes.len() - self.at
    }

    /// A head: (major type, argument); the initial byte stays readable through `start`.
    fn head(&mut self) -> Result<(u8, u64), DecodeError> {
        let start = self.at;
        let initial = self.take(1)?[0];
        let (major, info) = (initial >> 5, initial & 0x1f);
        let arg = match info {
            0..=23 => u64::from(info),
            24..=27 => {
                let n = 1usize << (info - 24);
                let mut buf = [0u8; 8];
                buf[8 - n..].copy_from_slice(self.take(n)?);
                let arg = u64::from_be_bytes(buf);
                let shortest = match info {
                    24 => arg >= 24,
                    25 => arg > 0xff,
                    26 => arg > 0xffff,
                    _ => arg > 0xffff_ffff,
                };
                // Floats (major 7) are judged by their width elsewhere.
                if !shortest && major != SIMPLE {
                    return Err(DecodeError {
                        at: start,
                        kind: ErrorKind::NotShortest,
                    });
                }
                arg
            }
            _ => {
                return Err(DecodeError {
                    at: start,
                    kind: ErrorKind::Unsupported,
                });
            }
        };
        Ok((major, arg))
    }

    /// A length that the rest of the input could hold, `min` bytes per element at least.
    fn len(&self, arg: u64, min: usize) -> Result<usize, DecodeError> {
        usize::try_from(arg)
            .ok()
            .filter(|&n| n.saturating_mul(min) <= self.remaining())
            .ok_or(self.err(ErrorKind::Truncated))
    }

    fn text_body(&mut self, arg: u64) -> Result<String, DecodeError> {
        let n = self.len(arg, 1)?;
        let start = self.at;
        let raw = self.take(n)?;
        core::str::from_utf8(raw)
            .map(String::from)
            .map_err(|_| DecodeError {
                at: start,
                kind: ErrorKind::InvalidUtf8,
            })
    }

    fn text(&mut self) -> Result<String, DecodeError> {
        let start = self.at;
        match self.head()? {
            (TEXT, arg) => self.text_body(arg),
            _ => Err(DecodeError {
                at: start,
                kind: ErrorKind::KeyNotText,
            }),
        }
    }

    fn int(&mut self) -> Result<i64, DecodeError> {
        let start = self.at;
        let out_of_range = DecodeError {
            at: start,
            kind: ErrorKind::OutOfRange,
        };
        match self.head()? {
            (UINT, n) => i64::try_from(n).map_err(|_| out_of_range),
            (NINT, n) => i64::try_from(n).map(|n| -1 - n).map_err(|_| out_of_range),
            _ => Err(DecodeError {
                at: start,
                kind: ErrorKind::BadTag,
            }),
        }
    }

    fn uint(&mut self) -> Result<u64, DecodeError> {
        let start = self.at;
        match self.head()? {
            (UINT, n) => Ok(n),
            _ => Err(DecodeError {
                at: start,
                kind: ErrorKind::BadTag,
            }),
        }
    }

    fn value(&mut self, depth: usize) -> Result<Value, DecodeError> {
        let start = self.at;
        let at = |kind| DecodeError { at: start, kind };
        let (major, arg) = self.head()?;
        Ok(match major {
            UINT | NINT => {
                self.at = start;
                Value::Int(self.int()?)
            }
            BYTES => {
                let n = self.len(arg, 1)?;
                Value::Bytes(self.take(n)?.to_vec())
            }
            TEXT => Value::Str(self.text_body(arg)?),
            ARRAY => {
                let depth = nested(depth).ok_or(at(ErrorKind::TooDeep))?;
                let n = self.len(arg, 1)?;
                let mut items = Vec::with_capacity(n);
                for _ in 0..n {
                    items.push(self.value(depth)?);
                }
                Value::List(items)
            }
            MAP => {
                let depth = nested(depth).ok_or(at(ErrorKind::TooDeep))?;
                let n = self.len(arg, 2)?;
                let mut fields: Vec<(String, Value)> = Vec::with_capacity(n);
                for _ in 0..n {
                    let key_at = self.at;
                    let name = self.text()?;
                    if fields.iter().any(|(f, _)| *f == name) {
                        return Err(DecodeError {
                            at: key_at,
                            kind: ErrorKind::DuplicateName,
                        });
                    }
                    let v = self.value(depth)?;
                    fields.push((name, v));
                }
                Value::Record(fields)
            }
            TAG => match arg {
                TAG_TIME => Value::Time(self.int()?),
                TAG_DURATION => Value::Duration(self.int()?),
                TAG_SIZE => Value::Size(self.uint()?),
                TAG_PATH => {
                    let inner = self.at;
                    match self.head()? {
                        (TEXT, n) => Value::Path(self.text_body(n)?),
                        _ => {
                            return Err(DecodeError {
                                at: inner,
                                kind: ErrorKind::BadTag,
                            });
                        }
                    }
                }
                TAG_CAP => {
                    let inner = self.at;
                    let n = self.uint()?;
                    Value::CapRef(u32::try_from(n).map_err(|_| DecodeError {
                        at: inner,
                        kind: ErrorKind::OutOfRange,
                    })?)
                }
                TAG_TABLE => {
                    let depth = nested(depth).ok_or(at(ErrorKind::TooDeep))?;
                    Value::Table(self.table(depth)?)
                }
                _ => return Err(at(ErrorKind::BadTag)),
            },
            _ => match self.bytes[start] {
                NULL => Value::Null,
                FALSE => Value::Bool(false),
                TRUE => Value::Bool(true),
                FLOAT64 => {
                    let f = f64::from_bits(arg);
                    if f.is_nan() && arg != CANONICAL_NAN {
                        return Err(at(ErrorKind::OutOfRange));
                    }
                    Value::Float(f)
                }
                _ => return Err(at(ErrorKind::Unsupported)),
            },
        })
    }

    /// The body of a table tag: `[[columns], [rows]]`.
    fn table(&mut self, depth: usize) -> Result<Table, DecodeError> {
        let start = self.at;
        let bad = |at| DecodeError {
            at,
            kind: ErrorKind::BadTable,
        };
        if self.head()? != (ARRAY, 2) {
            return Err(bad(start));
        }
        let cols_at = self.at;
        let (ARRAY, n) = self.head()? else {
            return Err(bad(cols_at));
        };
        let n = self.len(n, 1)?;
        let mut columns: Vec<String> = Vec::with_capacity(n);
        for _ in 0..n {
            let col_at = self.at;
            let c = self.text().map_err(|_| bad(col_at))?;
            if columns.contains(&c) {
                return Err(DecodeError {
                    at: col_at,
                    kind: ErrorKind::DuplicateName,
                });
            }
            columns.push(c);
        }
        let rows_at = self.at;
        let (ARRAY, rows) = self.head()? else {
            return Err(bad(rows_at));
        };
        let rows = self.len(rows, 1)?;
        let mut out = Vec::with_capacity(rows);
        for _ in 0..rows {
            let row_at = self.at;
            if self.head()? != (ARRAY, columns.len() as u64) {
                return Err(bad(row_at));
            }
            let mut row = Vec::with_capacity(columns.len());
            for _ in 0..columns.len() {
                row.push(self.value(depth)?);
            }
            out.push(row);
        }
        Ok(Table { columns, rows: out })
    }
}

/// One more level of nesting, if allowed.
fn nested(depth: usize) -> Option<usize> {
    (depth < MAX_DEPTH).then_some(depth + 1)
}
