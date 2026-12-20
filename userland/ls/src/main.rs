//! `ls` (P6.5): writes one record per directory entry — `{name, kind, size, modified}`, which
//! the shell shows as a table and `where`, `sort-by` and `get` work on — for each directory it
//! is given, or the working directory. A file given by name is one record itself; names
//! starting with `.` are left out unless `-a`. With several paths, names are shown with the
//! path they were found under.
//! Run by the shell, which grants it a capability for the working directory
//! (`carv_fs::CWD_SLOT`); on host targets it builds as an empty stub.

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

    use carv_fs::{Args, client, entry, failure};
    use carv_value::Value;
    use carv_vstore_core::EntryKind;

    /// Runs `ls` on the arguments the shell passes.
    pub fn main() {
        carv_fs::client::main("ls", run);
    }

    pub fn run(args: Vec<Value>) -> Result<(), String> {
        let args = Args::parse("ls", &args, &[("-a", "--all")])?;
        let mut paths = args.paths()?;
        if paths.is_empty() {
            paths.push(String::new());
        }
        let several = paths.len() > 1;
        let mut dir = client::working_dir();
        let mut failed = None;
        for path in &paths {
            let shown = |name: &str| {
                if several {
                    carv_fs::join(path, name)
                } else {
                    String::from(name)
                }
            };
            let stat = match dir.stat(path) {
                Ok(s) => s,
                Err(e) => {
                    failed = Some(failure("ls", path, e));
                    continue;
                }
            };
            if stat.kind == EntryKind::File {
                let name = if several {
                    path.as_str()
                } else {
                    carv_fs::base_name(path)
                };
                client::emit("ls", &entry(name, stat.kind, stat.size, stat.mtime))?;
                continue;
            }
            let mut records = match dir.list(path) {
                Ok(r) => r,
                Err(e) => {
                    failed = Some(failure("ls", path, e));
                    continue;
                }
            };
            records.sort_by(|a, b| a.name.cmp(&b.name));
            for r in records {
                if r.name.starts_with('.') && !args.has("--all") {
                    continue;
                }
                client::emit("ls", &entry(&shown(&r.name), r.kind, r.size, r.mtime))?;
            }
        }
        failed.map_or(Ok(()), Err)
    }
}
