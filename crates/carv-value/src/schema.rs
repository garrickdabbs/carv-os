//! Types and command schemas.
//!
//! A [`Type`] describes the values a program takes or gives; a [`Schema`] describes a command:
//! its name, a one-line summary, its arguments, its input and output types and the
//! capabilities it needs. Programs embed their schema, encoded with [`Schema::encode`], in the
//! `.carv_schema` ELF section (P6.2), so `help <cmd>` and `describe <cmd> --json` can show it
//! without running the program.
//!
//! As a [`Value`], a type is a string for the scalar kinds (`"int"`, `"size"`, …, and `"any"`)
//! or a one-field record for the others: `{list: T}`, `{optional: T}`, `{record: {name: T, …}}`
//! and `{table: {column: T, …}}`. Its text form ([`fmt::Display`]) is `list<int>`, `int?`,
//! `record{name: str}` and `table{name: str, size: size}`.

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

use crate::{Value, cbor};

/// The type of a value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Type {
    /// Any value.
    Any,
    /// [`Value::Null`].
    Null,
    /// [`Value::Bool`].
    Bool,
    /// [`Value::Int`].
    Int,
    /// [`Value::Float`].
    Float,
    /// [`Value::Str`].
    Str,
    /// [`Value::Bytes`].
    Bytes,
    /// [`Value::Time`].
    Time,
    /// [`Value::Duration`].
    Duration,
    /// [`Value::Size`].
    Size,
    /// [`Value::Path`].
    Path,
    /// [`Value::CapRef`].
    Cap,
    /// A list whose items all have this type.
    List(Box<Type>),
    /// Null or a value of this type.
    Optional(Box<Type>),
    /// A record with at least these fields, of these types (more fields are allowed).
    Record(Vec<(String, Type)>),
    /// A table with at least these columns, every value of the column's type.
    Table(Vec<(String, Type)>),
}

/// The scalar kinds, by name, in [`Value::kind`] spelling.
const SCALARS: [(&str, Type); 12] = [
    ("any", Type::Any),
    ("null", Type::Null),
    ("bool", Type::Bool),
    ("int", Type::Int),
    ("float", Type::Float),
    ("str", Type::Str),
    ("bytes", Type::Bytes),
    ("time", Type::Time),
    ("duration", Type::Duration),
    ("size", Type::Size),
    ("path", Type::Path),
    ("cap", Type::Cap),
];

impl Type {
    /// Whether `v` has this type.
    pub fn accepts(&self, v: &Value) -> bool {
        match (self, v) {
            (Type::Any, _) => true,
            (Type::Optional(_), Value::Null) => true,
            (Type::Optional(t), v) => t.accepts(v),
            (Type::List(t), Value::List(items)) => items.iter().all(|i| t.accepts(i)),
            (Type::Record(fields), Value::Record(_)) => fields
                .iter()
                .all(|(n, t)| v.field(n).is_some_and(|f| t.accepts(f))),
            (Type::Table(cols), Value::Table(table)) => cols.iter().all(|(n, t)| {
                table
                    .columns()
                    .iter()
                    .position(|c| c == n)
                    .is_some_and(|i| table.rows().iter().all(|r| t.accepts(&r[i])))
            }),
            (t, v) => t.scalar_name() == Some(v.kind()),
        }
    }

