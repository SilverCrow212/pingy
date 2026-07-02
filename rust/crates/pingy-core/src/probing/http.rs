//! L7 HTTP service check — Rust port of C# `HttpServiceCheck`.
//!
//! Runs only after the TCP port connects: issue a GET and assert the status
//! code. The C# original read just the response headers
//! (`ResponseHeadersRead`), never followed redirects, and compared
//! `(int)resp.StatusCode` against `expect_status ?? 200` — i.e. all it ever
//! needed was the **status line**. So plain HTTP is implemented directly over
//! `TcpStream` with a minimal request — zero dependencies.
//!
//! Status vocabulary (acceptance surface): the numeric code as text on any
//! HTTP response ("200", "500", …), `"NoCheck"`, `"InvalidHost"`,
//! `"Timeout"`, `"HttpError"` (connect/protocol failures).
//!
//! **HTTPS is not wired up yet** — it reports `"HttpsNotSupported"` until the
//! TLS decision lands (schannel vs rustls, see plan §3); `"CertInvalid"` and
//! `accept_self_signed` semantics come with it. Tracked as Phase 1 follow-up.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::models::{ServiceCheckResult, Target, TargetPort};
use crate::util::host_normalizer;

/// L7 service checker (C# `HttpServiceCheck : IServiceCheck`).
#[derive(Debug, Default)]
pub struct HttpServiceCheck;

impl HttpServiceCheck {
    pub fn new() -> Self {
        Self
    }

    /// Check one port once. Mirrors C# `HttpServiceCheck.CheckAsync`.
    pub fn check(
        &self,
        target: &Target,
        port: &TargetPort,
        timeout: Duration,
    ) -> ServiceCheckResult {
        let Some(check) = &port.check else {
            return Self::fail("NoCheck");
        };

        let host = host_normalizer::normalize(&target.host);
        if host.is_empty() {
            return Self::fail("InvalidHost");
        }

        if check.kind.eq_ignore_ascii_case("https") {
            return Self::fail("HttpsNotSupported");
        }

        let path = match check.path.as_deref() {
            None | Some("") => "/".to_string(),
            Some(p) if p.trim().is_empty() => "/".to_string(),
            Some(p) if p.starts_with('/') => p.to_string(),
            Some(p) => format!("/{p}"),
        };
        let expected = check.expect_status.unwrap_or(200);

        let started = Instant::now();
        let deadline = started + timeout;

        match Self::get_status_code(&host, port.number, &path, deadline) {
            Ok(code) => {
                let rtt_ms = started.elapsed().as_secs_f64() * 1000.0;
                ServiceCheckResult {
                    ok: i32::from(code) == expected,
                    rtt_ms: Some(rtt_ms),
                    status: code.to_string(),
                }
            }
            Err(status) => Self::fail(status),
        }
    }

