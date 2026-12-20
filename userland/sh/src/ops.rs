//! The pipeline operators the shell runs itself (P6.4): `where`, `get`, `select`, `sort-by`,
//! `take`, `first`, `count`, `each`, `to-json` and `from-json`.
//!
//! They work on the stream of values a stage receives. A table in the stream counts as its rows
//! (records), so `ls | where size > 1MB` works whether `ls` writes records or one table.
//! A field name may be a dotted path into nested records (`owner.name`), and `it` names the
//! value itself (`echo 3 1 2 | sort-by it`).
//!
//! `where <field> <op> <value>` keeps the values whose field compares true; `op` is one of
//! `== != < <= > >=` or `=~` (the text contains the value). Numbers compare across int, float,
//! size and duration; a size compares with `1.5MB`-style text (`B`, `KB`/`MB`/`GB`/`TB` in
//! powers of 1000, `KiB`/`MiB`/`GiB`/`TiB` in powers of 1024) and a duration with
//! `250ms`-style text (`ns us ms s m h d`), and a time with a UTC date, `2026-12-18` or
//! `2026-12-18T10:30:00`. A value without the field, or whose field does not compare with the
//! value, is dropped.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cmp::Ordering;

use carv_value::schema::{Arg, Schema, Type};
use carv_value::{Value, json};

/// The input stream with tables spread into their rows.
pub fn rows(input: Vec<Value>) -> Vec<Value> {
    let mut out = Vec::with_capacity(input.len());
    for v in input {
        match v {
            Value::Table(t) => out.extend(t.records().map(|r| {
                Value::Record(
                    r.into_iter()
                        .map(|(k, v)| (k.to_string(), v.clone()))
                        .collect(),
                )
            })),
            other => out.push(other),
        }
    }
    out
}

/// The field `path` of `v` (`it` is `v`; `a.b` looks into nested records).
pub fn field<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    if path == "it" {
        return Some(v);
    }
    path.split('.').try_fold(v, |v, name| v.field(name))
}

/// A field name argument.
fn name_arg<'a>(op: &str, v: &'a Value) -> Result<&'a str, String> {
    match v {
        Value::Str(s) if !s.is_empty() => Ok(s),
        other => Err(format!("{op}: `{}` is not a field name", show(other))),
    }
}

/// The field names in `args`: words, each possibly a comma-separated list.
fn names(op: &str, args: &[Value]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for a in args {
        for n in name_arg(op, a)?.split(',') {
            if n.is_empty() {
                return Err(format!("{op}: an empty field name"));
            }
            out.push(n.to_string());
        }
    }
    if out.is_empty() {
        return Err(format!("{op}: which fields?"));
    }
    Ok(out)
}

/// An argument as the user typed it, for messages.
fn show(v: &Value) -> String {
    match v {
        Value::Str(s) => s.clone(),
        other => json::to_json(other),
    }
}

/// `1.5MB`, `512KiB`, `12B` or a plain number of bytes.
pub fn parse_size(text: &str) -> Option<u64> {
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let factor: f64 = match unit {
        "" | "B" => 1.0,
        "KB" | "kB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        "KiB" => 1024.0,
        "MiB" => 1_048_576.0,
        "GiB" => 1_073_741_824.0,
        "TiB" => 1_099_511_627_776.0,
        _ => return None,
    };
    let n: f64 = number.parse().ok()?;
    let bytes = n * factor;
    (0.0..1.8e19).contains(&bytes).then_some(bytes as u64)
}

