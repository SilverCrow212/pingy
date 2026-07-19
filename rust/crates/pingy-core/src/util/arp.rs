//! ARP lookup — "which physical device actually answers at this address?"
//!
//! Exists to stop the network map making a claim it cannot support. Router
//! inventories are full of reused private gateways: three routers in the
//! reference inventory all claim `192.168.0.1`, each on its own NATed subnet.
//! A successful ping to that address therefore identifies an *address*, not a
//! *router* — attributing it to one of the three by name is a guess, and on a
//! machine whose own gateway happens to sit there it is usually the wrong one.
//!
//! `SendARP` resolves the address to a MAC on the local segment, which the
//! caller can corroborate against the inventory's `mac` column. That turns
//! "something replied" into either "this really is that router" or "something
//! else is here" — and where the inventory has no MAC to compare, into an
//! honest "cannot confirm" rather than a confident green.
//!
//! Air-gap safe: one `iphlpapi` import, no new deps, same hand-rolled FFI
//! discipline as `local_host` (windows-* crates need `dlltool` on
//! windows-gnu; `libiphlpapi.a` ships with the GNU toolchain).
//!
//! Scope: ARP is link-local by definition, so this only ever answers for hosts
//! on a segment we are attached to. Off-subnet addresses return `None`, which
//! is exactly right — we have no business claiming to identify them.

/// A MAC address, normalized for comparison.
///
/// Inventory data is hand-curated in a browser and arrives in every spelling
/// people use (`AC:84:C6:75:52:DE`, `ac-84-c6-75-52-de`, bare hex), so both
/// sides are reduced to uppercase hex with separators stripped before any
/// comparison happens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mac(String);

impl Mac {
    /// Parse any common spelling. `None` when the input does not yield exactly
    /// 12 hex digits — a blank or junk `mac` column is ordinary, not an error.
    pub fn parse(s: &str) -> Option<Mac> {
        let hex: String = s
            .chars()
            .filter(|c| c.is_ascii_hexdigit())
            .map(|c| c.to_ascii_uppercase())
            .collect();
        if hex.len() == 12 {
            Some(Mac(hex))
        } else {
            None
        }
    }

    fn from_bytes(b: &[u8]) -> Mac {
        Mac(b.iter().map(|x| format!("{x:02X}")).collect())
    }

    /// Canonical colon-separated form, for display.
    pub fn to_display(&self) -> String {
        self.0
            .as_bytes()
            .chunks(2)
            .map(|c| std::str::from_utf8(c).unwrap_or("??"))
            .collect::<Vec<_>>()
            .join(":")
    }

    pub fn as_hex(&self) -> &str {
        &self.0
    }
}

/// Anything that can answer "what MAC is at this IPv4 address?".
///
/// A trait so the map's identity check is testable without a network: the
/// interesting cases (mismatch, unresolvable, blank inventory MAC) are
/// precisely the ones that are miserable to reproduce against real hardware.
pub trait ArpTable {
    fn mac_of(&self, ipv4: &str) -> Option<Mac>;
}

/// Live lookup via `SendARP`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemArp;

impl ArpTable for SystemArp {
    fn mac_of(&self, ipv4: &str) -> Option<Mac> {
        lookup(ipv4)
    }
}

/// Resolve `ipv4` to a MAC on the local segment.
///
/// `None` for anything unresolvable: a malformed address, an off-subnet host,
/// or an ARP that simply gets no answer. All three mean the same thing to the
/// caller — no identity evidence — so they are not distinguished.
#[cfg(windows)]
pub fn lookup(ipv4: &str) -> Option<Mac> {
    let addr = parse_ipv4_be(ipv4)?;
    let mut mac = [0u8; 8]; // SendARP can report up to 8; Ethernet uses 6
    let mut len: u32 = mac.len() as u32;
    // SrcIP = 0 lets the stack pick the outgoing interface.
    let rc = unsafe { SendARP(addr, 0, mac.as_mut_ptr().cast(), &mut len) };
    if rc != 0 || len < 6 {
        return None;
    }
    let m = Mac::from_bytes(&mac[..6]);
    // An all-zero reply means "no entry" on some stacks rather than an error.
    if m.as_hex().chars().all(|c| c == '0') {
        return None;
    }
    Some(m)
}

