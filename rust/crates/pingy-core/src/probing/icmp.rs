//! ICMP echo probe — Rust port of C# `Pinger` (which wraps
//! `System.Net.NetworkInformation.Ping`).
//!
//! Calls `IcmpSendEcho` from `iphlpapi.dll` directly — the same Win32 API the
//! .NET `Ping` class uses under the hood — so no raw sockets and **no admin
//! rights** are required. The FFI is hand-rolled (3 functions, 2 structs)
//! instead of pulling in `windows-sys`: current windows-* crates link via
//! raw-dylib, which needs `dlltool` on windows-gnu, and the import lib
//! (`libiphlpapi.a`) already ships with the Rust GNU toolchain. Zero new
//! vendored dependencies (air-gap, plan §5).
//!
//! Parity notes vs C# `Pinger.cs`:
//! - 32-byte zero payload, DontFragment set, TTL 128 (the .NET defaults).
//! - `status` strings use the .NET `IPStatus` enum names ("Success",
//!   "TimedOut", "DestinationHostUnreachable", …) — the UI displays them.
//! - One deliberate divergence: an unresolvable hostname reports
//!   `"DnsFailure"` (consistent with `TcpPortProbe`'s vocabulary) instead of
//!   C#'s leaked exception name `"PingException"`.
//! - IPv6 goes through `Icmp6SendEcho2` (the API .NET `Ping` uses for v6),
//!   same non-admin story. Hostnames resolving to both families prefer IPv4
//!   (the existing v4-only behavior); v6 is used for v6 literals and
//!   v6-only hosts.
//!
//! The call is blocking; async callers (the probe fan-out loop) should wrap
//! it in `spawn_blocking` when the tokio runtime lands in Phase 3.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::time::{Duration, SystemTime};

use crate::models::{PingResult, Target};
use crate::util::host_normalizer;

// --- Win32 FFI (iphlpapi.dll) ---------------------------------------------

#[repr(C)]
struct IpOptionInformation {
    ttl: u8,
    tos: u8,
    flags: u8,
    options_size: u8,
    options_data: *mut u8,
}

/// `ICMP_ECHO_REPLY` (32-bit `IPAddr` variant used by `IcmpSendEcho`).
#[repr(C)]
struct IcmpEchoReply {
    address: u32,
    status: u32,
    round_trip_time: u32,
    data_size: u16,
    reserved: u16,
    data: *mut core::ffi::c_void,
    options: IpOptionInformation,
}

/// `IPV6_ADDRESS_EX` — **packed**: ipexport.h wraps it in `pshpack1.h`, so it
/// is 26 bytes with no padding (.NET's interop mirrors this with `Pack = 1`).
#[repr(C, packed(1))]
struct Ipv6AddressEx {
    sin6_port: u16,
    sin6_flowinfo: u32,
    sin6_addr: [u8; 16],
    sin6_scope_id: u32,
}

/// `ICMPV6_ECHO_REPLY_LH` — itself *not* packed, so `status` lands at
/// offset 28 (26 rounded up to the u32 alignment).
#[repr(C)]
struct Icmpv6EchoReply {
    address: Ipv6AddressEx,
    status: u32,
    round_trip_time: u32,
}

/// `SOCKADDR_IN6` for the source/destination of `Icmp6SendEcho2`.
#[repr(C)]
struct SockaddrIn6 {
    sin6_family: u16,
    sin6_port: u16,
    sin6_flowinfo: u32,
    sin6_addr: [u8; 16],
    sin6_scope_id: u32,
}

#[link(name = "iphlpapi")]
extern "system" {
    fn IcmpCreateFile() -> isize;
    fn Icmp6CreateFile() -> isize;
    fn IcmpCloseHandle(handle: isize) -> i32;
    #[allow(clippy::too_many_arguments)]
    fn IcmpSendEcho(
        handle: isize,
        destination: u32, // IPAddr, network byte order
        request_data: *const u8,
        request_size: u16,
        request_options: *const IpOptionInformation,
        reply_buffer: *mut u8,
        reply_size: u32,
        timeout_ms: u32,
    ) -> u32;
    #[allow(clippy::too_many_arguments)]
    fn Icmp6SendEcho2(
        handle: isize,
        event: *mut core::ffi::c_void,
        apc_routine: *mut core::ffi::c_void,
        apc_context: *mut core::ffi::c_void,
        source_address: *const SockaddrIn6,
        destination_address: *const SockaddrIn6,
        request_data: *const u8,
        request_size: u16,
        request_options: *const IpOptionInformation,
        reply_buffer: *mut u8,
        reply_size: u32,
        timeout_ms: u32,
    ) -> u32;
}

