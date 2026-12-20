//! `mv` (P6.5): moves each source to the destination — into it when it is an existing
//! directory (which it must be for several sources), otherwise to that name. Each move is one
//! `vstore` rename, so it is atomic, and capabilities for a moved directory stop working.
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

    /// Runs `mv` on the arguments the shell passes.
    pub fn main() {
        carv_fs::client::main("mv", run);
    }

    pub fn run(args: Vec<Value>) -> Result<(), String> {
        let mut paths = Args::parse("mv", &args, &[])?.paths()?;
        let dest = match paths.pop() {
            Some(d) if !paths.is_empty() => d,
            _ => return Err(String::from("mv: give what to move and where to")),
        };
        let mut dir = client::working_dir();
        let into = dir.is_dir(&dest).map_err(|e| failure("mv", &dest, e))?;
        if paths.len() > 1 && !into {
            return Err(alloc::format!("mv: {dest}: not a directory"));
        }
        for source in &paths {
            let to = carv_fs::target(source, &dest, into);
            dir.rename(source, &to)
                .map_err(|e| failure("mv", source, e))?;
        }
        Ok(())
    }
}
