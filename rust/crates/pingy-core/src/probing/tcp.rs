//! TCP connect probe — Rust port of C# `TcpPortProbe`.
//!
//! Opens a plain TCP connection to `host:port` with a timeout and reports how
//! it went. Status vocabulary is part of the acceptance surface (the UI keys
//! off it): `"Connected"`, `"Refused"`, `"DnsFailure"`, `"Timeout"`,
//! `"Unreachable"`, `"InvalidPort"`, `"InvalidHost"`, else a
//! `SocketError{code}` fallback (C# used `SocketErrorCode.ToString()`).
//!
//! Blocking, like the ICMP probe — async callers wrap in `spawn_blocking`
//! when the tokio runtime lands (Phase 3).
//!
//! Platform note (verified, and true of the C# client too): Windows retries
//! SYNs for ~2s before concluding `WSAECONNREFUSED`, so with the widget's
//! default 1500ms probe timeout a *closed* port reports `"Timeout"`, not
//! `"Refused"` — `Refused` only appears when the timeout exceeds the retry
//! cycle. Identical behavior to .NET `ConnectAsync` under a 1.5s CTS.

use std::io;
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant, SystemTime};

use crate::models::{Target, TcpProbeResult};
use crate::util::host_normalizer;

/// TCP port prober (C# `TcpPortProbe : IPortProbe`).
#[derive(Debug, Default)]
pub struct TcpPortProbe;

impl TcpPortProbe {
    pub fn new() -> Self {
        Self
    }

    /// Probe one port once. Mirrors C# `TcpPortProbe.ProbeAsync`: failures
    /// come back as `{ connected: false, status }`, never a panic.
    ///
    /// `port` is `u16` here, so only 0 is invalid (the C# `> 65535` half of
    /// the guard is unrepresentable by construction).
    pub fn probe(&self, target: &Target, port: u16, timeout: Duration) -> TcpProbeResult {
        if port == 0 {
            return Self::fail(target, port, "InvalidPort");
        }

        let host = host_normalizer::normalize(&target.host);
        if host.is_empty() {
            return Self::fail(target, port, "InvalidHost");
        }

        // Stopwatch starts before resolution — C#'s ConnectAsync(host, port)
        // resolved DNS inside the timed span, so the reported RTT matches.
        let started = Instant::now();
        let deadline = started + timeout;

        let addrs = match (host.as_str(), port).to_socket_addrs() {
            Ok(addrs) => addrs,
            Err(_) => return Self::fail(target, port, "DnsFailure"),
        };

        // .NET tried every resolved address under one overall budget; do the
        // same — each attempt gets whatever time remains.
        let mut last_err: Option<io::Error> = None;
        let mut tried_any = false;
        for addr in addrs {
            tried_any = true;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Self::fail(target, port, "Timeout");
            }
            match TcpStream::connect_timeout(&addr, remaining) {
                Ok(_stream) => {
                    let rtt_ms = started.elapsed().as_secs_f64() * 1000.0;
                    return TcpProbeResult {
                        target_id: target.id.clone(),
                        port,
                        connected: true,
                        rtt_ms: Some(rtt_ms),
                        status: "Connected".to_string(),
                        at: SystemTime::now(),
                    };
                }
                Err(e) => last_err = Some(e),
            }
        }

        if !tried_any {
            // Resolver succeeded but returned nothing usable.
            return Self::fail(target, port, "DnsFailure");
        }

        let status = last_err
            .map(|e| Self::status_for(&e))
            .unwrap_or_else(|| "Timeout".to_string());
        Self::fail(target, port, &status)
    }

    /// io::Error → the C# SocketError-derived status strings.
    fn status_for(e: &io::Error) -> String {
        use std::io::ErrorKind;
        match e.kind() {
            ErrorKind::ConnectionRefused => "Refused".to_string(),
            ErrorKind::TimedOut => "Timeout".to_string(),
            ErrorKind::HostUnreachable | ErrorKind::NetworkUnreachable => "Unreachable".to_string(),
            _ => match e.raw_os_error() {
                // Winsock codes, for kinds std doesn't classify.
                Some(10061) => "Refused".to_string(), // WSAECONNREFUSED
                Some(10060) => "Timeout".to_string(), // WSAETIMEDOUT
                Some(10051) | Some(10065) => "Unreachable".to_string(), // NET/HOST UNREACH
                Some(11001) | Some(11002) => "DnsFailure".to_string(), // HOST_NOT_FOUND/TRY_AGAIN
                Some(code) => format!("SocketError{code}"),
                None => format!("{:?}", e.kind()),
            },
        }
    }

    fn fail(target: &Target, port: u16, status: &str) -> TcpProbeResult {
        TcpProbeResult {
            target_id: target.id.clone(),
            port,
            connected: false,
            rtt_ms: None,
            status: status.to_string(),
            at: SystemTime::now(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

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

    // Ports from C# TcpPortProbeTests, adapted.

    #[test]
    fn connects_to_listening_loopback_port() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let r = TcpPortProbe::new().probe(&target("127.0.0.1"), port, Duration::from_millis(1500));
        assert!(r.connected, "status was {}", r.status);
        assert_eq!(r.status, "Connected");
        assert!(r.rtt_ms.is_some());
    }

    #[test]
    fn refused_on_closed_loopback_port() {
        // Bind to grab a port the OS considers free, then release it.
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };

        // Windows doesn't report ConnectionRefused until its SYN-retry cycle
        // finishes (~2s), so the timeout must exceed that to observe Refused.
        // Like the C# test, accept Timeout too (defensive) — the invariant
        // that matters is that we never claim Connected.
        let r = TcpPortProbe::new().probe(&target("127.0.0.1"), port, Duration::from_millis(4000));
        assert!(!r.connected);
        assert!(
            r.status == "Refused" || r.status == "Timeout",
            "got {}",
            r.status
        );
        assert!(r.rtt_ms.is_none());
    }

    #[test]
    fn rejects_invalid_port_without_socket_call() {
        let r = TcpPortProbe::new().probe(&target("127.0.0.1"), 0, Duration::from_millis(100));
        assert!(!r.connected);
        assert_eq!(r.status, "InvalidPort");
    }

    #[test]
    fn empty_host_is_invalid() {
        let r = TcpPortProbe::new().probe(&target("  "), 80, Duration::from_millis(100));
        assert!(!r.connected);
        assert_eq!(r.status, "InvalidHost");
    }

    #[test]
    fn unresolvable_host_reports_dns_failure() {
        let r = TcpPortProbe::new().probe(
            &target("definitely-not-a-real-host.invalid"),
            80,
            Duration::from_millis(1500),
        );
        assert!(!r.connected);
        assert_eq!(r.status, "DnsFailure");
    }

    #[test]
    fn unroutable_address_times_out() {
        // TEST-NET-1 never answers; connect burns the whole budget.
        let r = TcpPortProbe::new().probe(&target("192.0.2.1"), 80, Duration::from_millis(300));
        assert!(!r.connected);
        assert!(
            r.status == "Timeout" || r.status == "Unreachable",
            "got {}",
            r.status
        );
    }
}
