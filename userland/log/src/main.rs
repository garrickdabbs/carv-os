//! `log` (P6.6): writes one record per commit that changed a path, newest first — `{commit,
//! time, principal, program, kind, size, new_bytes}`: the commit's ID (16 hex digits, enough
//! for `undo --to`), when, the user it acted for (by name if
//! `authd` knows the uid, P7.3), the BLAKE3 of the program that made it, and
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

    use alloc::collections::BTreeMap;
    use alloc::string::String;
    use alloc::vec::Vec;

    use authd::request;
    use carv_fs::{Args, client, failure, history};
    use carv_rt::sys;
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
        let mut names = BTreeMap::new();
        for r in &records {
            let name = names
                .entry(r.principal)
                .or_insert_with(|| user_name(r.principal));
            client::emit("log", &history::log_entry(r, name.as_deref()))?;
        }
        Ok(())
    }

    /// The name of the user with this uid; `None` if nobody has it, or if the shell gave us no
    /// capability to ask with (nobody is logged in).
    fn user_name(uid: u64) -> Option<String> {
        let mut m = request::name_request(uid);
        sys::call(request::NAMES_SLOT, &mut m).ok()?;
        request::decode_name_reply(&m)
    }
}
