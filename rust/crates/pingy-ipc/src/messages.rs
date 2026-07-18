//! The message vocabulary spoken over the pipe.
//!
//! **Greenfield** — the C# `Pingy.Ipc` was never implemented (an empty
//! `Class1` placeholder), so this is a fresh design, not a port. It encodes
//! the two-process split the plan makes real in Phase 3: the **agent**
//! (`windows-service`, LocalSystem) owns the config and the probe loop; the
//! **widget** (per-user) is a view that connects over a named pipe.
//!
//! Roles on the wire:
//!
//! * [`ClientMessage`] — widget -> agent. A handshake, a snapshot request, a
//!   subscribe toggle for the live status stream, config mutations, and an
//!   on-demand probe trigger.
//! * [`ServerMessage`] — agent -> widget. A handshake reply, a full
//!   [`Snapshot`], live [`PingResult`]/[`PortProbeResult`] pushes as probes
//!   land (mirroring today's direct-probe live updates in the C# widget), a
//!   config-changed broadcast so multiple widgets stay consistent, and
//!   per-command [`ServerMessage::Ack`]/[`ServerMessage::Error`] replies.
//!
//! The domain payloads ([`Target`], [`PingResult`], [`PortProbeResult`]) are
//! `pingy-core` types reused verbatim — the pipe carries the same records the
//! probe loop produces, so there is no second set of DTOs to keep in sync.
//!
//! Health is intentionally **not** on the wire. Per the plan ("the widget
//! rewrite then only owns rendering"), the agent streams raw probe results and
//! each widget feeds them into its own `pingy_core::health::CardHealth` to
//! derive tiers/badges/sparklines. That keeps the widget's sample ring buffer
//! authoritative for what it draws and keeps the frame small.

use serde::{Deserialize, Serialize};

use pingy_core::models::{PingResult, PortProbeResult, Target};

/// Wire-protocol version. Bump on any breaking change to these types; the
/// handshake ([`ClientMessage::Hello`] / [`ServerMessage::Welcome`]) exchanges
/// it so a mismatched widget/agent pair fails fast with a clear error instead
/// of misparsing frames.
pub const PROTOCOL_VERSION: u32 = 1;

/// Widget -> agent messages.
///
/// Tagged with a `type` discriminator so the JSON is self-describing and a
/// future variant is an additive change. Mutating commands carry an optional
/// `request_id` the agent echoes in its [`ServerMessage::Ack`] /
/// [`ServerMessage::Error`], letting a widget that pipelines commands match
/// each reply to its request; `None` means the widget does not care to
/// correlate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    /// First frame after connecting. The agent replies [`ServerMessage::Welcome`]
    /// on a match or [`ServerMessage::Error`] with
    /// [`ErrorKind::UnsupportedProtocol`] otherwise.
    Hello { protocol_version: u32 },

    /// Request the current config + latest known results as one [`Snapshot`].
    GetSnapshot,

    /// Start receiving live [`ServerMessage::PingUpdate`] /
    /// [`ServerMessage::PortUpdate`] pushes as probes complete.
    Subscribe,

    /// Stop the live stream (the connection stays open for requests).
    Unsubscribe,

    /// Add a new target. Errors [`ErrorKind::DuplicateTarget`] if the id is
    /// already present.
    AddTarget {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
        target: Target,
    },

    /// Replace an existing target (matched by `id`). Errors
    /// [`ErrorKind::UnknownTarget`] if the id is absent.
    UpdateTarget {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
        target: Target,
    },

    /// Remove a target by id. Errors [`ErrorKind::UnknownTarget`] if absent.
    RemoveTarget {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
        target_id: String,
    },

    /// Set the manual card order — the full list of target ids in display
    /// order (C# manual drag-reorder, which wins over any sort). Errors
    /// [`ErrorKind::InvalidRequest`] if the set of ids does not match the
    /// current targets exactly.
    ReorderTargets {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
        order: Vec<String>,
    },

    /// Change the probe cadence. The agent sanitizes out-of-range values the
    /// same way the C# settings layer does, then broadcasts
    /// [`ServerMessage::ConfigChanged`].
    SetInterval {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
        interval_seconds: i32,
    },

    /// Probe now instead of waiting for the next tick. `None` probes every
    /// target; `Some(id)` probes just that one (e.g. a manual "retry" on a
    /// down card).
    ProbeNow {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_id: Option<String>,
    },
}

