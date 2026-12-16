//! The pattern `blkcheck` writes to [`SECTOR`] and recognises after a reboot, pure and tested on
//! the host. The program is `main.rs`.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

/// The sector `blkcheck` uses (1 MiB into the disk).
pub const SECTOR: u64 = 2048;
/// Bytes in a sector.
pub const SECTOR_BYTES: usize = blkd::SECTOR_BYTES as usize;
const MAGIC: &[u8; 16] = b"CARV-P4.1-BLKCHK";

/// Fills `sector` with the pattern of generation `n`: the magic, `n`, then bytes that depend on
/// both their position and `n`.
pub fn fill(sector: &mut [u8; SECTOR_BYTES], n: u64) {
    sector[..16].copy_from_slice(MAGIC);
    sector[16..24].copy_from_slice(&n.to_le_bytes());
    for (i, b) in sector.iter_mut().enumerate().skip(24) {
        *b = ((i as u64 * 7 + n) % 251) as u8;
    }
}

/// The generation of the pattern in `sector`, if it holds an intact one.
pub fn parse(sector: &[u8; SECTOR_BYTES]) -> Option<u64> {
    if &sector[..16] != MAGIC {
        return None;
    }
    let n = u64::from_le_bytes(sector[16..24].try_into().ok()?);
    let mut expected = [0u8; SECTOR_BYTES];
    fill(&mut expected, n);
    (sector == &expected).then_some(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_round_trip_and_damage_is_noticed() {
        let mut s = [0u8; SECTOR_BYTES];
        assert_eq!(parse(&s), None, "a blank disk holds no pattern");
        fill(&mut s, 1);
        assert_eq!(parse(&s), Some(1));
        fill(&mut s, 2);
        assert_eq!(parse(&s), Some(2));
        s[300] ^= 1;
        assert_eq!(parse(&s), None);
    }
}
