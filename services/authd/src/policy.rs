//! Who may ask for which directory, and for how long (P7.4, ADR-0013).
//!
//! A user's session only reaches their home directory. `grant` asks `authd` for a capability for
//! another directory of the volume, and `authd` hands one out if a rule allows it. The rules
//! are the lines of [`RULES_FILE`]:
//!
//! ```text
//! # who            path             access  at most
//! allow alice      /system/policy   write   10m
//! allow @staff     /home/shared     read    8h
//! ```
//!
//! `who` is a user, or a group after an `@`; `write` includes `read`; the time is whole seconds,
//! minutes, hours or days. A rule covers exactly the directory it names, with what is below it.
//! Blank lines and lines starting with `#` mean nothing. A file with any other line in it
//! allows nothing at all, so a typing error never leaves half a policy in force.
//!
//! Two things do not depend on the file. The rules in [`BUILT_IN`] always hold, so that an
//! administrator can write the first policy and repair a broken one. And [`never()`] lists what
//! no rule can allow.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use carv_value::{Value, duration_seconds, json};

use crate::user::is_name;
use crate::{USERS_DIR, User};

/// The directory of the policy, below the volume's root.
pub const POLICY_DIR: &str = "system/policy";
/// The rules, in [`POLICY_DIR`].
pub const RULES_FILE: &str = "system/policy/rules";
/// The directory with one file per user: the last grant they got. Its history has them all.
pub const GRANTS_DIR: &str = "system/grants";
/// Rules that hold whatever the file says.
pub const BUILT_IN: &str = "allow @admin /system/policy write 10m\n\
                            allow @admin /system/grants read 10m\n";
/// Longest rules file.
pub const MAX_RULES_BYTES: usize = 16 << 10;
/// Longest a rule can allow, in seconds (a week).
pub const MAX_SECS: u64 = 7 * 86_400;
/// How long a grant lasts if the user does not say, unless the rule allows less.
pub const DEFAULT_SECS: u64 = 300;
/// Longest path in a rule or a request.
pub const MAX_PATH_BYTES: usize = 512;

/// One `allow` line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    /// A user name, or a group name after an `@`.
    pub who: String,
    /// The directory, below the volume's root (`system/policy`).
    pub path: String,
    /// Whether it may be changed, not only read.
    pub write: bool,
    /// The longest a grant lasts, in seconds.
    pub secs: u64,
}

impl Rule {
    fn parse(line: &str) -> Result<Self, &'static str> {
        let words: Vec<&str> = line.split_whitespace().collect();
        let ["allow", who, path, access, time] = words.as_slice() else {
            return Err("not `allow <who> <path> <read|write> <time>`");
        };
        if !is_name(who.strip_prefix('@').unwrap_or(who)) {
            return Err("not a user or @group");
        }
        let path = volume_path(path).ok_or("not a path from the top, like /home/shared")?;
        let write = access_word(access).ok_or("the access is read or write")?;
        if never(&path, write) {
            return Err("that can never be granted");
        }
        let secs = duration_seconds(time)
            .filter(|s| (1..=MAX_SECS).contains(s))
            .ok_or("not a time from 1s to 7d")?;
        Ok(Self {
            who: String::from(*who),
            path,
            write,
            secs,
        })
    }

    /// Whether it is about `user`.
    pub fn covers(&self, user: &User) -> bool {
        match self.who.strip_prefix('@') {
            Some(group) => user.groups.iter().any(|g| g == group),
            None => self.who == user.name,
        }
    }
}

/// Reads a rules file: every rule, or which line is wrong.
pub fn parse(text: &str) -> Result<Vec<Rule>, String> {
    text.lines()
        .enumerate()
        .map(|(i, line)| (i + 1, line.trim()))
        .filter(|(_, line)| !line.is_empty() && !line.starts_with('#'))
        .map(|(n, line)| Rule::parse(line).map_err(|e| format!("line {n}: {e}")))
        .collect()
}

