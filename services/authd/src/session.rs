//! What `authd` tells the shell it starts for a user (P7.2): who logged in, and which
//! capabilities the shell holds.
//!
//! The shell gets the program archive at `carv_abi::init::INITRD_BASE`, as `svcmgr` would map
//! it, and the encoded [`Session`] at [`SESSION_VA`], both read-only; [`pack_arg`] puts their
//! lengths in its start argument. The record only informs the shell (`whoami`, the names of its
//! capabilities): what the shell may do depends on the capabilities alone.

use alloc::string::String;
use alloc::vec::Vec;

use carv_value::{Value, cbor};

/// Where the session record is mapped: halfway through the range the ABI sets aside for the
/// initrd, which no archive comes near ([`pack_arg`] checks).
pub const SESSION_VA: u64 = carv_abi::init::INITRD_BASE + MAX_ARCHIVE_BYTES;
/// Longest archive that leaves room for the record.
pub const MAX_ARCHIVE_BYTES: u64 = carv_abi::init::INITRD_MAX_BYTES / 2;
/// Longest encoded record.
pub const MAX_SESSION_BYTES: u64 = 64 << 10;

/// One login.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    /// The user's name.
    pub name: String,
    /// The user's groups.
    pub groups: Vec<String>,
    /// The endpoints the shell holds, from `svcmgr::USES_SLOT` on.
    pub uses: Vec<String>,
}

impl Session {
    /// The record's bytes.
    pub fn encode(&self) -> Vec<u8> {
        let list =
            |names: &[String]| Value::List(names.iter().map(|n| Value::from(n.as_str())).collect());
        cbor::encode(&Value::Record(Vec::from([
            (String::from("name"), Value::from(self.name.as_str())),
            (String::from("groups"), list(&self.groups)),
            (String::from("uses"), list(&self.uses)),
        ])))
    }

    /// Reads a record back; `None` if it is damaged.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let v = cbor::decode(bytes).ok()?;
        let text = |v: &Value| match v {
            Value::Str(s) => Some(s.clone()),
            _ => None,
        };
        let list = |field| match v.field(field)? {
            Value::List(l) => l.iter().map(text).collect::<Option<Vec<_>>>(),
            _ => None,
        };
        Some(Self {
            name: text(v.field("name")?)?,
            groups: list("groups")?,
            uses: list("uses")?,
        })
    }
}

/// The shell's start argument: the archive's length, and the record's in the upper half.
/// `None` if either is too long.
pub const fn pack_arg(archive_len: u64, session_len: u64) -> Option<u64> {
    if archive_len > MAX_ARCHIVE_BYTES || session_len > MAX_SESSION_BYTES {
        None
    } else {
        Some(archive_len | session_len << 32)
    }
}

/// The archive's and the record's lengths; the record's is 0 for a shell `svcmgr` started.
pub const fn split_arg(arg: u64) -> (u64, u64) {
    (arg & 0xffff_ffff, arg >> 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_arguments_round_trip() {
        let s = Session {
            name: "alice".into(),
            groups: Vec::from(["staff".into()]),
            uses: Vec::from(["vstore".into(), "time".into()]),
        };
        let bytes = s.encode();
        assert_eq!(Session::decode(&bytes), Some(s));
        assert_eq!(Session::decode(&bytes[1..]), None);
        let arg = pack_arg(5 << 20, bytes.len() as u64).unwrap();
        assert_eq!(split_arg(arg), (5 << 20, bytes.len() as u64));
        // What svcmgr passes a shell it starts itself.
        assert_eq!(split_arg(5 << 20), (5 << 20, 0));
        assert_eq!(pack_arg(MAX_ARCHIVE_BYTES + 1, 0), None);
        assert_eq!(pack_arg(0, MAX_SESSION_BYTES + 1), None);
    }
}