/// Agent -> widget messages. Tagged like [`ClientMessage`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    /// Handshake reply accepting a matching [`ClientMessage::Hello`]. Carries
    /// the agent's build version for the widget's diagnostics readout.
    Welcome {
        protocol_version: u32,
        agent_version: String,
    },

    /// Full current state — sent in reply to [`ClientMessage::GetSnapshot`]
    /// and typically once right after [`Welcome`](ServerMessage::Welcome).
    Snapshot(Snapshot),

    /// Config mutated (by any connected widget, or the agent itself). Every
    /// subscriber receives it so multiple widgets converge on one view.
    ConfigChanged {
        interval_seconds: i32,
        targets: Vec<Target>,
    },

    /// A fresh ICMP result for one target (live stream).
    PingUpdate { result: PingResult },

    /// A fresh port (TCP + optional L7) result for one target (live stream).
    PortUpdate { result: PortProbeResult },

    /// A mutating command succeeded. `request_id` echoes the command's, if it
    /// set one. The resulting state change also arrives as a broadcast
    /// [`ConfigChanged`](ServerMessage::ConfigChanged); `Ack` is the direct
    /// "your command specifically was applied" signal.
    Ack {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
    },

    /// A request failed. `request_id` echoes the offending command's, if any.
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
        kind: ErrorKind,
        message: String,
    },
}

/// Full state the agent hands a widget on connect / on request: the config it
/// needs to render cards plus the latest known probe result per target, so a
/// freshly connected widget shows real data immediately instead of a wall of
/// `INIT` badges until the next tick.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub interval_seconds: i32,
    pub targets: Vec<Target>,
    pub statuses: Vec<TargetStatus>,
}

/// Everything currently known about one target — its most recent ICMP result
/// and the latest result for each of its watched ports. Fields are absent/
/// empty when a target has not been probed yet this session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetStatus {
    pub target_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ping: Option<PingResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<PortProbeResult>,
}

/// Categories of request failure, so the widget can react in code (retry the
/// handshake, refresh its snapshot, surface a toast) instead of string-matching
/// the human-readable `message`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// [`ClientMessage::Hello`]'s `protocol_version` did not match the agent's.
    UnsupportedProtocol,
    /// A command referenced a target id the agent does not have.
    UnknownTarget,
    /// [`ClientMessage::AddTarget`] used an id that already exists.
    DuplicateTarget,
    /// A well-formed message the agent cannot honor (e.g. a reorder whose id
    /// set does not match the current targets).
    InvalidRequest,
    /// The agent hit an internal fault applying an otherwise valid request
    /// (e.g. the config failed to persist).
    Internal,
}

#[cfg(test)]
mod tests {
    use super::*;
    use pingy_core::models::{PingResult, PortHealth, PortProbeResult};
    use std::time::{Duration, UNIX_EPOCH};

    fn sample_ping() -> PingResult {
        PingResult {
            target_id: "host-a".into(),
            success: true,
            rtt_ms: Some(3.5),
            status: "Success".into(),
            at: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        }
    }

    fn sample_target() -> Target {
        Target {
            id: "host-a".into(),
            host: "192.168.7.41".into(),
            kind: "server".into(),
            label: Some("Host A".into()),
            tags: Some(vec!["server".into()]),
            ports: None,
            owner: None,
        }
    }

    /// Round-trip via the JSON wire form the framing layer uses.
    fn reserialize<T>(v: &T) -> T
    where
        T: serde::Serialize + serde::de::DeserializeOwned,
    {
        serde_json::from_slice(&serde_json::to_vec(v).unwrap()).unwrap()
    }

