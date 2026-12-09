//! The tablet code: a tablet's address on the network, short enough to type
//! on the computer when the computer can't be reached from the network
//! (ADR-0017: a firewall blocks incoming connections and the two are on
//! different subnets). The computer then dials the tablet at that address.
//!
//! It carries no secret and grants nothing: the connection it leads to is
//! authenticated as always (the pinned certificates, the QR code's pairing
//! secret). A check catches typing mistakes.
//!
//! Crockford base32 (no I, L, O or U; I and L read as 1, O as 0), shown in
//! groups of four: `K7Q4-MZP2`.
//! - 8 characters (40 bits): an IPv4 address and an 8-bit check; the port
//!   is [`TABLET_PORT`].
//! - 12 characters (60 bits): IPv4 address, port, and a 12-bit check, for a
//!   tablet that couldn't listen on [`TABLET_PORT`].

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};

/// The UDP port a tablet listens on over Wi-Fi while it connects, for the
/// computer to dial (ADR-0017). Next to [`crate::DEFAULT_PORT`].
pub const TABLET_PORT: u16 = 27841;

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Why a typed code isn't a tablet code.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CodeError {
    #[error("a tablet code has 8 or 12 characters, this one has {0}")]
    Length(usize),
    #[error("'{0}' is not in a tablet code")]
    Character(char),
    #[error("the code has a typing mistake: check it against the tablet")]
    Check,
    #[error("the code is not a tablet's address on a local network ({0})")]
    Address(SocketAddrV4),
}

/// Whether `addr` can be where a tablet listens, for the computer to dial
/// (ADR-0017): an IPv4 unicast address (also written IPv4-mapped in IPv6)
/// that isn't this machine, a broadcast, multicast, link-local or
/// documentation address, on an unprivileged port. Remembered addresses and
/// typed codes both pass through it, so neither a paired tablet nor a
/// crafted code can make the computer dial its own services, a group, or a
/// well-known port elsewhere. Public addresses stay allowed: some networks
/// (campuses) give devices public addresses on the local network.
#[must_use]
pub fn dialable(addr: SocketAddr) -> bool {
    let IpAddr::V4(ip) = addr.ip().to_canonical() else {
        return false;
    };
    let o = ip.octets();
    addr.port() >= 1024
        && !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_broadcast()
        && !ip.is_multicast()
        && !ip.is_link_local()
        && !ip.is_documentation()
        && o[0] != 0
        && o[0] < 240
}

/// The code for a tablet listening at `addr`.
pub fn encode(addr: SocketAddrV4) -> String {
    let ip = u64::from(addr.ip().to_bits());
    let (bits, chars) = if addr.port() == TABLET_PORT {
        ((ip << 8) | u64::from(check8(addr)), 8)
    } else {
        let body = (ip << 16) | u64::from(addr.port());
        ((body << 12) | u64::from(check12(addr)), 12)
    };
    let mut out = String::with_capacity(chars + chars / 4);
    for i in 0..chars {
        if i > 0 && i % 4 == 0 {
            out.push('-');
        }
        let shift = 5 * (chars - 1 - i);
        out.push(char::from(
            ALPHABET[usize::try_from((bits >> shift) & 31).unwrap_or(0)],
        ));
    }
    out
}

/// The address in a code as typed: case, spaces and dashes don't matter, and
/// letters easily mistaken for digits are read as those digits.
pub fn parse(typed: &str) -> Result<SocketAddrV4, CodeError> {
    let mut bits = 0u64;
    let mut chars = 0usize;
    for c in typed.chars().filter(|c| !c.is_whitespace() && *c != '-') {
        bits = (bits << 5) | u64::from(value(c).ok_or(CodeError::Character(c))?);
        chars += 1;
        if chars > 12 {
            return Err(CodeError::Length(
                typed.chars().filter(char::is_ascii_alphanumeric).count(),
            ));
        }
    }
    let (addr, ok) = match chars {
        8 => {
            let ip = Ipv4Addr::from_bits(u32::try_from(bits >> 8).unwrap_or(0));
            let addr = SocketAddrV4::new(ip, TABLET_PORT);
            (addr, u64::from(check8(addr)) == bits & 0xff)
        }
        12 => {
            let body = bits >> 12;
            let ip = Ipv4Addr::from_bits(u32::try_from(body >> 16).unwrap_or(0));
            let addr = SocketAddrV4::new(ip, u16::try_from(body & 0xffff).unwrap_or(0));
            (addr, u64::from(check12(addr)) == bits & 0xfff)
        }
        n => return Err(CodeError::Length(n)),
    };
    if !ok {
        Err(CodeError::Check)
    } else if dialable(addr.into()) {
        Ok(addr)
    } else {
        Err(CodeError::Address(addr))
    }
}

/// A character's value; `I`/`L` read as 1 and `O` as 0 (Crockford).
fn value(c: char) -> Option<u8> {
    let c = match c.to_ascii_uppercase() {
        'I' | 'L' => '1',
        'O' => '0',
        c => c,
    };
    ALPHABET
        .iter()
        .position(|a| char::from(*a) == c)
        .and_then(|p| u8::try_from(p).ok())
}

