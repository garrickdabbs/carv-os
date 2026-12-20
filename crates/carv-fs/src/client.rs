//! A client for one `vstore` directory capability (kernel target only): it attaches the
//! capability's 4 KiB buffer on first use (and again if `vstore` took it back for another
//! client), puts paths and data in it and makes the protocol's calls (`services/vstore`).

use alloc::string::String;
use alloc::vec::Vec;

use carv_abi::{Message, init, map};
use carv_rt::sys::{self, Space};
use carv_rt::{pipe, println};
use carv_value::Value;
use carv_vstore_core::EntryKind;
use vstore::{BUFFER_BYTES, ListRecord, Status};

/// Where [`working_dir`] maps its capability's buffer.
pub const CWD_BUFFER: u64 = 0x30_0000_0000;

/// A path's metadata ([`Dir::stat`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    /// File or directory.
    pub kind: EntryKind,
    /// Size in bytes (0 for a directory).
    pub size: u64,
    /// Last change, Unix seconds.
    pub mtime: i64,
}

/// A directory capability and the page its buffer is mapped at.
pub struct Dir {
    cap: u64,
    buffer: u64,
    attached: bool,
    in_transaction: bool,
}

/// The working directory the shell granted this program ([`crate::CWD_SLOT`]).
pub fn working_dir() -> Dir {
    Dir::new(crate::CWD_SLOT, CWD_BUFFER)
}

/// Requests that carry their paths or data in the buffer.
fn uses_buffer(label: u64) -> bool {
    !matches!(
        label,
        vstore::INFO | vstore::ATTACH | vstore::BEGIN | vstore::ABORT
    )
}

impl Dir {
    /// The capability in slot `cap`, its buffer to be mapped at the page `buffer` (which must
    /// be otherwise unused in this address space).
    pub const fn new(cap: u64, buffer: u64) -> Self {
        Self {
            cap,
            buffer,
            attached: false,
            in_transaction: false,
        }
    }

    /// The capability's slot.
    pub const fn cap(&self) -> u64 {
        self.cap
    }

    fn attach(&mut self) -> Result<(), Status> {
        let mut m = vstore::message(vstore::ATTACH, &[]);
        sys::call(self.cap, &mut m).map_err(|_| Status::UnknownCapability)?;
        vstore::reply(&m)?;
        if m.info.caps() != 1 {
            return Err(Status::BadRequest);
        }
        if self.attached {
            // `vstore` took the old buffer back; its page is still mapped here.
            let _ = sys::unmap_page(init::ADDRESS_SPACE, self.buffer);
            self.attached = false;
        }
        sys::frame_map(m.caps[0], self.buffer, map::WRITE, Space::Own).map_err(|_| Status::Busy)?;
        self.attached = true;
        Ok(())
    }

    fn buf(&mut self) -> &mut [u8; BUFFER_BYTES] {
        // SAFETY: `buffer` is the page `attach` mapped writable for this capability (callers
        // attach first); `&mut self` keeps this the only reference here, and `vstore` only
        // reads or writes the page while this thread waits in `call`.
        unsafe { &mut *(self.buffer as *mut [u8; BUFFER_BYTES]) }
    }

    /// Puts `parts` one after another in the buffer and calls with `label` and `words`;
    /// attaches first if needed, and once more if `vstore` took the buffer back.
    fn call(&mut self, label: u64, parts: &[&[u8]], words: &[u64]) -> Result<Message, Status> {
        let total: usize = parts.iter().map(|p| p.len()).sum();
        if total > BUFFER_BYTES {
            return Err(Status::TooLarge);
        }
        for attempt in 0..2 {
            if uses_buffer(label) && !self.attached {
                self.attach()?;
            }
            if uses_buffer(label) {
                let mut at = 0;
                for p in parts {
                    self.buf()[at..at + p.len()].copy_from_slice(p);
                    at += p.len();
                }
            }
            let mut m = vstore::message(label, words);
            sys::call(self.cap, &mut m).map_err(|_| Status::UnknownCapability)?;
            match vstore::reply(&m) {
                // `vstore` gave the buffer to another client: attach again (replacing the
                // mapping) and repeat the request once.
                Err(Status::NotAttached) if attempt == 0 => self.attach()?,
                Err(e) => return Err(e),
                Ok(()) => return Ok(m),
            }
        }
        Err(Status::NotAttached)
    }