/// The rules in force: [`BUILT_IN`], and the file's (`None` if there is none). If the file is
/// wrong, only the built-in ones, and what is wrong with it.
pub fn in_force(file: Option<&[u8]>) -> (Vec<Rule>, Option<String>) {
    let mut rules = parse(BUILT_IN).unwrap_or_default();
    let written = match file.map(core::str::from_utf8) {
        None => return (rules, None),
        Some(Ok(text)) if text.len() <= MAX_RULES_BYTES => parse(text),
        Some(Ok(_)) => Err(String::from("too long")),
        Some(Err(_)) => Err(String::from("not text")),
    };
    match written {
        Ok(more) => {
            rules.extend(more);
            (rules, None)
        }
        Err(e) => (rules, Some(e)),
    }
}

/// How many seconds `user` gets `path` for, having asked for `secs`: as asked, or
/// [`DEFAULT_SECS`]. `None` if no rule allows it at all, the longest one does if it is
/// shorter than what was asked.
pub fn decide(
    rules: &[Rule],
    user: &User,
    path: &str,
    write: bool,
    secs: Option<u64>,
) -> Option<u64> {
    if never(path, write) {
        return None;
    }
    let most = rules
        .iter()
        .filter(|r| r.covers(user) && r.path == path && (r.write || !write))
        .map(|r| r.secs)
        .max()?;
    Some(secs.unwrap_or(DEFAULT_SECS).clamp(1, most))
}

/// What no rule can allow: the accounts, with everything above and below them, and changing the
/// record of grants.
pub fn never(path: &str, write: bool) -> bool {
    overlaps(path, USERS_DIR) || (write && overlaps(path, GRANTS_DIR))
}

/// Whether one of the paths is the other or lies below it.
fn overlaps(a: &str, b: &str) -> bool {
    a.split('/')
        .filter(|c| !c.is_empty())
        .zip(b.split('/'))
        .all(|(x, y)| x == y)
}

/// The volume path `/a/b` names, as `authd` uses it (`a/b`); `None` unless it starts at the top,
/// names something below it and is written the one plain way.
pub fn volume_path(path: &str) -> Option<String> {
    let below = path.strip_prefix('/')?;
    let plain = |c: &str| !c.is_empty() && c != "." && c != ".." && !c.contains(char::is_control);
    (path.len() <= MAX_PATH_BYTES && below.split('/').all(plain)).then(|| String::from(below))
}

/// `read` (`false`) or `write` (`true`).
pub fn access_word(word: &str) -> Option<bool> {
    match word {
        "read" => Some(false),
        "write" => Some(true),
        _ => None,
    }
}

/// The word for an access, the other way round.
pub const fn access_name(write: bool) -> &'static str {
    if write { "write" } else { "read" }
}

/// A grant as `authd` answers and records it: `{user, uid, path, access, until}`.
pub fn grant_value(user: &User, path: &str, write: bool, until: i64) -> Value {
    let f = |n: &str, v: Value| (String::from(n), v);
    Value::Record(Vec::from([
        f("user", Value::from(user.name.as_str())),
        f("uid", Value::Int(user.uid as i64)),
        f("path", Value::Path(format!("/{path}"))),
        f("access", Value::from(access_name(write))),
        f("until", Value::Time(until.saturating_mul(1_000_000_000))),
    ]))
}

/// The file in [`GRANTS_DIR`] for the user called `name`.
pub fn record_path(name: &str) -> String {
    format!("{GRANTS_DIR}/{name}")
}

/// The record file's bytes: the grant as one line of JSON.
pub fn record(grant: &Value) -> Vec<u8> {
    let mut line = json::to_json(grant);
    line.push('\n');
    line.into_bytes()
}

