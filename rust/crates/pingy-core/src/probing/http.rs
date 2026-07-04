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
//! `"Timeout"`, `"HttpError"` (connect/protocol failures), `"CertInvalid"`
//! (TLS validation failure).
//!
//! HTTPS rides the same code path with a schannel `TlsStream` (see
//! `probing::tls`) slotted between the socket and the parser — the TLS
//! decision from plan §3, resolved in favor of hand-rolled SSPI over
//! vendoring rustls/windows-sys. `accept_self_signed` skips certificate
//! validation exactly like the C# `_lax` client.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

#[cfg(windows)]
use super::tls::{TlsError, TlsStream};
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

        let is_https = check.kind.eq_ignore_ascii_case("https");
        #[cfg(not(windows))]
        if is_https {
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

        match Self::get_status_code(
            &host,
            port.number,
            &path,
            deadline,
            is_https,
            check.accept_self_signed,
        ) {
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

    /// Connect (and handshake, for https), send a minimal GET, read and
    /// parse the status line — all under one deadline.
    fn get_status_code(
        host: &str,
        port: u16,
        path: &str,
        deadline: Instant,
        is_https: bool,
        accept_self_signed: bool,
    ) -> Result<u16, &'static str> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("Timeout");
        }

        // Try every resolved address under the shared deadline — HttpClient
        // (and this crate's TcpPortProbe) walk the full A/AAAA set, and
        // "localhost" commonly resolves to ::1 before 127.0.0.1.
        let mut stream: Option<TcpStream> = None;
        let mut last_err = "HttpError";
        for addr in (host, port).to_socket_addrs().map_err(|_| "HttpError")? {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("Timeout");
            }
            match TcpStream::connect_timeout(&addr, left) {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) => {
                    last_err = if e.kind() == std::io::ErrorKind::TimedOut {
                        "Timeout"
                    } else {
                        "HttpError"
                    };
                }
            }
        }
        let Some(stream) = stream else {
            return Err(last_err);
        };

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

        // For https, slot the TLS session between the socket and the parser.
        // TlsStream re-arms the socket timeouts from the same deadline before
        // every internal read/write, so the budget stays global.
        let mut stream = if is_https {
            #[cfg(windows)]
            {
                match TlsStream::connect(stream, host, accept_self_signed, deadline) {
                    Ok(tls) => CheckStream::Tls(tls),
                    Err(TlsError::CertInvalid) => return Err("CertInvalid"),
                    Err(TlsError::Timeout) => return Err("Timeout"),
                    Err(TlsError::Failed) => return Err("HttpError"),
                }
            }
            #[cfg(not(windows))]
            unreachable!("https rejected earlier on non-windows")
        } else {
            CheckStream::Plain(stream)
        };
        let _ = accept_self_signed; // consumed only on the windows/https path

        // Host header: omit the port when it's the scheme default, like
        // HttpClient did for http://host/… and https://host/…
        let default_port = if is_https { 443 } else { 80 };
        let host_header = if port == default_port {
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
            set_deadline(stream.tcp())?;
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

/// The byte stream a check talks over — plain TCP or TLS-wrapped.
enum CheckStream {
    Plain(TcpStream),
    #[cfg(windows)]
    Tls(TlsStream),
}

impl CheckStream {
    /// The underlying socket, for deadline re-arming.
    fn tcp(&self) -> &TcpStream {
        match self {
            Self::Plain(s) => s,
            #[cfg(windows)]
            Self::Tls(t) => t.get_ref(),
        }
    }
}

impl Read for CheckStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            #[cfg(windows)]
            Self::Tls(t) => t.read(buf),
        }
    }
}

impl Write for CheckStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            #[cfg(windows)]
            Self::Tls(t) => t.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            #[cfg(windows)]
            Self::Tls(t) => t.flush(),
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

    // -- HTTPS: ports of the two C# TLS cases, served by the PowerShell
    // SslStream twin of the C# test fixture (tests/tls_test_server.ps1).

    fn https_port(number: u16, accept_self_signed: bool) -> TargetPort {
        TargetPort {
            number,
            label: None,
            check: Some(ServiceCheck {
                kind: "HTTPS".into(), // case-insensitive like C#
                path: None,
                expect_status: None,
                accept_self_signed,
                timeout_ms: None,
            }),
        }
    }

    /// Spawn the one-shot TLS responder; returns (port, child). The child
    /// exits on its own after serving (or after a rejected handshake).
    fn serve_tls_once() -> (u16, std::process::Child) {
        use std::io::BufRead;
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/tls_test_server.ps1");
        let mut child = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", script])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn tls_test_server.ps1");
        let stdout = child.stdout.take().expect("child stdout");
        let mut line = String::new();
        std::io::BufReader::new(stdout)
            .read_line(&mut line)
            .expect("read PORT line");
        let port = line
            .trim()
            .strip_prefix("PORT ")
            .and_then(|p| p.parse().ok())
            .unwrap_or_else(|| panic!("bad PORT line: {line:?}"));
        (port, child)
    }

    /// Reap the responder without risking a hang: kill if still running
    /// (e.g. a test failure left it waiting in Accept), then wait.
    fn stop_tls_server(mut server: std::process::Child) {
        let _ = server.kill();
        let _ = server.wait();
    }

    #[test]
    fn https_self_signed_ok_when_accepted() {
        let (port, server) = serve_tls_once();
        let r = HttpServiceCheck::new().check(
            &target("localhost"),
            &https_port(port, true),
            Duration::from_millis(10_000), // PS-hosted server is slow to shake hands
        );
        stop_tls_server(server);
        assert!(r.ok, "status was {}", r.status);
        assert_eq!(r.status, "200");
        assert!(r.rtt_ms.is_some());
    }

    #[test]
    fn https_self_signed_cert_invalid_when_strict() {
        let (port, server) = serve_tls_once();
        let r = HttpServiceCheck::new().check(
            &target("localhost"),
            &https_port(port, false),
            Duration::from_millis(10_000),
        );
        stop_tls_server(server);
        assert!(!r.ok);
        assert_eq!(r.status, "CertInvalid");
        assert!(r.rtt_ms.is_none());
    }
}
