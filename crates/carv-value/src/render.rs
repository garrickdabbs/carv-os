//! How the shell shows a value at the end of a pipeline.
//!
//! - A [`Table`](crate::Table), or a list of records (columns in the order fields first
//!   appear, a missing field left blank), is drawn as aligned columns under a header and a
//!   rule; columns whose values are all numbers, sizes or durations are right-aligned.
//! - A record is a list of `name  value` lines.
//! - Any other list is one item per line.
//! - [`Value::Bytes`] that are UTF-8 are written as they are (what `cat` gives); other bytes as
//!   a count.
//! - A string on its own is written as text over as many lines as it holds (what `help`
//!   gives), ending in one newline; control characters other than newline and tab are escaped.
//! - Scalars are shown in human units: sizes in B/KiB/MiB/GiB/TiB with one decimal, durations as
//!   `1h 2m 3s` or `250ms`, times as `YYYY-MM-DD HH:MM:SS` UTC.
//!
//! Inside a cell, text is shown on one line (control characters escaped) and nested lists,
//! records and tables are summarized (`[3 items]`, `{2 fields}`, `[table 2×4]`). Widths count
//! characters, so text in scripts whose characters take two columns will misalign.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Write;

use crate::Value;

/// `v` as text for the terminal, ending in a newline unless it is empty.
pub fn render(v: &Value) -> String {
    match v {
        Value::Table(t) => grid(t.columns(), t.rows().iter().map(|r| r.iter().collect())),
        Value::List(items) if !items.is_empty() && items.iter().all(is_record) => {
            let mut columns: Vec<String> = Vec::new();
            for item in items {
                if let Value::Record(fields) = item {
                    for (n, _) in fields {
                        if !columns.contains(n) {
                            columns.push(n.clone());
                        }
                    }
                }
            }
            let rows = items.iter().map(|item| {
                columns
                    .iter()
                    .map(|c| item.field(c).unwrap_or(&Value::Null))
                    .collect()
            });
            grid(&columns, rows)
        }
        Value::List(items) => {
            let mut out = String::new();
            for item in items {
                out.push_str(&cell(item));
                out.push('\n');
            }
            out
        }
        Value::Record(fields) => {
            let width = fields.iter().map(|(n, _)| chars(n)).max().unwrap_or(0);
            let mut out = String::new();
            for (n, v) in fields {
                let value = cell(v);
                if value.is_empty() {
                    out.push_str(n);
                } else {
                    let _ = write!(out, "{n}{}  {value}", pad(width - chars(n)));
                }
                out.push('\n');
            }
            out
        }
        Value::Bytes(b) => match core::str::from_utf8(b) {
            Ok(s) => String::from(s),
            Err(_) => format!("{}\n", cell(v)),
        },
        Value::Str(s) => {
            let mut out: String = s
                .split('\n')
                .map(one_line_keep_tabs)
                .collect::<Vec<_>>()
                .join("\n");
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out
        }
        scalar => format!("{}\n", cell(scalar)),
    }
}

/// One line of a string shown on its own: tabs kept, other control characters escaped.
fn one_line_keep_tabs(line: &str) -> String {
    line.split('\t')
        .map(one_line)
        .collect::<Vec<_>>()
        .join("\t")
}

fn is_record(v: &Value) -> bool {
    matches!(v, Value::Record(_))
}

/// Columns under a header and a rule.
fn grid<'a>(columns: &[String], rows: impl Iterator<Item = Vec<&'a Value>>) -> String {
    let rows: Vec<Vec<(String, bool)>> = rows
        .map(|r| r.into_iter().map(|v| (cell(v), is_number(v))).collect())
        .collect();
    let widths: Vec<usize> = columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            rows.iter()
                .map(|r| chars(&r[i].0))
                .chain([chars(c)])
                .max()
                .unwrap_or(0)
        })
        .collect();
    // Right-aligned when every non-empty value in the column is a number.
    let right: Vec<bool> = (0..columns.len())
        .map(|i| {
            let mut filled = rows.iter().filter(|r| !r[i].0.is_empty()).peekable();
            filled.peek().is_some() && filled.all(|r| r[i].1)
        })
        .collect();
    let mut out = String::new();
    let line = |out: &mut String, cells: &mut dyn Iterator<Item = (usize, &str)>| {
        let mut text = String::new();
        for (i, c) in cells {
            if i > 0 {
                text.push_str("  ");
            }
            let gap = pad(widths[i] - chars(c));
            if right[i] {
                text.push_str(&gap);
                text.push_str(c);
            } else {
                text.push_str(c);
                text.push_str(&gap);
            }
        }
        out.push_str(text.trim_end());
        out.push('\n');
    };
    line(
        &mut out,
        &mut columns.iter().map(String::as_str).enumerate(),
    );
    let rules: Vec<String> = widths.iter().map(|&w| "─".repeat(w)).collect();
    line(&mut out, &mut rules.iter().map(String::as_str).enumerate());
    for r in &rows {
        line(&mut out, &mut r.iter().map(|(c, _)| c.as_str()).enumerate());
    }
    out
}

fn is_number(v: &Value) -> bool {
    matches!(
        v,
        Value::Int(_) | Value::Float(_) | Value::Size(_) | Value::Duration(_)
    )
}

fn chars(s: &str) -> usize {
    s.chars().count()
}

fn pad(n: usize) -> String {
    " ".repeat(n)
}

