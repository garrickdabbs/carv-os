//! The pure parts of `cons`, the CarvOS console service (P3.4), unit-tested on the host. The
//! program itself is `main.rs`.
//!
//! `cons` owns the serial port (COM1, through an IoPort capability, and its interrupt through an
//! Irq capability; ADR-0005). Every client holds its own capability to the console endpoint,
//! badged by `svcmgr` with a number unique to that client's run (a restarted client gets a new
//! one, so nothing a dead run left half-written is glued to its successor's output), and talks the
//! `carv_rt::console` protocol over it:
//!
//! - **Output** ([`Outputs`]): a client's `WRITE` messages are collected per badge and printed a
//!   whole line at a time, so two programs printing at once never garble each other's lines —
//!   the reason the console exists (before it, every program wrote straight to the kernel's
//!   `debug_putc`, one byte per syscall).
//! - **Input** ([`LineDiscipline`]): bytes typed on the serial line are echoed and edited
//!   (backspace, `^U`) and `Enter` (CR, LF or CR LF) completes a line; a client's `READ` takes
//!   the oldest completed line. A line longer than one reply is read in pieces, and until its
//!   last piece no other client can read: each line goes whole to one reader.
//! - **Raw input** (P6.3): a client that asks for raw input (the shell, which edits lines and
//!   keeps a history itself) gets every typed byte as it is, unechoed, until it gives raw input
//!   back or another client takes it; its `WRITE_NOW` output (a prompt, its echo) is printed at
//!   once instead of a line at a time ([`Outputs::write_now`]).

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

extern crate alloc;

#[cfg(test)]
extern crate std;

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;

/// Longest line `cons` buffers for one client before printing it anyway.
pub const MAX_LINE: usize = 256;
/// Most clients with a partial line buffered at once; when one more arrives, the longest-standing
/// partial line (lowest badge, as `svcmgr` numbers runs in order) is printed to make room.
pub const MAX_CLIENTS: usize = 64;
/// Most completed input lines kept for `READ`; older ones are dropped.
pub const MAX_PENDING_LINES: usize = 16;
/// Most raw input bytes kept for the raw client; bytes typed past that are dropped.
pub const MAX_RAW_BYTES: usize = 1024;

/// Per-client output buffers that release whole lines.
#[derive(Debug, Default)]
pub struct Outputs {
    partial: BTreeMap<u64, Vec<u8>>,
}

impl Outputs {
    /// An empty set of buffers.
    pub const fn new() -> Self {
        Self {
            partial: BTreeMap::new(),
        }
    }

    /// Takes `bytes` written by client `badge` and passes every completed line (with its
    /// newline) to `emit`, in order. A line that reaches [`MAX_LINE`] bytes without a newline is
    /// emitted as it is.
    pub fn write(&mut self, badge: u64, bytes: &[u8], mut emit: impl FnMut(&[u8])) {
        if !self.partial.contains_key(&badge)
            && self.partial.len() >= MAX_CLIENTS
            && let Some((_, mut stale)) = self.partial.pop_first()
        {
            stale.push(b'\n');
            emit(&stale);
        }
        let buf = self.partial.entry(badge).or_default();
        for &b in bytes {
            buf.push(b);
            if b == b'\n' || buf.len() >= MAX_LINE {
                emit(buf);
                buf.clear();
            }
        }
        if buf.is_empty() {
            self.partial.remove(&badge);
        }
    }

    /// Prints `bytes` from client `badge` at once: the client's unfinished line (if any), then
    /// `bytes`, passed to `emit` together.
    pub fn write_now(&mut self, badge: u64, bytes: &[u8], mut emit: impl FnMut(&[u8])) {
        let mut out = self.partial.remove(&badge).unwrap_or_default();
        out.extend_from_slice(bytes);
        if !out.is_empty() {
            emit(&out);
        }
    }

    /// Bytes client `badge` has written since its last complete line.
    pub fn pending(&self, badge: u64) -> &[u8] {
        self.partial.get(&badge).map_or(&[], Vec::as_slice)
    }
}

/// Echo and line editing for console input.
#[derive(Debug, Default)]
pub struct LineDiscipline {
    line: Vec<u8>,
    done: VecDeque<Vec<u8>>,
    /// Read position in the front completed line (for replies split over several messages).
    offset: usize,
    /// The badge of the client part-way through reading the front line.
    reader: Option<u64>,
    /// The last byte fed was a CR: a LF right after it ends no second line.
    after_cr: bool,
    /// The client holding raw input, if any.
    raw_owner: Option<u64>,
    /// Raw bytes typed for it and not read yet.
    raw: VecDeque<u8>,
}

