//! `netd`, the CarvOS network service — its driver half (P4.2): the Ethernet and ARP framing it
//! needs, pure and unit-tested on the host. The driver is `main.rs`.
//!
//! `netd` drives a virtio-net card through the PciDevice capability `svcmgr` gives it
//! (`pci=1af4:1041`, ADR-0006). Until the TCP/IP stack arrives (P8.1, `smoltcp`) it proves both
//! directions work on QEMU's user network: it sends an ARP request for the gateway
//! ([`GATEWAY`]), logs the frames it receives (the gateway's ARP reply among them) and answers
//! ARP requests for its own address ([`OWN_IP`]).

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

use core::fmt;

/// The address QEMU's user network hands the guest (10.0.2.15). Static until DHCP (P8.1).
pub const OWN_IP: Ipv4 = Ipv4([10, 0, 2, 15]);
/// QEMU's user-network gateway (10.0.2.2).
pub const GATEWAY: Ipv4 = Ipv4([10, 0, 2, 2]);
/// Ethertype of ARP.
pub const ETHERTYPE_ARP: u16 = 0x0806;
/// Ethertype of IPv4.
pub const ETHERTYPE_IPV4: u16 = 0x0800;
/// Bytes of an Ethernet frame carrying ARP (header 14 + ARP 28).
pub const ARP_FRAME_BYTES: usize = 42;
/// ARP operation: request.
pub const ARP_REQUEST: u16 = 1;
/// ARP operation: reply.
pub const ARP_REPLY: u16 = 2;

/// An Ethernet (MAC) address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mac(pub [u8; 6]);

impl Mac {
    /// The broadcast address.
    pub const BROADCAST: Self = Self([0xff; 6]);
}

impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let m = self.0;
        write!(
            f,
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            m[0], m[1], m[2], m[3], m[4], m[5]
        )
    }
}

/// An IPv4 address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ipv4(pub [u8; 4]);

impl fmt::Display for Ipv4 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let a = self.0;
        write!(f, "{}.{}.{}.{}", a[0], a[1], a[2], a[3])
    }
}

/// An ARP packet for IPv4 over Ethernet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arp {
    /// [`ARP_REQUEST`] or [`ARP_REPLY`].
    pub op: u16,
    /// Who sends it.
    pub sender_mac: Mac,
    /// The sender's IPv4 address.
    pub sender_ip: Ipv4,
    /// Who it is for (zero in a request).
    pub target_mac: Mac,
    /// The address asked about (request) or answered to (reply).
    pub target_ip: Ipv4,
}

/// A received frame, as far as `netd` looks into it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    /// Destination.
    pub dst: Mac,
    /// Source.
    pub src: Mac,
    /// Ethertype.
    pub ethertype: u16,
    /// The ARP packet, if it is one.
    pub arp: Option<Arp>,
}

fn mac(b: &[u8]) -> Mac {
    let mut m = [0; 6];
    m.copy_from_slice(&b[..6]);
    Mac(m)
}

fn ip(b: &[u8]) -> Ipv4 {
    let mut a = [0; 4];
    a.copy_from_slice(&b[..4]);
    Ipv4(a)
}

/// Parses an Ethernet frame (without the virtio header); `None` if it is shorter than a header.
pub fn parse(frame: &[u8]) -> Option<Frame> {
    if frame.len() < 14 {
        return None;
    }
    let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    let arp = (ethertype == ETHERTYPE_ARP)
        .then(|| parse_arp(&frame[14..]))
        .flatten();
    Some(Frame {
        dst: mac(&frame[0..6]),
        src: mac(&frame[6..12]),
        ethertype,
        arp,
    })
}

/// Parses an IPv4-over-Ethernet ARP packet.
fn parse_arp(p: &[u8]) -> Option<Arp> {
    // Hardware type 1 (Ethernet), protocol IPv4, address lengths 6 and 4.
    if p.len() < 28 || p[0..6] != [0, 1, 8, 0, 6, 4] {
        return None;
    }
    Some(Arp {
        op: u16::from_be_bytes([p[6], p[7]]),
        sender_mac: mac(&p[8..14]),
        sender_ip: ip(&p[14..18]),
        target_mac: mac(&p[18..24]),
        target_ip: ip(&p[24..28]),
    })
}