/// `v` on one line, as a table cell or record value shows it.
pub fn cell(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Int(n) => n.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Str(s) | Value::Path(s) => one_line(s),
        Value::Bytes(b) => format!("<{} bytes>", b.len()),
        Value::Time(t) => time(*t),
        Value::Duration(d) => duration(*d),
        Value::Size(s) => size(*s),
        Value::CapRef(i) => format!("cap#{i}"),
        Value::List(items) => match items.len() {
            1 => String::from("[1 item]"),
            n => format!("[{n} items]"),
        },
        Value::Record(fields) => match fields.len() {
            1 => String::from("{1 field}"),
            n => format!("{{{n} fields}}"),
        },
        Value::Table(t) => format!("[table {}×{}]", t.rows().len(), t.columns().len()),
    }
}

/// Text with control characters escaped (`\n`, `\t`, `\u{1b}`).
fn one_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// `1.5 KiB`: bytes below 1 KiB exactly, then one decimal, rounded to nearest.
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut unit = 0;
    let mut scale: u128 = 1024;
    while unit + 1 < UNITS.len() && u128::from(bytes) >= scale * 1024 {
        scale *= 1024;
        unit += 1;
    }
    let tenths = (u128::from(bytes) * 10 + scale / 2) / scale;
    // Rounding can reach 1024.0 of a unit; show it in the next one up.
    if tenths >= 10_240 && unit + 1 < UNITS.len() {
        return format!("1.0 {}", UNITS[unit + 1]);
    }
    format!("{}.{} {}", tenths / 10, tenths % 10, UNITS[unit])
}

/// `1h 2m 3s`, `250ms`, `-5m`: whole seconds and up as days, hours, minutes and seconds
/// (zero parts left out); below a second in ms, µs or ns.
pub fn duration(ns: i64) -> String {
    let sign = if ns < 0 { "-" } else { "" };
    let n = ns.unsigned_abs();
    const US: u64 = 1_000;
    const MS: u64 = 1_000_000;
    const S: u64 = 1_000_000_000;
    if n < US {
        return format!("{sign}{n}ns");
    }
    if n < MS {
        return format!("{sign}{}µs", n / US);
    }
    if n < S {
        return format!("{sign}{}ms", n / MS);
    }
    let secs = n / S;
    let parts = [
        (secs / 86_400, "d"),
        (secs / 3_600 % 24, "h"),
        (secs / 60 % 60, "m"),
        (secs % 60, "s"),
    ];
    let mut out = String::from(sign);
    for (amount, unit) in parts.iter().filter(|(a, _)| *a > 0) {
        if out.len() > sign.len() {
            out.push(' ');
        }
        let _ = write!(out, "{amount}{unit}");
    }
    out
}

/// `2026-12-18 18:23:00` (UTC, to the second); outside years 0–9999, the raw nanoseconds.
pub fn time(ns: i64) -> String {
    let secs = ns.div_euclid(1_000_000_000);
    match carv_rtc::DateTime::from_unix(secs) {
        Some(t) => format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            t.year, t.month, t.day, t.hour, t.minute, t.second
        ),
        None => format!("@{ns}ns"),
    }
}

/// A command's help text from its schema, as `help <cmd>` and `describe <cmd>` print it:
///
/// ```text
/// ls: List a directory
///
/// usage: ls <path> [--all] [--depth <int>]
///
///   path     path  Directory to list
///   --all          Include hidden entries
///   --depth  int   Levels
///
/// input   null
/// output  table{name: str, size: size}
/// caps    vstore:read
/// ```
///
/// Required arguments are shown bare in the usage line, optional ones in brackets; a command
/// without arguments has no argument list. A schema comes from a program's file, so control
/// characters in its text are escaped as in [`cell`].
pub fn help(schema: &crate::schema::Schema) -> String {
    use crate::schema::ArgKind;

    let name = one_line(&schema.name);
    let mut out = format!("{name}: {}\n\nusage: {name}", one_line(&schema.summary));
    let mut rows = Vec::new();
    for arg in &schema.args {
        let arg_name = one_line(&arg.name);
        let ty = arg.ty.to_string();
        let (usage, label, ty) = match arg.kind {
            ArgKind::Positional => (format!("<{arg_name}>"), arg_name, ty),
            ArgKind::Switch => (
                format!("--{arg_name}"),
                format!("--{arg_name}"),
                String::new(),
            ),
            ArgKind::Named => (format!("--{arg_name} <{ty}>"), format!("--{arg_name}"), ty),
        };
        if arg.required {
            let _ = write!(out, " {usage}");
        } else {
            let _ = write!(out, " [{usage}]");
        }
        rows.push((label, ty, one_line(&arg.doc)));
    }
    out.push('\n');
    if !rows.is_empty() {
        let label_width = rows.iter().map(|r| chars(&r.0)).max().unwrap_or(0);
        let type_width = rows.iter().map(|r| chars(&r.1)).max().unwrap_or(0);
        out.push('\n');
        for (label, ty, doc) in rows {
            let line = format!(
                "  {label}{}  {ty}{}  {doc}",
                pad(label_width - chars(&label)),
                pad(type_width - chars(&ty))
            );
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }
    let caps = if schema.caps.is_empty() {
        String::from("none")
    } else {
        let caps: Vec<String> = schema.caps.iter().map(|c| one_line(c)).collect();
        caps.join(", ")
    };
    let _ = write!(
        out,
        "\ninput   {}\noutput  {}\ncaps    {caps}\n",
        schema.input, schema.output
    );
    out
}
