//! `netd`, the CarvOS network service, driver half (P4.2); see the library half (`lib.rs`). On
//! host targets it builds as an empty stub so workspace host checks can include the crate.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
carv_rt::entry!(network::main);

#[cfg(target_os = "none")]
mod network {
    use carv_rt::carv_abi::init;
    use carv_rt::{println, runtime, sys};
    use carv_virtio::CarvHal;
    use carv_virtio::virtio_drivers::device::net::VirtIONet;
    use carv_virtio::virtio_drivers::transport::pci::PciTransport;
    use netd::{ARP_REPLY, GATEWAY, Mac, OWN_IP, arp_answer, arp_request, ethertype_name, parse};

    // The CSpace `svcmgr` gives a service (services/svcmgr/src/lib.rs).
    const READY: u64 = init::FIRST_FREE;
    /// The console endpoint (`svcmgr.conf` `console`, svcmgr::CONSOLE_SLOT).
    const CONSOLE: u64 = init::FIRST_FREE + 1;
    const PCI: u64 = init::FIRST_FREE + 4;

    /// Receive buffers in the device's queue.
    const QUEUE: usize = 16;
    /// Bytes per receive buffer (a full Ethernet frame plus the virtio header).
    const BUFFER_BYTES: usize = 2048;
    /// Frames logged one by one; after that only every [`LOG_EVERY`]th.
    const LOG_FIRST: u64 = 16;
    const LOG_EVERY: u64 = 100;
    /// Polls between ARP requests for the gateway until it answers.
    const PROBE_EVERY: u64 = 20_000;

    type Nic = VirtIONet<CarvHal, PciTransport, QUEUE>;

    /// Opens the card, reports ready, probes the gateway and handles frames forever.
    pub fn main() {
        let run = runtime::start_arg();
        // Whole lines through `cons`: per-byte kernel output from several services interleaves.
        carv_rt::console::set_console_cap(CONSOLE);
        let transport = match carv_virtio::open(PCI) {
            Ok(t) => t,
            Err(e) => {
                println!("netd: cannot open the device: {e:?}");
                return;
            }
        };
        let mut nic = match Nic::new(transport, BUFFER_BYTES) {
            Ok(n) => n,
            Err(e) => {
                println!("netd: virtio-net refused: {e:?}");
                return;
            }
        };
        let mac = Mac(nic.mac_address());
        println!("netd: virtio-net up (run {run}): mac {mac}, ip {OWN_IP} (static until DHCP)");
        if let Err(e) = sys::signal(READY) {
            println!("netd: cannot signal svcmgr: {e:?}");
        }

        let mut received = 0u64;
        let mut gateway_seen = false;
        let mut polls = 0u64;
        loop {
            if !gateway_seen && polls.is_multiple_of(PROBE_EVERY) {
                send(&mut nic, &arp_request(mac, OWN_IP, GATEWAY));
                println!("netd: tx ARP who-has {GATEWAY} tell {OWN_IP}");
            }
            polls += 1;
            let Ok(rx) = nic.receive() else {
                // Nothing yet: let others run (no interrupts until MSI-X, ADR-0006).
                sys::yield_now();
                continue;
            };
            received += 1;
            let packet = rx.packet();
            if let Some(frame) = parse(packet) {
                let log = received <= LOG_FIRST || received.is_multiple_of(LOG_EVERY);
                match frame.arp {
                    Some(arp) if arp.op == ARP_REPLY => {
                        // Sampled like other frames, except the gateway's first answer, which
                        // the smoke test waits for.
                        let first_gateway = !gateway_seen && arp.sender_ip == GATEWAY;
                        if log || first_gateway {
                            println!(
                                "netd: rx ARP reply {} is at {} ({} bytes, frame {received})",
                                arp.sender_ip,
                                arp.sender_mac,
                                packet.len()
                            );
                        }
                        gateway_seen |= arp.sender_ip == GATEWAY;
                    }
                    Some(arp) => {
                        if log {
                            println!(
                                "netd: rx ARP who-has {} tell {} (frame {received})",
                                arp.target_ip, arp.sender_ip
                            );
                        }
                        if let Some(answer) = arp_answer(&arp, mac, OWN_IP) {
                            send(&mut nic, &answer);
                        }
                    }
                    None if log => println!(
                        "netd: rx {} bytes {} from {} (frame {received})",
                        packet.len(),
                        ethertype_name(frame.ethertype),
                        frame.src
                    ),
                    None => {}
                }
            }
            if let Err(e) = nic.recycle_rx_buffer(rx) {
                println!("netd: lost a receive buffer: {e:?}");
            }
        }
    }

    fn send(nic: &mut Nic, frame: &[u8]) {
        let mut tx = nic.new_tx_buffer(frame.len());
        tx.packet_mut().copy_from_slice(frame);
        if let Err(e) = nic.send(tx) {
            println!("netd: send failed: {e:?}");
        }
    }
}
