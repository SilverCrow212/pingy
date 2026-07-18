//! Agent core: owns the config and the probe loop, speaks `pingy-ipc` to any
//! number of connected widgets.
//!
//! Threading model (std threads — no async runtime, keeping the vendored tree
//! untouched):
//!
//! * **probe loop** — one thread; each round clones the target list, fans out
//!   to all targets in parallel (scoped threads, like the C# widget's loop),
//!   updates the latest-status map, and pushes `PingUpdate`/`PortUpdate` to
//!   subscribers. Sleeps on a condvar so `ProbeNow` and config changes wake
//!   it immediately.
//! * **accept loop** — one thread per served pipe name; each accepted client
//!   gets its own thread.
//! * **client threads** — each owns its pipe handle exclusively and runs a
//!   poll loop: drain queued broadcasts, then `PeekNamedPipe` and only read
//!   when a frame is actually waiting. Push messages reach the client thread
//!   over an `mpsc` channel. This single-owner design is deliberate: on a
//!   synchronous named pipe a pending blocking `ReadFile` stalls concurrent
//!   `WriteFile`s on the same instance, so a separate broadcast writer would
//!   deadlock against a parked reader (client waiting on server write,
//!   server write waiting on server read, server read waiting on client).
//!
//! Mutations are save-first: the new config is persisted via
//! `JsonTargetLoader` *before* it's committed to memory; a failed save
//! reports `ErrorKind::Internal` and changes nothing.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use pingy_core::config::{ConfigError, JsonTargetLoader};
use pingy_core::models::{
    PingResult, PortHealth, PortProbeResult, Target, TargetsConfig, TcpProbeResult,
};
use pingy_core::probing::{HttpServiceCheck, Pinger, TcpPortProbe};

use pingy_ipc::{
    try_read_message, write_message_flush, ClientMessage, ErrorKind, ServerMessage, Snapshot,
    TargetStatus, PROTOCOL_VERSION,
};

use crate::pipe::{bytes_available, disconnect, PipeListener};

const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// Client-loop poll cadence: the latency ceiling for delivering a queued
/// broadcast or noticing an inbound request. Negligible against probe
/// intervals measured in seconds.
const POLL_INTERVAL: Duration = Duration::from_millis(15);
/// Interval sanitization bounds (agent-side guard; the C# settings layer
/// applied the same never-trust-the-input policy).
const MIN_INTERVAL_S: i32 = 1;
const MAX_INTERVAL_S: i32 = 3600;

struct Subscriber {
    id: u64,
    /// Queue into the owning client thread — the only place that may touch
    /// that client's pipe handle.
    tx: mpsc::Sender<ServerMessage>,
}

struct Shared {
    config: TargetsConfig,
    statuses: HashMap<String, TargetStatus>,
    subscribers: Vec<Subscriber>,
    /// Set by `ProbeNow` / config changes to cut the inter-round sleep short.
    poke: bool,
}

/// The agent's shared state. One per process (or per test).
pub struct Agent {
    loader: JsonTargetLoader,
    shared: Mutex<Shared>,
    wake: Condvar,
    next_sub_id: AtomicU64,
    /// Once set, every loop (probe, accept, per-client) winds down; see
    /// [`Agent::shutdown`]. Never cleared.
    shutting_down: AtomicBool,
    /// The pipe name [`serve`] is accepting on — `shutdown` connects a
    /// throwaway client to it to unblock the pending `ConnectNamedPipe`.
    serving_pipe: Mutex<Option<String>>,
}

