//! Argon2id password hashes and the rules a new password must meet.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use argon2::{Algorithm, Argon2, Block, Params, Version};
use carv_value::Value;

/// Bytes of random salt in every new hash.
pub const SALT_BYTES: usize = 16;
/// Bytes of the hash itself.
pub const HASH_BYTES: usize = 32;
/// Fewest characters in a new password.
pub const MIN_CHARS: usize = 8;
/// Most bytes in a password.
pub const MAX_BYTES: usize = 128;

/// What one hash costs to compute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cost {
    /// Memory in KiB.
    pub memory_kib: u32,
    /// Passes over that memory.
    pub passes: u32,
    /// Lanes.
    pub lanes: u32,
}

impl Cost {
    /// The cost of new hashes: 7 MiB, 5 passes, 1 lane, the OWASP-recommended Argon2id setting
    /// that needs the least memory. A mapped page costs four times its size in budget, so
    /// hashing takes 28 MiB of `authd`'s; the 19 MiB setting would take 76 MiB.
    pub const DEFAULT: Self = Self {
        memory_kib: 7168,
        passes: 5,
        lanes: 1,
    };

    /// The most a stored record may ask for, so a damaged one cannot stall `authd`.
    const MAX: Self = Self {
        memory_kib: 64 << 10,
        passes: 16,
        lanes: 4,
    };

    fn params(self) -> Result<Params, HashError> {
        if self.memory_kib > Self::MAX.memory_kib
            || self.passes > Self::MAX.passes
            || self.lanes > Self::MAX.lanes
        {
            return Err(HashError::BadCost);
        }
        Params::new(self.memory_kib, self.passes, self.lanes, Some(HASH_BYTES))
            .map_err(|_| HashError::BadCost)
    }
}

/// Why a hash could not be computed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashError {
    /// The cost is outside what Argon2 or [`Cost`]'s upper bounds allow.
    BadCost,
    /// The memory for it is not there.
    NoMemory,
    /// Argon2 refused the password or the salt.
    BadInput,
}

/// A stored Argon2id hash with everything needed to check a password against it.
#[derive(Clone, PartialEq, Eq)]
pub struct PasswordHash {
    cost: Cost,
    salt: [u8; SALT_BYTES],
    hash: [u8; HASH_BYTES],
}

/// Shows the cost only: hashes have no business in a log.
impl fmt::Debug for PasswordHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PasswordHash")
            .field("cost", &self.cost)
            .finish_non_exhaustive()
    }
}

impl PasswordHash {
    /// Hashes `password` with a fresh random `salt`.
    pub fn new(password: &str, salt: [u8; SALT_BYTES], cost: Cost) -> Result<Self, HashError> {
        let hash = derive(password, &salt, cost)?;
        Ok(Self { cost, salt, hash })
    }

    /// Whether `password` is the one that was hashed.
    pub fn verify(&self, password: &str) -> Result<bool, HashError> {
        let hash = derive(password, &self.salt, self.cost)?;
        // Every byte is compared, so the time taken does not say where they differ.
        let difference = hash
            .iter()
            .zip(&self.hash)
            .fold(0u8, |d, (a, b)| d | (a ^ b));
        Ok(core::hint::black_box(difference) == 0)
    }

    /// The record field's value.
    pub(crate) fn to_value(&self) -> Value {
        let int = |n: u32| Value::Int(i64::from(n));
        Value::Record(Vec::from([
            (String::from("algorithm"), Value::from("argon2id")),
            (String::from("memory_kib"), int(self.cost.memory_kib)),
            (String::from("passes"), int(self.cost.passes)),
            (String::from("lanes"), int(self.cost.lanes)),
            (String::from("salt"), Value::Bytes(self.salt.to_vec())),
            (String::from("hash"), Value::Bytes(self.hash.to_vec())),
        ]))
    }

    /// Reads the record field back; `None` if it is not one this version can check.
    pub(crate) fn from_value(v: &Value) -> Option<Self> {
        if v.field("algorithm")? != &Value::from("argon2id") {
            return None;
        }
        let int = |name| match v.field(name)? {
            Value::Int(n) => u32::try_from(*n).ok(),
            _ => None,
        };
        let cost = Cost {
            memory_kib: int("memory_kib")?,
            passes: int("passes")?,
            lanes: int("lanes")?,
        };
        cost.params().ok()?;
        let (Value::Bytes(salt), Value::Bytes(hash)) = (v.field("salt")?, v.field("hash")?) else {
            return None;
        };
        Some(Self {
            cost,
            salt: salt.as_slice().try_into().ok()?,
            hash: hash.as_slice().try_into().ok()?,
        })
    }
}