    fn path(&mut self, label: u64, path: &str) -> Result<Message, Status> {
        self.call(label, &[path.as_bytes()], &[path.len() as u64])
    }

    /// Checks the capability is still one `vstore` knows (it forgets one whose directory was
    /// removed or moved); returns whether it may write.
    pub fn info(&mut self) -> Result<bool, Status> {
        let m = self.call(vstore::INFO, &[], &[])?;
        Ok(m.words[2] != 0)
    }

    /// `path`'s metadata.
    pub fn stat(&mut self, path: &str) -> Result<Stat, Status> {
        let m = self.path(vstore::STAT, path)?;
        let kind = match m.words[0] {
            1 => EntryKind::File,
            2 => EntryKind::Dir,
            _ => return Err(Status::BadRequest),
        };
        Ok(Stat {
            kind,
            size: m.words[1],
            mtime: m.words[2] as i64,
        })
    }

    /// Whether `path` is a directory (`false` if it is missing or a file).
    pub fn is_dir(&mut self, path: &str) -> Result<bool, Status> {
        match self.stat(path) {
            Ok(s) => Ok(s.kind == EntryKind::Dir),
            Err(Status::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// A whole file, at most [`crate::MAX_FILE_BYTES`].
    pub fn read_all(&mut self, path: &str) -> Result<Vec<u8>, Status> {
        let mut out = Vec::new();
        loop {
            let words = [path.len() as u64, out.len() as u64];
            let m = self.call(vstore::READ, &[path.as_bytes()], &words)?;
            let (n, size) = (m.words[0] as usize, m.words[1] as usize);
            if size > crate::MAX_FILE_BYTES {
                return Err(Status::TooLarge);
            }
            let n = n.min(BUFFER_BYTES);
            out.extend_from_slice(&self.buf()[..n]);
            if n == 0 || out.len() >= size {
                return Ok(out);
            }
        }
    }

    /// Writes `data` as the whole file (or after its end with `append`), creating it if
    /// missing. Data larger than one buffer goes in pieces inside one transaction (unless one
    /// is open already), so the file changes in one commit.
    pub fn write(&mut self, path: &str, data: &[u8], append: bool) -> Result<(), Status> {
        let room = BUFFER_BYTES
            .checked_sub(path.len())
            .filter(|r| *r > 0)
            .ok_or(Status::TooLarge)?;
        let pieces = data.len().div_ceil(room).max(1);
        let own = pieces > 1 && !self.in_transaction;
        if own {
            self.begin()?;
        }
        let result = (|| {
            for i in 0..pieces {
                let chunk = &data[(i * room).min(data.len())..((i + 1) * room).min(data.len())];
                let mode = if i == 0 && !append {
                    vstore::REPLACE
                } else {
                    vstore::APPEND
                };
                let words = [path.len() as u64, chunk.len() as u64, mode];
                self.call(vstore::WRITE, &[path.as_bytes(), chunk], &words)?;
            }
            Ok(())
        })();
        match (own, result) {
            (true, Ok(())) => self.commit("write"),
            (true, Err(e)) => {
                let _ = self.abort();
                Err(e)
            }
            (false, r) => r,
        }
    }

    /// Creates the directory `path`.
    pub fn mkdir(&mut self, path: &str) -> Result<(), Status> {
        self.path(vstore::MKDIR, path).map(|_| ())
    }

    /// Removes the file or empty directory `path`.
    pub fn remove(&mut self, path: &str) -> Result<(), Status> {
        self.path(vstore::REMOVE, path).map(|_| ())
    }

    /// Moves `from` to `to`.
    pub fn rename(&mut self, from: &str, to: &str) -> Result<(), Status> {
        let words = [from.len() as u64, to.len() as u64];
        self.call(vstore::RENAME, &[from.as_bytes(), to.as_bytes()], &words)
            .map(|_| ())
    }

    /// Every entry of the directory `path`.
    pub fn list(&mut self, path: &str) -> Result<Vec<ListRecord>, Status> {
        let mut out = Vec::new();
        loop {
            let words = [path.len() as u64, out.len() as u64];
            let m = self.call(vstore::LIST, &[path.as_bytes()], &words)?;
            let (n, total) = (m.words[0] as usize, m.words[1] as usize);
            let records = ListRecord::decode_all(&self.buf()[..], n).ok_or(Status::BadRequest)?;
            out.extend(records);
            if n == 0 || out.len() >= total {
                return Ok(out);
            }
        }
    }

    /// Opens a transaction: changes from now on are kept until [`Dir::commit`].
    ///
    /// Programs the shell starts share the capability (and so its transaction) with the
    /// shell and with programs before them; one that ended with a transaction still open left
    /// it behind, and it is dropped first.
    pub fn begin(&mut self) -> Result<(), Status> {
        if let Err(Status::TransactionOpen) = self.call(vstore::BEGIN, &[], &[]) {
            self.call(vstore::ABORT, &[], &[])?;
            self.call(vstore::BEGIN, &[], &[])?;
        }
        self.in_transaction = true;
        Ok(())
    }

    /// Commits the open transaction with `message`.
    pub fn commit(&mut self, message: &str) -> Result<(), Status> {
        self.in_transaction = false;
        self.call(
            vstore::COMMIT,
            &[message.as_bytes()],
            &[message.len() as u64],
        )
        .map(|_| ())
    }

    /// Drops the open transaction.
    pub fn abort(&mut self) -> Result<(), Status> {
        self.in_transaction = false;
        self.call(vstore::ABORT, &[], &[]).map(|_| ())
    }

    /// A new capability for the directory `path` (read-only unless `write`); returns the slot
    /// it landed in.
    pub fn derive(&mut self, path: &str, write: bool) -> Result<u64, Status> {
        let rights = if write { vstore::RIGHT_WRITE } else { 0 };
        let m = self.call(
            vstore::DERIVE,
            &[path.as_bytes()],
            &[path.len() as u64, rights],
        )?;
        if m.info.caps() != 1 {
            return Err(Status::BadRequest);
        }
        Ok(m.caps[0])
    }
}

/// The console capability the shell passes on (`svcmgr::CONSOLE_SLOT`).
pub const CONSOLE_SLOT: u64 = init::FIRST_FREE + 1;

/// A coreutil's whole run: installs the console, fetches the arguments from the shell and runs
/// `body` on them, printing the error it returns.
pub fn main(command: &str, body: fn(Vec<Value>) -> Result<(), String>) {
    carv_rt::console::set_console_cap(CONSOLE_SLOT);
    match pipe::args() {
        Ok(args) => {
            if let Err(e) = body(args) {
                println!("{e}");
            }
        }
        Err(e) => println!("{command}: no pipeline to read arguments from ({e:?}); run me from sh"),
    }
}

/// Writes `value` to the next stage.
pub fn emit(command: &str, value: &Value) -> Result<(), String> {
    pipe::emit(value).map_err(|e| alloc::format!("{command}: the shell refused a value: {e:?}"))
}

/// Every value the previous stage wrote.
pub fn input(command: &str) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    loop {
        match pipe::next() {
            Ok(Some(v)) => out.push(v),
            Ok(None) => return Ok(out),
            Err(e) => return Err(alloc::format!("{command}: cannot read the input: {e:?}")),
        }
    }
}
