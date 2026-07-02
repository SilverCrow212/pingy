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
//! - IPv6 (`Icmp6SendEcho2`) is not wired up yet: v6 literals report
//!   `"Ipv6NotSupported"`. Tracked as Phase 1 follow-up.
//!
//! The call is blocking; async callers (the probe fan-out loop) should wrap
//! it in `spawn_blocking` when the tokio runtime lands in Phase 3.

use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};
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

#[link(name = "iphlpapi")]
extern "system" {
    fn IcmpCreateFile() -> isize;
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
}

const INVALID_HANDLE_VALUE: isize = -1;
const IP_FLAG_DF: u8 = 0x02; // DontFragment — matches C# PingOptions
const PAYLOAD_LEN: usize = 32; // matches C# `new byte[32]`
const TTL: u8 = 128; // .NET PingOptions default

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
        other => return format!("IcmpError{other}"),
    }
    .to_string()
}

/// RAII wrapper so the ICMP handle is closed on every exit path.
struct IcmpHandle(isize);

impl IcmpHandle {
    fn open() -> Option<Self> {
        // SAFETY: no preconditions; returns INVALID_HANDLE_VALUE on failure.
        let h = unsafe { IcmpCreateFile() };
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

        let dest = match Self::resolve_v4(&host) {
            Ok(addr) => addr,
            Err(status) => return Self::fail(target, status),
        };

        let Some(handle) = IcmpHandle::open() else {
            return Self::fail(target, "IcmpOpenFailed");
        };

        let payload = [0u8; PAYLOAD_LEN];
        let options = IpOptionInformation {
            ttl: TTL,
            tos: 0,
            flags: IP_FLAG_DF,
            options_size: 0,
            options_data: std::ptr::null_mut(),
        };

        // Docs: reply buffer must hold one ICMP_ECHO_REPLY + payload + 8 bytes
        // for an ICMP error message; pad generously.
        let mut reply_buf = vec![0u8; std::mem::size_of::<IcmpEchoReply>() + PAYLOAD_LEN + 8 + 64];
        let timeout_ms = timeout.as_millis().clamp(1, u32::MAX as u128) as u32;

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
            let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32;
            return Self::fail(target, &ip_status_name(code));
        }

        // SAFETY: replies >= 1 guarantees the buffer starts with a valid
        // ICMP_ECHO_REPLY; read_unaligned because Vec<u8> guarantees no
        // particular alignment for the struct view.
        let reply = unsafe { std::ptr::read_unaligned(reply_buf.as_ptr() as *const IcmpEchoReply) };

        let success = reply.status == 0;
        PingResult {
            target_id: target.id.clone(),
            success,
            rtt_ms: success.then_some(reply.round_trip_time as f64),
            status: ip_status_name(reply.status),
            at: SystemTime::now(),
        }
    }

    /// Resolve to an IPv4 address. `to_socket_addrs` parses numeric literals
    /// without touching DNS, then falls back to the system resolver.
    fn resolve_v4(host: &str) -> Result<Ipv4Addr, &'static str> {
        if let Ok(ip) = host.parse::<IpAddr>() {
            return match ip {
                IpAddr::V4(v4) => Ok(v4),
                IpAddr::V6(_) => Err("Ipv6NotSupported"),
            };
        }
        match (host, 0u16).to_socket_addrs() {
            Ok(addrs) => addrs
                .filter_map(|a| match a.ip() {
                    IpAddr::V4(v4) => Some(v4),
                    IpAddr::V6(_) => None,
                })
                .next()
                .ok_or("DnsFailure"),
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
    fn ipv6_literal_reports_not_supported_yet() {
        let r = Pinger::new().ping(&target("::1"), Duration::from_millis(100));
        assert!(!r.success);
        assert_eq!(r.status, "Ipv6NotSupported");
    }
}
