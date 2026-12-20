//! `undo` (P6.6): undoes the newest change to each path it is given, or with `--to <commit>`
//! or `--before <time|duration>` puts it back to how it was then (a file, or a directory with
//! everything in it; nothing if it did not exist then). An undo is a new commit like any other,
//! so history keeps the version it replaced and `undo` again puts that back.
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

    /// Runs `undo` on the arguments the shell passes.
    pub fn main() {
        carv_fs::client::main("undo", run);
    }

    pub fn run(args: Vec<Value>) -> Result<(), String> {
        let args = Args::parse_with("undo", &args, &[], &["--to", "--before"])?;
        let paths = args.paths()?;
        if paths.is_empty() {
            return Err(String::from("undo: give what to put back"));
        }
        let when = match (args.option("--to"), args.option("--before")) {
            (Some(_), Some(_)) => {
                return Err(String::from("undo: give --to or --before, not both"));
            }
            (Some(v), None) => Some(history::parse_to(v).map_err(|e| alloc::format!("undo: {e}"))?),
            (None, Some(v)) => {
                Some(history::parse_before(v).map_err(|e| alloc::format!("undo: {e}"))?)
            }
            (None, None) => None,
        };
        let mut dir = client::working_dir();
        for path in &paths {
            match &when {
                None => dir.undo(path).map_err(|e| failure("undo", path, e))?,
                Some(w) => {
                    let older = dir.older("undo", path, w)?;
                    dir.restore(path, &older)
                        .map_err(|e| failure("undo", path, e))?;
                }
            }
        }
        Ok(())
    }
}
