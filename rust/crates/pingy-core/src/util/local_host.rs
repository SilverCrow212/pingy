//! Local machine identity — Rust port of C# `Pingy.Core.Util.LocalHost`.
//!
//! Reads the device name, primary IPv4, its subnet prefix, the default
//! gateway, and the adapter name. Air-gap safe: enumerates local NIC
//! configuration only — sends no traffic and does no internet DNS. The Agent
//! will reuse this when stamping HTTPS uploads with their origin.
//!
//! The C# side leans on `NetworkInterface.GetAllNetworkInterfaces()`; here we
//! call `GetAdaptersAddresses` (iphlpapi) directly — the API .NET wraps — with
//! hand-rolled FFI for the same reason as `probing::icmp`: current windows-*
//! crates need `dlltool` on windows-gnu, and `libiphlpapi.a`/`libkernel32.a`
//! ship with the toolchain. Zero new vendored dependencies.
//!
//! Parity notes vs `LocalHost.cs`:
//! - Prefers the interface that has an IPv4 default gateway (the real LAN
//!   NIC) over virtual/host-only/VPN adapters; original adapter order is
//!   otherwise preserved (C# `OrderByDescending` is a stable sort).
//! - Skips loopback and tunnel interfaces and non-Up interfaces.
//! - Falls back to resolving the local hostname when NIC enumeration fails
//!   or yields no usable IPv4 (C# used `Dns.GetHostName()`; we resolve the
//!   computer name — same address set in practice).

use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};

/// Identity and LAN attachment of this machine (C# `LocalHostInfo` record).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalHostInfo {
    /// Windows computer name (e.g. "DESKTOP-A1B2C3").
    pub device_name: String,
    /// Primary IPv4 as text; `None` when the host has no usable IPv4.
    pub ipv4: Option<String>,
    /// On-link prefix length; 0 when unknown (DNS fallback path).
    pub prefix_length: u8,
    /// IPv4 default gateway of the chosen adapter, if any.
    pub gateway: Option<String>,
    /// Friendly adapter name (e.g. "Ethernet"); `None` on the fallback path.
    pub adapter_name: Option<String>,
}

impl LocalHostInfo {
    /// IPv4 with its CIDR suffix (e.g. "192.168.17.217/24"); plain IPv4 when
    /// the prefix is unknown; `None` when the host has no usable IPv4.
    pub fn cidr(&self) -> Option<String> {
        let ip = self.ipv4.as_ref()?;
        Some(if (1..=32).contains(&self.prefix_length) {
            format!("{ip}/{}", self.prefix_length)
        } else {
            ip.clone()
        })
    }
}

// --- Win32 FFI (iphlpapi.dll + kernel32.dll) --------------------------------

/// `SOCKET_ADDRESS` — pointer + length, 16 bytes on x64 with padding.
#[repr(C)]
struct SocketAddress {
    lp_sockaddr: *const u8,
    i_sockaddr_length: i32,
}

/// `SOCKADDR_IN` (IPv4 only — we pass `AF_INET` to the API).
#[repr(C)]
struct SockaddrIn {
    sin_family: u16,
    sin_port: u16,
    sin_addr: [u8; 4],
    sin_zero: [u8; 8],
}

/// `IP_ADAPTER_UNICAST_ADDRESS_LH`.
#[repr(C)]
struct IpAdapterUnicastAddress {
    length_flags: u64, // union { Alignment; { Length, Flags } }
    next: *const IpAdapterUnicastAddress,
    address: SocketAddress,
    prefix_origin: u32,
    suffix_origin: u32,
    dad_state: u32,
    valid_lifetime: u32,
    preferred_lifetime: u32,
    lease_lifetime: u32,
    /// The CIDR prefix (.NET `UnicastIPAddressInformation.PrefixLength`).
    on_link_prefix_length: u8,
}

/// `IP_ADAPTER_GATEWAY_ADDRESS_LH`.
#[repr(C)]
struct IpAdapterGatewayAddress {
    length_reserved: u64,
    next: *const IpAdapterGatewayAddress,
    address: SocketAddress,
}

