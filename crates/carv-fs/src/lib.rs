//! What the CarvOS file coreutils (P6.5: `ls cat mkdir rm cp mv stat touch write`) and the
//! shell's `cd`/`pwd` share: how a program finds its working directory, how arguments become
//! paths and flags, the record a directory entry becomes, and — on the kernel target — a client
//! for `vstore` directory capabilities (`client`). [`history`] serves the history coreutils
//! (P6.6: `log undo snapshot diff`).
//!
//! # The working directory is a capability
//!
//! There is no path namespace outside `vstore`'s directory capabilities, so a program cannot
//! name a file by an absolute path: it reaches what lies below the directory capability it was
//! given. The shell keeps a working directory (`cd`, `pwd`) and, when it starts a program whose
//! schema asks for [`CAP_READ`] or [`CAP_WRITE`], grants it a capability for that directory at
//! [`CWD_SLOT`] — read-only for [`CAP_READ`]. A program asking for neither gets none. Paths a
//! program is given are relative to that directory and only lead downwards ([`path_arg`]):
//! to work elsewhere, `cd` there first.

#![no_std]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

extern crate alloc;

#[cfg(test)]
extern crate std;

#[cfg(target_os = "none")]
pub mod client;
pub mod history;

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use carv_value::{Value, json};
pub use carv_vstore_core::EntryKind;
pub use vstore::Status;

/// The slot of the working-directory capability in a program the shell starts.
pub const CWD_SLOT: u64 = carv_abi::init::FIRST_FREE + 17;
/// Schema capability: read what lies below the working directory (a read-only capability).
pub const CAP_READ: &str = "vstore:read";
/// Schema capability: read and change what lies below the working directory.
pub const CAP_WRITE: &str = "vstore:write";
/// Most bytes `client::Dir::read_all` reads of one file (a pipeline value's limit).
pub const MAX_FILE_BYTES: usize = 1 << 20;

/// What a [`Status`] means, for an error line.
pub fn status_text(status: Status) -> &'static str {
    match status {
        Status::BadRequest => "bad request",
        Status::NotAttached => "no buffer attached",
        Status::UnknownCapability => {
            "the working directory is gone (removed or moved); cd somewhere else"
        }
        Status::ReadOnly => "read-only",
        Status::NotFound => "no such file or directory",
        Status::AlreadyExists => "already exists",
        Status::NotADirectory => "not a directory",
        Status::IsADirectory => "is a directory",
        Status::NotEmpty => "directory not empty",
        Status::InvalidPath => "invalid path",
        Status::TooLarge => "too large",
        Status::NoSpace => "no space left on the volume",
        Status::OverQuota => "over the storage limit",
        Status::NoTransaction => "no transaction open",
        Status::TransactionOpen => "a transaction is already open",
        Status::Busy => "vstore is busy",
        Status::IoError => "I/O error",
        Status::Expired => "the grant has expired (grant asks again)",
        Status::NotPermitted => "needs the whole volume (cd / first)",
    }
}

/// The path an argument names, relative to the working directory: a string, a path or a whole
/// number (`ls 2026`). `.` names the directory itself; a path may not start with `/` or contain
/// `..`, because a capability only reaches downwards.
pub fn path_arg(v: &Value) -> Result<String, String> {
    let text = match v {
        Value::Str(s) | Value::Path(s) => s.clone(),
        Value::Int(n) => n.to_string(),
        other => {
            return Err(alloc::format!(
                "expected a path, got {}",
                carv_value::render::render(other)
            ));
        }
    };
    if text.starts_with('/') {
        return Err(alloc::format!(
            "{text}: paths are relative to the working directory (cd / to reach the top)"
        ));
    }
    let mut parts = Vec::new();
    for part in text.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                return Err(alloc::format!(
                    "{text}: a path cannot lead upwards (cd .. first)"
                ));
            }
            p => parts.push(p),
        }
    }
    Ok(parts.join("/"))
}

/// An error line for a failed request on `path`: `command: path: what went wrong`.
pub fn failure(command: &str, path: &str, status: Status) -> String {
    let shown = if path.is_empty() { "." } else { path };
    alloc::format!("{command}: {shown}: {}", status_text(status))
}

/// `name` inside directory `dir` (`""` is the working directory).
pub fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        alloc::format!("{dir}/{name}")
    }
}

/// The last component of `path` (`""` for the working directory).
pub fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `file` or `dir`.
pub fn kind_name(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::File => "file",
        EntryKind::Dir => "dir",
    }
}