const INVALID_HANDLE_VALUE: isize = -1;
const AF_INET6: u16 = 23;
const IP_FLAG_DF: u8 = 0x02; // DontFragment — matches C# PingOptions
const PAYLOAD_LEN: usize = 32; // matches C# `new byte[32]`
const TTL: u8 = 128; // .NET PingOptions default

/// Our sentinel (not a Win32 code) for "IcmpCreateFile itself failed".
const IP_STATUS_OPEN_FAILED: u32 = u32::MAX;

/// A resolved ping destination; v6 carries the scope id for link-local.
enum Dest {
    V4(Ipv4Addr),
    V6(Ipv6Addr, u32),
}

/// Map Win32 `IP_STATUS` codes to the .NET `IPStatus` enum names the C# UI
/// displayed (`reply.Status.ToString()`), so downstream display keys match.
fn ip_status_name(code: u32) -> String {
    match code {
        0 => "Success",
        11002 => "DestinationNetworkUnreachable",
        11003 => "DestinationHostUnreachable",
        11004 => "DestinationProtocolUnreachable",
        11005 => "DestinationPortUnreachable",
        11006 => "NoResources",
        11007 => "BadOption",
        11008 => "HardwareError",
        11009 => "PacketTooBig",
        11010 => "TimedOut",
        11012 => "BadRoute",
        11013 => "TtlExpired",
        11014 => "TtlReassemblyTimeExceeded",
        11015 => "ParameterProblem",
        11016 => "SourceQuench",
        11018 => "BadDestination",
        11040 => "DestinationUnreachable",
        11041 => "TimeExceeded",
        11042 => "BadHeader",
        11043 => "UnrecognizedNextHeader",
        11044 => "IcmpError",
        11045 => "DestinationScopeMismatch",
        IP_STATUS_OPEN_FAILED => "IcmpOpenFailed",
        other => return format!("IcmpError{other}"),
    }
    .to_string()
}

/// RAII wrapper so the ICMP handle is closed on every exit path.
struct IcmpHandle(isize);

impl IcmpHandle {
    fn open_v4() -> Option<Self> {
        // SAFETY: no preconditions; returns INVALID_HANDLE_VALUE on failure.
        let h = unsafe { IcmpCreateFile() };
        (h != INVALID_HANDLE_VALUE).then_some(Self(h))
    }

    fn open_v6() -> Option<Self> {
        // SAFETY: no preconditions; returns INVALID_HANDLE_VALUE on failure.
        let h = unsafe { Icmp6CreateFile() };
        (h != INVALID_HANDLE_VALUE).then_some(Self(h))
    }
}

impl Drop for IcmpHandle {
    fn drop(&mut self) {
        // SAFETY: handle came from IcmpCreateFile and is closed exactly once.
        unsafe { IcmpCloseHandle(self.0) };
    }
}

// --- Public probe -----------------------------------------------------------

/// ICMP echo prober (C# `Pinger : IPinger`).
#[derive(Debug, Default)]
pub struct Pinger;

impl Pinger {
    pub fn new() -> Self {
        Self
    }

    /// Ping the target once. Mirrors C# `Pinger.PingAsync`: never panics on
    /// probe failure — errors come back as `{ success: false, status }`.
    pub fn ping(&self, target: &Target, timeout: Duration) -> PingResult {
        let host = host_normalizer::normalize(&target.host);
        if host.is_empty() {
            return Self::fail(target, "InvalidHost");
        }

        let dest = match Self::resolve(&host) {
            Ok(addr) => addr,
            Err(status) => return Self::fail(target, status),
        };

        let timeout_ms = timeout.as_millis().clamp(1, u32::MAX as u128) as u32;
        let (status, rtt) = match dest {
            Dest::V4(v4) => Self::send_v4(v4, timeout_ms),
            Dest::V6(v6, scope) => Self::send_v6(v6, scope, timeout_ms),
        };

        let success = status == 0;
        PingResult {
            target_id: target.id.clone(),
            success,
            rtt_ms: success.then_some(rtt as f64),
            status: ip_status_name(status),
            at: SystemTime::now(),
        }
    }

