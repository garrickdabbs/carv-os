//! `stat` (P6.5): writes one record per path it is given — `{name, kind, size, modified}`, the
//! same fields as `ls` — with the path as the name (`.` for the working directory).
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

    /// Runs `stat` on the arguments the shell passes.
    pub fn main() {
        carv_fs::client::main("stat", run);
    }

    pub fn run(args: Vec<Value>) -> Result<(), String> {
        let paths = Args::parse("stat", &args, &[])?.paths()?;
        if paths.is_empty() {
            return Err(String::from("stat: give the paths to look at"));
        }
        let mut dir = client::working_dir();
        for path in &paths {
            let s = dir.stat(path).map_err(|e| failure("stat", path, e))?;
            let name = if path.is_empty() { "." } else { path.as_str() };
            client::emit("stat", &entry(name, s.kind, s.size, s.mtime))?;
        }
        Ok(())
    }
}