impl Agent {
    /// Load (seeding/migrating if needed) and wrap the config.
    pub fn new(loader: JsonTargetLoader) -> Result<Arc<Self>, ConfigError> {
        let config = loader.load()?;
        Ok(Arc::new(Self {
            loader,
            shared: Mutex::new(Shared {
                config,
                statuses: HashMap::new(),
                subscribers: Vec::new(),
                poke: false,
            }),
            wake: Condvar::new(),
            next_sub_id: AtomicU64::new(1),
            shutting_down: AtomicBool::new(false),
            serving_pipe: Mutex::new(None),
        }))
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    /// Begin an orderly stop (the SCM stop path): the probe loop is woken to
    /// exit, client threads drop their pipes on the next poll tick, and the
    /// accept loop is unblocked by a throwaway self-connection so [`serve`]
    /// returns. Idempotent; safe from any thread (the SCM control handler
    /// calls it).
    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        // Wake the probe loop out of its inter-round sleep.
        self.wake.notify_all();
        // Unblock the accept loop: ConnectNamedPipe only returns when a
        // client shows up, so be that client for a moment. The accept loop
        // can be between instances (nothing to open yet) — retry briefly
        // until the next pending instance appears.
        let name = self.serving_pipe.lock().unwrap().clone();
        if let Some(name) = name {
            let deadline = Instant::now() + Duration::from_millis(500);
            loop {
                match std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&name)
                {
                    Ok(_) => break,
                    Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
        }
    }

    pub fn interval_seconds(&self) -> i32 {
        self.shared.lock().unwrap().config.interval_seconds
    }

    pub fn target_count(&self) -> usize {
        self.shared.lock().unwrap().config.targets.len()
    }

    fn snapshot(&self) -> Snapshot {
        let g = self.shared.lock().unwrap();
        let statuses = g
            .config
            .targets
            .iter()
            .map(|t| {
                g.statuses.get(&t.id).cloned().unwrap_or(TargetStatus {
                    target_id: t.id.clone(),
                    last_ping: None,
                    ports: Vec::new(),
                })
            })
            .collect();
        Snapshot {
            interval_seconds: g.config.interval_seconds,
            targets: g.config.targets.clone(),
            statuses,
        }
    }

    /// Queue a message to every subscriber, pruning any whose client thread
    /// has gone away (its receiver is dropped, so `send` fails).
    fn broadcast(&self, msg: &ServerMessage) {
        let senders: Vec<(u64, mpsc::Sender<ServerMessage>)> = {
            let g = self.shared.lock().unwrap();
            g.subscribers.iter().map(|s| (s.id, s.tx.clone())).collect()
        };
        let mut dead = Vec::new();
        for (id, tx) in senders {
            if tx.send(msg.clone()).is_err() {
                dead.push(id);
            }
        }
        if !dead.is_empty() {
            let mut g = self.shared.lock().unwrap();
            g.subscribers.retain(|s| !dead.contains(&s.id));
        }
    }

    fn poke_probe_loop(&self) {
        self.shared.lock().unwrap().poke = true;
        self.wake.notify_all();
    }

    fn remove_subscriber(&self, id: u64) {
        let mut g = self.shared.lock().unwrap();
        g.subscribers.retain(|s| s.id != id);
    }

    /// Apply one config mutation: build the new config, **save it first**,
    /// then commit to memory. Returns the reply to send.
    fn mutate(&self, cmd: &ClientMessage) -> ServerMessage {
        let (request_id, outcome) = match cmd {
            ClientMessage::AddTarget { request_id, target } => {
                (*request_id, self.apply(|cfg| add_target(cfg, target)))
            }
            ClientMessage::UpdateTarget { request_id, target } => {
                (*request_id, self.apply(|cfg| update_target(cfg, target)))
            }
            ClientMessage::RemoveTarget {
                request_id,
                target_id,
            } => (*request_id, self.apply(|cfg| remove_target(cfg, target_id))),
            ClientMessage::ReorderTargets { request_id, order } => {
                (*request_id, self.apply(|cfg| reorder_targets(cfg, order)))
            }
            ClientMessage::SetInterval {
                request_id,
                interval_seconds,
            } => (
                *request_id,
                self.apply(|cfg| {
                    cfg.interval_seconds =
                        (*interval_seconds).clamp(MIN_INTERVAL_S, MAX_INTERVAL_S);
                    Ok(())
                }),
            ),
            _ => unreachable!("mutate() called with a non-mutating message"),
        };

        match outcome {
            Ok(()) => ServerMessage::Ack { request_id },
            Err((kind, message)) => ServerMessage::Error {
                request_id,
                kind,
                message,
            },
        }
    }

    fn apply<F>(&self, edit: F) -> Result<(), (ErrorKind, String)>
    where
        F: FnOnce(&mut TargetsConfig) -> Result<(), (ErrorKind, String)>,
    {
        let mut g = self.shared.lock().unwrap();
        let mut next = g.config.clone();
        edit(&mut next)?;
        self.loader.save(&next).map_err(|e| {
            (
                ErrorKind::Internal,
                format!("config failed to persist: {e}"),
            )
        })?;
        // Drop statuses for targets that no longer exist.
        g.statuses
            .retain(|id, _| next.targets.iter().any(|t| &t.id == id));
        g.config = next;
        g.poke = true;
        self.wake.notify_all();
        drop(g);

        let g = self.shared.lock().unwrap();
        let changed = ServerMessage::ConfigChanged {
            interval_seconds: g.config.interval_seconds,
            targets: g.config.targets.clone(),
        };
        drop(g);
        self.broadcast(&changed);
        Ok(())
    }
}

// ---- config edits ----------------------------------------------------------

fn add_target(cfg: &mut TargetsConfig, target: &Target) -> Result<(), (ErrorKind, String)> {
    if cfg.targets.iter().any(|t| t.id == target.id) {
        return Err((
            ErrorKind::DuplicateTarget,
            format!("a target with id '{}' already exists", target.id),
        ));
    }
    cfg.targets.push(target.clone());
    Ok(())
}

fn update_target(cfg: &mut TargetsConfig, target: &Target) -> Result<(), (ErrorKind, String)> {
    match cfg.targets.iter_mut().find(|t| t.id == target.id) {
        Some(slot) => {
            *slot = target.clone();
            Ok(())
        }
        None => Err((
            ErrorKind::UnknownTarget,
            format!("no target with id '{}'", target.id),
        )),
    }
}

fn remove_target(cfg: &mut TargetsConfig, target_id: &str) -> Result<(), (ErrorKind, String)> {
    let before = cfg.targets.len();
    cfg.targets.retain(|t| t.id != target_id);
    if cfg.targets.len() == before {
        return Err((
            ErrorKind::UnknownTarget,
            format!("no target with id '{target_id}'"),
        ));
    }
    Ok(())
}

fn reorder_targets(cfg: &mut TargetsConfig, order: &[String]) -> Result<(), (ErrorKind, String)> {
    let mut have: Vec<&str> = cfg.targets.iter().map(|t| t.id.as_str()).collect();
    let mut want: Vec<&str> = order.iter().map(String::as_str).collect();
    have.sort_unstable();
    want.sort_unstable();
    if have != want {
        return Err((
            ErrorKind::InvalidRequest,
            "reorder id set does not match the current targets".into(),
        ));
    }
    cfg.targets
        .sort_by_key(|t| order.iter().position(|id| *id == t.id));
    Ok(())
}

// ---- probing ---------------------------------------------------------------

/// L7 runs only after TCP connects (the `ServiceCheck` contract).
fn probe_port(
    http: &HttpServiceCheck,
    target: &Target,
    port: &pingy_core::models::TargetPort,
    tcp_res: &TcpProbeResult,
) -> PortProbeResult {
    let l7 = if tcp_res.connected {
        port.check
            .as_ref()
            .map(|_| http.check(target, port, PROBE_TIMEOUT))
    } else {
        None
    };
    let health = if !tcp_res.connected {
        PortHealth::Down
    } else if matches!(&l7, Some(r) if !r.ok) {
        PortHealth::Degraded
    } else {
        PortHealth::Ok
    };
    PortProbeResult {
        target_id: target.id.clone(),
        port: port.number,
        health,
        tcp_rtt_ms: tcp_res.rtt_ms,
        l7_rtt_ms: l7.as_ref().and_then(|r| r.rtt_ms),
        tcp_status: tcp_res.status.clone(),
        l7_status: l7.map(|r| r.status),
        at: SystemTime::now(),
    }
}

fn probe_round(
    pinger: &Pinger,
    tcp: &TcpPortProbe,
    http: &HttpServiceCheck,
    targets: &[Target],
) -> Vec<(PingResult, Vec<PortProbeResult>)> {
    thread::scope(|sc| {
        let handles: Vec<_> = targets
            .iter()
            .map(|t| {
                sc.spawn(move || {
                    let ping = pinger.ping(t, PROBE_TIMEOUT);
                    let ports = t
                        .ports
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .map(|p| {
                            let tcp_res = tcp.probe(t, p.number, PROBE_TIMEOUT);
                            probe_port(http, t, p, &tcp_res)
                        })
                        .collect();
                    (ping, ports)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

fn probe_loop(agent: Arc<Agent>) {
    let pinger = Pinger::new();
    let tcp = TcpPortProbe::new();
    let http = HttpServiceCheck::new();

    loop {
        if agent.is_shutting_down() {
            return;
        }
        let round_start = Instant::now();
        let (targets, interval_s) = {
            let g = agent.shared.lock().unwrap();
            (
                g.config.targets.clone(),
                g.config.interval_seconds.max(1) as u64,
            )
        };

        let results = probe_round(&pinger, &tcp, &http, &targets);

        let mut updates = Vec::new();
        {
            let mut g = agent.shared.lock().unwrap();
            for (target, (ping, ports)) in targets.iter().zip(&results) {
                g.statuses.insert(
                    target.id.clone(),
                    TargetStatus {
                        target_id: target.id.clone(),
                        last_ping: Some(ping.clone()),
                        ports: ports.clone(),
                    },
                );
                updates.push(ServerMessage::PingUpdate {
                    result: ping.clone(),
                });
                for p in ports {
                    updates.push(ServerMessage::PortUpdate { result: p.clone() });
                }
            }
        }
        for u in &updates {
            agent.broadcast(u);
        }

        // Sleep out the rest of the interval; a poke ends the wait early.
        let interval = Duration::from_secs(interval_s);
        let elapsed = round_start.elapsed();
        let remaining = interval.saturating_sub(elapsed);
        let g = agent.shared.lock().unwrap();
        let (mut g, _) = agent
            .wake
            .wait_timeout_while(g, remaining, |s| !s.poke && !agent.is_shutting_down())
            .unwrap();
        g.poke = false;
    }
}

// ---- per-client protocol ---------------------------------------------------

fn handle_client(agent: Arc<Agent>, mut pipe: File) {
    let sub_id = agent.next_sub_id.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = mpsc::channel::<ServerMessage>();

    'conn: loop {
        if agent.is_shutting_down() {
            break;
        }
        // 1) Push out anything the probe loop / other clients queued for us.
        while let Ok(m) = rx.try_recv() {
            if write_message_flush(&mut pipe, &m).is_err() {
                break 'conn;
            }
        }

        // 2) Only read when a frame has actually started arriving — a parked
        //    blocking read would stall our own writes (module docs).
        match bytes_available(&pipe) {
            Ok(0) => {
                thread::sleep(POLL_INTERVAL);
                continue;
            }
            Ok(_) => {}
            Err(_) => break, // peer went away
        }
        let msg = match try_read_message::<_, ClientMessage>(&mut pipe) {
            Ok(Some(m)) => m,
            // Clean EOF, broken pipe, or garbage: the connection is over
            // either way — drop it and let the client reconnect.
            Ok(None) | Err(_) => break,
        };

        // 3) Handle it; replies go out inline (this thread owns the pipe).
        let mut replies: Vec<ServerMessage> = Vec::new();
        match &msg {
            ClientMessage::Hello { protocol_version } => {
                if *protocol_version == PROTOCOL_VERSION {
                    replies.push(ServerMessage::Welcome {
                        protocol_version: PROTOCOL_VERSION,
                        agent_version: env!("CARGO_PKG_VERSION").to_string(),
                    });
                    replies.push(ServerMessage::Snapshot(agent.snapshot()));
                } else {
                    let _ = write_message_flush(
                        &mut pipe,
                        &ServerMessage::Error {
                            request_id: None,
                            kind: ErrorKind::UnsupportedProtocol,
                            message: format!(
                                "agent speaks protocol {PROTOCOL_VERSION}, client sent {protocol_version}"
                            ),
                        },
                    );
                    break;
                }
            }
            ClientMessage::GetSnapshot => {
                replies.push(ServerMessage::Snapshot(agent.snapshot()));
            }
            ClientMessage::Subscribe => {
                let mut g = agent.shared.lock().unwrap();
                if !g.subscribers.iter().any(|s| s.id == sub_id) {
                    g.subscribers.push(Subscriber {
                        id: sub_id,
                        tx: tx.clone(),
                    });
                }
            }
            ClientMessage::Unsubscribe => {
                agent.remove_subscriber(sub_id);
            }
            ClientMessage::ProbeNow { .. } => {
                // v1 pokes a full round; per-target probing can come with the
                // widget's "retry this card" affordance.
                agent.poke_probe_loop();
            }
            ClientMessage::AddTarget { .. }
            | ClientMessage::UpdateTarget { .. }
            | ClientMessage::RemoveTarget { .. }
            | ClientMessage::ReorderTargets { .. }
            | ClientMessage::SetInterval { .. } => {
                replies.push(agent.mutate(&msg));
            }
        }
        for r in &replies {
            if write_message_flush(&mut pipe, r).is_err() {
                break 'conn;
            }
        }
    }

    agent.remove_subscriber(sub_id);
    disconnect(&pipe);
}

/// Serve the pipe: spawn the probe loop, then accept clients and give each
/// its own thread. Returns `Ok(())` after [`Agent::shutdown`], `Err` only on
/// an accept error while still meant to be running.
pub fn serve(agent: Arc<Agent>, pipe_name: &str) -> io::Result<()> {
    *agent.serving_pipe.lock().unwrap() = Some(pipe_name.to_string());
    {
        let agent = agent.clone();
        thread::spawn(move || probe_loop(agent));
    }
    let listener = PipeListener::new(pipe_name);
    loop {
        let client = match listener.accept() {
            Ok(c) => c,
            Err(_) if agent.is_shutting_down() => return Ok(()),
            Err(e) => return Err(e),
        };
        if agent.is_shutting_down() {
            // The connection that woke us is shutdown()'s throwaway client.
            drop(client);
            return Ok(());
        }
        let agent = agent.clone();
        thread::spawn(move || handle_client(agent, client));
    }
}
