//! `cp` (P6.5): copies each source to the destination — into it when it is an existing
//! directory (which it must be for several sources), otherwise to that name. A directory needs
//! `-r` and is copied whole in one transaction. `vstore` deduplicates the data, so a copy costs
//! little storage until one side changes.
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

    use carv_fs::{Args, client, failure};
    use carv_value::Value;
    use carv_vstore_core::EntryKind;
    use vstore::Status;

    /// Runs `cp` on the arguments the shell passes.
    pub fn main() {
        carv_fs::client::main("cp", run);
    }

    pub fn run(args: Vec<Value>) -> Result<(), String> {
        let args = Args::parse("cp", &args, &[("-r", "--recursive")])?;
        let mut paths = args.paths()?;
        let dest = match paths.pop() {
            Some(d) if !paths.is_empty() => d,
            _ => return Err(String::from("cp: give what to copy and where to")),
        };
        let mut dir = client::working_dir();
        let into = dir.is_dir(&dest).map_err(|e| failure("cp", &dest, e))?;
        if paths.len() > 1 && !into {
            return Err(alloc::format!("cp: {dest}: not a directory"));
        }
        for source in &paths {
            let to = carv_fs::target(source, &dest, into);
            let stat = dir.stat(source).map_err(|e| failure("cp", source, e))?;
            if stat.kind == EntryKind::File {
                let data = dir.read_all(source).map_err(|e| failure("cp", source, e))?;
                dir.write(&to, &data, false)
                    .map_err(|e| failure("cp", &to, e))?;
                continue;
            }
            if !args.has("--recursive") {
                return Err(alloc::format!("cp: {source}: is a directory (use cp -r)"));
            }
            if carv_fs::is_within(&to, source) {
                return Err(alloc::format!("cp: cannot copy {source} into itself"));
            }
            dir.begin().map_err(|e| failure("cp", &to, e))?;
            if let Err((p, e)) = copy_tree(&mut dir, source, &to) {
                let _ = dir.abort();
                return Err(failure("cp", &p, e));
            }
            dir.commit("cp -r").map_err(|e| failure("cp", &to, e))?;
        }
        Ok(())
    }

    /// Stages a copy of directory `from` as `to` (reads see the last commit, so `to` and what
    /// it gets are only staged, never read back).
    fn copy_tree(dir: &mut client::Dir, from: &str, to: &str) -> Result<(), (String, Status)> {
        dir.mkdir(to).map_err(|e| (String::from(to), e))?;
        let records = dir.list(from).map_err(|e| (String::from(from), e))?;
        for r in records {
            let (src, dst) = (carv_fs::join(from, &r.name), carv_fs::join(to, &r.name));
            match r.kind {
                EntryKind::Dir => copy_tree(dir, &src, &dst)?,
                EntryKind::File => {
                    let data = dir.read_all(&src).map_err(|e| (src.clone(), e))?;
                    dir.write(&dst, &data, false).map_err(|e| (dst, e))?;
                }
            }
        }
        Ok(())
    }
}