/// The address's bytes, the port included.
fn bytes(addr: SocketAddrV4) -> [u8; 6] {
    let mut out = [0; 6];
    out[..4].copy_from_slice(&addr.ip().octets());
    out[4..].copy_from_slice(&addr.port().to_be_bytes());
    out
}

/// CRC-8 (polynomial 0x07): catches every single-character mistake.
fn check8(addr: SocketAddrV4) -> u8 {
    let mut crc = 0u8;
    for byte in bytes(addr) {
        crc ^= byte;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 {
                (crc << 1) ^ 0x07
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// CRC-12 (polynomial 0x80F), for the long form.
fn check12(addr: SocketAddrV4) -> u16 {
    let mut crc = 0u16;
    for byte in bytes(addr) {
        crc ^= u16::from(byte) << 4;
        for _ in 0..8 {
            crc = if crc & 0x800 != 0 {
                ((crc << 1) ^ 0x80F) & 0xfff
            } else {
                (crc << 1) & 0xfff
            };
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn at(ip: [u8; 4], port: u16) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::from(ip), port)
    }

    #[test]
    fn the_usual_code_is_eight_characters_in_two_groups() {
        let code = encode(at([10, 200, 71, 98], TABLET_PORT));
        assert_eq!(code.len(), 9);
        assert_eq!(code.as_bytes()[4], b'-');
        assert_eq!(parse(&code), Ok(at([10, 200, 71, 98], TABLET_PORT)));
    }

    #[test]
    fn another_port_makes_a_longer_code() {
        let addr = at([192, 168, 1, 23], 40_000);
        let code = encode(addr);
        assert_eq!(code.len(), 14);
        assert_eq!(parse(&code), Ok(addr));
    }

    #[test]
    fn case_spaces_and_lookalikes_are_forgiven() {
        let addr = at([10, 0, 0, 1], TABLET_PORT);
        let code = encode(addr);
        let sloppy = code
            .to_ascii_lowercase()
            .replace('-', " ")
            .replace('1', "l")
            .replace('0', "o");
        assert_eq!(parse(&sloppy), Ok(addr));
    }

    #[test]
    fn wrong_lengths_and_characters_are_named() {
        assert_eq!(parse("ABC"), Err(CodeError::Length(3)));
        assert_eq!(parse("ABCD-EFG*"), Err(CodeError::Character('*')));
        assert_eq!(parse("ABCD-EFGU"), Err(CodeError::Character('U')));
    }

    #[test]
    fn a_code_for_no_tablet_is_refused() {
        for addr in [
            at([127, 0, 0, 1], TABLET_PORT),
            at([0, 0, 0, 0], TABLET_PORT),
            at([255, 255, 255, 255], TABLET_PORT),
            at([224, 0, 0, 251], TABLET_PORT),
            at([169, 254, 1, 2], TABLET_PORT),
            at([192, 0, 2, 1], TABLET_PORT),
            at([10, 0, 0, 1], 22),
        ] {
            assert_eq!(
                parse(&encode(addr)),
                Err(CodeError::Address(addr)),
                "{addr}"
            );
        }
    }

    #[test]
    fn only_tablet_addresses_are_dialable_also_written_in_ipv6() {
        let yes = |a: &str| dialable(a.parse().unwrap());
        assert!(yes("10.200.71.98:27841"));
        assert!(yes("192.168.1.5:40000"));
        assert!(
            yes("130.1.2.3:27841"),
            "public addresses on campus networks"
        );
        assert!(yes("[::ffff:10.0.0.2]:27841"));
        for no in [
            "[::ffff:127.0.0.1]:27841",
            "[::ffff:224.0.0.1]:27841",
            "[::ffff:0.0.0.0]:27841",
            "[::ffff:169.254.3.4]:27841",
            "[::1]:27841",
            "[2001:db8::7]:27841",
            "10.0.0.2:0",
            "10.0.0.2:443",
            "240.0.0.1:27841",
        ] {
            assert!(!yes(no), "{no}");
        }
    }

    proptest! {
        #[test]
        fn every_address_comes_back(ip: u32, port: u16) {
            let addr = SocketAddrV4::new(Ipv4Addr::from_bits(ip), port);
            let expected = if dialable(addr.into()) { Ok(addr) } else { Err(CodeError::Address(addr)) };
            prop_assert_eq!(parse(&encode(addr)), expected);
        }

        #[test]
        fn a_single_mistyped_character_is_caught(ip: u32, long: bool, at in 0usize..12, by in 1u8..32) {
            let port = if long { 5000 } else { TABLET_PORT };
            let addr = SocketAddrV4::new(Ipv4Addr::from_bits(ip), port);
            let mut chars: Vec<u8> = encode(addr).bytes().filter(|b| *b != b'-').collect();
            let i = at % chars.len();
            let v = value(char::from(chars[i])).unwrap();
            chars[i] = ALPHABET[usize::from((v + by) % 32)];
            prop_assert_ne!(parse(std::str::from_utf8(&chars).unwrap()), Ok(addr));
        }
    }
}
