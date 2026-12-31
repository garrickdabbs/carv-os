//! Typed values for CarvOS pipelines (P6.1, PLAN §3.3 C), pure and host-tested.
//!
//! - [`Value`]: the value model every program passes down a pipeline: `Null, Bool, Int, Float,
//!   Str, Bytes, Time, Duration, Size, Path, CapRef, List, Record, Table`.
//! - [`cbor`]: their wire form, a strict, deterministic subset of CBOR (RFC 8949): one encoding
//!   per value, so `decode(encode(v)) == v` and `encode(decode(b)) == b` for every accepted `b`.
//! - [`schema`]: types and command schemas (name, arguments, input and output types, required
//!   capabilities), which the `.carv_schema` ELF section (P6.2) carries as an encoded value.
//! - [`json`]: JSON for `--json` output and `describe --json` (P6.2).
//! - [`render`]: how the shell shows a value at the end of a pipeline: tables, records as
//!   key/value lists, lists, and scalars in human units.
//!
//! ```
//! use carv_value::{Value, cbor, render};
//!
//! let v = Value::table(
//!     ["name", "size"],
//!     [
//!         [Value::from("notes.txt"), Value::Size(1536)],
//!         [Value::from("todo"), Value::Size(12)],
//!     ],
//! )
//! .unwrap();
//! let bytes = cbor::encode(&v);
//! assert_eq!(cbor::decode(&bytes).unwrap(), v);
//! assert_eq!(
//!     render::render(&v),
//!     "name          size\n\
//!      ─────────  ───────\n\
//!      notes.txt  1.5 KiB\n\
//!      todo          12 B\n",
//! );
//! ```

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

extern crate alloc;

pub mod cbor;
pub mod json;
pub mod render;
pub mod schema;

#[cfg(test)]
mod tests;

use alloc::string::String;
use alloc::vec::Vec;

/// One value in a pipeline.
///
/// Equality is structural, with floats compared by their bits except that every NaN equals
/// every other (the encoding keeps one NaN), so equality is reflexive and round-trips can be
/// asserted.
#[derive(Clone, Debug)]
pub enum Value {
    /// No value.
    Null,
    /// True or false.
    Bool(bool),
    /// A signed integer.
    Int(i64),
    /// A floating-point number.
    Float(f64),
    /// UTF-8 text.
    Str(String),
    /// Raw bytes (the contents of a file, say).
    Bytes(Vec<u8>),
    /// A point in time: nanoseconds since the Unix epoch, UTC.
    Time(i64),
    /// A span of time in nanoseconds (negative for "ago").
    Duration(i64),
    /// An amount of storage or memory in bytes.
    Size(u64),
    /// A path inside a directory capability (`vstore` paths only lead downwards).
    Path(String),
    /// A capability that travels with the value: the index of one of the capabilities sent in
    /// the same IPC message. The value names it; only the message carries the authority.
    CapRef(u32),
    /// An ordered list.
    List(Vec<Value>),
    /// Named fields in order; names are unique.
    Record(Vec<(String, Value)>),
    /// Rows of values under named columns.
    Table(Table),
}

/// Rows of values under named columns; every row has one value per column.
#[derive(Clone, Debug, PartialEq)]
pub struct Table {
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
}

/// Why a [`Table`] or [`Value::Record`] could not be built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShapeError {
    /// Two columns or fields have the same name.
    DuplicateName(String),
    /// A row has a different number of values than there are columns.
    RowLength {
        /// The row's index.
        row: usize,
        /// How many values it has.
        len: usize,
    },
}

impl Table {
    /// A table with `columns`, refusing duplicate column names and rows of the wrong length.
    pub fn new(columns: Vec<String>, rows: Vec<Vec<Value>>) -> Result<Self, ShapeError> {
        check_unique(columns.iter().map(String::as_str))?;
        if let Some((row, r)) = rows
            .iter()
            .enumerate()
            .find(|(_, r)| r.len() != columns.len())
        {
            return Err(ShapeError::RowLength { row, len: r.len() });
        }
        Ok(Self { columns, rows })
    }

    /// The column names.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// The rows.
    pub fn rows(&self) -> &[Vec<Value>] {
        &self.rows
    }