/// `250ms`, `1.5s`, `10m`, `2h`, `1d` or a plain number of nanoseconds.
pub fn parse_duration(text: &str) -> Option<i64> {
    let (negative, text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let factor: f64 = match unit {
        "" | "ns" => 1.0,
        "us" | "µs" => 1e3,
        "ms" => 1e6,
        "s" => 1e9,
        "m" => 60e9,
        "h" => 3600e9,
        "d" => 86_400e9,
        _ => return None,
    };
    let n: f64 = number.parse().ok()?;
    let ns = n * factor;
    if !ns.is_finite() || ns >= 9.2e18 {
        return None;
    }
    Some(if negative { -(ns as i64) } else { ns as i64 })
}

/// `2026-12-18` or `2026-12-18T10:30:00` (UTC) in nanoseconds since the epoch.
pub fn parse_time(text: &str) -> Option<i64> {
    let (date, clock) = match text.split_once('T') {
        Some((d, c)) => (d, Some(c)),
        None => (text, None),
    };
    let mut d = date.split('-');
    let (year, month, day) = (
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
    );
    if d.next().is_some() {
        return None;
    }
    let (hour, minute, second) = match clock {
        None => (0, 0, 0),
        Some(c) => {
            let mut c = c.split(':');
            let t = (
                c.next()?.parse().ok()?,
                c.next()?.parse().ok()?,
                c.next()?.parse().ok()?,
            );
            if c.next().is_some() {
                return None;
            }
            t
        }
    };
    let t = carv_rtc::DateTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
    };
    t.valid()
        .then(|| t.unix_seconds().checked_mul(1_000_000_000))?
}

/// A number for comparing: ints, floats, sizes and durations.
fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Int(n) => Some(*n as f64),
        Value::Float(f) => Some(*f),
        Value::Size(n) => Some(*n as f64),
        Value::Duration(n) => Some(*n as f64),
        _ => None,
    }
}

