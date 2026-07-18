//! End-to-end protocol test: a real `Agent` served over a real named pipe,
//! spoken to with plain `std::fs` client I/O + the `pingy-ipc` framing —
//! exactly what the widget will do.
#![cfg(windows)]

use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use pingy_agent::server::{serve, Agent};
use pingy_core::config::JsonTargetLoader;
use pingy_core::models::Target;
use pingy_ipc::{
    read_message, write_message_flush, ClientMessage, ErrorKind, ServerMessage, PROTOCOL_VERSION,
};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TestServer {
    pipe_name: String,
    config_path: PathBuf,
    agent: Arc<Agent>,
    /// Signalled when `serve` returns (the shutdown test waits on it).
    served: mpsc::Receiver<std::io::Result<()>>,
    _dir: PathBuf,
}

/// Spin up an agent on a unique pipe name + temp config.
fn start_server(config_json: &str) -> TestServer {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("pingy-agent-test-{}-{n}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let config_path = dir.join("targets.json");
    fs::write(&config_path, config_json).unwrap();

    let pipe_name = format!(r"\\.\pipe\pingy-agent-test-{}-{n}", std::process::id());
    let loader = JsonTargetLoader::with_paths(config_path.clone(), None);
    let agent = Agent::new(loader).unwrap();
    let (served_tx, served) = mpsc::channel();
    {
        let agent = agent.clone();
        let name = pipe_name.clone();
        thread::spawn(move || {
            let _ = served_tx.send(serve(agent, &name));
        });
    }
    TestServer {
        pipe_name,
        config_path,
        agent,
        served,
        _dir: dir,
    }
}

/// Connect, retrying briefly — the accept loop may not be listening yet.
fn connect(pipe_name: &str) -> File {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match OpenOptions::new().read(true).write(true).open(pipe_name) {
            Ok(f) => return f,
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("could not connect to {pipe_name}: {e}"),
        }
    }
}

fn hello(pipe: &mut File) -> ServerMessage {
    write_message_flush(
        pipe,
        &ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
        },
    )
    .unwrap();
    read_message(pipe).unwrap()
}

const ONE_TARGET: &str = r#"{
  "version": 1,
  "interval_seconds": 60,
  "targets": [
    { "id": "loopback", "host": "127.0.0.1", "kind": "server", "label": "Loopback" }
  ]
}"#;

fn make_target(id: &str, host: &str) -> Target {
    Target {
        id: id.into(),
        host: host.into(),
        kind: "server".into(),
        label: None,
        tags: None,
        ports: None,
        owner: None,
    }
}

#[test]
fn handshake_returns_welcome_then_snapshot() {
    let srv = start_server(ONE_TARGET);
    let mut pipe = connect(&srv.pipe_name);

    let welcome = hello(&mut pipe);
    match welcome {
        ServerMessage::Welcome {
            protocol_version, ..
        } => assert_eq!(protocol_version, PROTOCOL_VERSION),
        other => panic!("expected Welcome, got {other:?}"),
    }

    // The snapshot follows immediately, carrying the configured target.
    match read_message::<_, ServerMessage>(&mut pipe).unwrap() {
        ServerMessage::Snapshot(s) => {
            assert_eq!(s.interval_seconds, 60);
            assert_eq!(s.targets.len(), 1);
            assert_eq!(s.targets[0].id, "loopback");
            assert_eq!(s.statuses.len(), 1);
            assert_eq!(s.statuses[0].target_id, "loopback");
        }
        other => panic!("expected Snapshot, got {other:?}"),
    }
}

#[test]
fn wrong_protocol_version_is_rejected() {
    let srv = start_server(ONE_TARGET);
    let mut pipe = connect(&srv.pipe_name);

    write_message_flush(
        &mut pipe,
        &ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION + 99,
        },
    )
    .unwrap();
    match read_message::<_, ServerMessage>(&mut pipe).unwrap() {
        ServerMessage::Error { kind, .. } => assert_eq!(kind, ErrorKind::UnsupportedProtocol),
        other => panic!("expected Error, got {other:?}"),
    }
}

