//! `cons`, the CarvOS console service. For now (P3.3) it is the service `svcmgr` starts and
//! supervises: it reports in, tells `svcmgr` it is ready and waits for requests that do not come
//! yet. The serial line discipline and per-client console capabilities arrive with P3.4. On host
//! targets it builds as an empty stub so workspace host checks can include the crate.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
carv_rt::entry!(main);

/// Report in, signal readiness to `svcmgr` (the notification in slot 4), then serve an endpoint
/// of our own.
#[cfg(target_os = "none")]
fn main() {
    use carv_rt::carv_abi::{Message, ObjectType, init};
    use carv_rt::{println, runtime, sys};

    /// Where `svcmgr` puts the notification a service signals once it is ready.
    const READY: u64 = init::FIRST_FREE;

    println!("cons: up (run {})", runtime::start_arg());
    let endpoint = init::FIRST_FREE + 1;
    if let Err(e) = sys::budget_create(init::ROOT_BUDGET, ObjectType::Endpoint, endpoint, 0, 0) {
        println!("cons: cannot create its endpoint: {e:?}");
        return;
    }
    if let Err(e) = sys::signal(READY) {
        println!("cons: cannot signal svcmgr: {e:?}");
    }
    let mut message = Message::default();
    loop {
        let _ = sys::recv(endpoint, &mut message);
    }
}
