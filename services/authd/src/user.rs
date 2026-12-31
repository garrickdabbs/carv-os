//! User records: what an account is and how it is stored.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use carv_value::{Value, cbor};

use crate::{ADMIN, ADMIN_UID, FIRST_USER_UID, PasswordHash, USERS_DIR};

/// Most bytes in a user or group name.
pub const MAX_NAME_BYTES: usize = 32;

/// What a user's session may use, carved out of the system's budget at login (P7.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Memory in bytes.
    pub memory_bytes: u64,
    /// CPU time per 10 ms period, in nanoseconds.
    pub cpu_ns: u64,
    /// Storage in `vstore`, in bytes (0 = no limit).
    pub storage_bytes: u64,
}

impl Limits {
    /// The admin's, with no storage limit. The CPU share leaves `authd` a tenth of the CPU
    /// while a session runs, to hash the passwords of `useradd` and `passwd`.
    pub const ADMIN: Self = Self {
        memory_bytes: 48 << 20,
        cpu_ns: 1_500_000,
        storage_bytes: 0,
    };
    /// Everybody else's: the same session, and a quarter of a default 64 MiB volume.
    pub const USER: Self = Self {
        storage_bytes: 16 << 20,
        ..Self::ADMIN
    };
}

/// One account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct User {
    /// The login name ([`is_name`]).
    pub name: String,
    /// The principal its commits carry: unique, never reused, never 0.
    pub uid: u64,
    /// Group names.
    pub groups: Vec<String>,
    /// The home directory, below the volume's root.
    pub home: String,
    /// Its default budget.
    pub limits: Limits,
    /// Its password.
    pub password: PasswordHash,
}

impl User {
    /// The account first-boot setup creates.
    pub fn admin(password: PasswordHash) -> Self {
        Self {
            name: String::from(ADMIN),
            uid: ADMIN_UID,
            groups: Vec::from([String::from(ADMIN)]),
            home: format!("home/{ADMIN}"),
            limits: Limits::ADMIN,
            password,
        }
    }

    /// An account `useradd` creates.
    pub fn new(name: &str, uid: u64, groups: Vec<String>, password: PasswordHash) -> Self {
        Self {
            name: String::from(name),
            uid,
            groups,
            home: Self::home_of(name),
            limits: Limits::USER,
            password,
        }
    }

    /// The home directory a user called `name` gets.
    pub fn home_of(name: &str) -> String {
        format!("home/{name}")
    }

    /// Where the home directory goes when the user is deleted but their files are kept. User
    /// names have no `.` and uids are never reused, so nothing is ever there already.
    pub fn retired_home(&self) -> String {
        format!("{}.{}", self.home, self.uid)
    }

    /// The path of the record of the user called `name`.
    pub fn path(name: &str) -> String {
        format!("{USERS_DIR}/{name}")
    }

    /// The record file's bytes.
    pub fn encode(&self) -> Vec<u8> {
        let groups = self.groups.iter().map(|g| Value::from(g.as_str()));
        // Durations are signed nanoseconds; no CPU share comes near the limit.
        let cpu = i64::try_from(self.limits.cpu_ns).unwrap_or(i64::MAX);
        let uid = i64::try_from(self.uid).unwrap_or(i64::MAX);
        cbor::encode(&Value::Record(Vec::from([
            (String::from("name"), Value::from(self.name.as_str())),
            (String::from("uid"), Value::Int(uid)),
            (String::from("groups"), Value::List(groups.collect())),
            (String::from("home"), Value::Path(self.home.clone())),
            (
                String::from("memory"),
                Value::Size(self.limits.memory_bytes),
            ),
            (String::from("cpu"), Value::Duration(cpu)),
            (
                String::from("storage"),
                Value::Size(self.limits.storage_bytes),
            ),
            (String::from("password"), self.password.to_value()),
        ])))
    }

