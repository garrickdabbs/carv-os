//! `cat` (P6.5): writes the contents of each file it is given to the pipeline as one value: a
//! string if the file is UTF-8, bytes otherwise (at most 1 MiB, a pipeline value's limit).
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

    /// Runs `cat` on the arguments the shell passes.
    pub fn main() {
        carv_fs::client::main("cat", run);
    }

    pub fn run(args: Vec<Value>) -> Result<(), String> {
        let paths = Args::parse("cat", &args, &[])?.paths()?;
        if paths.is_empty() {
            return Err(String::from("cat: give the files to read"));
        }
        let mut dir = client::working_dir();
        for path in &paths {
            let bytes = dir.read_all(path).map_err(|e| failure("cat", path, e))?;
            client::emit("cat", &carv_fs::content(bytes))?;
        }
        Ok(())
    }
}
