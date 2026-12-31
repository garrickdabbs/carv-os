//! `authd`, the CarvOS user account and login service (P7.1 to P7.4): user records, password hashes,
//! password entry, lockout, session records, account commands
//! and the policy for grants, pure and unit-tested on the host. The program is
//! `main.rs`; the design is ADR-0010 (accounts), ADR-0011 (login), ADR-0012 (account commands) and ADR-0013
//! (grants).
//!
//! # Accounts in `vstore`
//!
//! | Path | Content |
//! |---|---|
//! | [`USERS_DIR`]`/<name>` | one [`User`] record, the `carv-value` CBOR of a record value |
//! | [`USERS_DIR`]`/`[`NEXT_UID_FILE`] | the uid the next new user gets, a CBOR integer |
//! | [`policy::RULES_FILE`] | who may ask for which directory, and for how long ([`policy`]) |
//! | [`policy::GRANTS_DIR`]`/<name>` | the last grant that user got; `log` has the earlier ones |
//!
//! Every account change is one `vstore` transaction, so `log system/users` lists who changed
//! accounts and when, and no crash leaves half a user. Uids are never handed out twice, even
//! after a user is deleted: commits name their principal by uid.
//!
//! # First boot
//!
//! When [`USERS_DIR`] does not exist, `authd` creates it with the user [`ADMIN`]. The password
//! is asked for on the console, or taken from the file [`PASSWORD_FILE`] in the `programs=`
//! archive `svcmgr` maps, which only test images carry. If the directory exists, setup never
//! runs again, whatever it holds.
//!
//! # Login
//!
//! With `sh` in its `programs=` archive, `authd` owns the console between sessions: it asks for a
//! name and a password, and after [`MAX_FAILURES`](lockout::MAX_FAILURES) wrong ones in a row
//! refuses that name for a while ([`lockout`]). A right one starts the user's shell on a budget
//! of the user's size, holding only:
//!
//! - the console, and `time`;
//! - a `vstore` capability for the user's home directory, which the shell shows as `/`, acting
//!   for the user's uid under the user's storage limit (`vstore`'s `DERIVE_FOR`);
//! - `auth`, this service, for the account commands ([`request`]), and a capability that only
//!   turns uids into names;
//! - for members of the group [`ADMIN`], `svc`: listing and stopping services.
//!
//! While the shell runs, `authd` serves those commands. When it ends, everything its budget paid for is destroyed and `authd` asks again.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

extern crate alloc;

#[cfg(test)]
extern crate std;

pub mod entry;
pub mod lockout;
pub mod password;
pub mod policy;
pub mod request;
pub mod session;
pub mod user;

pub use password::{Cost, PasswordHash};
pub use user::User;

/// The directory of user records, below the volume's root.
pub const USERS_DIR: &str = "system/users";
/// The file in [`USERS_DIR`] with the next free uid. User names cannot start with a `.`.
pub const NEXT_UID_FILE: &str = ".next-uid";
/// The file that supplies the first-boot admin password in test images.
pub const PASSWORD_FILE: &str = "admin-password";
/// The user first-boot setup creates, and the group that marks an administrator.
pub const ADMIN: &str = "admin";
/// The admin's uid. Uid 0 is the system itself (services) and never a user's.
pub const ADMIN_UID: u64 = 1;
/// The first uid of users added later.
pub const FIRST_USER_UID: u64 = 1000;

/// Passwords and salts for the tests, different in every run.
#[cfg(test)]
mod testing {
    use alloc::format;
    use alloc::string::String;
    use std::hash::{BuildHasher, RandomState};

    use crate::password::SALT_BYTES;

    fn random() -> u64 {
        RandomState::new().hash_one(())
    }

    /// 16 hex digits.
    pub fn password() -> String {
        format!("{:016x}", random())
    }

    /// A random salt.
    pub fn salt() -> [u8; SALT_BYTES] {
        let halves = [random().to_le_bytes(), random().to_le_bytes()];
        halves.concat().try_into().expect("two words fill a salt")
    }
}