    /// Reads the record file of the user called `name`; `None` if it is damaged or describes
    /// someone else (a record copied over another's must not lend its uid).
    pub fn decode(name: &str, bytes: &[u8]) -> Option<Self> {
        let v = cbor::decode(bytes).ok()?;
        let Value::Str(stored) = v.field("name")? else {
            return None;
        };
        if stored != name || !is_name(name) {
            return None;
        }
        let Value::List(groups) = v.field("groups")? else {
            return None;
        };
        let groups = groups
            .iter()
            .map(|g| match g {
                Value::Str(g) if is_name(g) => Some(g.clone()),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        let (
            Value::Int(uid),
            Value::Path(home),
            Value::Size(memory_bytes),
            Value::Duration(cpu),
            Value::Size(storage_bytes),
        ) = (
            v.field("uid")?,
            v.field("home")?,
            v.field("memory")?,
            v.field("cpu")?,
            v.field("storage")?,
        )
        else {
            return None;
        };
        Some(Self {
            name: stored.clone(),
            uid: u64::try_from(*uid).ok().filter(|uid| *uid != 0)?,
            groups,
            home: home.clone(),
            limits: Limits {
                memory_bytes: *memory_bytes,
                cpu_ns: u64::try_from(*cpu).ok()?,
                storage_bytes: *storage_bytes,
            },
            password: PasswordHash::from_value(v.field("password")?)?,
        })
    }
}

/// Whether `name` can name a user or a group: 1 to [`MAX_NAME_BYTES`] lower-case ASCII letters,
/// digits, `-` and `_`, starting with a letter. So a name is always one plain path component.
pub fn is_name(name: &str) -> bool {
    name.len() <= MAX_NAME_BYTES
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// The [`NEXT_UID_FILE`](crate::NEXT_UID_FILE)'s bytes.
pub fn encode_next_uid(uid: u64) -> Vec<u8> {
    cbor::encode(&Value::Int(i64::try_from(uid).unwrap_or(i64::MAX)))
}

/// Reads the [`NEXT_UID_FILE`](crate::NEXT_UID_FILE); `None` if it is damaged.
pub fn decode_next_uid(bytes: &[u8]) -> Option<u64> {
    match cbor::decode(bytes).ok()? {
        Value::Int(n) => u64::try_from(n).ok().filter(|n| *n >= FIRST_USER_UID),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::password::Cost;
    use crate::testing;

    fn admin() -> User {
        admin_with(&testing::password())
    }

    fn admin_with(password: &str) -> User {
        let cost = Cost {
            memory_kib: 64,
            passes: 1,
            lanes: 1,
        };
        User::admin(PasswordHash::new(password, testing::salt(), cost).unwrap())
    }

    #[test]
    fn records_round_trip_with_a_hash_that_still_verifies() {
        let password = testing::password();
        let user = admin_with(&password);
        let read = User::decode("admin", &user.encode()).unwrap();
        assert_eq!(read, user);
        assert_eq!(read.password.verify(&password), Ok(true));
        assert_eq!(read.password.verify(&testing::password()), Ok(false));
        assert_eq!(User::path(&read.name), "system/users/admin");
    }

    #[test]
    fn added_users_get_a_home_and_limits_of_their_own() {
        let hash = admin().password;
        let alice = User::new("alice", 1000, Vec::from(["staff".into()]), hash);
        assert_eq!(User::decode("alice", &alice.encode()), Some(alice.clone()));
        assert_eq!(alice.home, "home/alice");
        assert_eq!(alice.retired_home(), "home/alice.1000");
        assert!(alice.limits.storage_bytes > 0);
    }

    #[test]
    fn a_record_under_another_name_is_refused() {
        assert_eq!(User::decode("alice", &admin().encode()), None);
    }

    #[test]
    fn damaged_records_are_refused() {
        let bytes = admin().encode();
        for len in 0..bytes.len() {
            assert_eq!(User::decode("admin", &bytes[..len]), None);
        }
        let Value::Record(fields) = cbor::decode(&bytes).unwrap() else {
            panic!("a record")
        };
        for (name, bad) in [
            ("uid", Value::Int(0)),
            ("uid", Value::Int(-1)),
            ("groups", Value::List(Vec::from([Value::from("../x")]))),
            ("home", Value::from("home/admin")),
            ("cpu", Value::Duration(-1)),
            ("password", Value::Null),
        ] {
            let mut damaged = fields.clone();
            damaged.iter_mut().find(|(n, _)| n == name).unwrap().1 = bad;
            let bytes = cbor::encode(&Value::Record(damaged));
            assert_eq!(User::decode("admin", &bytes), None, "{name}");
        }
    }

    #[test]
    fn names_are_single_plain_path_components() {
        for good in ["admin", "a", "bob-2", "x_y", &"a".repeat(MAX_NAME_BYTES)] {
            assert!(is_name(good), "{good}");
        }
        let long = "a".repeat(MAX_NAME_BYTES + 1);
        for bad in [
            "",
            ".",
            "..",
            ".next-uid",
            "a/b",
            "Bob",
            "2bob",
            "é",
            "a b",
            &long,
        ] {
            assert!(!is_name(bad), "{bad}");
        }
    }

    #[test]
    fn the_next_uid_round_trips() {
        assert_eq!(decode_next_uid(&encode_next_uid(1000)), Some(1000));
        assert_eq!(decode_next_uid(&encode_next_uid(ADMIN_UID)), None);
        assert_eq!(decode_next_uid(b""), None);
    }
}