    fn scalar_name(&self) -> Option<&'static str> {
        SCALARS.iter().find(|(_, t)| t == self).map(|(n, _)| *n)
    }

    /// The type as a value (see the module documentation).
    pub fn to_value(&self) -> Value {
        let one = |k: &str, v: Value| Value::Record(alloc::vec![(String::from(k), v)]);
        let fields = |fs: &[(String, Type)]| {
            Value::Record(fs.iter().map(|(n, t)| (n.clone(), t.to_value())).collect())
        };
        match self {
            Type::List(t) => one("list", t.to_value()),
            Type::Optional(t) => one("optional", t.to_value()),
            Type::Record(fs) => one("record", fields(fs)),
            Type::Table(cs) => one("table", fields(cs)),
            scalar => Value::Str(String::from(scalar.scalar_name().unwrap_or("any"))),
        }
    }

    /// The type a value describes, if it describes one.
    pub fn from_value(v: &Value) -> Result<Self, SchemaError> {
        Self::from_value_at(v, 0)
    }

    fn from_value_at(v: &Value, depth: usize) -> Result<Self, SchemaError> {
        if depth > cbor::MAX_DEPTH {
            return Err(SchemaError::Malformed("type nested too deeply"));
        }
        let fields = |fs: &[(String, Value)]| {
            fs.iter()
                .map(|(n, t)| Ok((n.clone(), Self::from_value_at(t, depth + 1)?)))
                .collect::<Result<Vec<_>, SchemaError>>()
        };
        match v {
            Value::Str(s) => SCALARS
                .iter()
                .find(|(n, _)| n == s)
                .map(|(_, t)| t.clone())
                .ok_or(SchemaError::UnknownType(s.clone())),
            Value::Record(f) if f.len() == 1 => match (f[0].0.as_str(), &f[0].1) {
                ("list", t) => Ok(Type::List(Box::new(Self::from_value_at(t, depth + 1)?))),
                ("optional", t) => Ok(Type::Optional(Box::new(Self::from_value_at(t, depth + 1)?))),
                ("record", Value::Record(fs)) => Ok(Type::Record(fields(fs)?)),
                ("table", Value::Record(cs)) => Ok(Type::Table(fields(cs)?)),
                (other, _) => Err(SchemaError::UnknownType(other.to_string())),
            },
            _ => Err(SchemaError::Malformed(
                "a type is a string or a one-field record",
            )),
        }
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let fields = |f: &mut fmt::Formatter<'_>, fs: &[(String, Type)]| {
            for (i, (n, t)) in fs.iter().enumerate() {
                if i > 0 {
                    f.write_str(", ")?;
                }
                write!(f, "{n}: {t}")?;
            }
            Ok(())
        };
        match self {
            Type::List(t) => write!(f, "list<{t}>"),
            Type::Optional(t) => write!(f, "{t}?"),
            Type::Record(fs) => {
                f.write_str("record{")?;
                fields(f, fs)?;
                f.write_str("}")
            }
            Type::Table(cs) => {
                f.write_str("table{")?;
                fields(f, cs)?;
                f.write_str("}")
            }
            scalar => f.write_str(scalar.scalar_name().unwrap_or("any")),
        }
    }
}

/// How an argument is given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgKind {
    /// By position (`ls /home`).
    Positional,
    /// A switch, present or not (`--json`).
    Switch,
    /// A named option followed by its value (`--before 10m`).
    Named,
}

impl ArgKind {
    fn name(self) -> &'static str {
        match self {
            ArgKind::Positional => "positional",
            ArgKind::Switch => "switch",
            ArgKind::Named => "named",
        }
    }
}

/// One argument of a command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Arg {
    /// Its name (`path`, or `before` for `--before`).
    pub name: String,
    /// How it is given.
    pub kind: ArgKind,
    /// The type of its value ([`Type::Bool`] for a switch).
    pub ty: Type,
    /// Whether it must be given.
    pub required: bool,
    /// One line on what it does.
    pub doc: String,
}

/// What a command is: what `help` and `describe` show, and what the shell checks a pipeline
/// against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Schema {
    /// The command's name.
    pub name: String,
    /// One line on what it does.
    pub summary: String,
    /// Its arguments, positional ones in order.
    pub args: Vec<Arg>,
    /// What it reads from the pipeline ([`Type::Null`] if nothing).
    pub input: Type,
    /// What it writes to the pipeline.
    pub output: Type,
    /// The capabilities it needs, by name (`vstore:read`, `net:tcp`, …).
    pub caps: Vec<String>,
}

/// Why a value is not a schema or a type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchemaError {
    /// A type name that is not one of the kinds.
    UnknownType(String),
    /// A field that must be present is missing or has the wrong kind.
    Field(&'static str),
    /// The value has the wrong shape.
    Malformed(&'static str),
    /// The bytes are not a value.
    Decode(cbor::DecodeError),
}

impl fmt::Display for SchemaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SchemaError::UnknownType(t) => write!(f, "unknown type `{t}`"),
            SchemaError::Field(n) => write!(f, "field `{n}` missing or of the wrong kind"),
            SchemaError::Malformed(why) => f.write_str(why),
            SchemaError::Decode(e) => write!(f, "{e}"),
        }
    }
}

impl Arg {
    /// An argument given by position, optional until [`Arg::required`].
    pub fn positional(name: &str, ty: Type, doc: &str) -> Self {
        Self::new(name, ArgKind::Positional, ty, doc)
    }

    /// A switch (`--name`), present or not.
    pub fn switch(name: &str, doc: &str) -> Self {
        Self::new(name, ArgKind::Switch, Type::Bool, doc)
    }

    /// A named option (`--name VALUE`), optional until [`Arg::required`].
    pub fn named(name: &str, ty: Type, doc: &str) -> Self {
        Self::new(name, ArgKind::Named, ty, doc)
    }

    /// The same argument, which must be given.
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    fn new(name: &str, kind: ArgKind, ty: Type, doc: &str) -> Self {
        Arg {
            name: String::from(name),
            kind,
            ty,
            required: false,
            doc: String::from(doc),
        }
    }
}

