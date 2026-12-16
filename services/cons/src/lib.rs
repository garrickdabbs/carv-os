//! The pure parts of `cons`, the CarvOS console service (P3.4), unit-tested on the host. The
//! program itself is `main.rs`.
//!
//! `cons` owns the serial port (COM1, through an IoPort capability, and its interrupt through an
//! Irq capability; ADR-0005). Every client holds its own capability to the console endpoint,
//! badged by `svcmgr` with a number unique to that client, and talks the
//! `carv_rt::console` protocol over it:
//!
//! - **Output** ([`Outputs`]): a client's `WRITE` messages are collected per badge and printed a
//!   whole line at a time, so two programs printing at once never garble each other's lines —
//!   the reason the console exists (before it, every program wrote straight to the kernel's
//!   `debug_putc`, one byte per syscall).
//! - **Input** ([`LineDiscipline`]): bytes typed on the serial line are echoed and edited
//!   (backspace, `^U`) and `Enter` completes a line; a client's `READ` takes the oldest completed
//!   line.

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
/// Most clients with a partial line buffered at once; output from further clients is printed
/// as it arrives.
pub const MAX_CLIENTS: usize = 64;
/// Most completed input lines kept for `READ`; older ones are dropped.
pub const MAX_PENDING_LINES: usize = 16;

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
        if !self.partial.contains_key(&badge) && self.partial.len() >= MAX_CLIENTS {
            emit(bytes);
            return;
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
        }
    }

    /// Takes one typed byte and passes what to echo to `echo`.
    pub fn feed(&mut self, byte: u8, mut echo: impl FnMut(&[u8])) {
        match byte {
            b'\r' | b'\n' => {
                echo(b"\r\n");
                if self.done.len() == MAX_PENDING_LINES {
                    self.done.pop_front();
                    self.offset = 0;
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

    /// Takes up to `max` bytes of the oldest completed line. Returns the bytes and whether they
    /// end the line, or `None` if no line is complete.
    pub fn read(&mut self, max: usize) -> Option<(Vec<u8>, bool)> {
        let front = self.done.front()?;
        let end = (self.offset + max).min(front.len());
        let chunk = front[self.offset..end].to_vec();
        if end == front.len() {
            self.done.pop_front();
            self.offset = 0;
            Some((chunk, true))
        } else {
            self.offset = end;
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
        for badge in 100..100 + MAX_CLIENTS as u64 {
            o.write(badge, b"partial", |_| {});
        }
        let mut direct = Vec::new();
        o.write(999, b"straight through", collect(&mut direct));
        assert_eq!(direct, vec![b"straight through".to_vec()]);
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
        assert_eq!(ld.read(64), Some((b"hello cons".to_vec(), true)));
        assert_eq!(ld.read(64), None);
    }

    #[test]
    fn long_lines_are_read_in_parts_and_capped() {
        let mut ld = LineDiscipline::new();
        let echo = typed(&mut ld, &[b'a'; MAX_LINE + 2]);
        assert!(echo.ends_with("\x07\x07"), "bell once the line is full");
        typed(&mut ld, b"\n");
        assert_eq!(
            ld.read(100).map(|(b, end)| (b.len(), end)),
            Some((100, false))
        );
        assert_eq!(
            ld.read(100).map(|(b, end)| (b.len(), end)),
            Some((100, false))
        );
        assert_eq!(
            ld.read(100).map(|(b, end)| (b.len(), end)),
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
        assert_eq!(ld.read(8), Some((b"2".to_vec(), true)));
    }
}