/// The rules about `user`, for a `grant` that asks for nothing: `{path, access, most}` each.
pub fn offers(rules: &[Rule], user: &User) -> Value {
    let row = |r: &Rule| {
        Value::Record(Vec::from([
            (String::from("path"), Value::Path(format!("/{}", r.path))),
            (String::from("access"), Value::from(access_name(r.write))),
            (
                String::from("most"),
                Value::Duration(r.secs as i64 * 1_000_000_000),
            ),
        ]))
    };
    Value::List(rules.iter().filter(|r| r.covers(user)).map(row).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::password::{Cost, PasswordHash};
    use crate::testing;

    fn user(name: &str, groups: &[&str]) -> User {
        let cost = Cost {
            memory_kib: 8,
            passes: 1,
            lanes: 1,
        };
        let hash = PasswordHash::new(&testing::password(), testing::salt(), cost).unwrap();
        let groups = groups.iter().map(|g| String::from(*g)).collect();
        User::new(name, 1000, groups, hash)
    }

    #[test]
    fn a_policy_allows_what_it_says_and_nothing_else() {
        let (alice, bob) = (user("alice", &["staff"]), user("bob", &[]));
        let text = "# who may do what\n\n  allow alice /system/policy write 10m\r\n\
                    allow @staff /home/shared read 8h\nallow alice /home/shared read 1m\n";
        let (rules, wrong) = in_force(Some(text.as_bytes()));
        assert_eq!((rules.len(), wrong), (5, None));
        let ask = |u, path, write, secs| decide(&rules, u, path, write, secs);
        // As long as asked, five minutes if not said, never longer than the rule.
        assert_eq!(ask(&alice, "system/policy", true, Some(30)), Some(30));
        assert_eq!(ask(&alice, "system/policy", true, None), Some(300));
        assert_eq!(ask(&alice, "system/policy", true, Some(3600)), Some(600));
        assert_eq!(ask(&alice, "system/policy", false, Some(0)), Some(1));
        // The most generous of several rules counts; a rule to read does not allow writing.
        assert_eq!(ask(&alice, "home/shared", false, Some(3600)), Some(3600));
        assert_eq!(ask(&alice, "home/shared", true, None), None);
        for path in ["home", "home/shared/x", "system", ""] {
            assert_eq!(ask(&alice, path, false, None), None, "{path}");
        }
        assert_eq!(ask(&bob, "system/policy", false, None), None);
        assert_eq!(ask(&bob, "home/shared", false, None), None);
        let Value::List(offers) = offers(&rules, &alice) else {
            panic!("a list")
        };
        assert_eq!(offers.len(), 3);
    }

    #[test]
    fn administrators_can_always_repair_the_policy() {
        let (admin, alice) = (user("root2", &["admin"]), user("alice", &["staff"]));
        let broken = "allow alice /system/policy write 10m\nallow alice\n";
        let long = "#".repeat(MAX_RULES_BYTES + 1);
        for (file, wrong) in [
            (None, None),
            (Some(broken.as_bytes()), Some("line 2: ")),
            (Some(&b"\xff"[..]), Some("not text")),
            (Some(long.as_bytes()), Some("too long")),
        ] {
            let (rules, error) = in_force(file);
            assert_eq!(error.is_some(), wrong.is_some());
            assert!(error.unwrap_or_default().starts_with(wrong.unwrap_or("")));
            assert!(decide(&rules, &admin, POLICY_DIR, true, None).is_some());
            assert!(decide(&rules, &admin, GRANTS_DIR, false, None).is_some());
            assert_eq!(decide(&rules, &alice, POLICY_DIR, true, None), None);
        }
    }

    #[test]
    fn wrong_lines_are_refused() {
        for bad in [
            "deny alice /home/x read 1m",
            "allow Alice /home/x read 1m",
            "allow @ /home/x read 1m",
            "allow alice home/x read 1m",
            "allow alice / read 1m",
            "allow alice /home/ read 1m",
            "allow alice /home/../system read 1m",
            "allow alice /home/x all 1m",
            "allow alice /home/x read 0s",
            "allow alice /home/x read 8d",
            "allow alice /home/x read forever",
            "allow alice /home/x read 1m please",
            // The accounts, their parents and what is below them; the record of grants.
            "allow alice /system read 1m",
            "allow alice /system/users read 1m",
            "allow alice /system/users/x read 1m",
            "allow alice /system/grants write 1m",
        ] {
            assert!(parse(bad).unwrap_err().starts_with("line 1: "), "{bad}");
        }
        assert!(never("", false));
        assert!(!never("system/users2", true));
        assert!(!never("system/grants", false));
    }

    #[test]
    fn grants_are_recorded_as_a_line_of_json() {
        let v = grant_value(&user("alice", &[]), "system/policy", true, 60);
        let line = String::from_utf8(record(&v)).unwrap();
        assert!(
            line.starts_with("{\"user\":\"alice\",\"uid\":1000,"),
            "{line}"
        );
        assert!(line.contains("1970-01-01T00:01:00"), "{line}");
        assert!(line.ends_with("}\n") && line.lines().count() == 1);
        assert_eq!(record_path("alice"), "system/grants/alice");
    }
}