impl Schema {
    /// A command that takes no arguments, reads nothing, writes nothing and needs no
    /// capabilities; the `with_*` methods add to it.
    ///
    /// ```
    /// use carv_value::schema::{Arg, Schema, Type};
    ///
    /// let ls = Schema::new("ls", "List a directory")
    ///     .with_arg(Arg::positional("path", Type::Path, "Directory to list"))
    ///     .with_arg(Arg::switch("all", "Include hidden entries"))
    ///     .with_output(Type::Table(vec![
    ///         ("name".into(), Type::Str),
    ///         ("size".into(), Type::Size),
    ///     ]))
    ///     .with_cap("vstore:read");
    /// assert_eq!(Schema::decode(&ls.encode()), Ok(ls));
    /// ```
    pub fn new(name: &str, summary: &str) -> Self {
        Schema {
            name: String::from(name),
            summary: String::from(summary),
            args: Vec::new(),
            input: Type::Null,
            output: Type::Null,
            caps: Vec::new(),
        }
    }

    /// The same schema with `arg` after its other arguments.
    pub fn with_arg(mut self, arg: Arg) -> Self {
        self.args.push(arg);
        self
    }

    /// The same schema reading `ty` from the pipeline.
    pub fn with_input(mut self, ty: Type) -> Self {
        self.input = ty;
        self
    }

    /// The same schema writing `ty` to the pipeline.
    pub fn with_output(mut self, ty: Type) -> Self {
        self.output = ty;
        self
    }

    /// The same schema also needing the capability `cap` (`vstore:read`, `net:tcp`, …).
    pub fn with_cap(mut self, cap: &str) -> Self {
        self.caps.push(String::from(cap));
        self
    }

    /// The schema as a record: `{name, summary, args: [{name, kind, type, required, doc}],
    /// input, output, caps}`.
    pub fn to_value(&self) -> Value {
        let s = |x: &str| Value::Str(String::from(x));
        let field = |n: &str, v: Value| (String::from(n), v);
        let args = self
            .args
            .iter()
            .map(|a| {
                Value::Record(alloc::vec![
                    field("name", s(&a.name)),
                    field("kind", s(a.kind.name())),
                    field("type", a.ty.to_value()),
                    field("required", Value::Bool(a.required)),
                    field("doc", s(&a.doc)),
                ])
            })
            .collect();
        Value::Record(alloc::vec![
            field("name", s(&self.name)),
            field("summary", s(&self.summary)),
            field("args", Value::List(args)),
            field("input", self.input.to_value()),
            field("output", self.output.to_value()),
            field(
                "caps",
                Value::List(self.caps.iter().map(|c| s(c)).collect())
            ),
        ])
    }

    /// The schema a record describes.
    pub fn from_value(v: &Value) -> Result<Self, SchemaError> {
        let text = |v: &Value, n: &'static str| match v.field(n) {
            Some(Value::Str(s)) => Ok(s.clone()),
            _ => Err(SchemaError::Field(n)),
        };
        let list = |v: &Value, n: &'static str| match v.field(n) {
            Some(Value::List(items)) => Ok(items.clone()),
            _ => Err(SchemaError::Field(n)),
        };
        let ty =
            |v: &Value, n: &'static str| Type::from_value(v.field(n).ok_or(SchemaError::Field(n))?);
        if !matches!(v, Value::Record(_)) {
            return Err(SchemaError::Malformed("a schema is a record"));
        }
        let args = list(v, "args")?
            .iter()
            .map(|a| {
                let kind = match text(a, "kind")?.as_str() {
                    "positional" => ArgKind::Positional,
                    "switch" => ArgKind::Switch,
                    "named" => ArgKind::Named,
                    _ => return Err(SchemaError::Field("kind")),
                };
                let required = match a.field("required") {
                    Some(Value::Bool(b)) => *b,
                    _ => return Err(SchemaError::Field("required")),
                };
                Ok(Arg {
                    name: text(a, "name")?,
                    kind,
                    ty: ty(a, "type")?,
                    required,
                    doc: text(a, "doc")?,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let caps = list(v, "caps")?
            .iter()
            .map(|c| match c {
                Value::Str(s) => Ok(s.clone()),
                _ => Err(SchemaError::Field("caps")),
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Schema {
            name: text(v, "name")?,
            summary: text(v, "summary")?,
            args,
            input: ty(v, "input")?,
            output: ty(v, "output")?,
            caps,
        })
    }

    /// The schema encoded ([`cbor`]), as the `.carv_schema` section holds it.
    pub fn encode(&self) -> Vec<u8> {
        cbor::encode(&self.to_value())
    }

    /// The schema `bytes` encode.
    pub fn decode(bytes: &[u8]) -> Result<Self, SchemaError> {
        Self::from_value(&cbor::decode(bytes).map_err(SchemaError::Decode)?)
    }
}