    #[test]
    fn client_messages_round_trip() {
        let cases = vec![
            ClientMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
            },
            ClientMessage::GetSnapshot,
            ClientMessage::Subscribe,
            ClientMessage::Unsubscribe,
            ClientMessage::AddTarget {
                request_id: Some(7),
                target: sample_target(),
            },
            ClientMessage::UpdateTarget {
                request_id: None,
                target: sample_target(),
            },
            ClientMessage::RemoveTarget {
                request_id: Some(9),
                target_id: "host-a".into(),
            },
            ClientMessage::ReorderTargets {
                request_id: None,
                order: vec!["host-b".into(), "host-a".into()],
            },
            ClientMessage::SetInterval {
                request_id: Some(1),
                interval_seconds: 10,
            },
            ClientMessage::ProbeNow {
                target_id: Some("host-a".into()),
            },
        ];
        for c in &cases {
            assert_eq!(&reserialize(c), c);
        }
    }

    #[test]
    fn server_messages_round_trip() {
        let port_result = PortProbeResult {
            target_id: "host-a".into(),
            port: 443,
            health: PortHealth::Ok,
            tcp_rtt_ms: Some(1.0),
            l7_rtt_ms: Some(4.0),
            tcp_status: "Connected".into(),
            l7_status: Some("200".into()),
            at: UNIX_EPOCH + Duration::from_secs(1_700_000_001),
        };
        let cases = vec![
            ServerMessage::Welcome {
                protocol_version: PROTOCOL_VERSION,
                agent_version: "0.1.0".into(),
            },
            ServerMessage::Snapshot(Snapshot {
                interval_seconds: 5,
                targets: vec![sample_target()],
                statuses: vec![TargetStatus {
                    target_id: "host-a".into(),
                    last_ping: Some(sample_ping()),
                    ports: vec![port_result.clone()],
                }],
            }),
            ServerMessage::ConfigChanged {
                interval_seconds: 5,
                targets: vec![sample_target()],
            },
            ServerMessage::PingUpdate {
                result: sample_ping(),
            },
            ServerMessage::PortUpdate {
                result: port_result,
            },
            ServerMessage::Ack {
                request_id: Some(7),
            },
            ServerMessage::Error {
                request_id: Some(9),
                kind: ErrorKind::UnknownTarget,
                message: "no target with id 'ghost'".into(),
            },
        ];
        for c in &cases {
            assert_eq!(&reserialize(c), c);
        }
    }

    #[test]
    fn discriminator_tags_are_snake_case_and_stable() {
        // These strings are the wire contract — pin them so a rename that would
        // silently break an already-deployed agent/widget pair fails a test.
        let hello = serde_json::to_value(ClientMessage::Hello {
            protocol_version: 1,
        })
        .unwrap();
        assert_eq!(hello["type"], "hello");
        assert_eq!(hello["protocol_version"], 1);

        let probe = serde_json::to_value(ClientMessage::ProbeNow { target_id: None }).unwrap();
        assert_eq!(probe["type"], "probe_now");

        let welcome = serde_json::to_value(ServerMessage::Welcome {
            protocol_version: 1,
            agent_version: "0.1.0".into(),
        })
        .unwrap();
        assert_eq!(welcome["type"], "welcome");

        let err = serde_json::to_value(ServerMessage::Error {
            request_id: None,
            kind: ErrorKind::UnsupportedProtocol,
            message: "x".into(),
        })
        .unwrap();
        assert_eq!(err["type"], "error");
        assert_eq!(err["kind"], "unsupported_protocol");
        // request_id: None must be omitted, not serialized as null.
        assert!(err.get("request_id").is_none());
    }

    #[test]
    fn absent_request_id_is_omitted_and_reads_back_as_none() {
        let json = serde_json::to_string(&ClientMessage::SetInterval {
            request_id: None,
            interval_seconds: 5,
        })
        .unwrap();
        assert!(!json.contains("request_id"), "got: {json}");
        // And an incoming command without the field decodes to None.
        let back: ClientMessage =
            serde_json::from_str(r#"{"type":"set_interval","interval_seconds":5}"#).unwrap();
        assert_eq!(
            back,
            ClientMessage::SetInterval {
                request_id: None,
                interval_seconds: 5,
            }
        );
    }

    #[test]
    fn target_status_omits_empty_fields() {
        // A never-probed target: no last_ping, no ports -> a compact frame.
        let s = TargetStatus {
            target_id: "host-a".into(),
            last_ping: None,
            ports: vec![],
        };
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(json, r#"{"target_id":"host-a"}"#);
        assert_eq!(reserialize(&s), s);
    }
}
