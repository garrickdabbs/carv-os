//! `log` (P6.6): writes one record per commit that changed a path, newest first — `{commit,
//! time, principal, program, kind, size, new_bytes}`: the commit's ID (16 hex digits, enough
//! for `undo --to`), when, the user it acted for, the BLAKE3 of the program that made it, and
//! what the path was afterwards (`removed` if the commit took it away). For a directory, every
//! commit that changed anything below it.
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

    use carv_fs::{Args, client, failure, history};
    use carv_value::Value;

    /// Runs `log` on the arguments the shell passes.
    pub fn main() {
        carv_fs::client::main("log", run);
    }

    pub fn run(args: Vec<Value>) -> Result<(), String> {
        let paths = Args::parse("log", &args, &[])?.paths()?;
        let path = match paths.as_slice() {
            [] => String::new(),
            [p] => p.clone(),
            _ => return Err(String::from("log: give one path")),
        };
        let mut dir = client::working_dir();
        let records = dir.log(&path).map_err(|e| failure("log", &path, e))?;
        for r in &records {
            client::emit("log", &history::log_entry(r))?;
        }
        Ok(())
    }
}