/// Builds the Ethernet frame carrying `arp`, sent to `dst`.
pub fn arp_frame(dst: Mac, arp: &Arp) -> [u8; ARP_FRAME_BYTES] {
    let mut f = [0u8; ARP_FRAME_BYTES];
    f[0..6].copy_from_slice(&dst.0);
    f[6..12].copy_from_slice(&arp.sender_mac.0);
    f[12..14].copy_from_slice(&ETHERTYPE_ARP.to_be_bytes());
    f[14..20].copy_from_slice(&[0, 1, 8, 0, 6, 4]);
    f[20..22].copy_from_slice(&arp.op.to_be_bytes());
    f[22..28].copy_from_slice(&arp.sender_mac.0);
    f[28..32].copy_from_slice(&arp.sender_ip.0);
    f[32..38].copy_from_slice(&arp.target_mac.0);
    f[38..42].copy_from_slice(&arp.target_ip.0);
    f
}

/// The broadcast frame asking who has `target`, from `own_mac`/`own_ip`.
pub fn arp_request(own_mac: Mac, own_ip: Ipv4, target: Ipv4) -> [u8; ARP_FRAME_BYTES] {
    arp_frame(
        Mac::BROADCAST,
        &Arp {
            op: ARP_REQUEST,
            sender_mac: own_mac,
            sender_ip: own_ip,
            target_mac: Mac([0; 6]),
            target_ip: target,
        },
    )
}

/// The reply to `request` if it asks for `own_ip`, telling the asker `own_mac`.
pub fn arp_answer(request: &Arp, own_mac: Mac, own_ip: Ipv4) -> Option<[u8; ARP_FRAME_BYTES]> {
    if request.op != ARP_REQUEST || request.target_ip != own_ip {
        return None;
    }
    Some(arp_frame(
        request.sender_mac,
        &Arp {
            op: ARP_REPLY,
            sender_mac: own_mac,
            sender_ip: own_ip,
            target_mac: request.sender_mac,
            target_ip: request.sender_ip,
        },
    ))
}

/// Words for an ethertype in the log.
pub const fn ethertype_name(ethertype: u16) -> &'static str {
    match ethertype {
        ETHERTYPE_ARP => "ARP",
        ETHERTYPE_IPV4 => "IPv4",
        0x86dd => "IPv6",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::string::ToString;

    const OWN: Mac = Mac([0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
    const GW: Mac = Mac([0x52, 0x55, 0x0a, 0x00, 0x02, 0x02]);

    #[test]
    fn a_request_parses_back_and_is_broadcast() {
        let f = arp_request(OWN, OWN_IP, GATEWAY);
        let parsed = parse(&f).unwrap();
        assert_eq!(parsed.dst, Mac::BROADCAST);
        assert_eq!(parsed.src, OWN);
        assert_eq!(parsed.ethertype, ETHERTYPE_ARP);
        let arp = parsed.arp.unwrap();
        assert_eq!(
            (arp.op, arp.sender_ip, arp.target_ip),
            (ARP_REQUEST, OWN_IP, GATEWAY)
        );
    }

    #[test]
    fn requests_for_us_are_answered_and_others_are_not() {
        let ask = Arp {
            op: ARP_REQUEST,
            sender_mac: GW,
            sender_ip: GATEWAY,
            target_mac: Mac([0; 6]),
            target_ip: OWN_IP,
        };
        let reply = parse(&arp_answer(&ask, OWN, OWN_IP).unwrap()).unwrap();
        assert_eq!(reply.dst, GW);
        let arp = reply.arp.unwrap();
        assert_eq!(
            (arp.op, arp.sender_mac, arp.target_ip),
            (ARP_REPLY, OWN, GATEWAY)
        );
        let other = Arp {
            target_ip: Ipv4([10, 0, 2, 99]),
            ..ask
        };
        assert_eq!(arp_answer(&other, OWN, OWN_IP), None);
        assert_eq!(
            arp_answer(&arp, OWN, OWN_IP),
            None,
            "replies are not answered"
        );
    }

    #[test]
    fn short_and_foreign_frames_are_handled() {
        assert_eq!(parse(&[0; 13]), None);
        let mut f = arp_request(OWN, OWN_IP, GATEWAY);
        f[12..14].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        assert_eq!(parse(&f).unwrap().arp, None);
        let truncated = arp_request(OWN, OWN_IP, GATEWAY);
        assert_eq!(parse(&truncated[..30]).unwrap().arp, None);
        assert_eq!(ethertype_name(0x86dd), "IPv6");
        assert_eq!(GW.to_string(), "52:55:0a:00:02:02");
        assert_eq!(GATEWAY.to_string(), "10.0.2.2");
    }
}