const BACKSPACE: u8 = 0x08;
const DELETE: u8 = 0x7f;
const KILL_LINE: u8 = 0x15; // ^U
const BELL: u8 = 0x07;

impl LineDiscipline {
    /// No input yet.
    pub const fn new() -> Self {
        Self {
            line: Vec::new(),
            done: VecDeque::new(),
            offset: 0,
            reader: None,
            after_cr: false,
            raw_owner: None,
            raw: VecDeque::new(),
        }
    }

    /// Gives raw input to client `owner` (`on`), or takes it back from it (`!on`; a client that
    /// does not hold raw input changes nothing). Raw bytes not yet read are dropped when raw
    /// input changes hands.
    pub fn set_raw(&mut self, owner: u64, on: bool) {
        if on {
            if self.raw_owner != Some(owner) {
                self.raw.clear();
            }
            self.raw_owner = Some(owner);
        } else if self.raw_owner == Some(owner) {
            self.raw_owner = None;
            self.raw.clear();
        }
    }

    /// The client holding raw input.
    pub fn raw_owner(&self) -> Option<u64> {
        self.raw_owner
    }

    /// Takes up to `max` raw bytes for client `reader`, or `None` if it does not hold raw input.
    pub fn read_raw(&mut self, reader: u64, max: usize) -> Option<Vec<u8>> {
        if self.raw_owner != Some(reader) {
            return None;
        }
        let n = max.min(self.raw.len());
        Some(self.raw.drain(..n).collect())
    }

    /// Takes one typed byte and passes what to echo to `echo`. While a client holds raw input
    /// the byte is queued for it instead, unechoed.
    pub fn feed(&mut self, byte: u8, mut echo: impl FnMut(&[u8])) {
        if self.raw_owner.is_some() {
            if self.raw.len() < MAX_RAW_BYTES {
                self.raw.push_back(byte);
            }
            return;
        }
        let after_cr = core::mem::replace(&mut self.after_cr, byte == b'\r');
        match byte {
            // CR LF (what many terminals send for Enter) is one line end, not two.
            b'\n' if after_cr => {}
            b'\r' | b'\n' => {
                echo(b"\r\n");
                if self.done.len() == MAX_PENDING_LINES {
                    // Drop the oldest line nobody has started reading: a line a client is
                    // part-way through stays whole.
                    let oldest_unread = usize::from(self.reader.is_some());
                    self.done.remove(oldest_unread);
                }
                self.done.push_back(core::mem::take(&mut self.line));
            }
            BACKSPACE | DELETE => {
                if self.line.pop().is_some() {
                    echo(b"\x08 \x08");
                }
            }
            KILL_LINE => {
                for _ in 0..self.line.len() {
                    echo(b"\x08 \x08");
                }
                self.line.clear();
            }
            0x20..=0x7e => {
                if self.line.len() < MAX_LINE {
                    self.line.push(byte);
                    echo(&[byte]);
                } else {
                    echo(&[BELL]);
                }
            }
            // Other control bytes (and the upper half, which a plain serial line does not send
            // as text) are dropped.
            _ => {}
        }
    }

    /// The line being typed.
    pub fn editing(&self) -> &[u8] {
        &self.line
    }

    /// Number of completed lines waiting to be read.
    pub fn completed(&self) -> usize {
        self.done.len()
    }