    /// One `IcmpSendEcho` round trip → (IP_STATUS code, RTT ms).
    fn send_v4(dest: Ipv4Addr, timeout_ms: u32) -> (u32, u32) {
        let Some(handle) = IcmpHandle::open_v4() else {
            return (IP_STATUS_OPEN_FAILED, 0);
        };

        let payload = [0u8; PAYLOAD_LEN];
        let options = Self::options();

        // Docs: reply buffer must hold one ICMP_ECHO_REPLY + payload + 8 bytes
        // for an ICMP error message; pad generously.
        let mut reply_buf = vec![0u8; std::mem::size_of::<IcmpEchoReply>() + PAYLOAD_LEN + 8 + 64];

        // IPAddr is a ULONG in network byte order: the octets laid out as-is.
        let dest_ne = u32::from_ne_bytes(dest.octets());

        // SAFETY: handle is live (RAII guard), payload/options/reply_buf all
        // outlive the call, and reply_size matches the buffer we pass.
        let replies = unsafe {
            IcmpSendEcho(
                handle.0,
                dest_ne,
                payload.as_ptr(),
                PAYLOAD_LEN as u16,
                &options,
                reply_buf.as_mut_ptr(),
                reply_buf.len() as u32,
                timeout_ms,
            )
        };

        if replies == 0 {
            // Failure surfaced via last-error; timeouts land here as 11010.
            return (Self::last_ip_status(), 0);
        }

        // SAFETY: replies >= 1 guarantees the buffer starts with a valid
        // ICMP_ECHO_REPLY; read_unaligned because Vec<u8> guarantees no
        // particular alignment for the struct view.
        let reply = unsafe { std::ptr::read_unaligned(reply_buf.as_ptr() as *const IcmpEchoReply) };
        (reply.status, reply.round_trip_time)
    }

    /// One `Icmp6SendEcho2` round trip → (IP_STATUS code, RTT ms). Source is
    /// the unspecified `::` (kernel picks the egress address — same as .NET).
    fn send_v6(dest: Ipv6Addr, scope_id: u32, timeout_ms: u32) -> (u32, u32) {
        let Some(handle) = IcmpHandle::open_v6() else {
            return (IP_STATUS_OPEN_FAILED, 0);
        };

        let payload = [0u8; PAYLOAD_LEN];
        let options = Self::options();

        let source = SockaddrIn6 {
            sin6_family: AF_INET6,
            sin6_port: 0,
            sin6_flowinfo: 0,
            sin6_addr: Ipv6Addr::UNSPECIFIED.octets(),
            sin6_scope_id: 0,
        };
        let destination = SockaddrIn6 {
            sin6_family: AF_INET6,
            sin6_port: 0,
            sin6_flowinfo: 0,
            sin6_addr: dest.octets(),
            sin6_scope_id: scope_id,
        };

        let mut reply_buf =
            vec![0u8; std::mem::size_of::<Icmpv6EchoReply>() + PAYLOAD_LEN + 8 + 64];

        // SAFETY: handle is live (RAII guard); source/destination/payload/
        // options/reply_buf all outlive the synchronous call (event and APC
        // are null, so the API blocks); reply_size matches the buffer.
        let replies = unsafe {
            Icmp6SendEcho2(
                handle.0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &source,
                &destination,
                payload.as_ptr(),
                PAYLOAD_LEN as u16,
                &options,
                reply_buf.as_mut_ptr(),
                reply_buf.len() as u32,
                timeout_ms,
            )
        };

        if replies == 0 {
            return (Self::last_ip_status(), 0);
        }

        // SAFETY: replies >= 1 guarantees a valid ICMPV6_ECHO_REPLY at the
        // start of the buffer; read_unaligned for the same reason as v4.
        let reply =
            unsafe { std::ptr::read_unaligned(reply_buf.as_ptr() as *const Icmpv6EchoReply) };
        (reply.status, reply.round_trip_time)
    }

    fn options() -> IpOptionInformation {
        IpOptionInformation {
            ttl: TTL,
            tos: 0,
            flags: IP_FLAG_DF,
            options_size: 0,
            options_data: std::ptr::null_mut(),
        }
    }