/// Orders `left` (a value's field) against `right` (what the user typed), or `None` if they do
/// not compare.
pub fn compare(left: &Value, right: &Value) -> Option<Ordering> {
    match (left, right) {
        (Value::Size(n), Value::Str(t)) => Some(n.cmp(&parse_size(t)?)),
        (Value::Duration(n), Value::Str(t)) => Some(n.cmp(&parse_duration(t)?)),
        (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
        (Value::Time(a), Value::Time(b)) => Some(a.cmp(b)),
        (Value::Time(a), Value::Str(t)) => Some(a.cmp(&parse_time(t)?)),
        (Value::Time(a), Value::Int(b)) => Some(a.cmp(b)),
        (Value::Str(a) | Value::Path(a), Value::Str(b) | Value::Path(b)) => Some(a.cmp(b)),
        (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
        (Value::Null, Value::Null) => Some(Ordering::Equal),
        (Value::Bool(a), Value::Str(t)) => match t.as_str() {
            "true" => Some(a.cmp(&true)),
            "false" => Some(a.cmp(&false)),
            _ => None,
        },
        _ => number(left)?.partial_cmp(&number(right)?),
    }
}

/// A total order for sorting: by kind (null, bool, numbers, time, text, then the rest), then
/// by value within the kind; values that do not order compare equal and keep their order.
pub fn sort_order(a: &Value, b: &Value) -> Ordering {
    fn rank(v: &Value) -> u8 {
        match v {
            Value::Null => 0,
            Value::Bool(_) => 1,
            Value::Int(_) | Value::Float(_) | Value::Size(_) | Value::Duration(_) => 2,
            Value::Time(_) => 3,
            Value::Str(_) | Value::Path(_) => 4,
            _ => 5,
        }
    }
    rank(a).cmp(&rank(b)).then_with(|| match (a, b) {
        (Value::Size(x), Value::Size(y)) => x.cmp(y),
        (Value::Duration(x), Value::Duration(y)) => x.cmp(y),
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        (Value::Time(x), Value::Time(y)) => x.cmp(y),
        (Value::Str(x) | Value::Path(x), Value::Str(y) | Value::Path(y)) => x.cmp(y),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        _ => match (number(a), number(b)) {
            (Some(x), Some(y)) => x.total_cmp(&y),
            _ => Ordering::Equal,
        },
    })
}

/// `where <field> <op> <value>`.
pub fn where_(args: &[Value], input: Vec<Value>) -> Result<Vec<Value>, String> {
    let [path, Value::Str(op), want] = args else {
        return Err("where: give <field> <op> <value>, e.g. `where size > 1MB`".to_string());
    };
    let path = name_arg("where", path)?;
    let test: fn(Ordering) -> bool = match op.as_str() {
        "==" => Ordering::is_eq,
        "!=" => Ordering::is_ne,
        "<" => Ordering::is_lt,
        "<=" => Ordering::is_le,
        ">" => Ordering::is_gt,
        ">=" => Ordering::is_ge,
        "=~" => {
            let needle = show(want);
            return Ok(rows(input)
                .into_iter()
                .filter(|v| match field(v, path) {
                    Some(Value::Str(s) | Value::Path(s)) => s.contains(needle.as_str()),
                    _ => false,
                })
                .collect());
        }
        other => {
            return Err(format!("where: `{other}` is not one of == != < <= > >= =~"));
        }
    };
    Ok(rows(input)
        .into_iter()
        .filter(|v| {
            field(v, path)
                .and_then(|f| compare(f, want))
                .is_some_and(test)
        })
        .collect())
}

/// `get <field>[,<field>…]`: one field gives its values; several give records of them. A value
/// without a field is an error.
pub fn get(args: &[Value], input: Vec<Value>) -> Result<Vec<Value>, String> {
    let names = names("get", args)?;
    let mut out = Vec::new();
    for v in rows(input) {
        let pick = |n: &String| {
            field(&v, n)
                .cloned()
                .ok_or_else(|| format!("get: a value has no field `{n}`"))
        };
        if let [one] = names.as_slice() {
            out.push(pick(one)?);
        } else {
            let fields = names
                .iter()
                .map(|n| Ok((n.clone(), pick(n)?)))
                .collect::<Result<Vec<_>, String>>()?;
            out.push(Value::Record(fields));
        }
    }
    Ok(out)
}

/// `select <field>[,<field>…]`: records of just those fields (null where one is missing).
pub fn select(args: &[Value], input: Vec<Value>) -> Result<Vec<Value>, String> {
    let names = names("select", args)?;
    Ok(rows(input)
        .into_iter()
        .map(|v| {
            Value::Record(
                names
                    .iter()
                    .map(|n| (n.clone(), field(&v, n).cloned().unwrap_or(Value::Null)))
                    .collect(),
            )
        })
        .collect())
}

/// `sort-by <field> [-r|--reverse]`: a stable sort; values without the field go last.
pub fn sort_by(args: &[Value], input: Vec<Value>) -> Result<Vec<Value>, String> {
    let mut path = None;
    let mut reverse = false;
    for a in args {
        match a {
            Value::Str(s) if s == "-r" || s == "--reverse" => reverse = true,
            other if path.is_none() => path = Some(name_arg("sort-by", other)?),
            other => return Err(format!("sort-by: unexpected `{}`", show(other))),
        }
    }
    let path = path.ok_or("sort-by: which field?")?;
    let mut values = rows(input);
    values.sort_by(|a, b| match (field(a, path), field(b, path)) {
        (Some(x), Some(y)) if reverse => sort_order(y, x),
        (Some(x), Some(y)) => sort_order(x, y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    });
    Ok(values)
}

/// A count argument (`take 5`).
fn count_arg(op: &str, args: &[Value], default: Option<usize>) -> Result<usize, String> {
    match (args, default) {
        ([], Some(n)) => Ok(n),
        ([Value::Int(n)], _) if *n >= 0 => Ok(*n as usize),
        _ => Err(format!("{op}: give how many, e.g. `{op} 3`")),
    }
}

/// `take <n>`: the first `n` values.
pub fn take(args: &[Value], input: Vec<Value>) -> Result<Vec<Value>, String> {
    let n = count_arg("take", args, None)?;
    Ok(input.into_iter().take(n).collect())
}

/// `first [<n>]`: the first value, or the first `n`.
pub fn first(args: &[Value], input: Vec<Value>) -> Result<Vec<Value>, String> {
    let n = count_arg("first", args, Some(1))?;
    Ok(input.into_iter().take(n).collect())
}

/// `count`: how many values came in.
pub fn count(args: &[Value], input: Vec<Value>) -> Result<Vec<Value>, String> {
    if !args.is_empty() {
        return Err("count: takes no arguments".to_string());
    }
    Ok(alloc::vec![Value::Int(input.len() as i64)])
}

/// `to-json [--compact]`: the input as one JSON string (one value as itself, several as an
/// array).
pub fn to_json(args: &[Value], input: Vec<Value>) -> Result<Vec<Value>, String> {
    let compact = match args {
        [] => false,
        [Value::Str(s)] if s == "--compact" || s == "-c" => true,
        _ => return Err("to-json: takes only --compact".to_string()),
    };
    let value = if input.len() == 1 {
        input.into_iter().next().unwrap_or(Value::Null)
    } else {
        Value::List(input)
    };
    let text = if compact {
        json::to_json(&value)
    } else {
        let mut t = json::to_json_pretty(&value);
        t.pop(); // its newline
        t
    };
    Ok(alloc::vec![Value::Str(text)])
}

/// `from-json [<text>]`: reads JSON from the argument, or from each string that comes in. A
/// top-level array becomes its elements, so `to-json | from-json` gives the stream back.
pub fn from_json(args: &[Value], input: Vec<Value>) -> Result<Vec<Value>, String> {
    let texts: Vec<String> = match args {
        [Value::Str(t)] => alloc::vec![t.clone()],
        [] => input
            .into_iter()
            .map(|v| match v {
                Value::Str(t) => Ok(t),
                Value::Bytes(b) => {
                    String::from_utf8(b).map_err(|_| "from-json: input is not text".to_string())
                }
                other => Err(format!("from-json: input is a {}, not text", other.kind())),
            })
            .collect::<Result<_, _>>()?,
        _ => return Err("from-json: give one JSON text, or pipe text in".to_string()),
    };
    let mut out = Vec::new();
    for t in texts {
        match json::from_json(&t).map_err(|e| format!("from-json: {e}"))? {
            Value::List(items) => out.extend(items),
            other => out.push(other),
        }
    }
    Ok(out)
}

/// The schemas of the operators, as `describe` shows them.
pub fn schema(name: &str) -> Option<Schema> {
    let any_list = || Type::List(Box::new(Type::Any));
    let field = |doc| Arg::positional("field", Type::Str, doc).required();
    Some(match name {
        "where" => Schema::new("where", "Keep the values whose field compares true")
            .with_arg(field("The field (`it` for the value itself)"))
            .with_arg(Arg::positional("op", Type::Str, "== != < <= > >= or =~").required())
            .with_arg(Arg::positional("value", Type::Any, "What to compare with").required())
            .with_input(any_list())
            .with_output(any_list()),
        "get" => Schema::new(
            "get",
            "Take fields out: one field's values, or records of several",
        )
        .with_arg(field("Fields, separated by commas or spaces"))
        .with_input(any_list())
        .with_output(any_list()),
        "select" => Schema::new("select", "Keep only some fields of each record")
            .with_arg(field("Fields, separated by commas or spaces"))
            .with_input(any_list())
            .with_output(Type::List(Box::new(Type::Record(Vec::new())))),
        "sort-by" => Schema::new("sort-by", "Sort by a field")
            .with_arg(field("The field (`it` for the value itself)"))
            .with_arg(Arg::switch("reverse", "Largest first (also -r)"))
            .with_input(any_list())
            .with_output(any_list()),
        "take" => Schema::new("take", "Keep the first n values")
            .with_arg(Arg::positional("n", Type::Int, "How many").required())
            .with_input(any_list())
            .with_output(any_list()),
        "first" => Schema::new("first", "Keep the first value, or the first n")
            .with_arg(Arg::positional("n", Type::Int, "How many (1)"))
            .with_input(any_list())
            .with_output(any_list()),
        "count" => Schema::new("count", "Count the values that come in")
            .with_input(any_list())
            .with_output(Type::Int),
        "each" => Schema::new("each", "Run a built-in on each value by itself")
            .with_arg(
                Arg::positional("command", Type::Str, "A built-in and its arguments").required(),
            )
            .with_input(any_list())
            .with_output(any_list()),
        "to-json" => Schema::new("to-json", "Turn the values into JSON text")
            .with_arg(Arg::switch("compact", "On one line (also -c)"))
            .with_input(any_list())
            .with_output(Type::Str),
        "from-json" => Schema::new("from-json", "Read values from JSON text")
            .with_arg(Arg::positional(
                "text",
                Type::Str,
                "The JSON (or pipe text in)",
            ))
            .with_input(Type::List(Box::new(Type::Str)))
            .with_output(any_list()),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;

    #[test]
    fn units_parse() {
        assert_eq!(parse_size("12"), Some(12));
        assert_eq!(parse_size("12B"), Some(12));
        assert_eq!(parse_size("1.5KB"), Some(1500));
        assert_eq!(parse_size("2KiB"), Some(2048));
        assert_eq!(parse_size("1MB"), Some(1_000_000));
        assert_eq!(parse_size("1GiB"), Some(1 << 30));
        assert_eq!(parse_size("1XB"), None);
        assert_eq!(parse_size("MB"), None);
        assert_eq!(parse_size("1e30TB"), None);
        assert_eq!(parse_duration("250ms"), Some(250_000_000));
        assert_eq!(parse_duration("1.5s"), Some(1_500_000_000));
        assert_eq!(parse_duration("2m"), Some(120_000_000_000));
        assert_eq!(parse_duration("-1h"), Some(-3_600_000_000_000));
        assert_eq!(parse_duration("7"), Some(7));
        assert_eq!(parse_duration("1y"), None);
        assert_eq!(parse_duration("999999d"), None);
        assert_eq!(parse_time("1970-01-02"), Some(86_400_000_000_000));
        assert_eq!(
            parse_time("2026-12-18T12:00:00"),
            Some(1_797_595_200_000_000_000)
        );
        assert_eq!(parse_time("2026-02-30"), None);
        assert_eq!(parse_time("2026-12-18T25:00:00"), None);
        assert_eq!(parse_time("2026-12"), None);
        assert_eq!(parse_time("2026-12-18T12:00"), None);
    }

    #[test]
    fn values_compare_across_number_kinds() {
        use Ordering::*;
        assert_eq!(
            compare(&Value::Size(2048), &Value::from("2KiB")),
            Some(Equal)
        );
        assert_eq!(compare(&Value::Size(2048), &Value::Int(100)), Some(Greater));
        assert_eq!(compare(&Value::Int(2), &Value::Float(2.5)), Some(Less));
        assert_eq!(
            compare(&Value::Duration(5), &Value::from("1ms")),
            Some(Less)
        );
        assert_eq!(
            compare(&Value::Path("/a".into()), &Value::from("/a")),
            Some(Equal)
        );
        assert_eq!(
            compare(&Value::Bool(true), &Value::from("true")),
            Some(Equal)
        );
        assert_eq!(compare(&Value::from("a"), &Value::Int(1)), None);
        assert_eq!(compare(&Value::Size(1), &Value::from("lots")), None);
        let mut v = vec![
            Value::from("b"),
            Value::Int(3),
            Value::Null,
            Value::Float(1.5),
            Value::Bool(false),
            Value::from("a"),
        ];
        v.sort_by(sort_order);
        assert_eq!(
            v,
            vec![
                Value::Null,
                Value::Bool(false),
                Value::Float(1.5),
                Value::Int(3),
                Value::from("a"),
                Value::from("b"),
            ]
        );
    }

    #[test]
    fn fields_follow_paths_and_tables_spread() {
        let v = Value::record([(
            "owner",
            Value::record([("name", Value::from("alice"))]).unwrap(),
        )])
        .unwrap();
        assert_eq!(field(&v, "owner.name"), Some(&Value::from("alice")));
        assert_eq!(field(&v, "owner.uid"), None);
        assert_eq!(field(&Value::Int(1), "it"), Some(&Value::Int(1)));
        let t = Value::table(["n"], [[Value::Int(1)], [Value::Int(2)]]).unwrap();
        assert_eq!(
            rows(vec![t, Value::Int(9)]),
            vec![
                Value::record([("n", Value::Int(1))]).unwrap(),
                Value::record([("n", Value::Int(2))]).unwrap(),
                Value::Int(9),
            ]
        );
    }
}
