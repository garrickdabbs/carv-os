//! `authd`, the CarvOS user account service (P7.1): user records, password hashes and password
//! entry, pure and unit-tested on the host. The program is `main.rs`; the design is ADR-0010.
//!
//! # Accounts in `vstore`
//!
//! | Path | Content |
//! |---|---|
//! | [`USERS_DIR`]`/<name>` | one [`User`] record, the `carv-value` CBOR of a record value |
//! | [`USERS_DIR`]`/`[`NEXT_UID_FILE`] | the uid the next new user gets, a CBOR integer |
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

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

extern crate alloc;

#[cfg(test)]
extern crate std;

pub mod entry;
pub mod password;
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