    /// The rows as records (column name, value), for operators that work field by field.
    pub fn records(&self) -> impl Iterator<Item = Vec<(&str, &Value)>> + '_ {
        self.rows.iter().map(|r| {
            self.columns
                .iter()
                .map(String::as_str)
                .zip(r.iter())
                .collect()
        })
    }
}

/// Refuses the first name that repeats.
fn check_unique<'a>(names: impl Iterator<Item = &'a str>) -> Result<(), ShapeError> {
    let mut seen: Vec<&str> = Vec::new();
    for n in names {
        if seen.contains(&n) {
            return Err(ShapeError::DuplicateName(String::from(n)));
        }
        seen.push(n);
    }
    Ok(())
}

impl Value {
    /// A table value from column names and rows (see [`Table::new`]).
    pub fn table<C, R, Row>(columns: C, rows: R) -> Result<Self, ShapeError>
    where
        C: IntoIterator,
        C::Item: Into<String>,
        R: IntoIterator<Item = Row>,
        Row: IntoIterator<Item = Value>,
    {
        Table::new(
            columns.into_iter().map(Into::into).collect(),
            rows.into_iter().map(|r| r.into_iter().collect()).collect(),
        )
        .map(Value::Table)
    }

    /// A record value, refusing duplicate field names.
    pub fn record<N: Into<String>>(
        fields: impl IntoIterator<Item = (N, Value)>,
    ) -> Result<Self, ShapeError> {
        let fields: Vec<(String, Value)> = fields.into_iter().map(|(n, v)| (n.into(), v)).collect();
        check_unique(fields.iter().map(|(n, _)| n.as_str()))?;
        Ok(Value::Record(fields))
    }

    /// The field `name` of a record, or the column `name` of a table row viewed as a record.
    pub fn field(&self, name: &str) -> Option<&Value> {
        match self {
            Value::Record(fields) => fields.iter().find(|(n, _)| n == name).map(|(_, v)| v),
            _ => None,
        }
    }

    /// The name of its kind, as schemas and error messages spell it (`int`, `table`, …).
    pub fn kind(&self) -> &'static str {
        match self {
            Value::Null => "null",
            Value::Bool(_) => "bool",
            Value::Int(_) => "int",
            Value::Float(_) => "float",
            Value::Str(_) => "str",
            Value::Bytes(_) => "bytes",
            Value::Time(_) => "time",
            Value::Duration(_) => "duration",
            Value::Size(_) => "size",
            Value::Path(_) => "path",
            Value::CapRef(_) => "cap",
            Value::List(_) => "list",
            Value::Record(_) => "record",
            Value::Table(_) => "table",
        }
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        use Value::*;
        match (self, other) {
            (Null, Null) => true,
            (Bool(a), Bool(b)) => a == b,
            (Int(a), Int(b)) => a == b,
            (Float(a), Float(b)) => (a.is_nan() && b.is_nan()) || a.to_bits() == b.to_bits(),
            (Str(a), Str(b)) | (Path(a), Path(b)) => a == b,
            (Bytes(a), Bytes(b)) => a == b,
            (Time(a), Time(b)) | (Duration(a), Duration(b)) => a == b,
            (Size(a), Size(b)) => a == b,
            (CapRef(a), CapRef(b)) => a == b,
            (List(a), List(b)) => a == b,
            (Record(a), Record(b)) => a == b,
            (Table(a), Table(b)) => a == b,
            _ => false,
        }
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Value::Str(String::from(s))
    }
}

impl From<String> for Value {
    fn from(s: String) -> Self {
        Value::Str(s)
    }
}

impl From<i64> for Value {
    fn from(n: i64) -> Self {
        Value::Int(n)
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Value::Bool(b)
    }
}

/// Whole seconds in `90s`, `10m`, `2h` or `1d`.
pub fn duration_seconds(text: &str) -> Option<u64> {
    let split = text.find(|c: char| !c.is_ascii_digit())?;
    let (number, unit) = text.split_at(split);
    let factor = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return None,
    };
    number.parse::<u64>().ok()?.checked_mul(factor)
}