/// `IP_ADAPTER_ADDRESSES_LH`, truncated after `FirstGatewayAddress` — the API
/// fills the full struct inside the caller-supplied buffer; we only declare
/// (and therefore only read) the fields up to the last one we use. Offsets
/// verified against the x64 layout.
#[repr(C)]
struct IpAdapterAddresses {
    length_if_index: u64, // union { Alignment; { Length, IfIndex } }
    next: *const IpAdapterAddresses,
    adapter_name: *const i8,
    first_unicast_address: *const IpAdapterUnicastAddress,
    first_anycast_address: *const core::ffi::c_void,
    first_multicast_address: *const core::ffi::c_void,
    first_dns_server_address: *const core::ffi::c_void,
    dns_suffix: *const u16,
    description: *const u16,
    friendly_name: *const u16,
    physical_address: [u8; 8],
    physical_address_length: u32,
    flags: u32,
    mtu: u32,
    if_type: u32,
    oper_status: u32,
    ipv6_if_index: u32,
    zone_indices: [u32; 16],
    first_prefix: *const core::ffi::c_void,
    transmit_link_speed: u64,
    receive_link_speed: u64,
    first_wins_server_address: *const core::ffi::c_void,
    first_gateway_address: *const IpAdapterGatewayAddress,
}

#[link(name = "iphlpapi")]
extern "system" {
    fn GetAdaptersAddresses(
        family: u32,
        flags: u32,
        reserved: *mut core::ffi::c_void,
        adapter_addresses: *mut u8,
        size_pointer: *mut u32,
    ) -> u32;
    fn NotifyAddrChange(handle: *mut isize, overlapped: *mut core::ffi::c_void) -> u32;
}

/// Block the calling thread until the local IPv4 address table changes — the
/// C# widget's `NetworkChange.NetworkAddressChanged` trigger for refreshing
/// the "this device" identity readout. Returns `false` on error, in which
/// case the caller should back off rather than spin.
pub fn wait_for_address_change() -> bool {
    // Both arguments null = synchronous mode: the call parks in the kernel
    // until an address is added/removed, then returns NO_ERROR.
    unsafe { NotifyAddrChange(std::ptr::null_mut(), std::ptr::null_mut()) == 0 }
}

#[link(name = "kernel32")]
extern "system" {
    fn GetComputerNameW(buffer: *mut u16, size: *mut u32) -> i32;
}

const AF_INET: u16 = 2;
const IF_OPER_STATUS_UP: u32 = 1;
const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24; // C# NetworkInterfaceType.Loopback
const IF_TYPE_TUNNEL: u32 = 131; // C# NetworkInterfaceType.Tunnel
const ERROR_SUCCESS: u32 = 0;
const ERROR_BUFFER_OVERFLOW: u32 = 111;

// Gateways are the one extra we need; anycast/multicast/DNS lists are skipped.
const GAA_FLAGS: u32 = 0x2 /* SKIP_ANYCAST */ | 0x4 /* SKIP_MULTICAST */
    | 0x8 /* SKIP_DNS_SERVER */ | 0x80 /* INCLUDE_GATEWAYS */;

// --- Public API ---------------------------------------------------------------

/// Windows computer name (C# `Environment.MachineName`).
pub fn device_name() -> String {
    let mut buf = [0u16; 256];
    let mut size = buf.len() as u32;
    // SAFETY: buf outlives the call and size tells the API its capacity; on
    // success size is rewritten to the name length (without the NUL).
    let ok = unsafe { GetComputerNameW(buf.as_mut_ptr(), &mut size) };
    if ok != 0 {
        String::from_utf16_lossy(&buf[..size as usize])
    } else {
        std::env::var("COMPUTERNAME").unwrap_or_default()
    }
}

/// Best-effort snapshot of the machine's identity and LAN attachment
/// (C# `LocalHost.Describe`). Never panics — degrades to a DNS-resolved
/// address, then to a name-only record.
pub fn describe() -> LocalHostInfo {
    if let Some(info) = describe_via_adapters() {
        return info;
    }

    // NIC enumeration failed or found no usable IPv4 — resolve our own name,
    // like the C# `Dns.GetHostAddresses(Dns.GetHostName())` fallback.
    let name = device_name();
    let dns_ip = (name.as_str(), 0u16)
        .to_socket_addrs()
        .ok()
        .and_then(|addrs| {
            addrs
                .filter_map(|a| match a.ip() {
                    IpAddr::V4(v4) if !v4.is_loopback() => Some(v4),
                    _ => None,
                })
                .next()
        });

    LocalHostInfo {
        device_name: name,
        ipv4: dns_ip.map(|ip| ip.to_string()),
        prefix_length: 0,
        gateway: None,
        adapter_name: None,
    }
}

