//! The bounce-buffer allocator behind `Hal::share`.

/// Allocation unit of a [`BouncePool`] in bytes.
pub const GRANULE: usize = 64;
/// Most granules a pool manages (256 KiB at [`GRANULE`] bytes).
const MAX_GRANULES: usize = 4096;
const WORDS: usize = MAX_GRANULES / 64;

/// A first-fit allocator of byte ranges inside one region, in [`GRANULE`]-sized units, so a
/// 16-byte request header and a 1.5 KiB packet can share a page. It only hands out offsets; the
/// caller owns the memory.
#[derive(Clone, Debug)]
pub struct BouncePool {
    used: [u64; WORDS],
    granules: usize,
}

impl BouncePool {
    /// A pool over `bytes` bytes (rounded down to whole granules, at most 256 KiB).
    pub const fn new(bytes: usize) -> Self {
        let granules = bytes / GRANULE;
        Self {
            used: [0; WORDS],
            granules: if granules > MAX_GRANULES {
                MAX_GRANULES
            } else {
                granules
            },
        }
    }

    fn is_used(&self, g: usize) -> bool {
        self.used[g / 64] & (1 << (g % 64)) != 0
    }

    fn set(&mut self, first: usize, count: usize, on: bool) {
        for g in first..first + count {
            if on {
                self.used[g / 64] |= 1 << (g % 64);
            } else {
                self.used[g / 64] &= !(1 << (g % 64));
            }
        }
    }

    /// Reserves `len` bytes (at least one granule) and returns their offset, or `None` if no
    /// free run is long enough.
    pub fn alloc(&mut self, len: usize) -> Option<usize> {
        let count = len.max(1).div_ceil(GRANULE);
        let mut run = 0;
        for g in 0..self.granules {
            if self.is_used(g) {
                run = 0;
                continue;
            }
            run += 1;
            if run == count {
                let first = g + 1 - count;
                self.set(first, count, true);
                return Some(first * GRANULE);
            }
        }
        None
    }

    /// Returns the `len` bytes at `offset` handed out by [`Self::alloc`].
    ///
    /// # Panics
    /// If the range was not allocated: the caller freed something twice.
    pub fn free(&mut self, offset: usize, len: usize) {
        assert!(
            offset.is_multiple_of(GRANULE),
            "unaligned bounce offset {offset}"
        );
        let first = offset / GRANULE;
        let count = len.max(1).div_ceil(GRANULE);
        assert!(
            first + count <= self.granules && (first..first + count).all(|g| self.is_used(g)),
            "freeing bounce range {offset}+{len} that is not allocated"
        );
        self.set(first, count, false);
    }

    /// Bytes currently free.
    pub fn free_bytes(&self) -> usize {
        (0..self.granules).filter(|g| !self.is_used(*g)).count() * GRANULE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_fit_in_granules_and_frees_coalesce() {
        let mut p = BouncePool::new(4096);
        assert_eq!(p.alloc(16), Some(0));
        assert_eq!(p.alloc(1526), Some(64), "a packet takes 24 granules");
        assert_eq!(
            p.alloc(0),
            Some(64 + 24 * 64),
            "an empty buffer still gets a granule"
        );
        assert_eq!(p.free_bytes(), 4096 - 26 * 64);
        p.free(0, 16);
        assert_eq!(p.alloc(64), Some(0), "the freed granule is reused");
        p.free(64, 1526);
        assert_eq!(p.alloc(24 * 64), Some(64));
        assert_eq!(p.alloc(4096), None);
    }

    #[test]
    fn a_pool_is_bounded_and_rejects_bad_frees() {
        let mut p = BouncePool::new(1 << 30);
        assert_eq!(p.free_bytes(), MAX_GRANULES * GRANULE);
        let all = p.alloc(MAX_GRANULES * GRANULE).unwrap();
        assert_eq!(p.alloc(1), None);
        p.free(all, MAX_GRANULES * GRANULE);
        let caught = std::panic::catch_unwind(move || {
            let mut q = BouncePool::new(4096);
            q.free(0, 64);
        });
        assert!(caught.is_err());
    }
}
