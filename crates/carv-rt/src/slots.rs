//! Handing out the program's own CSpace slots.
//!
//! The kernel names every capability by a slot in the caller's CSpace and installs new ones only
//! in slots the caller picks (`BUDGET_CREATE`, `IRQ_CONTROL_GET`), so a program that creates
//! objects at run time — such as a service manager starting and restarting services — needs to
//! know which slots are free. [`SlotAllocator`] tracks that for a range of slots; it is pure
//! bookkeeping and never talks to the kernel. Slots emptied by the kernel (for example when
//! `sys::budget_reclaim` destroys an object) are given back with [`SlotAllocator::free`].

/// Most slots one allocator tracks.
pub const MAX_SLOTS: usize = 1024;

const WORDS: usize = MAX_SLOTS / 64;

/// A free-slot bitmap over `first..first + count`.
#[derive(Clone, Debug)]
pub struct SlotAllocator {
    first: u64,
    count: usize,
    used: [u64; WORDS],
}

impl SlotAllocator {
    /// Tracks slots `first..first + count` (at most [`MAX_SLOTS`]), all free.
    pub const fn new(first: u64, count: usize) -> Self {
        let count = if count > MAX_SLOTS { MAX_SLOTS } else { count };
        Self {
            first,
            count,
            used: [0; WORDS],
        }
    }

    /// Takes the lowest free slot.
    pub fn allocate(&mut self) -> Option<u64> {
        let index = (0..self.count).find(|i| self.used[i / 64] & (1 << (i % 64)) == 0)?;
        self.used[index / 64] |= 1 << (index % 64);
        Some(self.first + index as u64)
    }

    /// Marks `slot` used, for slots filled some other way. `false` if it is out of range or
    /// already used.
    pub fn reserve(&mut self, slot: u64) -> bool {
        match self.index(slot) {
            Some(i) if self.used[i / 64] & (1 << (i % 64)) == 0 => {
                self.used[i / 64] |= 1 << (i % 64);
                true
            }
            _ => false,
        }
    }

    /// Gives `slot` back. Out-of-range or already-free slots are ignored.
    pub fn free(&mut self, slot: u64) {
        if let Some(i) = self.index(slot) {
            self.used[i / 64] &= !(1 << (i % 64));
        }
    }

    /// Number of free slots.
    pub fn available(&self) -> usize {
        (0..self.count)
            .filter(|i| self.used[i / 64] & (1 << (i % 64)) == 0)
            .count()
    }

    fn index(&self, slot: u64) -> Option<usize> {
        let i = usize::try_from(slot.checked_sub(self.first)?).ok()?;
        (i < self.count).then_some(i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hands_out_lowest_free_slots_and_takes_them_back() {
        let mut s = SlotAllocator::new(4, 3);
        assert_eq!(s.allocate(), Some(4));
        assert_eq!(s.allocate(), Some(5));
        assert_eq!(s.allocate(), Some(6));
        assert_eq!(s.allocate(), None);
        s.free(5);
        assert_eq!(s.available(), 1);
        assert_eq!(s.allocate(), Some(5));
        s.free(3);
        s.free(7);
        assert_eq!(s.available(), 0, "out-of-range frees are ignored");
    }

    #[test]
    fn reserve_marks_specific_slots() {
        let mut s = SlotAllocator::new(0, 130);
        assert!(s.reserve(0));
        assert!(!s.reserve(0), "already used");
        assert!(s.reserve(129));
        assert!(!s.reserve(130), "out of range");
        assert_eq!(s.allocate(), Some(1));
        assert_eq!(s.available(), 127);
    }

    #[test]
    fn count_is_capped() {
        let s = SlotAllocator::new(0, MAX_SLOTS + 10);
        assert_eq!(s.available(), MAX_SLOTS);
    }
}
