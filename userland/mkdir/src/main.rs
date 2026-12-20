//! `mkdir` (P6.5): creates each directory it is given below the working directory; with `-p`
//! it creates missing parents too and accepts directories that already exist.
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
    use vstore::Status;

    /// Runs `mkdir` on the arguments the shell passes.
    pub fn main() {
        carv_fs::client::main("mkdir", run);
    }

    pub fn run(args: Vec<Value>) -> Result<(), String> {
        let args = Args::parse("mkdir", &args, &[("-p", "--parents")])?;
        let paths = args.paths()?;
        if paths.is_empty() {
            return Err(String::from("mkdir: give the directories to create"));
        }
        let mut dir = client::working_dir();
        for path in &paths {
            if args.has("--parents") {
                let mut prefix = String::new();
                for part in path.split('/') {
                    prefix = carv_fs::join(&prefix, part);
                    match dir.mkdir(&prefix) {
                        Ok(()) => {}
                        Err(Status::AlreadyExists) if dir.is_dir(&prefix) == Ok(true) => {}
                        Err(e) => return Err(failure("mkdir", &prefix, e)),
                    }
                }
            } else {
                dir.mkdir(path).map_err(|e| failure("mkdir", path, e))?;
            }
        }
        Ok(())
    }
}
