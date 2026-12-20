//! `snapshot` (P6.6): lists the volume's snapshots as `{name, commit, time}` records, takes a
//! snapshot of the newest commit by name, or deletes one with `-d`. A snapshot keeps its commit
//! (and what it reaches) past the retention policy. Snapshots name the whole volume, so `vstore`
//! only takes and lists them for the volume's root: run it from `/`.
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

    /// Runs `snapshot` on the arguments the shell passes.
    pub fn main() {
        carv_fs::client::main("snapshot", run);
    }

    pub fn run(args: Vec<Value>) -> Result<(), String> {
        let args = Args::parse("snapshot", &args, &[("-d", "--delete")])?;
        let mut dir = client::working_dir();
        let name = match args.positional.as_slice() {
            [] => {
                let list = dir.snapshots().map_err(|e| failure("snapshot", "", e))?;
                for s in &list {
                    client::emit("snapshot", &history::snapshot_entry(s))?;
                }
                return Ok(());
            }
            [Value::Str(n)] => n.clone(),
            [Value::Int(n)] => alloc::format!("{n}"),
            _ => return Err(String::from("snapshot: give one name")),
        };
        dir.snapshot(&name, args.has("--delete"))
            .map_err(|e| alloc::format!("snapshot: {name}: {}", carv_fs::status_text(e)))
    }
}
