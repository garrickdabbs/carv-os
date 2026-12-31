//! What the history coreutils (P6.6: `log undo snapshot diff`) share: how a program names an
//! older commit (`--to <commit>`, `--before <time>`), the records `log` and `snapshot` write,
//! and line and listing differences for `diff`.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use carv_value::Value;
use vstore::{ListRecord, LogRecord, SnapshotRecord};

use crate::{EntryKind, kind_name};

/// Hex digits of a commit ID that `log` and `snapshot` show; `--to` takes any prefix.
pub const SHORT_ID: usize = 16;
/// Most edits [`diff_lines`] looks for before giving up (it keeps memory small enough for a
/// pipeline stage).
pub const MAX_EDITS: usize = 300;

/// An older commit, as a program was asked for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum When {
    /// `--to <hex>`: the commit whose ID starts with these hex digits (lowercase).
    Commit(String),
    /// `--before 2026-12-20T10:00:00` (or a time value): the newest commit at or before this
    /// time, Unix seconds.
    Before(i64),
    /// `--before 10m` (or a duration value): the newest commit at or before this many seconds
    /// ago.
    Ago(u64),
}

/// `bytes` as lowercase hex.
pub fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from(b"0123456789abcdef"[(b >> 4) as usize]));
        s.push(char::from(b"0123456789abcdef"[(b & 15) as usize]));
    }
    s
}

/// What `--before` means: a duration ago (`90s`, `10m`, `2h`, `1d`, or a duration value) or a
/// time (`2026-12-20`, `2026-12-20T10:30:00` UTC, or a time value).
pub fn parse_before(v: &Value) -> Result<When, String> {
    let bad = || {
        String::from("--before takes a duration ago (10m, 2h, 1d) or a time (2026-12-20T10:30:00)")
    };
    match v {
        Value::Duration(ns) if *ns >= 0 => Ok(When::Ago((*ns as u64).div_ceil(1_000_000_000))),
        Value::Time(ns) => Ok(When::Before(ns.div_euclid(1_000_000_000))),
        Value::Str(s) => {
            if let Some(secs) = duration_seconds(s) {
                return Ok(When::Ago(secs));
            }
            time_seconds(s).map(When::Before).ok_or_else(bad)
        }
        _ => Err(bad()),
    }
}

/// What `--to` means: a commit ID or a prefix of one (at least 4 hex digits).
pub fn parse_to(v: &Value) -> Result<When, String> {
    let text = match v {
        Value::Str(s) => s.to_ascii_lowercase(),
        Value::Int(n) if *n >= 0 => n.to_string(),
        _ => return Err(String::from("--to takes a commit ID from log")),
    };
    if text.len() < 4 || text.len() > 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(alloc::format!(
            "--to {text}: give at least 4 hex digits of a commit ID from log"
        ));
    }
    Ok(When::Commit(text))
}

/// Whole seconds in `90s`, `10m`, `2h` or `1d`.
fn duration_seconds(text: &str) -> Option<u64> {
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

/// Unix seconds of `2026-12-20` or `2026-12-20T10:30:00` (UTC).
fn time_seconds(text: &str) -> Option<i64> {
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
    if d.next().is_some() {
        return None;
    }
    let t = carv_rtc::DateTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
    };
    t.valid().then(|| t.unix_seconds())
}

/// The ID among `ids` that starts with `prefix`; an error if none or several do.
pub fn find_commit(prefix: &str, ids: &[[u8; 32]]) -> Result<[u8; 32], String> {
    let mut found = ids.iter().filter(|id| hex(&id[..]).starts_with(prefix));
    match (found.next(), found.next()) {
        (Some(id), None) => Ok(*id),
        (None, _) => Err(alloc::format!(
            "no commit {prefix} in this path's log (log lists them)"
        )),
        (Some(_), Some(_)) => Err(alloc::format!(
            "{prefix} names several commits; give more digits"
        )),
    }
}

/// The record `log` writes for a commit that changed a path: `{commit, time, principal,
/// program, kind, size, new_bytes}`, with the commit and program hashes shortened to
/// [`SHORT_ID`] hex digits, the principal as the user's name if it is known and as the uid
/// otherwise, and `kind` `removed` when the commit took the path away.
pub fn log_entry(r: &LogRecord, principal: Option<&str>) -> Value {
    let kind = match r.kind {
        1 => "file",
        2 => "dir",
        _ => "removed",
    };
    let f = |n: &str, v: Value| (n.to_string(), v);
    Value::Record(alloc::vec![
        f("commit", Value::Str(hex(&r.commit)[..SHORT_ID].to_string())),
        f("time", Value::Time(r.time.saturating_mul(1_000_000_000))),
        f(
            "principal",
            principal.map_or(Value::Int(r.principal as i64), Value::from)
        ),
        f(
            "program",
            Value::Str(hex(&r.program)[..SHORT_ID].to_string())
        ),
        f("kind", Value::from(kind)),
        f("size", Value::Size(r.size)),
        f("new_bytes", Value::Size(r.new_bytes)),
    ])
}

/// The record `snapshot` writes for a snapshot: `{name, commit, time}`.
pub fn snapshot_entry(r: &SnapshotRecord) -> Value {
    Value::Record(alloc::vec![
        ("name".to_string(), Value::from(r.name.as_str())),
        (
            "commit".to_string(),
            Value::Str(hex(&r.commit)[..SHORT_ID].to_string())
        ),
        (
            "time".to_string(),
            Value::Time(r.time.saturating_mul(1_000_000_000))
        ),
    ])
}