/// The record a directory entry becomes: `{name, kind, size, modified}`, with the size as a
/// [`Value::Size`] and the modification time (Unix seconds) as a [`Value::Time`].
pub fn entry(name: &str, kind: EntryKind, size: u64, mtime: i64) -> Value {
    Value::Record(alloc::vec![
        ("name".to_string(), Value::from(name)),
        ("kind".to_string(), Value::from(kind_name(kind))),
        ("size".to_string(), Value::Size(size)),
        (
            "modified".to_string(),
            Value::Time(mtime.saturating_mul(1_000_000_000)),
        ),
    ])
}

/// A file's contents as a value: text if it is UTF-8, otherwise bytes.
pub fn content(bytes: Vec<u8>) -> Value {
    match String::from_utf8(bytes) {
        Ok(text) => Value::Str(text),
        Err(e) => Value::Bytes(e.into_bytes()),
    }
}

/// The bytes `write` stores for its input values: text as it is, bytes raw, anything else as
/// compact JSON; values after the first start on a new line.
pub fn file_bytes(values: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, v) in values.iter().enumerate() {
        if i > 0 {
            out.push(b'\n');
        }
        match v {
            Value::Str(s) => out.extend_from_slice(s.as_bytes()),
            Value::Bytes(b) => out.extend_from_slice(b),
            other => out.extend_from_slice(json::to_json(other).as_bytes()),
        }
    }
    out
}

/// A command's arguments split into positional values and the switches it knows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Args {
    /// The values that are not switches, in order.
    pub positional: Vec<Value>,
    /// The long names of the switches given.
    switches: Vec<&'static str>,
    /// The named options given (`--before 10m`), by long name.
    options: Vec<(&'static str, Value)>,
    /// The command, for error lines.
    command: String,
}

impl Args {
    /// Splits `args` for command `cmd`, whose switches are `known` as `(short, long)` pairs
    /// (`("-r", "--recursive")`). A string that starts with `-` and is not one of them is an
    /// error; `--` ends the switches.
    pub fn parse(
        cmd: &str,
        args: &[Value],
        known: &[(&'static str, &'static str)],
    ) -> Result<Self, String> {
        Self::parse_with(cmd, args, known, &[])
    }

    /// Like [`Args::parse`], also taking the named options `named` (long names, `--to`), each
    /// followed by its value.
    pub fn parse_with(
        cmd: &str,
        args: &[Value],
        known: &[(&'static str, &'static str)],
        named: &[&'static str],
    ) -> Result<Self, String> {
        let mut out = Args {
            command: cmd.to_string(),
            ..Args::default()
        };
        let mut switches_end = false;
        let mut args = args.iter();
        while let Some(a) = args.next() {
            match a {
                Value::Str(s) if !switches_end && s == "--" => switches_end = true,
                Value::Str(s) if !switches_end && named.contains(&s.as_str()) => {
                    let long = named
                        .iter()
                        .find(|n| **n == s.as_str())
                        .copied()
                        .unwrap_or("");
                    let value = args
                        .next()
                        .ok_or_else(|| alloc::format!("{cmd}: {s} needs a value"))?;
                    out.options.retain(|(n, _)| *n != long);
                    out.options.push((long, value.clone()));
                }
                Value::Str(s) if !switches_end && s.starts_with('-') && s.len() > 1 => {
                    let (_, long) = known
                        .iter()
                        .find(|(short, long)| s == short || s == long)
                        .ok_or_else(|| alloc::format!("{cmd}: unknown switch {s}"))?;
                    if !out.switches.contains(long) {
                        out.switches.push(long);
                    }
                }
                v => out.positional.push(v.clone()),
            }
        }
        Ok(out)
    }

    /// The value of the named option `long`, if given.
    pub fn option(&self, long: &str) -> Option<&Value> {
        self.options
            .iter()
            .find(|(n, _)| *n == long)
            .map(|(_, v)| v)
    }

    /// Whether the switch with long name `long` was given.
    pub fn has(&self, long: &str) -> bool {
        self.switches.contains(&long)
    }

    /// The positional values as paths ([`path_arg`]); an error line names the command.
    pub fn paths(&self) -> Result<Vec<String>, String> {
        self.positional
            .iter()
            .map(|v| path_arg(v).map_err(|e| alloc::format!("{}: {e}", self.command)))
            .collect()
    }
}

/// Where `cp` or `mv` puts `source` when the destination is `dest`: inside `dest` when it is an
/// existing directory (or several sources are given), otherwise `dest` itself.
pub fn target(source: &str, dest: &str, dest_is_dir: bool) -> String {
    if dest_is_dir {
        join(dest, base_name(source))
    } else {
        dest.to_string()
    }
}

/// Whether `inner` is `outer` or lies below it (copying a directory into itself never ends).
pub fn is_within(inner: &str, outer: &str) -> bool {
    outer.is_empty()
        || inner == outer
        || (inner.starts_with(outer) && inner.as_bytes().get(outer.len()) == Some(&b'/'))
}

#[cfg(test)]
mod tests;
