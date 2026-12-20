//! `write` (P6.5): stores the values the previous stage wrote in a file — strings as they are,
//! bytes raw, anything else as compact JSON, one value per line — replacing it, or adding to
//! its end with `-a`. The file changes in one commit however large it is.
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

    /// Runs `write` on the arguments the shell passes.
    pub fn main() {
        carv_fs::client::main("write", run);
    }

    pub fn run(args: Vec<Value>) -> Result<(), String> {
        let args = Args::parse("write", &args, &[("-a", "--append")])?;
        let path = match args.paths()?.as_slice() {
            [p] => p.clone(),
            _ => return Err(String::from("write: give one file to write")),
        };
        let values = client::input("write")?;
        let bytes = carv_fs::file_bytes(&values);
        let mut dir = client::working_dir();
        dir.write(&path, &bytes, args.has("--append"))
            .map_err(|e| failure("write", &path, e))
    }
}