    fn last_ip_status() -> u32 {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32
    }

    /// Resolve to a pingable address, IPv4 preferred for hostnames (the
    /// pre-v6 behavior); literals keep their family. `to_socket_addrs`
    /// parses numeric literals — including scoped v6 like `fe80::1%3` —
    /// before falling back to the system resolver.
    fn resolve(host: &str) -> Result<Dest, &'static str> {
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(match ip {
                IpAddr::V4(v4) => Dest::V4(v4),
                IpAddr::V6(v6) => Dest::V6(v6, 0),
            });
        }
        match (host, 0u16).to_socket_addrs() {
            Ok(addrs) => {
                let mut v6: Option<Dest> = None;
                for addr in addrs {
                    match addr {
                        SocketAddr::V4(a) => return Ok(Dest::V4(*a.ip())),
                        SocketAddr::V6(a) => {
                            v6.get_or_insert(Dest::V6(*a.ip(), a.scope_id()));
                        }
                    }
                }
                v6.ok_or("DnsFailure")
            }
            Err(_) => Err("DnsFailure"),
        }
    }

    fn fail(target: &Target, status: &str) -> PingResult {
        PingResult {
            target_id: target.id.clone(),
            success: false,
            rtt_ms: None,
            status: status.to_string(),
            at: SystemTime::now(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(host: &str) -> Target {
        Target {
            id: "t".into(),
            host: host.into(),
            kind: "host".into(),
            label: None,
            tags: None,
            ports: None,
            owner: None,
        }
    }

    #[test]
    fn loopback_ping_succeeds() {
        let r = Pinger::new().ping(&target("127.0.0.1"), Duration::from_millis(1000));
        assert!(r.success, "status was {}", r.status);
        assert_eq!(r.status, "Success");
        assert!(r.rtt_ms.is_some());
    }

    #[test]
    fn url_input_is_normalized_before_pinging() {
        // Mirrors the C# flow: HostNormalizer runs inside the prober.
        let r = Pinger::new().ping(
            &target("http://127.0.0.1:8080/x"),
            Duration::from_millis(1000),
        );
        assert!(r.success, "status was {}", r.status);
    }

    #[test]
    fn empty_host_is_invalid() {
        let r = Pinger::new().ping(&target("   "), Duration::from_millis(100));
        assert!(!r.success);
        assert_eq!(r.status, "InvalidHost");
        assert!(r.rtt_ms.is_none());
    }

    #[test]
    fn unresolvable_host_reports_dns_failure() {
        let r = Pinger::new().ping(
            &target("definitely-not-a-real-host.invalid"),
            Duration::from_millis(500),
        );
        assert!(!r.success);
        assert_eq!(r.status, "DnsFailure");
    }

    #[test]
    fn unroutable_address_fails_within_timeout() {
        // TEST-NET-1 (RFC 5737) must never answer. Exact status varies by
        // network (TimedOut vs a gateway unreachable) — assert failure only.
        let r = Pinger::new().ping(&target("192.0.2.1"), Duration::from_millis(300));
        assert!(!r.success, "TEST-NET-1 unexpectedly answered: {}", r.status);
        assert!(r.rtt_ms.is_none());
    }

    #[test]
    fn loopback_v6_ping_succeeds() {
        let r = Pinger::new().ping(&target("::1"), Duration::from_millis(1000));
        assert!(r.success, "status was {}", r.status);
        assert_eq!(r.status, "Success");
        assert!(r.rtt_ms.is_some());
    }

    #[test]
    fn v6_reply_layout_matches_the_x64_headers() {
        use std::mem::{offset_of, size_of};
        // IPV6_ADDRESS_EX is pshpack1-packed: 26 bytes. The enclosing reply
        // is not, so status re-aligns to 28 and the whole struct is 36.
        assert_eq!(size_of::<Ipv6AddressEx>(), 26);
        assert_eq!(offset_of!(Icmpv6EchoReply, status), 28);
        assert_eq!(offset_of!(Icmpv6EchoReply, round_trip_time), 32);
        assert_eq!(size_of::<Icmpv6EchoReply>(), 36);
        assert_eq!(size_of::<SockaddrIn6>(), 28);
    }
}
