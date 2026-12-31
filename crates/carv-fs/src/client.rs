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
use vstore::{BUFFER_BYTES, ListRecord, LogRecord, SnapshotRecord, Status};

use crate::history::When;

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
        vstore::INFO | vstore::ATTACH | vstore::BEGIN | vstore::ABORT | vstore::EXTEND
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

    /// The uid this capability acts for: whom its commits name.
    pub fn principal(&mut self) -> Result<u64, Status> {
        Ok(self.call(vstore::INFO, &[], &[])?.words[0])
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

    /// Everything below the directory `path` and then `path` itself, children before their
    /// directory: the order to [`remove`](Self::remove) them in. An error names its path.
    pub fn tree(&mut self, path: &str) -> Result<Vec<String>, (String, Status)> {
        let mut order = Vec::new();
        self.collect(path, &mut order)?;
        Ok(order)
    }

    fn collect(&mut self, path: &str, order: &mut Vec<String>) -> Result<(), (String, Status)> {
        for r in self.list(path).map_err(|e| (String::from(path), e))? {
            let child = crate::join(path, &r.name);
            match r.kind {
                EntryKind::Dir => self.collect(&child, order)?,
                EntryKind::File => order.push(child),
            }
        }
        order.push(String::from(path));
        Ok(())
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

    /// A new capability for the directory `path` (read-only unless `write`; reaching this
    /// capability's history with `history`, otherwise only from now on); returns the slot it
    /// landed in.
    pub fn derive(&mut self, path: &str, write: bool, history: bool) -> Result<u64, Status> {
        let mut rights = if write { vstore::RIGHT_WRITE } else { 0 };
        if history {
            rights |= vstore::RIGHT_HISTORY;
        }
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

/// Whom a capability from [`Dir::derive_for`] acts for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Session {
    /// The user's uid (not 0).
    pub uid: u64,
    /// The user's storage limit in bytes (0 = none).
    pub storage_bytes: u64,
    /// BLAKE3 of the program that will hold it (the user's shell).
    pub program: [u8; 32],
}

impl Dir {
    /// A capability for the directory `path`, with its whole history, that acts for `who` and
    /// is refused from `expires` on (Unix seconds), if given; only for a `login` service (P7.2).
    /// Returns the slot it landed in and its badge, for [`extend`](Self::extend).
    pub fn derive_for(
        &mut self,
        path: &str,
        write: bool,
        who: &Session,
        expires: Option<i64>,
    ) -> Result<(u64, u64), Status> {
        let mut rights = vstore::RIGHT_HISTORY;
        if write {
            rights |= vstore::RIGHT_WRITE;
        }
        // 0 would mean never.
        let expires = expires.map_or(0, |t| t.max(1) as u64);
        let m = self.call(
            vstore::DERIVE_FOR,
            &[path.as_bytes(), &who.program],
            &[
                path.len() as u64,
                rights,
                who.uid,
                who.storage_bytes,
                expires,
            ],
        )?;
        if m.info.caps() != 1 || m.info.words() != 1 {
            return Err(Status::BadRequest);
        }
        Ok((m.caps[0], m.words[0]))
    }

    /// Moves the expiry of the capability [`derive_for`](Self::derive_for) made with `badge`.
    pub fn extend(&mut self, badge: u64, expires: i64) -> Result<(), Status> {
        self.call(vstore::EXTEND, &[], &[badge, expires.max(1) as u64])
            .map(|_| ())
    }
}

/// An older commit, as `vstore` takes it (`vstore::At`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Older {
    /// The commit with this ID.
    Commit([u8; 32]),
    /// The newest commit at or before this time, Unix seconds.
    Before(i64),
    /// The newest commit at or before this many seconds ago.
    Ago(u64),
}

impl Older {
    /// The request's "how" and time words and the bytes after the path.
    fn words(&self) -> (u64, u64, &[u8]) {
        match self {
            Older::Commit(id) => (vstore::At::Commit as u64, 0, &id[..]),
            Older::Before(t) => (vstore::At::Before as u64, *t as u64, &[]),
            Older::Ago(s) => (vstore::At::Ago as u64, *s, &[]),
        }
    }
}

impl Dir {
    /// A whole file as of an older commit, at most [`crate::MAX_FILE_BYTES`].
    pub fn read_at(&mut self, path: &str, at: &Older) -> Result<Vec<u8>, Status> {
        let (how, time, id) = at.words();
        let mut out = Vec::new();
        loop {
            let words = [path.len() as u64, out.len() as u64, how, time];
            let m = self.call(vstore::READ_AT, &[path.as_bytes(), id], &words)?;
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

    /// `path`'s metadata as of an older commit.
    pub fn stat_at(&mut self, path: &str, at: &Older) -> Result<Stat, Status> {
        let (how, time, id) = at.words();
        let words = [path.len() as u64, how, time];
        let m = self.call(vstore::STAT_AT, &[path.as_bytes(), id], &words)?;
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

    /// Every entry of the directory `path` as of an older commit.
    pub fn list_at(&mut self, path: &str, at: &Older) -> Result<Vec<ListRecord>, Status> {
        let (how, time, id) = at.words();
        let mut out = Vec::new();
        loop {
            let words = [path.len() as u64, out.len() as u64, how, time];
            let m = self.call(vstore::LIST_AT, &[path.as_bytes(), id], &words)?;
            let (n, total) = (m.words[0] as usize, m.words[1] as usize);
            let records = ListRecord::decode_all(&self.buf()[..], n).ok_or(Status::BadRequest)?;
            out.extend(records);
            if n == 0 || out.len() >= total {
                return Ok(out);
            }
        }
    }

    /// Puts `path` back to what it was at an older commit (a new commit, or staged in the
    /// open transaction).
    pub fn restore(&mut self, path: &str, at: &Older) -> Result<(), Status> {
        let (how, time, id) = at.words();
        let words = [path.len() as u64, how, time];
        self.call(vstore::RESTORE, &[path.as_bytes(), id], &words)
            .map(|_| ())
    }

    /// Undoes the newest change to `path`.
    pub fn undo(&mut self, path: &str) -> Result<(), Status> {
        self.path(vstore::UNDO, path).map(|_| ())
    }

    /// The commits that changed `path`, newest first.
    pub fn log(&mut self, path: &str) -> Result<Vec<LogRecord>, Status> {
        let mut out = Vec::new();
        loop {
            let words = [path.len() as u64, out.len() as u64];
            let m = self.call(vstore::LOG, &[path.as_bytes()], &words)?;
            let (n, more) = (m.words[0] as usize, m.words[1] != 0);
            for i in 0..n.min(BUFFER_BYTES / vstore::LOG_RECORD_BYTES) {
                let at = i * vstore::LOG_RECORD_BYTES;
                let bytes: &[u8; vstore::LOG_RECORD_BYTES] = self.buf()
                    [at..at + vstore::LOG_RECORD_BYTES]
                    .try_into()
                    .map_err(|_| Status::BadRequest)?;
                out.push(LogRecord::decode(bytes));
            }
            if n == 0 || !more {
                return Ok(out);
            }
        }
    }

    /// Takes a snapshot of the head named `name`, or deletes it.
    pub fn snapshot(&mut self, name: &str, delete: bool) -> Result<(), Status> {
        let op = if delete {
            vstore::SNAPSHOT_DELETE
        } else {
            vstore::SNAPSHOT_TAKE
        };
        self.call(
            vstore::SNAPSHOT,
            &[name.as_bytes()],
            &[name.len() as u64, op],
        )
        .map(|_| ())
    }

    /// The volume's snapshots, by name.
    pub fn snapshots(&mut self) -> Result<Vec<SnapshotRecord>, Status> {
        let mut out = Vec::new();
        loop {
            let m = self.call(vstore::SNAPSHOTS, &[], &[out.len() as u64])?;
            let (n, total) = (m.words[0] as usize, m.words[1] as usize);
            let records =
                SnapshotRecord::decode_all(&self.buf()[..], n).ok_or(Status::BadRequest)?;
            out.extend(records);
            if n == 0 || out.len() >= total {
                return Ok(out);
            }
        }
    }

    /// The commit `when` names for `path`: a `--to` prefix is looked up among the commits that
    /// changed `path` (and the snapshots, where this capability may list them).
    pub fn older(&mut self, command: &str, path: &str, when: &When) -> Result<Older, String> {
        match when {
            When::Before(t) => Ok(Older::Before(*t)),
            When::Ago(s) => Ok(Older::Ago(*s)),
            When::Commit(prefix) => {
                let mut ids: Vec<[u8; 32]> = self
                    .log(path)
                    .map_err(|e| crate::failure(command, path, e))?
                    .iter()
                    .map(|r| r.commit)
                    .collect();
                if let Ok(snaps) = self.snapshots() {
                    ids.extend(snaps.iter().map(|s| s.commit));
                }
                ids.sort_unstable();
                ids.dedup();
                crate::history::find_commit(prefix, &ids)
                    .map(Older::Commit)
                    .map_err(|e| alloc::format!("{command}: {e}"))
            }
        }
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
