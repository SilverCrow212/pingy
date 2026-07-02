//! Domain models — Rust port of `Pingy.Core.Models`.
//!
//! The config types (`TargetsConfig`, `Target`, `TargetPort`, `ServiceCheck`)
//! must round-trip the exact JSON the C# client reads/writes: snake_case keys,
//! null/absent fields omitted on write (`WhenWritingNull`), absence meaning
//! "not set" on read. A pre-existing `config/targets.json` written by the C#
//! widget must load unchanged.

use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// Root of `config/targets.json` (C# `TargetsConfig` record).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetsConfig {
    pub version: i32,
    pub interval_seconds: i32,
    pub targets: Vec<Target>,
}

/// A monitored host (C# `Target` record).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Target {
    pub id: String,
    pub host: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ports: Option<Vec<TargetPort>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

/// A TCP port watched on a target (C# `TargetPort` record).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetPort {
    pub number: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<ServiceCheck>,
}

/// Optional L7 health check, run only after the TCP port connects
/// (C# `ServiceCheck` record). All fields past `kind` default so absence
/// means "no L7 check" and older configs deserialize unchanged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceCheck {
    /// "http" | "https" (v1).
    pub kind: String,
    /// Request path, defaults to "/" at probe time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Expected HTTP status, defaults to 200 at probe time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_status: Option<i32>,
    /// https only — skip cert validation (intranet self-signed).
    /// Always written, even when false — matches C# `WhenWritingNull`,
    /// which only omits nulls, not default bools.
    #[serde(default)]
    pub accept_self_signed: bool,
    /// Optional L7 timeout override; falls back to the probe timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<i32>,
}

// ---------------------------------------------------------------------------
// Probe result types — runtime values, not part of the config JSON contract.
// They will cross the widget↔agent pipe later, so they derive serde now; the
// exact wire framing is pingy-ipc's concern (plan Phase 2).
// ---------------------------------------------------------------------------

/// Outcome of one ICMP probe (C# `PingResult` record).
///
/// `status` carries the same strings the C# side produced (`"Success"`,
/// `"TimedOut"`, exception-name-style errors like `"InvalidHost"`) — the UI
/// keys off them, so they are part of the acceptance surface.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PingResult {
    pub target_id: String,
    pub success: bool,
    pub rtt_ms: Option<f64>,
    pub status: String,
    pub at: SystemTime,
}

/// Outcome of one TCP connect probe (C# `TcpProbeResult` record).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TcpProbeResult {
    pub target_id: String,
    pub port: u16,
    pub connected: bool,
    pub rtt_ms: Option<f64>,
    /// "Connected" | "Refused" | "DnsFailure" | "Timeout" | "Unreachable" | error name.
    pub status: String,
    pub at: SystemTime,
}

/// Health of a watched port after combining TCP + optional L7 check
/// (C# `PortHealth` enum).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PortHealth {
    /// TCP connected and the L7 check (if any) passed.
    Ok,
    /// TCP connected but the L7 check failed.
    Degraded,
    /// TCP refused / timed out — proof of nothing.
    Down,
}

/// Combined TCP + L7 outcome pushed to the UI (C# `PortProbeResult` record).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortProbeResult {
    pub target_id: String,
    pub port: u16,
    pub health: PortHealth,
    pub tcp_rtt_ms: Option<f64>,
    pub l7_rtt_ms: Option<f64>,
    pub tcp_status: String,
    pub l7_status: Option<String>,
    pub at: SystemTime,
}

/// Outcome of one L7 service check (C# `ServiceCheckResult` record).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceCheckResult {
    pub ok: bool,
    pub rtt_ms: Option<f64>,
    /// HTTP status code as text, or "Timeout" | "CertInvalid" | "HttpError" | "NoCheck" | error name.
    pub status: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// JSON exactly as the C# `JsonTargetLoader` seeds it on first run —
    /// this must deserialize unchanged (portability acceptance criterion).
    const CSHARP_SEED: &str = r#"{
  "version": 1,
  "interval_seconds": 5,
  "targets": [
    {
      "id": "host-a",
      "host": "192.168.7.41",
      "kind": "server",
      "label": "Host A",
      "tags": ["server"]
    },
    {
      "id": "host-b",
      "host": "192.168.7.124",
      "kind": "server",
      "label": "Host B",
      "tags": ["server"]
    }
  ]
}"#;

    #[test]
    fn csharp_seed_config_deserializes() {
        let cfg: TargetsConfig = serde_json::from_str(CSHARP_SEED).unwrap();
        assert_eq!(cfg.version, 1);
        assert_eq!(cfg.interval_seconds, 5);
        assert_eq!(cfg.targets.len(), 2);
        let a = &cfg.targets[0];
        assert_eq!(a.id, "host-a");
        assert_eq!(a.host, "192.168.7.41");
        assert_eq!(a.kind, "server");
        assert_eq!(a.label.as_deref(), Some("Host A"));
        assert_eq!(a.tags.as_deref(), Some(&["server".to_string()][..]));
        assert!(a.ports.is_none());
        assert!(a.owner.is_none());
    }

    #[test]
    fn target_with_ports_and_check_round_trips() {
        let json = r#"{
          "id": "web",
          "host": "10.0.0.5",
          "kind": "server",
          "ports": [
            { "number": 443, "label": "https",
              "check": { "kind": "https", "path": "/health", "expect_status": 204,
                         "accept_self_signed": true, "timeout_ms": 3000 } },
            { "number": 22 }
          ]
        }"#;
        let t: Target = serde_json::from_str(json).unwrap();
        let ports = t.ports.as_ref().unwrap();
        assert_eq!(ports.len(), 2);
        let check = ports[0].check.as_ref().unwrap();
        assert_eq!(check.kind, "https");
        assert_eq!(check.path.as_deref(), Some("/health"));
        assert_eq!(check.expect_status, Some(204));
        assert!(check.accept_self_signed);
        assert_eq!(check.timeout_ms, Some(3000));
        assert!(ports[1].check.is_none());

        // Round-trip: serialize and read back identical.
        let back: Target = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
        assert_eq!(back, t);
    }

    #[test]
    fn null_and_absent_optionals_are_equivalent_and_omitted_on_write() {
        // C# writes with WhenWritingNull — absent keys, never `"label": null`.
        let t: Target =
            serde_json::from_str(r#"{ "id": "x", "host": "h", "kind": "host", "label": null }"#)
                .unwrap();
        assert!(t.label.is_none());
        let out = serde_json::to_string(&t).unwrap();
        assert!(
            !out.contains("label"),
            "null optional must be omitted, got: {out}"
        );
        assert!(!out.contains("tags"));
        assert!(!out.contains("owner"));
    }

    #[test]
    fn default_service_check_writes_false_bool_like_csharp() {
        // C# WhenWritingNull omits nulls but still writes `"accept_self_signed": false`.
        let c = ServiceCheck {
            kind: "http".into(),
            path: None,
            expect_status: None,
            accept_self_signed: false,
            timeout_ms: None,
        };
        let out = serde_json::to_string(&c).unwrap();
        assert_eq!(out, r#"{"kind":"http","accept_self_signed":false}"#);
    }

    #[test]
    fn service_check_accept_self_signed_defaults_false_when_absent() {
        let c: ServiceCheck = serde_json::from_str(r#"{ "kind": "https" }"#).unwrap();
        assert!(!c.accept_self_signed);
    }
}