    /// Connect, send a minimal GET, read and parse the status line — all
    /// under one deadline.
    fn get_status_code(
        host: &str,
        port: u16,
        path: &str,
        deadline: Instant,
    ) -> Result<u16, &'static str> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("Timeout");
        }

        let addr = (host, port)
            .to_socket_addrs()
            .map_err(|_| "HttpError")?
            .next()
            .ok_or("HttpError")?;

        let stream = TcpStream::connect_timeout(&addr, remaining).map_err(|e| {
            if e.kind() == std::io::ErrorKind::TimedOut {
                "Timeout"
            } else {
                "HttpError"
            }
        })?;

        let set_deadline = |s: &TcpStream| -> Result<(), &'static str> {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("Timeout");
            }
            s.set_read_timeout(Some(left)).map_err(|_| "HttpError")?;
            s.set_write_timeout(Some(left)).map_err(|_| "HttpError")?;
            Ok(())
        };
        set_deadline(&stream)?;

        let mut stream = stream;
        // Host header: omit the port when it's the scheme default, like
        // HttpClient did for http://host/…
        let host_header = if port == 80 {
            host.to_string()
        } else {
            format!("{host}:{port}")
        };
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).map_err(|e| {
            if e.kind() == std::io::ErrorKind::TimedOut
                || e.kind() == std::io::ErrorKind::WouldBlock
            {
                "Timeout"
            } else {
                "HttpError"
            }
        })?;

        // Read until the status line is complete (or the buffer/deadline runs
        // out). 1 KiB is plenty for "HTTP/1.1 NNN reason".
        let mut buf = [0u8; 1024];
        let mut filled = 0usize;
        loop {
            set_deadline(&stream)?;
            match stream.read(&mut buf[filled..]) {
                Ok(0) => break, // connection closed — parse what we have
                Ok(n) => {
                    filled += n;
                    if buf[..filled].windows(2).any(|w| w == b"\r\n") || filled == buf.len() {
                        break;
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::TimedOut
                        || e.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    return Err("Timeout");
                }
                Err(_) => return Err("HttpError"),
            }
        }

        Self::parse_status_line(&buf[..filled]).ok_or("HttpError")
    }

    /// `HTTP/1.1 200 OK` → 200.
    fn parse_status_line(bytes: &[u8]) -> Option<u16> {
        let line = std::str::from_utf8(bytes).ok()?.lines().next()?;
        let mut parts = line.split_whitespace();
        let version = parts.next()?;
        if !version.starts_with("HTTP/") {
            return None;
        }
        parts.next()?.parse::<u16>().ok()
    }

    fn fail(status: &str) -> ServiceCheckResult {
        ServiceCheckResult {
            ok: false,
            rtt_ms: None,
            status: status.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ServiceCheck;
    use std::net::TcpListener;
    use std::thread::{self, JoinHandle};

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

    fn http_port(number: u16, path: Option<&str>, expect: Option<i32>) -> TargetPort {
        TargetPort {
            number,
            label: None,
            check: Some(ServiceCheck {
                kind: "http".into(),
                path: path.map(String::from),
                expect_status: expect,
                accept_self_signed: false,
                timeout_ms: None,
            }),
        }
    }

    /// One-shot HTTP server: accepts a single connection, captures the
    /// request bytes, writes `response`, returns the request via join.
    fn serve_once(response: &'static str) -> (u16, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            use std::io::{Read, Write};
            let n = s.read(&mut buf).unwrap_or(0);
            s.write_all(response.as_bytes()).unwrap();
            String::from_utf8_lossy(&buf[..n]).to_string()
        });
        (port, handle)
    }

    // Ports of the C# HttpServiceCheckTests cases (minus the TLS ones, which
    // wait on the HTTPS follow-up).

    #[test]
    fn ok_when_status_matches() {
        let (port, _h) = serve_once("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        let r = HttpServiceCheck::new().check(
            &target("127.0.0.1"),
            &http_port(port, None, None),
            Duration::from_millis(2000),
        );
        assert!(r.ok, "status was {}", r.status);
        assert_eq!(r.status, "200");
        assert!(r.rtt_ms.is_some());
    }

    #[test]
    fn degraded_when_status_500() {
        let (port, _h) = serve_once("HTTP/1.1 500 Internal Server Error\r\n\r\n");
        let r = HttpServiceCheck::new().check(
            &target("127.0.0.1"),
            &http_port(port, None, None),
            Duration::from_millis(2000),
        );
        assert!(!r.ok);
        assert_eq!(r.status, "500");
    }

    #[test]
    fn degraded_when_expect_mismatch() {
        let (port, _h) = serve_once("HTTP/1.1 200 OK\r\n\r\n");
        let r = HttpServiceCheck::new().check(
            &target("127.0.0.1"),
            &http_port(port, None, Some(204)),
            Duration::from_millis(2000),
        );
        assert!(!r.ok);
        assert_eq!(r.status, "200"); // reports what it saw, not what it wanted
    }

    #[test]
    fn custom_path_routes_correctly() {
        let (port, h) = serve_once("HTTP/1.1 204 No Content\r\n\r\n");
        let r = HttpServiceCheck::new().check(
            &target("127.0.0.1"),
            &http_port(port, Some("health"), Some(204)), // no leading slash on purpose
            Duration::from_millis(2000),
        );
        assert!(r.ok, "status was {}", r.status);

        let request = h.join().unwrap();
        assert!(
            request.starts_with("GET /health HTTP/1.1"),
            "request line was: {}",
            request.lines().next().unwrap_or("")
        );
    }

    #[test]
    fn timeout_when_server_hangs() {
        // Accept the connection but never respond.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let _h = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            thread::sleep(Duration::from_millis(2000));
            drop(s);
        });

        let started = Instant::now();
        let r = HttpServiceCheck::new().check(
            &target("127.0.0.1"),
            &http_port(port, None, None),
            Duration::from_millis(300),
        );
        assert!(!r.ok);
        assert_eq!(r.status, "Timeout");
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "must respect deadline"
        );
    }

    #[test]
    fn not_ok_when_nothing_listening() {
        // Grab a free port, then release it.
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let r = HttpServiceCheck::new().check(
            &target("127.0.0.1"),
            &http_port(port, None, None),
            Duration::from_millis(500),
        );
        assert!(!r.ok);
        // Refused surfaces as HttpError; within Windows' SYN-retry window the
        // deadline may win instead — either way, never ok.
        assert!(
            r.status == "HttpError" || r.status == "Timeout",
            "got {}",
            r.status
        );
    }

    #[test]
    fn no_check_reports_nocheck() {
        let port = TargetPort {
            number: 80,
            label: None,
            check: None,
        };
        let r =
            HttpServiceCheck::new().check(&target("127.0.0.1"), &port, Duration::from_millis(100));
        assert!(!r.ok);
        assert_eq!(r.status, "NoCheck");
    }

    #[test]
    fn https_reports_not_supported_yet() {
        let port = TargetPort {
            number: 443,
            label: None,
            check: Some(ServiceCheck {
                kind: "HTTPS".into(), // case-insensitive like C#
                path: None,
                expect_status: None,
                accept_self_signed: true,
                timeout_ms: None,
            }),
        };
        let r =
            HttpServiceCheck::new().check(&target("127.0.0.1"), &port, Duration::from_millis(100));
        assert!(!r.ok);
        assert_eq!(r.status, "HttpsNotSupported");
    }
}
