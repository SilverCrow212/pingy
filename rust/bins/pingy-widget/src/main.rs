//! Pingy widget — Rust UI shell (Phase 4, first slice).
//!
//! A native Win32 window drawing a **grid of live target cards**: each card
//! shows label/host, the UP / NO PING / DOWN badge, last latency colored by
//! its tier, avg/max over the window, and a 30-dot recent-history strip — all
//! computed by `pingy_core::health` (the ported `TargetStatusViewModel`
//! rules). A status bar rolls everything up (`ALL UP` / `DEGRADED n/m` /
//! `ALL DOWN`) next to this device's identity.
//!
//! Toolkit decision: the plan leaned Slint/egui, but either would add
//! hundreds of vendored crates and their `windows-sys` versions risk the
//! windows-gnu dlltool gap. This shell instead hand-rolls Win32/GDI the same
//! way the icmp/schannel/local_host probes hand-roll their FFI — zero new
//! deps, air-gap tree untouched. If Phase 4 outgrows GDI painting, that is
//! the moment to revisit the toolkit question with an ADR.
//!
//! Data comes from one of two sources, hot-swapped by a background worker
//! (the plan's bring-up posture): **agent mode** connects to the Phase 3
//! agent's named pipe (`pingy-ipc` handshake → snapshot → subscribe → live
//! `PingUpdate`/`PortUpdate` stream — config and probing owned by the agent),
//! and **direct mode** is the fallback whenever the pipe is absent or drops —
//! the widget loads `config/targets.json` itself and probes via `pingy-core`
//! exactly like the C# widget's direct path, retrying the pipe every round.
//! Either way the widget owns its health ring buffers (`CardHealth` — health
//! is never on the wire) and publishes a render-ready view under a mutex +
//! `WM_APP_REFRESH`; the UI thread only paints that view.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("pingy-widget is Windows-only (Win32 shell + IcmpSendEcho probing).");
}

#[cfg(windows)]
mod win32;

#[cfg(windows)]
fn main() {
    app::run();
}

#[cfg(windows)]
mod app {
    use std::collections::HashMap;
    use std::fs::{File, OpenOptions};
    use std::ptr;
    use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::thread;
    use std::time::{Duration, Instant};

    use pingy_core::config::{AppSettings, CloseBehavior, JsonTargetLoader, SettingsStore};
    use pingy_core::health::{
        global_health, Badge, CardHealth, ChartPoint, ChartSeries, Tier, Tone, MINI_DOTS_COUNT,
        WINDOW,
    };
    use pingy_core::models::{PingResult, PortHealth, ServiceCheckResult, Target, TcpProbeResult};
    use pingy_core::probing::{HttpServiceCheck, Pinger, TcpPortProbe};
    use pingy_core::util::local_host;
    use pingy_ipc::{
        read_message, try_read_message, write_message_flush, ClientMessage, ServerMessage,
        PROTOCOL_VERSION,
    };

    use crate::win32::*;

    const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

    // ---- palette (C# widget dark theme; tier colors from health.rs docs) ----
    const BG: u32 = rgb(10, 13, 23);
    const CARD_BG: u32 = rgb(17, 23, 38);
    const CARD_BORDER: u32 = rgb(35, 45, 68);
    const TEXT: u32 = rgb(228, 233, 242);
    const DIM: u32 = rgb(139, 151, 175);

    fn tier_color(t: Tier) -> u32 {
        match t {
            Tier::Lan => rgb(0, 240, 255),
            Tier::Good => rgb(34, 197, 94),
            Tier::Fair | Tier::Unknown => rgb(255, 230, 0),
            Tier::Poor => rgb(255, 140, 0),
            Tier::Bad | Tier::Fail => rgb(255, 46, 99),
        }
    }

    fn badge_color(b: Badge) -> u32 {
        match b {
            Badge::Up => rgb(34, 197, 94),
            Badge::NoPing => rgb(255, 230, 0),
            Badge::Down => rgb(255, 46, 99),
            Badge::Init => DIM,
        }
    }

    fn tone_color(t: Tone) -> u32 {
        match t {
            Tone::Cyan => rgb(0, 240, 255),
            Tone::Yellow => rgb(255, 230, 0),
            Tone::Magenta => rgb(255, 46, 153),
        }
    }

    // ---- view state published by the worker, painted by the UI thread ------

    #[derive(Clone)]
    struct CardView {
        id: String,
        title: String,
        sub: String,
        badge: Badge,
        accent: Tier,
        overall: Tier,
        rtt: String,
        info: String,
        chart: Option<ChartSeries>,
        dots: Vec<Option<Tier>>,
        // Sort/filter inputs (C# TargetStatusViewModel's Label/Host/
        // StatusSortKey/RttSortKey + Tags). Cards are published in manual
        // (config) order; the painter applies the selected sort + tag filter
        // so a click re-sorts instantly instead of waiting a probe round.
        sort_label: String,
        sort_host: String,
        status_key: i32,
        rtt_key: f64,
        tags: Vec<String>,
    }

    #[derive(Clone)]
    struct AppView {
        cards: Vec<CardView>,
        tone: Tone,
        status: String,
        /// Union of tags across all targets, sorted — the filter chip row.
        chips: Vec<String>,
    }

    impl Default for AppView {
        fn default() -> Self {
            Self {
                cards: Vec::new(),
                tone: Tone::Yellow,
                status: "starting…".into(),
                chips: Vec::new(),
            }
        }
    }

    // ---- sort + filter state (UI-owned; painter applies both) --------------

    /// The C# widget's seven `SortChoices`, same order; index 0 = the manual
    /// default that adds no sort.
    const SORT_LABELS: [&str; 7] = [
        "MANUAL ORDER",
        "LABEL A→Z",
        "LABEL Z→A",
        "HOST A→Z",
        "STATUS (DOWN first)",
        "LATENCY (HIGH→LOW)",
        "LATENCY (LOW→HIGH)",
    ];

    static SORT_MODE: AtomicUsize = AtomicUsize::new(0);
    static ACTIVE_TAGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    /// The tag-filter predicate (C# `TargetFilter`): no chips selected =
    /// everything passes; otherwise any tag overlap shows the card.
    fn passes_filter(card: &CardView, active: &[String]) -> bool {
        active.is_empty() || card.tags.iter().any(|t| active.contains(t))
    }

    /// Filtered indices in sorted order. Stable sort, so equal keys keep
    /// manual order (matches `CollectionView`'s stable `SortDescriptions`).
    fn visible_order(cards: &[CardView]) -> Vec<usize> {
        let active = ACTIVE_TAGS.lock().unwrap().clone();
        let mut idx: Vec<usize> = (0..cards.len())
            .filter(|&i| passes_filter(&cards[i], &active))
            .collect();
        match SORT_MODE.load(Ordering::Relaxed) {
            1 => idx.sort_by(|&a, &b| cards[a].sort_label.cmp(&cards[b].sort_label)),
            2 => idx.sort_by(|&a, &b| cards[b].sort_label.cmp(&cards[a].sort_label)),
            3 => idx.sort_by(|&a, &b| cards[a].sort_host.cmp(&cards[b].sort_host)),
            4 => idx.sort_by_key(|&i| cards[i].status_key),
            5 => idx.sort_by(|&a, &b| cards[b].rtt_key.total_cmp(&cards[a].rtt_key)),
            6 => idx.sort_by(|&a, &b| cards[a].rtt_key.total_cmp(&cards[b].rtt_key)),
            _ => {} // manual order
        }
        idx
    }