/// One difference between two versions of a file: a line taken out (`-`, numbered in the
/// old version) or put in (`+`, numbered in the new one).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineChange {
    /// `-` or `+`.
    pub op: char,
    /// The line's number, from 1, in the version it belongs to.
    pub line: usize,
    /// The line.
    pub text: String,
}

impl LineChange {
    /// The record `diff` writes: `{op, line, text}`.
    pub fn to_value(&self) -> Value {
        Value::Record(alloc::vec![
            ("op".to_string(), Value::Str(self.op.to_string())),
            ("line".to_string(), Value::Int(self.line as i64)),
            ("text".to_string(), Value::Str(self.text.clone())),
        ])
    }
}

/// The lines to take out of `old` and put in to make `new`, in order (a shortest edit script,
/// Myers' algorithm), or `None` if more than [`MAX_EDITS`] are needed.
pub fn diff_lines(old: &str, new: &str) -> Option<Vec<LineChange>> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    // Common ends cost nothing and keep the search small.
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (a_mid, b_mid) = (&a[prefix..a.len() - suffix], &b[prefix..b.len() - suffix]);
    let edits = myers(a_mid, b_mid)?;
    Some(
        edits
            .into_iter()
            .map(|(op, i)| {
                let (line, text) = if op == '-' {
                    (prefix + i + 1, a_mid[i])
                } else {
                    (prefix + i + 1, b_mid[i])
                };
                LineChange {
                    op,
                    line,
                    text: text.to_string(),
                }
            })
            .collect(),
    )
}

/// Myers' shortest edit script from `a` to `b`: `('-', index in a)` and `('+', index in b)`.
fn myers(a: &[&str], b: &[&str]) -> Option<Vec<(char, usize)>> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let max = ((n + m) as usize).min(MAX_EDITS) as isize;
    let offset = max + 1;
    let mut v = alloc::vec![0isize; 2 * offset as usize + 1];
    // The furthest reach on each diagonal, after each number of edits, for the way back.
    let mut trace: Vec<Vec<isize>> = Vec::new();
    for d in 0..=max {
        trace.push(v[(offset - d) as usize..=(offset + d) as usize].to_vec());
        let mut k = -d;
        while k <= d {
            let down =
                k == -d || (k != d && v[(offset + k - 1) as usize] < v[(offset + k + 1) as usize]);
            let mut x = if down {
                v[(offset + k + 1) as usize]
            } else {
                v[(offset + k - 1) as usize] + 1
            };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[(offset + k) as usize] = x;
            if x >= n && y >= m {
                return Some(backtrack(&trace, d, k));
            }
            k += 2;
        }
    }
    None
}

/// Follows `trace` back from diagonal `k` after `d` edits to the edits themselves.
fn backtrack(trace: &[Vec<isize>], d: isize, k: isize) -> Vec<(char, usize)> {
    let mut out = Vec::new();
    let mut k = k;
    for d in (1..=d).rev() {
        // `trace[d]` holds the reach before edit `d`, on diagonals -d..=d.
        let row = &trace[d as usize];
        let at = |k: isize| row[(k + d) as usize];
        let down = k == -d || (k != d && at(k - 1) < at(k + 1));
        let prev_k = if down { k + 1 } else { k - 1 };
        let prev_x = at(prev_k);
        let prev_y = prev_x - prev_k;
        if down {
            out.push(('+', prev_y as usize));
        } else {
            out.push(('-', prev_x as usize));
        }
        k = prev_k;
    }
    out.reverse();
    out
}

/// One difference between two listings of a directory: an entry that is new (`+`), gone (`-`),
/// or changed (`~`: other contents, size or kind).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryChange {
    /// `+`, `-` or `~`.
    pub op: char,
    /// The entry's name.
    pub name: String,
    /// Its kind now (before, for `-`).
    pub kind: EntryKind,
    /// Its size now (before, for `-`).
    pub size: u64,
}

impl EntryChange {
    /// The record `diff` writes: `{op, name, kind, size}`.
    pub fn to_value(&self) -> Value {
        Value::Record(alloc::vec![
            ("op".to_string(), Value::Str(self.op.to_string())),
            ("name".to_string(), Value::from(self.name.as_str())),
            ("kind".to_string(), Value::from(kind_name(self.kind))),
            ("size".to_string(), Value::Size(self.size)),
        ])
    }
}

/// How the listing `old` became `new`, by name. An entry counts as changed when its kind, size
/// or modification time differs (listings carry no content hash).
pub fn diff_entries(old: &[ListRecord], new: &[ListRecord]) -> Vec<EntryChange> {
    let mut names: Vec<&str> = old.iter().chain(new).map(|r| r.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    let find = |list: &'_ [ListRecord], name: &str| list.iter().find(|r| r.name == name).cloned();
    let mut out = Vec::new();
    for name in names {
        let change = |op, r: &ListRecord| EntryChange {
            op,
            name: name.to_string(),
            kind: r.kind,
            size: r.size,
        };
        match (find(old, name), find(new, name)) {
            (Some(o), None) => out.push(change('-', &o)),
            (None, Some(n)) => out.push(change('+', &n)),
            (Some(o), Some(n)) if (o.kind, o.size, o.mtime) != (n.kind, n.size, n.mtime) => {
                out.push(change('~', &n))
            }
            _ => {}
        }
    }
    out
}