    /// Takes up to `max` bytes of the oldest completed line for client `reader`. Returns the
    /// bytes and whether they end the line, or `None` if no line is complete or another client
    /// is part-way through reading the oldest one.
    pub fn read(&mut self, reader: u64, max: usize) -> Option<(Vec<u8>, bool)> {
        if self.reader.is_some_and(|r| r != reader) {
            return None;
        }
        let front = self.done.front()?;
        let end = (self.offset + max).min(front.len());
        let chunk = front[self.offset..end].to_vec();
        if end == front.len() {
            self.done.pop_front();
            self.offset = 0;
            self.reader = None;
            Some((chunk, true))
        } else {
            self.offset = end;
            self.reader = Some(reader);
            Some((chunk, false))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::String;
    use std::vec;

    fn collect(out: &mut Vec<Vec<u8>>) -> impl FnMut(&[u8]) + '_ {
        |b| out.push(b.to_vec())
    }

    #[test]
    fn interleaved_writers_come_out_as_whole_lines() {
        let mut o = Outputs::new();
        let mut lines = Vec::new();
        o.write(1, b"chatter 1: the quick ", collect(&mut lines));
        o.write(2, b"chatter 2: jumps over", collect(&mut lines));
        o.write(1, b"brown fox\nchatter 1: sec", collect(&mut lines));
        o.write(2, b" the lazy dog\n", collect(&mut lines));
        assert_eq!(
            lines,
            vec![
                b"chatter 1: the quick brown fox\n".to_vec(),
                b"chatter 2: jumps over the lazy dog\n".to_vec(),
            ]
        );
        assert_eq!(o.pending(1), b"chatter 1: sec");
        assert_eq!(o.pending(2), b"");
    }

    #[test]
    fn overlong_lines_and_extra_clients_are_not_held_forever() {
        let mut o = Outputs::new();
        let mut lines = Vec::new();
        o.write(1, &[b'x'; MAX_LINE + 3], collect(&mut lines));
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].len(), MAX_LINE);
        assert_eq!(o.pending(1).len(), 3);
        for badge in 100..100 + MAX_CLIENTS as u64 - 1 {
            o.write(badge, b"partial", |_| {});
        }
        // One client too many: the longest-standing partial line (lowest badge) is printed.
        let mut out = Vec::new();
        o.write(999, b"newcomer", collect(&mut out));
        assert_eq!(
            out,
            vec![
                std::vec![b'x'; 3]
                    .into_iter()
                    .chain(*b"\n")
                    .collect::<Vec<u8>>()
            ]
        );
        assert_eq!(o.pending(1), b"");
        assert_eq!(o.pending(999), b"newcomer");
    }

    fn typed(ld: &mut LineDiscipline, input: &[u8]) -> String {
        let mut echo = Vec::new();
        for &b in input {
            ld.feed(b, |e| echo.extend_from_slice(e));
        }
        String::from_utf8(echo).unwrap()
    }

    #[test]
    fn typing_echoes_edits_and_completes_lines() {
        let mut ld = LineDiscipline::new();
        assert_eq!(typed(&mut ld, b"helo"), "helo");
        assert_eq!(typed(&mut ld, b"\x7flo"), "\x08 \x08lo");
        assert_eq!(ld.editing(), b"hello");
        assert_eq!(typed(&mut ld, b"\x01 cons\r"), " cons\r\n", "^A dropped");
        assert_eq!(ld.completed(), 1);
        assert_eq!(
            typed(&mut ld, b"oops\x15"),
            "oops\x08 \x08\x08 \x08\x08 \x08\x08 \x08"
        );
        assert_eq!(typed(&mut ld, b"\x08"), "", "nothing to erase");
        assert_eq!(ld.read(1, 64), Some((b"hello cons".to_vec(), true)));
        assert_eq!(ld.read(1, 64), None);
    }

    #[test]
    fn long_lines_are_read_in_parts_and_capped() {
        let mut ld = LineDiscipline::new();
        let echo = typed(&mut ld, &[b'a'; MAX_LINE + 2]);
        assert!(echo.ends_with("\x07\x07"), "bell once the line is full");
        typed(&mut ld, b"\n");
        assert_eq!(
            ld.read(1, 100).map(|(b, end)| (b.len(), end)),
            Some((100, false))
        );
        assert_eq!(
            ld.read(1, 100).map(|(b, end)| (b.len(), end)),
            Some((100, false))
        );
        assert_eq!(
            ld.read(1, 100).map(|(b, end)| (b.len(), end)),
            Some((MAX_LINE - 200, true))
        );
    }

    #[test]
    fn only_the_newest_lines_are_kept() {
        let mut ld = LineDiscipline::new();
        for i in 0..MAX_PENDING_LINES + 2 {
            typed(&mut ld, std::format!("{i}\n").as_bytes());
        }
        assert_eq!(ld.completed(), MAX_PENDING_LINES);
        assert_eq!(ld.read(1, 8), Some((b"2".to_vec(), true)));
    }

    #[test]
    fn cr_lf_ends_one_line_but_lone_cr_and_lf_each_end_one() {
        let mut ld = LineDiscipline::new();
        assert_eq!(
            typed(&mut ld, b"a\r\n"),
            "a\r\n",
            "the LF is not echoed again"
        );
        typed(&mut ld, b"b\rc\nd\n\n");
        let lines: Vec<Vec<u8>> = core::iter::from_fn(|| ld.read(1, 64).map(|(l, _)| l)).collect();
        assert_eq!(
            lines,
            vec![
                b"a".to_vec(),
                b"b".to_vec(),
                b"c".to_vec(),
                b"d".to_vec(),
                Vec::new()
            ]
        );
    }

    #[test]
    fn a_line_part_way_read_belongs_to_its_reader() {
        let mut ld = LineDiscipline::new();
        typed(&mut ld, b"0123456789\nnext\n");
        assert_eq!(ld.read(1, 4), Some((b"0123".to_vec(), false)));
        assert_eq!(
            ld.read(2, 64),
            None,
            "client 2 waits until client 1 has the whole line"
        );
        assert_eq!(ld.read(1, 64), Some((b"456789".to_vec(), true)));
        assert_eq!(ld.read(2, 64), Some((b"next".to_vec(), true)));
    }

    #[test]
    fn a_full_queue_keeps_the_line_being_read() {
        let mut ld = LineDiscipline::new();
        typed(&mut ld, b"first line\n");
        assert_eq!(ld.read(1, 5), Some((b"first".to_vec(), false)));
        for i in 0..MAX_PENDING_LINES {
            typed(&mut ld, std::format!("{i}\n").as_bytes());
        }
        assert_eq!(ld.completed(), MAX_PENDING_LINES);
        assert_eq!(ld.read(1, 64), Some((b" line".to_vec(), true)));
        assert_eq!(
            ld.read(1, 64),
            Some((b"1".to_vec(), true)),
            "line 0 was dropped"
        );
    }

    #[test]
    fn write_now_prints_the_unfinished_line_and_the_bytes_at_once() {
        let mut o = Outputs::new();
        let mut out = Vec::new();
        o.write(7, b"sh", collect(&mut out));
        o.write_now(7, b"> ", collect(&mut out));
        o.write_now(7, b"", collect(&mut out));
        o.write(7, b"next\n", collect(&mut out));
        assert_eq!(out, vec![b"sh> ".to_vec(), b"next\n".to_vec()]);
        assert_eq!(o.pending(7), b"");
    }

    #[test]
    fn raw_input_goes_unechoed_to_its_owner_only() {
        let mut ld = LineDiscipline::new();
        let mut echoed = Vec::new();
        ld.feed(b'a', collect(&mut echoed));
        ld.set_raw(5, true);
        for &b in b"x\x1b[A\r" {
            ld.feed(b, collect(&mut echoed));
        }
        assert_eq!(echoed, vec![b"a".to_vec()]);
        assert_eq!(ld.completed(), 0);
        assert_eq!(ld.read_raw(6, 64), None);
        assert_eq!(ld.read_raw(5, 2), Some(b"x\x1b".to_vec()));
        assert_eq!(ld.read_raw(5, 64), Some(b"[A\r".to_vec()));
        assert_eq!(ld.read_raw(5, 64), Some(Vec::new()));
        // Another client cannot give it back; the owner can, and cooked input resumes where
        // it was.
        ld.set_raw(6, false);
        assert_eq!(ld.raw_owner(), Some(5));
        ld.feed(b'q', collect(&mut echoed));
        ld.set_raw(5, false);
        assert_eq!(ld.raw_owner(), None);
        assert_eq!(ld.read_raw(5, 64), None);
        ld.feed(b'b', collect(&mut echoed));
        ld.feed(b'\r', collect(&mut echoed));
        assert_eq!(ld.read(1, 64), Some((b"ab".to_vec(), true)));
    }

    #[test]
    fn raw_input_is_capped_and_cleared_when_it_changes_hands() {
        let mut ld = LineDiscipline::new();
        ld.set_raw(1, true);
        for _ in 0..MAX_RAW_BYTES + 10 {
            ld.feed(b'z', |_| {});
        }
        assert_eq!(
            ld.read_raw(1, usize::MAX).map(|v| v.len()),
            Some(MAX_RAW_BYTES)
        );
        ld.feed(b'y', |_| {});
        ld.set_raw(2, true);
        assert_eq!(ld.read_raw(2, 64), Some(Vec::new()));
    }
}