    /// Clickable regions, rebuilt by every paint pass and hit-tested on
    /// `WM_LBUTTONDOWN`. UI-thread only.
    #[derive(Clone)]
    enum HitAction {
        SortButton,
        Chip(String),
        Card(String),
    }

    static HIT_REGIONS: Mutex<Vec<(Rect, HitAction)>> = Mutex::new(Vec::new());

    // ---- drag-reorder state + UI→worker command queue -----------------------

    /// A card drag in progress (UI thread only). Armed on card mouse-down;
    /// `dragging` flips once the pointer moves past the threshold — which is
    /// also the moment the sort resets to MANUAL ORDER (the locked C# rule:
    /// a drag always wins over sort).
    #[derive(Clone)]
    struct DragState {
        id: String,
        origin: Point,
        current: Point,
        dragging: bool,
    }

    static DRAG: Mutex<Option<DragState>> = Mutex::new(None);

    /// Commands the UI thread queues for the worker (which owns the pipe /
    /// the config). Drained by the agent session's poll loop and by direct
    /// mode's sleep ticks.
    enum UiCommand {
        Reorder(Vec<String>),
    }

    static UI_COMMANDS: Mutex<Vec<UiCommand>> = Mutex::new(Vec::new());

    fn drain_commands() -> Vec<UiCommand> {
        std::mem::take(&mut *UI_COMMANDS.lock().unwrap())
    }

    /// Grid slot index under a client point, clamped to the card count.
    /// Mirrors the paint loop's layout math (`TOPBAR_H + TOOLBAR_H` header,
    /// wrap at the window width).
    fn grid_slot_at(client: Rect, scale: f32, pt: Point, n: usize) -> usize {
        let sc = |v: i32| (v as f32 * scale).round() as i32;
        let grid_top = sc(TOPBAR_H) + sc(TOOLBAR_H);
        let (cw, ch, gap) = (sc(CARD_W), sc(CARD_H), sc(GAP));
        let cols = ((client.width() - gap) / (cw + gap)).max(1);
        let col = ((pt.x - gap).max(0) / (cw + gap)).min(cols - 1);
        let row = (pt.y - grid_top - gap).max(0) / (ch + gap);
        ((row * cols + col) as usize).min(n.saturating_sub(1))
    }