#[test]
fn mutations_ack_persist_and_validate() {
    let srv = start_server(ONE_TARGET);
    let mut pipe = connect(&srv.pipe_name);
    hello(&mut pipe); // Welcome
    let _: ServerMessage = read_message(&mut pipe).unwrap(); // Snapshot

    // Add: Ack echoing the request id.
    write_message_flush(
        &mut pipe,
        &ClientMessage::AddTarget {
            request_id: Some(7),
            target: make_target("second", "127.0.0.2"),
        },
    )
    .unwrap();
    match read_message::<_, ServerMessage>(&mut pipe).unwrap() {
        ServerMessage::Ack { request_id } => assert_eq!(request_id, Some(7)),
        other => panic!("expected Ack, got {other:?}"),
    }

    // Duplicate add: typed error, id echoed.
    write_message_flush(
        &mut pipe,
        &ClientMessage::AddTarget {
            request_id: Some(8),
            target: make_target("second", "10.0.0.1"),
        },
    )
    .unwrap();
    match read_message::<_, ServerMessage>(&mut pipe).unwrap() {
        ServerMessage::Error {
            request_id, kind, ..
        } => {
            assert_eq!(request_id, Some(8));
            assert_eq!(kind, ErrorKind::DuplicateTarget);
        }
        other => panic!("expected Error, got {other:?}"),
    }

    // Reorder with a bad id set: InvalidRequest.
    write_message_flush(
        &mut pipe,
        &ClientMessage::ReorderTargets {
            request_id: Some(9),
            order: vec!["second".into(), "ghost".into()],
        },
    )
    .unwrap();
    match read_message::<_, ServerMessage>(&mut pipe).unwrap() {
        ServerMessage::Error { kind, .. } => assert_eq!(kind, ErrorKind::InvalidRequest),
        other => panic!("expected Error, got {other:?}"),
    }

    // Valid reorder + out-of-range interval (sanitized to 1, not an error).
    write_message_flush(
        &mut pipe,
        &ClientMessage::ReorderTargets {
            request_id: None,
            order: vec!["second".into(), "loopback".into()],
        },
    )
    .unwrap();
    match read_message::<_, ServerMessage>(&mut pipe).unwrap() {
        ServerMessage::Ack { .. } => {}
        other => panic!("expected Ack, got {other:?}"),
    }
    write_message_flush(
        &mut pipe,
        &ClientMessage::SetInterval {
            request_id: None,
            interval_seconds: -5,
        },
    )
    .unwrap();
    match read_message::<_, ServerMessage>(&mut pipe).unwrap() {
        ServerMessage::Ack { .. } => {}
        other => panic!("expected Ack, got {other:?}"),
    }

    // Snapshot reflects everything…
    write_message_flush(&mut pipe, &ClientMessage::GetSnapshot).unwrap();
    match read_message::<_, ServerMessage>(&mut pipe).unwrap() {
        ServerMessage::Snapshot(s) => {
            assert_eq!(s.interval_seconds, 1, "interval sanitized to the floor");
            let ids: Vec<_> = s.targets.iter().map(|t| t.id.as_str()).collect();
            assert_eq!(ids, ["second", "loopback"], "manual order preserved");
        }
        other => panic!("expected Snapshot, got {other:?}"),
    }

    // …and it was save-first persisted: the file on disk agrees.
    let on_disk = JsonTargetLoader::with_paths(srv.config_path.clone(), None)
        .load()
        .unwrap();
    assert_eq!(on_disk.interval_seconds, 1);
    let ids: Vec<_> = on_disk.targets.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, ["second", "loopback"]);
}

#[test]
fn shutdown_unwinds_serve_and_drops_clients() {
    let srv = start_server(ONE_TARGET);
    let mut pipe = connect(&srv.pipe_name);
    hello(&mut pipe); // Welcome
    let _: ServerMessage = read_message(&mut pipe).unwrap(); // Snapshot

    srv.agent.shutdown();

    // serve() returns Ok — the SCM stop path relies on this unwind.
    let served = srv
        .served
        .recv_timeout(Duration::from_secs(5))
        .expect("serve did not return within 5s of shutdown");
    assert!(served.is_ok(), "orderly shutdown must not be an error");

    // The connected client is dropped: reads reach EOF/broken-pipe instead
    // of blocking (frame-boundary EOF is Ok(None), mid-frame is Err).
    match pingy_ipc::try_read_message::<_, ServerMessage>(&mut pipe) {
        Ok(None) | Err(_) => {}
        Ok(Some(m)) => panic!("expected the connection to close, got {m:?}"),
    }
}

#[test]
fn subscriber_receives_live_ping_updates() {
    // 1s interval so the probe loop produces updates quickly; loopback pings
    // are near-instant and always succeed.
    let srv = start_server(
        r#"{ "version": 1, "interval_seconds": 1,
             "targets": [ { "id": "lo", "host": "127.0.0.1", "kind": "server" } ] }"#,
    );
    let mut pipe = connect(&srv.pipe_name);
    hello(&mut pipe); // Welcome
    let _: ServerMessage = read_message(&mut pipe).unwrap(); // Snapshot

    write_message_flush(&mut pipe, &ClientMessage::Subscribe).unwrap();
    write_message_flush(&mut pipe, &ClientMessage::ProbeNow { target_id: None }).unwrap();

    // The next frames must include a PingUpdate for the loopback target.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline, "no PingUpdate within 10s");
        match read_message::<_, ServerMessage>(&mut pipe).unwrap() {
            ServerMessage::PingUpdate { result } => {
                assert_eq!(result.target_id, "lo");
                assert!(result.success, "loopback ping should succeed");
                break;
            }
            _ => continue, // e.g. a ConfigChanged from another test? own pipe — just skip
        }
    }
}