fn derive(
    password: &str,
    salt: &[u8; SALT_BYTES],
    cost: Cost,
) -> Result<[u8; HASH_BYTES], HashError> {
    let params = cost.params()?;
    // Reserved by hand, so running out of budget is an error rather than an abort.
    let mut memory: Vec<Block> = Vec::new();
    memory
        .try_reserve_exact(params.block_count())
        .map_err(|_| HashError::NoMemory)?;
    memory.resize(params.block_count(), Block::new());
    let mut out = [0; HASH_BYTES];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into_with_memory(password.as_bytes(), salt, &mut out, &mut memory)
        .map_err(|_| HashError::BadInput)?;
    Ok(out)
}

/// Why a new password is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Fewer than [`MIN_CHARS`] characters.
    TooShort,
    /// More than [`MAX_BYTES`] bytes.
    TooLong,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort => write!(f, "a password needs at least {MIN_CHARS} characters"),
            Self::TooLong => write!(f, "a password has at most {MAX_BYTES} bytes"),
        }
    }
}

/// Checks a new password against the rules (length only, as NIST SP 800-63B advises).
pub fn check_new(password: &str) -> Result<(), Refusal> {
    if password.len() > MAX_BYTES {
        Err(Refusal::TooLong)
    } else if password.chars().count() < MIN_CHARS {
        Err(Refusal::TooShort)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;
    use alloc::format;

    /// Cheap, so debug test runs stay fast.
    const TEST_COST: Cost = Cost {
        memory_kib: 64,
        passes: 1,
        lanes: 1,
    };

    #[test]
    fn a_hash_verifies_its_password_and_no_other() {
        let right = testing::password();
        let h = PasswordHash::new(&right, testing::salt(), TEST_COST).unwrap();
        assert_eq!(h.verify(&right), Ok(true));
        let wrong = [
            String::new(),
            String::from(&right[1..]),
            format!("{right} "),
            testing::password(),
        ];
        for (case, wrong) in wrong.iter().enumerate() {
            assert_eq!(h.verify(wrong), Ok(false), "case {case}");
        }
    }

    #[test]
    fn the_salt_changes_the_hash() {
        let same = testing::password();
        let a = PasswordHash::new(&same, testing::salt(), TEST_COST).unwrap();
        let b = PasswordHash::new(&same, testing::salt(), TEST_COST).unwrap();
        assert_ne!(a.hash, b.hash);
    }

    #[test]
    fn it_is_standard_argon2id() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/argon2id.txt");
        let vectors = std::fs::read_to_string(path).unwrap();
        let mut checked = 0;
        for line in vectors.lines().filter(|l| !l.starts_with('#')) {
            let fields: Vec<&str> = line.split(' ').collect();
            let salt = fields[1].as_bytes().try_into().unwrap();
            let h = PasswordHash::new(fields[0], salt, Cost::DEFAULT).unwrap();
            let hex: String = h.hash.iter().map(|b| format!("{b:02x}")).collect();
            assert_eq!(hex, fields[2]);
            checked += 1;
        }
        assert_eq!(checked, 1);
    }

    #[test]
    fn stored_hashes_round_trip_and_damaged_ones_are_refused() {
        let h = PasswordHash::new(&testing::password(), testing::salt(), TEST_COST).unwrap();
        let v = h.to_value();
        assert_eq!(PasswordHash::from_value(&v), Some(h));
        let Value::Record(fields) = v else {
            panic!("a record")
        };
        for (name, bad) in [
            ("algorithm", Value::from("md5")),
            ("memory_kib", Value::Int(1 << 30)),
            ("memory_kib", Value::Int(-1)),
            ("passes", Value::Int(0)),
            ("salt", Value::Bytes(Vec::from([1, 2]))),
            ("hash", Value::Null),
        ] {
            let mut damaged = fields.clone();
            damaged.iter_mut().find(|(n, _)| n == name).unwrap().1 = bad;
            assert_eq!(PasswordHash::from_value(&Value::Record(damaged)), None);
        }
        for i in 0..fields.len() {
            let mut missing = fields.clone();
            missing.remove(i);
            assert_eq!(PasswordHash::from_value(&Value::Record(missing)), None);
        }
    }

    #[test]
    fn debug_output_holds_no_hash() {
        let h = PasswordHash::new(&testing::password(), testing::salt(), TEST_COST).unwrap();
        assert_eq!(
            format!("{h:?}"),
            format!("PasswordHash {{ cost: {TEST_COST:?}, .. }}")
        );
    }

    #[test]
    fn new_passwords_are_checked_for_length_only() {
        assert_eq!(
            check_new(&"x".repeat(MIN_CHARS - 1)),
            Err(Refusal::TooShort)
        );
        // Characters, not bytes: seven of these are 14 bytes.
        assert_eq!(
            check_new(&"é".repeat(MIN_CHARS - 1)),
            Err(Refusal::TooShort)
        );
        assert_eq!(check_new(&"x".repeat(MIN_CHARS)), Ok(()));
        assert_eq!(check_new(&"x".repeat(MAX_BYTES)), Ok(()));
        assert_eq!(check_new(&"x".repeat(MAX_BYTES + 1)), Err(Refusal::TooLong));
    }
}
