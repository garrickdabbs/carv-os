//! `rm` (P6.5): removes each file it is given; a directory only with `-r`, which removes it and
//! everything below it in one transaction, so the volume never holds a half-removed tree.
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

    /// Runs `rm` on the arguments the shell passes.
    pub fn main() {
        carv_fs::client::main("rm", run);
    }

    pub fn run(args: Vec<Value>) -> Result<(), String> {
        let args = Args::parse("rm", &args, &[("-r", "--recursive")])?;
        let paths = args.paths()?;
        if paths.is_empty() {
            return Err(String::from("rm: give what to remove"));
        }
        let mut dir = client::working_dir();
        for path in &paths {
            if path.is_empty() {
                return Err(String::from("rm: cannot remove the working directory"));
            }
            let stat = dir.stat(path).map_err(|e| failure("rm", path, e))?;
            if stat.kind == EntryKind::File {
                dir.remove(path).map_err(|e| failure("rm", path, e))?;
                continue;
            }
            if !args.has("--recursive") {
                return Err(alloc::format!("rm: {path}: is a directory (use rm -r)"));
            }
            // Everything below `path`, children before their directory.
            let mut order = Vec::new();
            collect(&mut dir, path, &mut order).map_err(|(p, e)| failure("rm", &p, e))?;
            dir.begin().map_err(|e| failure("rm", path, e))?;
            for p in &order {
                if let Err(e) = dir.remove(p) {
                    let _ = dir.abort();
                    return Err(failure("rm", p, e));
                }
            }
            dir.commit("rm -r").map_err(|e| failure("rm", path, e))?;
        }
        Ok(())
    }

    /// Appends the paths below `path` and then `path` itself to `order`.
    fn collect(
        dir: &mut client::Dir,
        path: &str,
        order: &mut Vec<String>,
    ) -> Result<(), (String, Status)> {
        let records = dir.list(path).map_err(|e| (String::from(path), e))?;
        for r in records {
            let child = carv_fs::join(path, &r.name);
            match r.kind {
                EntryKind::Dir => collect(dir, &child, order)?,
                EntryKind::File => order.push(child),
            }
        }
        order.push(String::from(path));
        Ok(())
    }
}