// --- Adapter enumeration -----------------------------------------------------

/// One live, non-loopback, non-tunnel adapter that the walk found.
struct Candidate {
    name: Option<String>,
    ipv4: Ipv4Addr,
    prefix_length: u8,
    has_v4_gateway: bool,
    gateway: Option<String>,
}

fn describe_via_adapters() -> Option<LocalHostInfo> {
    let candidates = enumerate_candidates()?;

    // C# sorts live NICs by has-gateway descending (stable), then returns the
    // first with a non-loopback IPv4. Candidates without an IPv4 were already
    // dropped during the walk (the C# loop `continue`s past them).
    let pick = candidates
        .iter()
        .find(|c| c.has_v4_gateway)
        .or_else(|| candidates.first())?;

    Some(LocalHostInfo {
        device_name: device_name(),
        ipv4: Some(pick.ipv4.to_string()),
        prefix_length: pick.prefix_length,
        gateway: pick.gateway.clone(),
        adapter_name: pick.name.clone(),
    })
}

fn enumerate_candidates() -> Option<Vec<Candidate>> {
    // MSDN-recommended starting size; grow on ERROR_BUFFER_OVERFLOW. A u64
    // backing store keeps the buffer 8-aligned for the structs inside.
    let mut size: u32 = 16 * 1024;
    for _ in 0..4 {
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let mut len = size;
        // SAFETY: buf holds at least `len` bytes and outlives the call.
        let ret = unsafe {
            GetAdaptersAddresses(
                AF_INET as u32,
                GAA_FLAGS,
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut u8,
                &mut len,
            )
        };
        match ret {
            // SAFETY: on success the buffer holds a linked list of
            // IP_ADAPTER_ADDRESSES starting at offset 0 (walked while
            // `buf` is still alive).
            ERROR_SUCCESS => {
                return Some(unsafe { walk(buf.as_ptr() as *const IpAdapterAddresses) })
            }
            ERROR_BUFFER_OVERFLOW => size = len,
            _ => return None,
        }
    }
    None
}

/// Walk the adapter list, keeping Up, non-loopback, non-tunnel adapters that
/// carry a non-loopback IPv4 (the C# filter + per-NIC address pick).
unsafe fn walk(mut node: *const IpAdapterAddresses) -> Vec<Candidate> {
    let mut out = Vec::new();
    while !node.is_null() {
        let a = std::ptr::read_unaligned(node);
        node = a.next;

        if a.oper_status != IF_OPER_STATUS_UP
            || a.if_type == IF_TYPE_SOFTWARE_LOOPBACK
            || a.if_type == IF_TYPE_TUNNEL
        {
            continue;
        }

        // First non-loopback IPv4 unicast address (C# FirstOrDefault).
        let mut unicast = a.first_unicast_address;
        let mut ipv4: Option<(Ipv4Addr, u8)> = None;
        while !unicast.is_null() {
            let u = std::ptr::read_unaligned(unicast);
            unicast = u.next;
            if let Some(ip) = sockaddr_v4(u.address.lp_sockaddr) {
                if !ip.is_loopback() {
                    ipv4 = Some((ip, u.on_link_prefix_length));
                    break;
                }
            }
        }
        let Some((ip, prefix)) = ipv4 else { continue };

        // Gateway presence drives the sort; the reported gateway additionally
        // excludes 0.0.0.0 (C# `!g.Address.Equals(IPAddress.Any)`).
        let mut gw_node = a.first_gateway_address;
        let mut has_v4_gateway = false;
        let mut gateway: Option<String> = None;
        while !gw_node.is_null() {
            let g = std::ptr::read_unaligned(gw_node);
            gw_node = g.next;
            if let Some(gw) = sockaddr_v4(g.address.lp_sockaddr) {
                has_v4_gateway = true;
                if gateway.is_none() && !gw.is_unspecified() {
                    gateway = Some(gw.to_string());
                }
            }
        }

        out.push(Candidate {
            name: pwstr_to_string(a.friendly_name),
            ipv4: ip,
            prefix_length: prefix,
            has_v4_gateway,
            gateway,
        });
    }
    out
}

