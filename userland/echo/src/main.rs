//! `echo` (P6.3): writes each of its arguments to the pipeline as a value, so
//! `echo 1 2 3 | count` gives `3`. Run by the shell, which hands it its arguments over the
//! `carv_rt::pipe` protocol; started any other way it has no arguments and says so. On host
//! targets it builds as an empty stub.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
carv_rt::entry!(echo::main);

#[cfg(target_os = "none")]
mod echo {
    use carv_rt::carv_abi::init;
    use carv_rt::{console, pipe, println};

    /// The console capability the shell passes on (svcmgr's `CONSOLE_SLOT`).
    const CONSOLE: u64 = init::FIRST_FREE + 1;

    /// Writes every argument to the pipeline.
    pub fn main() {
        console::set_console_cap(CONSOLE);
        let args = match pipe::args() {
            Ok(args) => args,
            Err(e) => {
                println!("echo: no pipeline to write to ({e:?}); run me from sh");
                return;
            }
        };
        for value in &args {
            if let Err(e) = pipe::emit(value) {
                println!("echo: the shell refused a value: {e:?}");
                return;
            }
        }
    }
}
