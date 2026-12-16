//! Minimal CarvOS root task.
//!
//! On the kernel target this binary starts in ring 3, exercises the initial root-budget authority by
//! creating an endpoint, starts the service manager `svcmgr` from the initrd the kernel mapped for
//! it (P3.3), then blocks forever receiving on that endpoint. It is built on `carv-rt` (P3.1). On
//! host targets it builds as an empty stub so workspace host checks can include the crate.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
carv_rt::entry!(main);

/// The root task: report in, create an endpoint, then idle receiving on it.
#[cfg(target_os = "none")]
fn main() {
    use carv_rt::carv_abi::{self, Message, ObjectType};
    use carv_rt::{println, sys};

    println!("init: hello from ring 3");

    let endpoint = carv_abi::init::FIRST_FREE;
    let created = sys::budget_create(
        carv_abi::init::ROOT_BUDGET,
        ObjectType::Endpoint,
        endpoint,
        0,
        0,
    );
    let described = created.and_then(|_| sys::describe(endpoint));
    if described.is_ok_and(|d| d.object_type == Some(ObjectType::Endpoint)) {
        println!("init: created an endpoint via invoke");
    } else {
        println!("init: invoke failed");
    }

    // Prints "init: idle" itself, before svcmgr's first instruction runs: debug_putc output from
    // two running programs interleaves byte by byte until the console service (P3.4) exists.
    start_svcmgr();

    let mut message = Message::default();
    loop {
        let _ = sys::recv(endpoint, &mut message);
    }
}

/// Starts `svcmgr` from the initrd (if the kernel mapped one) on a budget carved out of the root
/// budget, handing it a copy of the initrd at the same address and the initrd's length as its
/// start argument. Its only other capability is a copy of init's IRQ-control capability (at
/// `svcmgr::DEVICE_CONTROL_SLOT`), from which it hands device ports and interrupts to the
/// services its configuration names (P3.4); everything it starts is paid for by its budget.
#[cfg(target_os = "none")]
fn start_svcmgr() {
    use carv_rt::carv_abi::Rights;
    use carv_rt::carv_abi::init;
    use carv_rt::slots::SlotAllocator;
    use carv_rt::spawn::{self, Grant, Region, Spec, SysKernel};
    use carv_rt::{println, runtime};

    let len = runtime::start_arg();
    if len == 0 || len > init::INITRD_MAX_BYTES {
        println!("init: no initrd; not starting svcmgr");
        println!("init: idle");
        return;
    }
    // SAFETY: the kernel mapped `len` bytes of initrd read-only at INITRD_BASE before starting
    // us (ADR-0004) and never unmaps them; nothing writes there, and the range is reserved for
    // the initrd (below the heap, above the image).
    let initrd: &[u8] =
        unsafe { core::slice::from_raw_parts(init::INITRD_BASE as *const u8, len as usize) };
    let Some(file) = carv_initrd::Initrd::parse(initrd)
        .ok()
        .and_then(|rd| rd.find(svcmgr::BINARY))
    else {
        println!("init: initrd has no {}", svcmgr::BINARY);
        return;
    };
    if !file.verify() {
        println!(
            "init: {} fails its BLAKE3 check; not starting it",
            svcmgr::BINARY
        );
        return;
    }
    let regions = [Region {
        va: init::INITRD_BASE,
        bytes: initrd,
        writable: false,
    }];
    let grants = [Grant {
        slot: init::IRQ_CONTROL,
        to: svcmgr::DEVICE_CONTROL_SLOT,
        rights: Rights::WRITE,
        badge: 0,
    }];
    let spec = Spec {
        cspace_slots: svcmgr::CSPACE_SLOTS,
        grants: &grants,
        regions: &regions,
        arg: len,
        ..Spec::new(file.data, svcmgr::CPU_NS, svcmgr::MEMORY_BYTES)
    };
    // Slot FIRST_FREE holds init's endpoint; the rest are free.
    let first = init::FIRST_FREE + 1;
    let mut slots = SlotAllocator::new(first, (init::CSPACE_SLOTS as u64 - first) as usize);
    println!(
        "init: starting svcmgr (blake3 {})",
        carv_initrd::Hex(&file.hash)
    );
    println!("init: idle");
    // The new thread starts only once spawn has built the whole process, so nothing init
    // prints above can interleave with svcmgr's output.
    if let Err(e) = spawn::spawn(&mut SysKernel, init::ROOT_BUDGET, &mut slots, &spec) {
        println!("init: starting svcmgr failed: {e:?}");
    }
}