/// Read an IPv4 out of a `SOCKADDR*`, `None` for null or non-AF_INET.
unsafe fn sockaddr_v4(sa: *const u8) -> Option<Ipv4Addr> {
    if sa.is_null() {
        return None;
    }
    let sin = std::ptr::read_unaligned(sa as *const SockaddrIn);
    (sin.sin_family == AF_INET).then(|| Ipv4Addr::from(sin.sin_addr))
}

/// NUL-terminated UTF-16 → String, `None` for null.
unsafe fn pwstr_to_string(p: *const u16) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let mut len = 0usize;
    while *p.add(len) != 0 {
        len += 1;
    }
    Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, len)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(ipv4: Option<&str>, prefix: u8) -> LocalHostInfo {
        LocalHostInfo {
            device_name: "TEST".into(),
            ipv4: ipv4.map(str::to_string),
            prefix_length: prefix,
            gateway: None,
            adapter_name: None,
        }
    }

    #[test]
    fn cidr_formats_like_csharp() {
        // prefix in 1..=32 -> "ip/len"; unknown prefix -> plain ip; no ip -> None.
        assert_eq!(
            info(Some("192.168.17.217"), 24).cidr().as_deref(),
            Some("192.168.17.217/24")
        );
        assert_eq!(
            info(Some("10.0.0.5"), 32).cidr().as_deref(),
            Some("10.0.0.5/32")
        );
        assert_eq!(
            info(Some("10.0.0.5"), 0).cidr().as_deref(),
            Some("10.0.0.5")
        );
        assert_eq!(
            info(Some("10.0.0.5"), 33).cidr().as_deref(),
            Some("10.0.0.5")
        );
        assert_eq!(info(None, 24).cidr(), None);
    }

    #[test]
    fn ffi_struct_offsets_match_the_x64_headers() {
        use std::mem::{offset_of, size_of};
        // IP_ADAPTER_ADDRESSES_LH (truncated) — offsets from the Win SDK x64.
        assert_eq!(offset_of!(IpAdapterAddresses, next), 8);
        assert_eq!(offset_of!(IpAdapterAddresses, first_unicast_address), 24);
        assert_eq!(offset_of!(IpAdapterAddresses, friendly_name), 72);
        assert_eq!(offset_of!(IpAdapterAddresses, if_type), 100);
        assert_eq!(offset_of!(IpAdapterAddresses, oper_status), 104);
        assert_eq!(offset_of!(IpAdapterAddresses, first_gateway_address), 208);
        assert_eq!(size_of::<IpAdapterAddresses>(), 216);
        // IP_ADAPTER_UNICAST_ADDRESS_LH.
        assert_eq!(offset_of!(IpAdapterUnicastAddress, address), 16);
        assert_eq!(
            offset_of!(IpAdapterUnicastAddress, on_link_prefix_length),
            56
        );
        // IP_ADAPTER_GATEWAY_ADDRESS_LH + SOCKET_ADDRESS.
        assert_eq!(offset_of!(IpAdapterGatewayAddress, address), 16);
        assert_eq!(size_of::<SocketAddress>(), 16);
    }

    #[test]
    fn device_name_is_nonempty() {
        assert!(!device_name().is_empty());
    }

    #[test]
    fn describe_never_panics_and_is_coherent() {
        let d = describe();
        assert!(!d.device_name.is_empty());
        if let Some(ip) = &d.ipv4 {
            let parsed: Ipv4Addr = ip.parse().expect("ipv4 field must parse");
            assert!(!parsed.is_loopback());
            assert!(d.prefix_length <= 32);
        }
        if let Some(gw) = &d.gateway {
            let parsed: Ipv4Addr = gw.parse().expect("gateway must parse");
            assert!(!parsed.is_unspecified());
        }
        // An adapter-path result must carry the address it was picked for.
        if d.adapter_name.is_some() {
            assert!(d.ipv4.is_some());
        }
    }
}