    static VIEW: Mutex<Option<AppView>> = Mutex::new(None);
    static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);

    // ---- "this device" identity, refreshed on network change ---------------

    static IDENTITY: Mutex<String> = Mutex::new(String::new());

    fn identity_snapshot() -> String {
        IDENTITY.lock().unwrap().clone()
    }

    fn refresh_identity() {
        *IDENTITY.lock().unwrap() = identity_line();
    }

    /// C# `NetworkChange.NetworkAddressChanged` parity: park until the IPv4
    /// address table changes, re-derive the identity readout, repaint. The
    /// debounce sleep coalesces the burst of notifications one reconnect
    /// fires; on error, back off instead of spinning.
    fn network_watcher() {
        loop {
            if local_host::wait_for_address_change() {
                thread::sleep(Duration::from_millis(500));
                refresh_identity();
                let hwnd = MAIN_HWND.load(Ordering::Acquire);
                if hwnd != 0 {
                    unsafe {
                        InvalidateRect(hwnd, ptr::null(), 0);
                    }
                }
            } else {
                thread::sleep(Duration::from_secs(30));
            }
        }
    }

    // ---- persisted settings (config/settings.json next to the exe) ---------

    static SETTINGS: Mutex<Option<AppSettings>> = Mutex::new(None);

    fn settings() -> AppSettings {
        SETTINGS.lock().unwrap().clone().unwrap_or_default()
    }

    /// Mutate + persist. Save failures are swallowed like the C# store did —
    /// a broken settings file must never take the widget down. Callers clamp
    /// values themselves; `sanitized()` resets out-of-range to defaults
    /// rather than clamping (the C# rule), which is not what a wheel step
    /// wants.
    fn update_settings(f: impl FnOnce(&mut AppSettings)) {
        let mut g = SETTINGS.lock().unwrap();
        let mut s = g.clone().unwrap_or_default();
        f(&mut s);
        let _ = SettingsStore::new(None).save(&s);
        *g = Some(s);
    }

    fn view_snapshot() -> AppView {
        VIEW.lock().unwrap().clone().unwrap_or_default()
    }

    fn publish(view: AppView) {
        *VIEW.lock().unwrap() = Some(view);
        let hwnd = MAIN_HWND.load(Ordering::Acquire);
        if hwnd != 0 {
            unsafe {
                PostMessageW(hwnd, WM_APP_REFRESH, 0, 0);
                InvalidateRect(hwnd, ptr::null(), 0);
            }
        }
    }

    // ---- data sources: agent pipe (preferred), direct probing (fallback) ---

    fn classify_port(tcp: &TcpProbeResult, l7: Option<&ServiceCheckResult>) -> PortHealth {
        if !tcp.connected {
            PortHealth::Down
        } else if matches!(l7, Some(r) if !r.ok) {
            PortHealth::Degraded
        } else {
            PortHealth::Ok
        }
    }

    fn identity_line() -> String {
        let info = local_host::describe();
        let mut s = info.device_name.clone();
        if let Some(cidr) = info.cidr() {
            s.push_str(" · ");
            s.push_str(&cidr);
        }
        if let Some(gw) = &info.gateway {
            s.push_str(" · gw ");
            s.push_str(gw);
        }
        s
    }

    enum Source {
        /// Fed by the agent over the named pipe; carries the agent's version.
        Agent(String),
        /// Widget probes via `pingy-core` itself (pipe absent/down).
        Direct,
    }

    /// One state, both sources: targets + interval (from the agent's snapshot
    /// or the local config), latest raw results, and the widget-owned health
    /// ring buffers. `hist` survives source switches so a pipe flap doesn't
    /// blank 90 samples of history.
    struct Model {
        targets: Vec<Target>,
        interval_seconds: i32,
        hist: HashMap<String, CardHealth>,
        latest_ping: HashMap<String, PingResult>,
        latest_ports: HashMap<String, HashMap<u16, PortHealth>>,
        source: Source,
    }

    impl Model {
        fn new() -> Self {
            Self {
                targets: Vec::new(),
                interval_seconds: 3,
                hist: HashMap::new(),
                latest_ping: HashMap::new(),
                latest_ports: HashMap::new(),
                source: Source::Direct,
            }
        }

        fn source_label(&self) -> String {
            match &self.source {
                Source::Agent(v) => format!("agent v{v}"),
                Source::Direct => "direct".into(),
            }
        }

        fn set_targets(&mut self, targets: Vec<Target>, interval_seconds: i32) {
            self.targets = targets;
            self.interval_seconds = interval_seconds.max(1);
            self.hist
                .retain(|id, _| self.targets.iter().any(|t| &t.id == id));
            self.latest_ping
                .retain(|id, _| self.targets.iter().any(|t| &t.id == id));
            self.latest_ports
                .retain(|id, _| self.targets.iter().any(|t| &t.id == id));
        }

        /// Fold a ping into the health history. Dedupe by the probe's `at`
        /// timestamp: a reconnect snapshot re-delivers the last known result,
        /// which must not count as a second sample.
        fn record_ping(&mut self, ping: PingResult) {
            let dup = self
                .latest_ping
                .get(&ping.target_id)
                .is_some_and(|prev| prev.at == ping.at);
            if !dup {
                self.hist
                    .entry(ping.target_id.clone())
                    .or_default()
                    .push(ping.success, ping.rtt_ms);
            }
            self.latest_ping.insert(ping.target_id.clone(), ping);
        }

        /// Apply a manual order (list of target ids) to the target list.
        fn reorder(&mut self, order: &[String]) {
            self.targets
                .sort_by_key(|t| order.iter().position(|id| *id == t.id));
        }

        fn record_port(&mut self, target_id: &str, port: u16, health: PortHealth) {
            self.latest_ports
                .entry(target_id.to_string())
                .or_default()
                .insert(port, health);
        }

        /// Fold one agent message into the model.
        fn apply(&mut self, msg: ServerMessage) {
            match msg {
                ServerMessage::Snapshot(s) => {
                    self.set_targets(s.targets, s.interval_seconds);
                    for st in s.statuses {
                        if let Some(p) = st.last_ping {
                            self.record_ping(p);
                        }
                        for pr in st.ports {
                            self.record_port(&pr.target_id, pr.port, pr.health);
                        }
                    }
                }
                ServerMessage::ConfigChanged {
                    interval_seconds,
                    targets,
                } => self.set_targets(targets, interval_seconds),
                ServerMessage::PingUpdate { result } => self.record_ping(result),
                ServerMessage::PortUpdate { result } => {
                    self.record_port(&result.target_id, result.port, result.health)
                }
                // Welcome is consumed by the handshake; Ack/Error matter once
                // the widget sends mutations (add/edit dialogs, later Phase 4).
                ServerMessage::Welcome { .. }
                | ServerMessage::Ack { .. }
                | ServerMessage::Error { .. } => {}
            }
        }

        /// Render-ready view of the current state (same card semantics as the
        /// C# widget; ports not yet probed this session get no ✓/!/✗ mark and
        /// don't count against health).
        fn rebuild(&self) -> AppView {
            if self.targets.is_empty() {
                return AppView {
                    tone: Tone::Yellow,
                    status: format!(
                        "no targets — edit config/targets.json next to the exe · {}",
                        self.source_label()
                    ),
                    ..Default::default()
                };
            }

            let never_probed = CardHealth::default();
            let mut cards = Vec::with_capacity(self.targets.len());
            let mut badges = Vec::with_capacity(self.targets.len());

            for target in &self.targets {
                let card = self.hist.get(&target.id).unwrap_or(&never_probed);
                let ports: Vec<(u16, Option<PortHealth>)> = target
                    .ports
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .map(|p| {
                        let h = self
                            .latest_ports
                            .get(&target.id)
                            .and_then(|m| m.get(&p.number))
                            .copied();
                        (p.number, h)
                    })
                    .collect();
                let port_health: Vec<PortHealth> = ports.iter().filter_map(|(_, h)| *h).collect();
                let badge = card.badge(&port_health);
                let tiers = card.evaluate(&port_health);
                let stats = card.stats();
                badges.push(badge);

                let mut sub = target.host.clone();
                for (num, h) in &ports {
                    let mark = match h {
                        Some(PortHealth::Ok) => "✓",
                        Some(PortHealth::Degraded) => "!",
                        Some(PortHealth::Down) => "✗",
                        None => "",
                    };
                    sub.push_str(&format!("  :{num}{mark}"));
                }

                let ping = self.latest_ping.get(&target.id);
                let rtt = match ping {
                    Some(p) if p.success => format!("{:.1} ms", p.rtt_ms.unwrap_or(0.0)),
                    _ => "—".into(),
                };
                let info = match ping {
                    Some(p) if p.success => match (stats.avg_ms, stats.max_ms) {
                        (Some(avg), Some(max)) => format!("avg {avg:.1} · max {max:.1}"),
                        _ => String::new(),
                    },
                    Some(p) => p.status.clone(),
                    None => String::new(),
                };

                let title = target.label.clone().unwrap_or_else(|| target.host.clone());
                cards.push(CardView {
                    id: target.id.clone(),
                    sort_label: title.to_lowercase(),
                    sort_host: target.host.to_lowercase(),
                    status_key: badge.status_sort_key(),
                    rtt_key: card.rtt_sort_key(),
                    tags: target.tags.clone().unwrap_or_default(),
                    title,
                    sub,
                    badge,
                    accent: tiers.accent,
                    overall: tiers.overall,
                    rtt,
                    info,
                    chart: card.chart_series(),
                    dots: card.recent_tiers(MINI_DOTS_COUNT),
                });
            }

            let mut chips: Vec<String> = self
                .targets
                .iter()
                .flat_map(|t| t.tags.as_deref().unwrap_or(&[]).iter().cloned())
                .collect();
            chips.sort();
            chips.dedup();

            let g = global_health(&badges);
            AppView {
                cards,
                tone: g.tone,
                status: format!(
                    "{} · {} targets · every {}s · {}",
                    g.label,
                    self.targets.len(),
                    self.interval_seconds,
                    self.source_label()
                ),
                chips,
            }
        }
    }

    // ---- agent mode --------------------------------------------------------

    /// Client side of the named pipe needs no FFI: `OpenOptions` on
    /// `\\.\pipe\...` connects to a waiting server instance.
    fn try_connect() -> Option<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(pingy_ipc::PIPE_NAME)
            .ok()
    }

    /// Speak the protocol until the connection drops: handshake, then fold
    /// the snapshot + live stream into the model. Subscribing after `Hello`
    /// arms the push stream; `ProbeNow` freshens the data immediately instead
    /// of waiting out the agent's current interval.
    fn agent_session(model: &mut Model, mut pipe: File) {
        if write_message_flush(
            &mut pipe,
            &ClientMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .is_err()
        {
            return;
        }
        match read_message::<_, ServerMessage>(&mut pipe) {
            Ok(ServerMessage::Welcome { agent_version, .. }) => {
                model.source = Source::Agent(agent_version);
            }
            // Version-mismatch Error, garbage, or a dropped pipe: not our
            // agent — the caller falls back to direct probing.
            _ => return,
        }
        if write_message_flush(&mut pipe, &ClientMessage::Subscribe).is_err() {
            return;
        }
        let _ = write_message_flush(&mut pipe, &ClientMessage::ProbeNow { target_id: None });

        // Session loop, same single-owner peek-before-read shape as the
        // agent's client threads: a parked blocking read would stall our own
        // writes on this pipe, so drain queued UI commands first, then only
        // read when a frame has actually started arriving. The Snapshot
        // queued behind Welcome is the first frame through.
        let mut next_request_id: u64 = 1;
        loop {
            for cmd in drain_commands() {
                match cmd {
                    UiCommand::Reorder(order) => {
                        // Optimistic local apply; the agent's ConfigChanged
                        // broadcast confirms (or corrects) it.
                        model.reorder(&order);
                        let msg = ClientMessage::ReorderTargets {
                            request_id: Some(next_request_id),
                            order,
                        };
                        next_request_id += 1;
                        if write_message_flush(&mut pipe, &msg).is_err() {
                            return;
                        }
                    }
                }
            }

            match pipe_bytes_available(&pipe) {
                Ok(0) => {
                    thread::sleep(Duration::from_millis(15));
                    continue;
                }
                Ok(_) => {}
                Err(_) => return,
            }
            match try_read_message::<_, ServerMessage>(&mut pipe) {
                Ok(Some(ServerMessage::Error { .. })) => {
                    // A command was rejected (e.g. reorder raced a config
                    // change) — our optimistic state may be wrong; resync.
                    if write_message_flush(&mut pipe, &ClientMessage::GetSnapshot).is_err() {
                        return;
                    }
                }
                Ok(Some(msg)) => {
                    model.apply(msg);
                    publish(model.rebuild());
                }
                Ok(None) | Err(_) => return,
            }
        }
    }

    // ---- direct mode -------------------------------------------------------

    /// Probe via `pingy-core` (the C# widget's direct path) until the agent's
    /// pipe appears; returns the connected pipe. Config is loaded from disk
    /// once per fallback entry — in agent mode it comes over the wire instead.
    fn direct_until_pipe(model: &mut Model) -> File {
        model.source = Source::Direct;
        let loader = JsonTargetLoader::new(None);
        let mut cfg = match loader.load() {
            Ok(cfg) => {
                model.set_targets(cfg.targets.clone(), cfg.interval_seconds);
                publish(model.rebuild());
                Some(cfg)
            }
            Err(e) => {
                // Keep whatever targets the model already has (e.g. from a
                // just-lost agent session) and surface the error.
                publish(AppView {
                    tone: Tone::Magenta,
                    status: format!("config error: {e} · direct"),
                    ..Default::default()
                });
                None
            }
        };

        // In direct mode the widget owns the config, so UI commands apply
        // locally with the same save-first policy as the agent.
        let mut handle_commands = |model: &mut Model| {
            for cmd in drain_commands() {
                match cmd {
                    UiCommand::Reorder(order) => {
                        model.reorder(&order);
                        if let Some(cfg) = cfg.as_mut() {
                            cfg.targets = model.targets.clone();
                            let _ = loader.save(cfg);
                        }
                        publish(model.rebuild());
                    }
                }
            }
        };

        let pinger = Pinger::new();
        let tcp = TcpPortProbe::new();
        let http = HttpServiceCheck::new();

        loop {
            if model.targets.is_empty() {
                // Nothing to probe; just watch for the agent (which may have
                // config of its own) at a gentle cadence.
                thread::sleep(Duration::from_secs(2));
            } else {
                let round_start = Instant::now();
                let targets = model.targets.clone();

                // Fan out to all targets in parallel, like the C# widget's
                // probe loop; results come back in target order.
                let results: Vec<(PingResult, Vec<(u16, PortHealth)>)> = thread::scope(|sc| {
                    let handles: Vec<_> = targets
                        .iter()
                        .map(|t| {
                            let (pinger, tcp, http) = (&pinger, &tcp, &http);
                            sc.spawn(move || {
                                let ping = pinger.ping(t, PROBE_TIMEOUT);
                                let ports: Vec<(u16, PortHealth)> = t
                                    .ports
                                    .as_deref()
                                    .unwrap_or(&[])
                                    .iter()
                                    .map(|p| {
                                        let tcp_res = tcp.probe(t, p.number, PROBE_TIMEOUT);
                                        let l7 = p
                                            .check
                                            .as_ref()
                                            .map(|_| http.check(t, p, PROBE_TIMEOUT));
                                        (p.number, classify_port(&tcp_res, l7.as_ref()))
                                    })
                                    .collect();
                                (ping, ports)
                            })
                        })
                        .collect();
                    handles.into_iter().map(|h| h.join().unwrap()).collect()
                });

                for (target, (ping, ports)) in targets.iter().zip(results) {
                    model.record_ping(ping);
                    for (num, h) in ports {
                        model.record_port(&target.id, num, h);
                    }
                }
                publish(model.rebuild());

                // Sleep out the interval in short ticks so a queued UI
                // command (drag-reorder) applies promptly, not next round.
                let interval = Duration::from_secs(model.interval_seconds as u64);
                let deadline = round_start + interval;
                loop {
                    handle_commands(model);
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    thread::sleep((deadline - now).min(Duration::from_millis(100)));
                }
            }

            // Pipe check *after* the round: also spaces out retries when an
            // agent is reachable but the handshake keeps failing (version
            // mismatch), instead of spinning reconnect attempts.
            if let Some(pipe) = try_connect() {
                return pipe;
            }
        }
    }

    // ---- worker ------------------------------------------------------------

    fn worker() {
        let mut model = Model::new();
        // Prefer the agent from the very first paint if it's already up.
        let mut pipe = try_connect();
        loop {
            if let Some(p) = pipe.take() {
                agent_session(&mut model, p);
            }
            pipe = Some(direct_until_pipe(&mut model));
        }
    }

    // ---- painting ----------------------------------------------------------

    /// Card geometry in 96-dpi units; scaled at paint time.
    const CARD_W: i32 = 270;
    const CARD_H: i32 = 164;
    const GAP: i32 = 12;
    const PAD: i32 = 12;
    const TOPBAR_H: i32 = 40;
    /// Sort button + tag chip row under the top bar.
    const TOOLBAR_H: i32 = 30;
    /// Sparkline band inside the card (between the avg/max line and the dot
    /// strip), same 96-dpi units.
    const CHART_TOP: i32 = 106;
    const CHART_BOTTOM: i32 = 136;

    struct Painter {
        hdc: Hdc,
        scale: f32,
    }

    impl Painter {
        fn sc(&self, v: i32) -> i32 {
            (v as f32 * self.scale).round() as i32
        }

        fn font(&self, height: i32, weight: i32) -> Handle {
            let face = wide("Segoe UI");
            unsafe {
                CreateFontW(
                    -self.sc(height),
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    0,
                    0,
                    CLEARTYPE_QUALITY,
                    0,
                    face.as_ptr(),
                )
            }
        }

        fn fill(&self, r: Rect, color: u32) {
            unsafe {
                let b = CreateSolidBrush(color);
                FillRect(self.hdc, &r, b);
                DeleteObject(b);
            }
        }

        fn round_rect(&self, r: Rect, radius: i32, fill: u32, border: Option<u32>) {
            unsafe {
                let brush = CreateSolidBrush(fill);
                let pen = match border {
                    Some(c) => CreatePen(PS_SOLID, 1, c),
                    None => GetStockObject(NULL_PEN),
                };
                let ob = SelectObject(self.hdc, brush);
                let op = SelectObject(self.hdc, pen);
                RoundRect(self.hdc, r.left, r.top, r.right, r.bottom, radius, radius);
                SelectObject(self.hdc, ob);
                SelectObject(self.hdc, op);
                DeleteObject(brush);
                if border.is_some() {
                    DeleteObject(pen);
                }
            }
        }

        fn circle(&self, cx: i32, cy: i32, radius: i32, color: u32) {
            unsafe {
                let brush = CreateSolidBrush(color);
                let pen = GetStockObject(NULL_PEN);
                let ob = SelectObject(self.hdc, brush);
                let op = SelectObject(self.hdc, pen);
                Ellipse(self.hdc, cx - radius, cy - radius, cx + radius, cy + radius);
                SelectObject(self.hdc, ob);
                SelectObject(self.hdc, op);
                DeleteObject(brush);
            }
        }

        /// Success-only latency sparkline (C# `BuildLatencyGeometry` render):
        /// one polyline per run — timeouts split runs, so they show as true
        /// gaps — and isolated successes become nubs (small dots) so a single
        /// good ping between outages stays visible. Y auto-scales to the
        /// window's min..max (higher latency plots higher); a flat series
        /// draws mid-band.
        fn chart(&self, r: Rect, series: &ChartSeries, color: u32) {
            let span = (WINDOW - 1).max(1) as f32;
            let range = series.max_ms - series.min_ms;
            let inset = self.sc(2);
            let (top, bottom) = (r.top + inset, r.bottom - inset);
            let map = |pt: &ChartPoint| -> Point {
                let x = r.left + ((pt.slot as f32 / span) * (r.width() - 1) as f32).round() as i32;
                let y = if range < 0.5 {
                    (top + bottom) / 2
                } else {
                    let t = ((pt.rtt_ms - series.min_ms) / range) as f32;
                    bottom - (t * (bottom - top) as f32).round() as i32
                };
                Point { x, y }
            };
            unsafe {
                let pen = CreatePen(PS_SOLID, self.sc(1).max(1), color);
                let op = SelectObject(self.hdc, pen);
                for run in &series.runs {
                    if run.len() == 1 {
                        let pt = map(&run[0]);
                        self.circle(pt.x, pt.y, self.sc(2).max(2), color);
                    } else {
                        let pts: Vec<Point> = run.iter().map(&map).collect();
                        Polyline(self.hdc, pts.as_ptr(), pts.len() as i32);
                    }
                }
                SelectObject(self.hdc, op);
                DeleteObject(pen);
            }
        }

        /// Rounded-rect border only (NULL_BRUSH keeps the interior).
        fn outline(&self, r: Rect, radius: i32, color: u32, width: i32) {
            unsafe {
                let pen = CreatePen(PS_SOLID, width, color);
                let ob = SelectObject(self.hdc, GetStockObject(NULL_BRUSH));
                let op = SelectObject(self.hdc, pen);
                RoundRect(self.hdc, r.left, r.top, r.right, r.bottom, radius, radius);
                SelectObject(self.hdc, ob);
                SelectObject(self.hdc, op);
                DeleteObject(pen);
            }
        }

        /// Pixel width of `s` in `font` (DT_CALCRECT).
        fn measure(&self, s: &str, font: Handle) -> i32 {
            unsafe {
                let of = SelectObject(self.hdc, font);
                let w = wide_n(s);
                let mut r = Rect::default();
                DrawTextW(
                    self.hdc,
                    w.as_ptr(),
                    w.len() as i32,
                    &mut r,
                    DT_CALCRECT | DT_NOPREFIX | DT_SINGLELINE,
                );
                SelectObject(self.hdc, of);
                r.width()
            }
        }

        fn text(&self, s: &str, mut r: Rect, font: Handle, color: u32, flags: u32) {
            if s.is_empty() {
                return;
            }
            unsafe {
                let of = SelectObject(self.hdc, font);
                SetTextColor(self.hdc, color);
                let w = wide_n(s);
                DrawTextW(
                    self.hdc,
                    w.as_ptr(),
                    w.len() as i32,
                    &mut r,
                    flags | DT_NOPREFIX | DT_SINGLELINE,
                );
                SelectObject(self.hdc, of);
            }
        }
    }

    fn paint(hdc: Hdc, client: Rect, scale: f32) {
        let view = view_snapshot();
        let p = Painter { hdc, scale };
        unsafe {
            SetBkMode(hdc, TRANSPARENT);
        }

        p.fill(client, BG);

        let f_brand = p.font(15, FW_BOLD);
        let f_title = p.font(14, FW_SEMIBOLD);
        let f_big = p.font(23, FW_BOLD);
        let f_small = p.font(11, FW_NORMAL);
        let f_badge = p.font(11, FW_BOLD);

        // ---- top bar: brand · rollup status · device identity ----
        let pad = p.sc(PAD);
        let bar_h = p.sc(TOPBAR_H);
        let bar = Rect::new(pad, 0, client.right - pad, bar_h);
        p.text("PINGY", bar, f_brand, TEXT, DT_LEFT | DT_VCENTER);
        let status_r = Rect::new(pad + p.sc(70), 0, client.right - pad, bar_h);
        p.text(
            &view.status,
            status_r,
            f_badge,
            tone_color(view.tone),
            DT_LEFT | DT_VCENTER,
        );
        p.text(
            &identity_snapshot(),
            bar,
            f_small,
            DIM,
            DT_RIGHT | DT_VCENTER,
        );

        // ---- toolbar: sort button + tag filter chips ----
        let tb_h = p.sc(TOOLBAR_H);
        let mut hits: Vec<(Rect, HitAction)> = Vec::new();
        {
            let (ct, cb) = (bar_h + p.sc(2), bar_h + tb_h - p.sc(4));
            let mut cx = pad;

            let sort_text = format!(
                "SORT: {} ▾",
                SORT_LABELS[SORT_MODE.load(Ordering::Relaxed).min(SORT_LABELS.len() - 1)]
            );
            let bw = p.measure(&sort_text, f_badge) + p.sc(20);
            let btn = Rect::new(cx, ct, cx + bw, cb);
            p.round_rect(btn, p.sc(6), CARD_BG, Some(CARD_BORDER));
            p.text(&sort_text, btn, f_badge, TEXT, DT_CENTER | DT_VCENTER);
            hits.push((btn, HitAction::SortButton));
            cx = btn.right + p.sc(10);

            let active = ACTIVE_TAGS.lock().unwrap().clone();
            for chip in &view.chips {
                let w = p.measure(chip, f_badge) + p.sc(16);
                if cx + w > client.right - pad {
                    break; // chip overflow: drop the rest this frame
                }
                let r = Rect::new(cx, ct, cx + w, cb);
                let selected = active.contains(chip);
                if selected {
                    p.round_rect(r, p.sc(10), rgb(0, 240, 255), None);
                    p.text(chip, r, f_badge, BG, DT_CENTER | DT_VCENTER);
                } else {
                    p.round_rect(r, p.sc(10), CARD_BG, Some(CARD_BORDER));
                    p.text(chip, r, f_badge, DIM, DT_CENTER | DT_VCENTER);
                }
                hits.push((r, HitAction::Chip(chip.clone())));
                cx = r.right + p.sc(6);
            }
        }

        // ---- card grid (wraps to the window width) ----
        let grid_top = bar_h + tb_h;
        let cw = p.sc(CARD_W);
        let ch = p.sc(CARD_H);
        let gap = p.sc(GAP);
        let cols = ((client.width() - gap) / (cw + gap)).max(1);

        let order = visible_order(&view.cards);
        if order.is_empty() {
            let msg = if view.cards.is_empty() {
                "no cards yet"
            } else {
                "no cards match the tag filter"
            };
            let r = Rect::new(client.left, grid_top, client.right, client.bottom);
            p.text(msg, r, f_small, DIM, DT_CENTER | DT_VCENTER);
        }

        for (slot, &ci) in order.iter().enumerate() {
            let card = &view.cards[ci];
            let col = (slot as i32) % cols;
            let row = (slot as i32) / cols;
            let x = gap + col * (cw + gap);
            let y = grid_top + gap + row * (ch + gap);
            hits.push((
                Rect::new(x, y, x + cw, y + ch),
                HitAction::Card(card.id.clone()),
            ));

            // Card body + top accent strip (device accent tier).
            p.round_rect(
                Rect::new(x, y, x + cw, y + ch),
                p.sc(10),
                CARD_BG,
                Some(CARD_BORDER),
            );
            p.round_rect(
                Rect::new(x + p.sc(8), y + p.sc(5), x + cw - p.sc(8), y + p.sc(10)),
                p.sc(4),
                tier_color(card.accent),
                None,
            );

            let left = x + pad;
            let right = x + cw - pad;

            // Badge (top-right) + overall-rollup dot beside it.
            let badge_r = Rect::new(left, y + p.sc(16), right, y + p.sc(32));
            p.text(
                card.badge.as_str(),
                badge_r,
                f_badge,
                badge_color(card.badge),
                DT_RIGHT | DT_VCENTER,
            );
            // Rough badge-text width (chars × ~9 px) to place the dot beside it.
            let badge_w = p.sc(9) * card.badge.as_str().len() as i32;
            p.circle(
                right - badge_w - p.sc(12),
                y + p.sc(24),
                p.sc(4),
                tier_color(card.overall),
            );

            // Title + host/ports line.
            let title_r = Rect::new(left, y + p.sc(14), right - p.sc(70), y + p.sc(34));
            p.text(
                &card.title,
                title_r,
                f_title,
                TEXT,
                DT_LEFT | DT_END_ELLIPSIS,
            );
            let sub_r = Rect::new(left, y + p.sc(36), right, y + p.sc(52));
            p.text(&card.sub, sub_r, f_small, DIM, DT_LEFT | DT_END_ELLIPSIS);

            // Latency, tier-colored, with avg/max (or failure status) below.
            let rtt_r = Rect::new(left, y + p.sc(56), right, y + p.sc(86));
            p.text(
                &card.rtt,
                rtt_r,
                f_big,
                tier_color(card.accent),
                DT_LEFT | DT_VCENTER,
            );
            let info_r = Rect::new(left, y + p.sc(88), right, y + p.sc(102));
            p.text(&card.info, info_r, f_small, DIM, DT_LEFT | DT_END_ELLIPSIS);

            // Latency sparkline over the 60-sample window.
            if let Some(series) = &card.chart {
                let chart_r = Rect::new(left, y + p.sc(CHART_TOP), right, y + p.sc(CHART_BOTTOM));
                p.chart(chart_r, series, tier_color(card.accent));
            }

            // 30-dot recent history strip.
            let dot = p.sc(6);
            let step = p.sc(8);
            let dy = y + ch - pad - dot;
            for (j, d) in card.dots.iter().enumerate() {
                if let Some(tier) = d {
                    let dx = left + (j as i32) * step;
                    if dx + dot > right {
                        break;
                    }
                    p.fill(Rect::new(dx, dy, dx + dot, dy + dot), tier_color(*tier));
                }
            }
        }
        *HIT_REGIONS.lock().unwrap() = hits;

        // ---- drag-reorder drop indicator ----
        let drag = DRAG.lock().unwrap().clone();
        if let Some(d) = drag.filter(|d| d.dragging) {
            if !order.is_empty() {
                let drop = grid_slot_at(client, scale, d.current, order.len());
                let col = (drop as i32) % cols;
                let row = (drop as i32) / cols;
                let x = gap + col * (cw + gap);
                let y = grid_top + gap + row * (ch + gap);
                p.outline(
                    Rect::new(x, y, x + cw, y + ch),
                    p.sc(10),
                    rgb(0, 240, 255),
                    p.sc(2).max(2),
                );
            }
        }

        unsafe {
            DeleteObject(f_brand);
            DeleteObject(f_title);
            DeleteObject(f_big);
            DeleteObject(f_small);
            DeleteObject(f_badge);
        }
    }

    // ---- chrome: layered opacity, tray icon, close behavior ----------------

    fn apply_opacity(hwnd: Hwnd) {
        let alpha = (settings().opacity.clamp(0.3, 1.0) * 255.0) as u8;
        unsafe {
            SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA);
        }
    }

    /// Minimal `NOTIFYICONDATAW`: zero it, fill what NIM_ADD/NIM_DELETE read.
    unsafe fn tray_data(hwnd: Hwnd) -> NotifyIconDataW {
        let mut d: NotifyIconDataW = std::mem::zeroed();
        d.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
        d.h_wnd = hwnd;
        d.u_id = 1;
        d
    }

    unsafe fn tray_add(hwnd: Hwnd) {
        let mut d = tray_data(hwnd);
        d.u_flags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        d.u_callback_message = WM_APP_TRAY;
        d.h_icon = LoadIconW(0, IDI_APPLICATION);
        let tip = wide("Pingy — network monitor");
        d.sz_tip[..tip.len().min(128)].copy_from_slice(&tip[..tip.len().min(128)]);
        Shell_NotifyIconW(NIM_ADD, &mut d);
    }

    unsafe fn tray_remove(hwnd: Hwnd) {
        let mut d = tray_data(hwnd);
        Shell_NotifyIconW(NIM_DELETE, &mut d);
    }

    unsafe fn toggle_window_visible(hwnd: Hwnd) {
        if IsWindowVisible(hwnd) != 0 {
            ShowWindow(hwnd, SW_HIDE);
        } else {
            ShowWindow(hwnd, SW_SHOW);
            SetForegroundWindow(hwnd);
        }
    }

    unsafe fn tray_menu(hwnd: Hwnd) {
        const CMD_TOGGLE: usize = 1;
        const CMD_TOPMOST: usize = 2;
        const CMD_EXIT: usize = 3;

        let menu = CreatePopupMenu();
        let visible = IsWindowVisible(hwnd) != 0;
        let toggle_label = wide(if visible { "Hide" } else { "Show" });
        AppendMenuW(menu, MF_STRING, CMD_TOGGLE, toggle_label.as_ptr());
        let topmost_flag = if settings().always_on_top {
            MF_CHECKED
        } else {
            0
        };
        let topmost_label = wide("Always on top");
        AppendMenuW(
            menu,
            MF_STRING | topmost_flag,
            CMD_TOPMOST,
            topmost_label.as_ptr(),
        );
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        let exit_label = wide("Exit");
        AppendMenuW(menu, MF_STRING, CMD_EXIT, exit_label.as_ptr());

        // Foreground first, or the menu won't dismiss on an outside click
        // (the classic Shell_NotifyIcon quirk).
        SetForegroundWindow(hwnd);
        let mut pt = Point::default();
        GetCursorPos(&mut pt);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD,
            pt.x,
            pt.y,
            0,
            hwnd,
            ptr::null(),
        );
        DestroyMenu(menu);

        match cmd as usize {
            CMD_TOGGLE => toggle_window_visible(hwnd),
            CMD_TOPMOST => {
                let on = !settings().always_on_top;
                update_settings(|s| s.always_on_top = on);
                SetWindowPos(
                    hwnd,
                    if on { HWND_TOPMOST } else { HWND_NOTOPMOST },
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE,
                );
            }
            CMD_EXIT => {
                DestroyWindow(hwnd);
            }
            _ => {}
        }
    }

    /// Sort picker: the seven modes as a popup menu anchored under the sort
    /// button, current mode checked (the C# ComboBox equivalent).
    unsafe fn sort_menu(hwnd: Hwnd, anchor: Rect) {
        const CMD_BASE: usize = 100;
        let menu = CreatePopupMenu();
        let current = SORT_MODE.load(Ordering::Relaxed);
        for (i, label) in SORT_LABELS.iter().enumerate() {
            let flag = if i == current { MF_CHECKED } else { 0 };
            let text = wide(label);
            AppendMenuW(menu, MF_STRING | flag, CMD_BASE + i, text.as_ptr());
        }
        let mut pt = Point {
            x: anchor.left,
            y: anchor.bottom,
        };
        ClientToScreen(hwnd, &mut pt);
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD,
            pt.x,
            pt.y,
            0,
            hwnd,
            ptr::null(),
        ) as usize;
        DestroyMenu(menu);
        if (CMD_BASE..CMD_BASE + SORT_LABELS.len()).contains(&cmd) {
            SORT_MODE.store(cmd - CMD_BASE, Ordering::Relaxed);
            InvalidateRect(hwnd, ptr::null(), 0);
        }
    }

    /// Toggle a tag chip in the filter set (C# `TagChipViewModel.IsSelected`).
    fn toggle_chip(name: &str) {
        let mut tags = ACTIVE_TAGS.lock().unwrap();
        if let Some(pos) = tags.iter().position(|t| t == name) {
            tags.remove(pos);
        } else {
            tags.push(name.to_string());
        }
    }

    /// Complete a card drag: compute the drop slot, reorder the published
    /// view for instant feedback, and queue the new order for the worker
    /// (pipe `ReorderTargets` in agent mode, config save in direct mode).
    unsafe fn finish_drag(hwnd: Hwnd, id: &str, pt: Point) {
        let mut client = Rect::default();
        GetClientRect(hwnd, &mut client);
        let dpi = GetDpiForWindow(hwnd);
        let scale = (if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }) * settings().zoom as f32;

        let mut order: Vec<String> = {
            let v = VIEW.lock().unwrap();
            match v.as_ref() {
                Some(view) => view.cards.iter().map(|c| c.id.clone()).collect(),
                None => return,
            }
        };
        if order.len() < 2 {
            return;
        }
        let drop = grid_slot_at(client, scale, pt, order.len());
        let Some(from) = order.iter().position(|x| x == id) else {
            return;
        };
        if from != drop {
            let moved = order.remove(from);
            order.insert(drop, moved);
        }

        {
            let mut v = VIEW.lock().unwrap();
            if let Some(view) = v.as_mut() {
                view.cards
                    .sort_by_key(|c| order.iter().position(|id| *id == c.id));
            }
        }
        UI_COMMANDS.lock().unwrap().push(UiCommand::Reorder(order));
        InvalidateRect(hwnd, ptr::null(), 0);
    }

    /// C# `CloseBehavior` parity: `Ask` prompts on first close and remembers
    /// the pick; afterwards the close button silently does what was chosen
    /// (the tray menu's Exit always quits).
    unsafe fn handle_close(hwnd: Hwnd) {
        match settings().close_behavior {
            CloseBehavior::MinimizeToTray => {
                ShowWindow(hwnd, SW_HIDE);
            }
            CloseBehavior::Exit => {
                DestroyWindow(hwnd);
            }
            CloseBehavior::Ask => {
                let text = wide(
                    "Keep Pingy running in the tray?\n\n\
                     Yes — minimize to tray (remembered)\n\
                     No — exit (remembered)",
                );
                let caption = wide("Pingy");
                match MessageBoxW(
                    hwnd,
                    text.as_ptr(),
                    caption.as_ptr(),
                    MB_YESNOCANCEL | MB_ICONQUESTION,
                ) {
                    IDYES => {
                        update_settings(|s| s.close_behavior = CloseBehavior::MinimizeToTray);
                        ShowWindow(hwnd, SW_HIDE);
                    }
                    IDNO => {
                        update_settings(|s| s.close_behavior = CloseBehavior::Exit);
                        DestroyWindow(hwnd);
                    }
                    _ => {} // Cancel: stay open, keep asking next time
                }
            }
        }
    }

    // ---- window plumbing ---------------------------------------------------

    unsafe extern "system" fn wndproc(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize {
        match msg {
            WM_PAINT => {
                let mut ps = PaintStruct {
                    hdc: 0,
                    f_erase: 0,
                    rc_paint: Rect::default(),
                    f_restore: 0,
                    f_inc_update: 0,
                    rgb_reserved: [0; 32],
                };
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut client = Rect::default();
                GetClientRect(hwnd, &mut client);

                // Double-buffer: draw to a memory bitmap, blit once.
                let mem = CreateCompatibleDC(hdc);
                let bmp = CreateCompatibleBitmap(hdc, client.width(), client.height());
                let old = SelectObject(mem, bmp);

                let dpi = GetDpiForWindow(hwnd);
                let dpi_scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
                let scale = dpi_scale * settings().zoom as f32;
                paint(mem, client, scale);

                BitBlt(
                    hdc,
                    0,
                    0,
                    client.width(),
                    client.height(),
                    mem,
                    0,
                    0,
                    SRCCOPY,
                );
                SelectObject(mem, old);
                DeleteObject(bmp);
                DeleteDC(mem);
                EndPaint(hwnd, &ps);
                0
            }
            WM_APP_REFRESH => {
                InvalidateRect(hwnd, ptr::null(), 0);
                0
            }
            WM_SIZE => {
                InvalidateRect(hwnd, ptr::null(), 0);
                0
            }
            WM_ERASEBKGND => 1, // fully painted in WM_PAINT — kills flicker
            // Frameless: with WS_THICKFRAME the system still wants to dress
            // the window; claiming the whole rect as client area (return 0)
            // removes the chrome while keeping interactive resize + shadow.
            WM_NCCALCSIZE if wparam != 0 => 0,
            WM_NCHITTEST => {
                let x = (lparam & 0xFFFF) as u16 as i16 as i32;
                let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
                let mut r = Rect::default();
                GetWindowRect(hwnd, &mut r);
                let dpi = GetDpiForWindow(hwnd);
                let m = ((8 * dpi as i32) / 96).max(4); // resize border width
                let (left, right) = (x < r.left + m, x >= r.right - m);
                let (top, bottom) = (y < r.top + m, y >= r.bottom - m);
                if top && left {
                    return HTTOPLEFT;
                }
                if top && right {
                    return HTTOPRIGHT;
                }
                if bottom && left {
                    return HTBOTTOMLEFT;
                }
                if bottom && right {
                    return HTBOTTOMRIGHT;
                }
                if top {
                    return HTTOP;
                }
                if bottom {
                    return HTBOTTOM;
                }
                if left {
                    return HTLEFT;
                }
                if right {
                    return HTRIGHT;
                }
                // The top bar doubles as the drag handle (no title bar).
                let scale = (dpi as f32 / 96.0) * settings().zoom as f32;
                if y < r.top + (TOPBAR_H as f32 * scale).round() as i32 {
                    return HTCAPTION;
                }
                HTCLIENT
            }
            WM_GETMINMAXINFO => {
                let mmi = &mut *(lparam as *mut MinMaxInfo);
                mmi.pt_min_track_size = Point { x: 340, y: 200 };
                0
            }
            WM_MOUSEWHEEL => {
                let keys = wparam & 0xFFFF;
                let delta = (((wparam >> 16) & 0xFFFF) as u16 as i16 as i32) / 120;
                if keys & MK_CONTROL != 0 && delta != 0 {
                    if keys & MK_SHIFT != 0 {
                        // Ctrl+Shift+wheel: opacity in 0.05 steps.
                        let v = (settings().opacity + 0.05 * delta as f64).clamp(0.3, 1.0);
                        update_settings(|s| s.opacity = v);
                        apply_opacity(hwnd);
                    } else {
                        // Ctrl+wheel: zoom in 0.1 steps.
                        let v = (settings().zoom + 0.1 * delta as f64).clamp(0.6, 2.0);
                        update_settings(|s| s.zoom = v);
                        InvalidateRect(hwnd, ptr::null(), 0);
                    }
                    0
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }
            WM_LBUTTONDOWN => {
                let x = (lparam & 0xFFFF) as u16 as i16 as i32;
                let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
                let hit = HIT_REGIONS
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
                    .map(|(r, a)| (*r, a.clone()));
                match hit {
                    Some((r, HitAction::SortButton)) => sort_menu(hwnd, r),
                    Some((_, HitAction::Chip(name))) => {
                        toggle_chip(&name);
                        InvalidateRect(hwnd, ptr::null(), 0);
                    }
                    // Arm a potential drag — unless a filter is active
                    // (C# CanReorder: no dropping into a filtered subset).
                    Some((_, HitAction::Card(id))) if ACTIVE_TAGS.lock().unwrap().is_empty() => {
                        let pt = Point { x, y };
                        *DRAG.lock().unwrap() = Some(DragState {
                            id,
                            origin: pt,
                            current: pt,
                            dragging: false,
                        });
                        SetCapture(hwnd);
                    }
                    _ => {}
                }
                0
            }
            WM_MOUSEMOVE => {
                let x = (lparam & 0xFFFF) as u16 as i16 as i32;
                let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
                let mut armed = DRAG.lock().unwrap();
                if let Some(d) = armed.as_mut() {
                    if wparam & MK_LBUTTON == 0 {
                        *armed = None;
                        drop(armed);
                        ReleaseCapture();
                    } else {
                        d.current = Point { x, y };
                        let past_threshold =
                            (x - d.origin.x).abs() > 6 || (y - d.origin.y).abs() > 6;
                        if !d.dragging && past_threshold {
                            d.dragging = true;
                            // The locked rule: a drag always wins over sort.
                            SORT_MODE.store(0, Ordering::Relaxed);
                        }
                        if d.dragging {
                            InvalidateRect(hwnd, ptr::null(), 0);
                        }
                    }
                }
                0
            }
            WM_LBUTTONUP => {
                let state = DRAG.lock().unwrap().take();
                if state.is_some() {
                    ReleaseCapture();
                }
                if let Some(d) = state.filter(|d| d.dragging) {
                    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
                    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
                    finish_drag(hwnd, &d.id, Point { x, y });
                }
                0
            }
            WM_CAPTURECHANGED => {
                // Capture stolen (alt-tab, menu…) — abandon any drag cleanly.
                *DRAG.lock().unwrap() = None;
                InvalidateRect(hwnd, ptr::null(), 0);
                0
            }
            WM_CLOSE => {
                handle_close(hwnd);
                0
            }
            WM_APP_TRAY => {
                match lparam as u32 {
                    WM_LBUTTONUP => toggle_window_visible(hwnd),
                    WM_RBUTTONUP => tray_menu(hwnd),
                    _ => {}
                }
                0
            }
            WM_DPICHANGED => {
                // lparam -> suggested new window rect at the new DPI.
                let r = &*(lparam as *const Rect);
                SetWindowPos(
                    hwnd,
                    0,
                    r.left,
                    r.top,
                    r.width(),
                    r.height(),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                InvalidateRect(hwnd, ptr::null(), 0);
                0
            }
            WM_DESTROY => {
                tray_remove(hwnd);
                MAIN_HWND.store(0, Ordering::Release);
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    pub fn run() {
        unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            *SETTINGS.lock().unwrap() = Some(SettingsStore::new(None).load());
            refresh_identity();

            let hinstance = GetModuleHandleW(ptr::null());
            let class_name = wide("PingyWidget");
            let wc = WndClassExW {
                cb_size: std::mem::size_of::<WndClassExW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfn_wnd_proc: wndproc,
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance: hinstance,
                h_icon: 0,
                h_cursor: LoadCursorW(0, IDC_ARROW),
                hbr_background: 0,
                lpsz_menu_name: ptr::null(),
                lpsz_class_name: class_name.as_ptr(),
                h_icon_sm: 0,
            };
            if RegisterClassExW(&wc) == 0 {
                return;
            }

            let title = wide("Pingy (Rust)");
            // Frameless (WM_NCCALCSIZE claims the frame) but WS_THICKFRAME
            // keeps interactive resize + the DWM shadow; layered for opacity.
            let topmost = if settings().always_on_top {
                WS_EX_TOPMOST
            } else {
                0
            };
            let hwnd = CreateWindowExW(
                topmost | WS_EX_APPWINDOW | WS_EX_LAYERED,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP | WS_THICKFRAME | WS_VISIBLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                900,
                560,
                0,
                0,
                hinstance,
                ptr::null(),
            );
            if hwnd == 0 {
                return;
            }
            MAIN_HWND.store(hwnd, Ordering::Release);
            apply_opacity(hwnd);
            try_round_corners(hwnd);
            tray_add(hwnd);
            ShowWindow(hwnd, SW_SHOW);

            thread::spawn(worker);
            thread::spawn(network_watcher);

            let mut msg = Msg {
                hwnd: 0,
                message: 0,
                w_param: 0,
                l_param: 0,
                time: 0,
                pt: Point::default(),
                l_private: 0,
            };
            while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}
