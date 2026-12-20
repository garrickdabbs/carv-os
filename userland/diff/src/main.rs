//! `diff` (P6.6): shows how a path changed between an older version — the one before its
//! newest change, or `--to <commit>`, or `--before <time|duration>` — and now. For a file it
//! writes `{op, line, text}` records: lines taken out (`-`, numbered in the old version) and put
//! in (`+`, numbered in the new one), a shortest edit script. For a directory it writes `{op,
//! name, kind, size}` records for entries that are new (`+`), gone (`-`) or changed (`~`).
//! Run by the shell, which grants it a capability for the working directory
//! (`carv_fs::CWD_SLOT`) that reaches its history; on host targets it builds as an empty stub.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
carv_rt::entry!(program::main);

#[cfg(target_os = "none")]
mod program {
    extern crate alloc;

    use alloc::string::String;
    use alloc::vec::Vec;

    use carv_fs::client::Older;
    use carv_fs::{Args, EntryKind, Status, client, failure, history};
    use carv_rt::println;
    use carv_value::Value;

    /// Runs `diff` on the arguments the shell passes.
    pub fn main() {
        carv_fs::client::main("diff", run);
    }

    pub fn run(args: Vec<Value>) -> Result<(), String> {
        let args = Args::parse_with("diff", &args, &[], &["--to", "--before"])?;
        let path = match args.paths()?.as_slice() {
            [p] => p.clone(),
            _ => return Err(String::from("diff: give one path")),
        };
        let mut dir = client::working_dir();
        let when = match (args.option("--to"), args.option("--before")) {
            (Some(_), Some(_)) => {
                return Err(String::from("diff: give --to or --before, not both"));
            }
            (Some(v), None) => Some(history::parse_to(v).map_err(|e| alloc::format!("diff: {e}"))?),
            (None, Some(v)) => {
                Some(history::parse_before(v).map_err(|e| alloc::format!("diff: {e}"))?)
            }
            (None, None) => None,
        };
        // The older version: as asked, or the one the newest change replaced (none if that
        // change created the path).
        let older = match &when {
            Some(w) => Some(dir.older("diff", &path, w)?),
            None => {
                let log = dir.log(&path).map_err(|e| failure("diff", &path, e))?;
                log.get(1).map(|r| Older::Commit(r.commit))
            }
        };
        let missing = |r: Result<client::Stat, Status>| match r {
            Ok(s) => Ok(Some(s.kind)),
            Err(Status::NotFound) => Ok(None),
            Err(e) => Err(failure("diff", &path, e)),
        };
        let now_kind = missing(dir.stat(&path))?;
        let old_kind = match &older {
            Some(o) => missing(dir.stat_at(&path, o))?,
            None => None,
        };
        if now_kind == Some(EntryKind::Dir) || old_kind == Some(EntryKind::Dir) {
            let new = match now_kind {
                Some(EntryKind::Dir) => dir.list(&path).map_err(|e| failure("diff", &path, e))?,
                _ => Vec::new(),
            };
            let old = match (old_kind, &older) {
                (Some(EntryKind::Dir), Some(o)) => dir
                    .list_at(&path, o)
                    .map_err(|e| failure("diff", &path, e))?,
                _ => Vec::new(),
            };
            for c in history::diff_entries(&old, &new) {
                client::emit("diff", &c.to_value())?;
            }
            return Ok(());
        }
        let new = match now_kind {
            Some(_) => dir.read_all(&path).map_err(|e| failure("diff", &path, e))?,
            None => Vec::new(),
        };
        let old = match (old_kind, &older) {
            (Some(_), Some(o)) => dir
                .read_at(&path, o)
                .map_err(|e| failure("diff", &path, e))?,
            _ => Vec::new(),
        };
        let (Ok(old), Ok(new)) = (core::str::from_utf8(&old), core::str::from_utf8(&new)) else {
            if old != new {
                println!("diff: {path}: binary contents differ");
            }
            return Ok(());
        };
        let changes = history::diff_lines(old, new).ok_or_else(|| {
            alloc::format!(
                "diff: {path}: more than {} lines changed",
                history::MAX_EDITS
            )
        })?;
        for c in &changes {
            client::emit("diff", &c.to_value())?;
        }
        Ok(())
    }
}