#[cfg(not(windows))]
pub fn lookup(_ipv4: &str) -> Option<Mac> {
    None
}

/// Dotted quad to the network-byte-order `IPAddr` `SendARP` expects.
fn parse_ipv4_be(s: &str) -> Option<u32> {
    let mut octets = [0u8; 4];
    let mut n = 0;
    for part in s.trim().split('.') {
        if n == 4 || part.is_empty() || part.len() > 3 {
            return None;
        }
        octets[n] = part.parse().ok()?;
        n += 1;
    }
    if n != 4 {
        return None;
    }
    // Network byte order: first octet in the low byte on little-endian x86.
    Some(u32::from_le_bytes(octets))
}

#[cfg(windows)]
#[link(name = "iphlpapi")]
extern "system" {
    /// `ULONG SendARP(IPAddr DestIP, IPAddr SrcIP, PVOID pMacAddr, PULONG PhyAddrLen)`
    fn SendARP(dest_ip: u32, src_ip: u32, mac: *mut core::ffi::c_void, len: *mut u32) -> u32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_spelling_people_use() {
        let want = "AC84C67552DE";
        for s in [
            "AC:84:C6:75:52:DE",
            "ac:84:c6:75:52:de",
            "AC-84-C6-75-52-DE",
            "ac84c67552de",
            "AC 84 C6 75 52 DE",
        ] {
            assert_eq!(Mac::parse(s).unwrap().as_hex(), want, "{s}");
        }
    }

    #[test]
    fn rejects_blank_and_junk() {
        // The inventory's mac column is blank for many rows; that is ordinary.
        for s in ["", "   ", "n/a", "AC:84:C6:75:52", "AC:84:C6:75:52:DE:FF"] {
            assert!(Mac::parse(s).is_none(), "{s} should not parse");
        }
    }

    #[test]
    fn display_round_trips() {
        let m = Mac::parse("ac84c67552de").unwrap();
        assert_eq!(m.to_display(), "AC:84:C6:75:52:DE");
    }

    #[test]
    fn different_spellings_compare_equal() {
        assert_eq!(
            Mac::parse("AC:84:C6:75:52:DE"),
            Mac::parse("ac-84-c6-75-52-de")
        );
        assert_ne!(
            Mac::parse("AC:84:C6:75:52:DE"),
            Mac::parse("00:11:22:33:44:55")
        );
    }

    #[test]
    fn ipv4_parses_to_network_order() {
        // 192.168.0.1 -> octets in ascending byte positions on little-endian.
        assert_eq!(parse_ipv4_be("192.168.0.1"), Some(0x0100_A8C0));
        assert_eq!(parse_ipv4_be("1.2.3.4"), Some(0x0403_0201));
    }

    /// Live check against this machine's default gateway. Ignored by default —
    /// it needs a real network and a real neighbour, so it is a hand-run
    /// smoke test rather than something CI can assert on:
    /// `cargo test -p pingy-core -- --ignored --nocapture arp_live`
    #[test]
    #[ignore]
    fn arp_live_resolves_the_default_gateway() {
        let gw = crate::util::local_host::describe()
            .gateway
            .expect("no default gateway on this machine");
        let mac = lookup(&gw);
        println!("gateway {gw} -> {mac:?}");
        assert!(mac.is_some(), "SendARP failed for the default gateway {gw}");
    }

    #[test]
    fn ipv4_rejects_junk() {
        for s in [
            "",
            "192.168.0",
            "192.168.0.256",
            "DHCP (VLAN 210)",
            "a.b.c.d",
        ] {
            assert_eq!(parse_ipv4_be(s), None, "{s}");
        }
    }
}
