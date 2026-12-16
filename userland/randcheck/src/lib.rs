//! What `randcheck` reports about the bytes it reads from `randd`, pure and tested on the host.
//! The program is `main.rs`.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

/// Bytes `randcheck` reads (P4.3's acceptance criterion: 1 KiB).
pub const SAMPLE_BYTES: usize = 1024;

/// A summary of a sample: enough to tell a dead or constant source from a working one, and to
/// compare two boots' samples in a log without printing them whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Summary {
    /// Bytes that are zero.
    pub zero_bytes: usize,
    /// Distinct byte values (1 to 256).
    pub distinct: usize,
    /// 64-bit FNV-1a hash of the sample.
    pub digest: u64,
}

impl Summary {
    /// Summarises `sample`.
    pub fn of(sample: &[u8]) -> Self {
        let mut seen = [false; 256];
        let mut digest: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in sample {
            seen[b as usize] = true;
            digest = (digest ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        Self {
            zero_bytes: sample.iter().filter(|b| **b == 0).count(),
            distinct: seen.iter().filter(|s| **s).count(),
            digest,
        }
    }

    /// Whether the sample looks like the output of a working source: not all zero, and (for a
    /// sample of 1 KiB) using most byte values. Uniform random bytes give about 250 distinct
    /// values in 1 KiB; fewer than 128 means something is badly wrong.
    pub fn plausible(&self, len: usize) -> bool {
        self.zero_bytes < len && (len < SAMPLE_BYTES || self.distinct >= 128)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_and_zero_samples_are_implausible() {
        let zeros = [0u8; SAMPLE_BYTES];
        let s = Summary::of(&zeros);
        assert_eq!((s.zero_bytes, s.distinct), (SAMPLE_BYTES, 1));
        assert!(!s.plausible(SAMPLE_BYTES));
        assert!(!Summary::of(&[7u8; SAMPLE_BYTES]).plausible(SAMPLE_BYTES));
    }

    #[test]
    fn a_spread_sample_is_plausible_and_digests_differ() {
        let mut x: u64 = 0x1234_5678;
        let sample: [u8; SAMPLE_BYTES] = core::array::from_fn(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        });
        let s = Summary::of(&sample);
        assert!(s.plausible(SAMPLE_BYTES), "{s:?}");
        let mut other = sample;
        other[500] ^= 1;
        assert_ne!(Summary::of(&other).digest, s.digest);
        // FNV-1a of the empty input is the offset basis.
        assert_eq!(Summary::of(&[]).digest, 0xcbf2_9ce4_8422_2325);
    }
}
