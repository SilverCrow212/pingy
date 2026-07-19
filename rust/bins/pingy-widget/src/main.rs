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
mod dialog;
#[cfg(windows)]
mod form;
#[cfg(windows)]
mod map;
#[cfg(windows)]
mod paint;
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
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::thread;
    use std::time::{Duration, Instant};

    use pingy_core::config::scenarios::{ScenarioSet, ScenarioStore};
    use pingy_core::config::{AppSettings, CloseBehavior, JsonTargetLoader, SettingsStore};
    use pingy_core::health::{
        global_health, Badge, CardHealth, ChartSeries, Tier, Tone, MINI_DOTS_COUNT,
    };
    use pingy_core::models::{PingResult, PortHealth, ServiceCheckResult, Target, TcpProbeResult};
    use pingy_core::probing::{HttpServiceCheck, Pinger, TcpPortProbe};
    use pingy_core::util::local_host;
    use pingy_ipc::{
        read_message, try_read_message, write_message_flush, ClientMessage, ServerMessage,
        PROTOCOL_VERSION,
    };

    use crate::dialog;
    use crate::form::{self, TargetForm};
    use crate::map::{self, HostStatus};
    use crate::paint::*;
    use crate::win32::*;

    const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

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

    // ---- network-map view --------------------------------------------------

    /// Which view the window is showing. The card grid stays the default —
    /// the map is an additional view, not a replacement.
    static MAP_MODE: AtomicBool = AtomicBool::new(false);
    /// Index into `ScenarioSet::scenarios`; clamped by `map::selected`.
    static MAP_INDEX: AtomicUsize = AtomicUsize::new(0);
    /// Loaded once and cached — scenarios are externally curated and change
    /// only when someone drops in a new export, never during a probe round.
    static SCENARIOS: Mutex<Option<ScenarioSet>> = Mutex::new(None);

    fn scenarios() -> ScenarioSet {
        let mut slot = SCENARIOS.lock().unwrap();
        if slot.is_none() {
            // A missing file is not an error: scenarios are optional and
            // externally curated, so an absent one means "no map yet".
            *slot = Some(ScenarioStore::new(None).load_or_default());
        }
        slot.clone().unwrap_or_default()
    }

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
        AddButton,
        Chip(String),
        Card(String),
        /// Switch between the card grid and the network map.
        ToggleView,
        /// Advance to the next scenario (building/floor) in the map view.
        NextScenario,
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
        Add(Target),
        Update(Target),
        Remove(String),
    }

    static UI_COMMANDS: Mutex<Vec<UiCommand>> = Mutex::new(Vec::new());

    fn drain_commands() -> Vec<UiCommand> {
        std::mem::take(&mut *UI_COMMANDS.lock().unwrap())
    }

    fn queue_command(cmd: UiCommand) {
        UI_COMMANDS.lock().unwrap().push(cmd);
    }

    /// A one-off message shown in the status bar instead of the rollup —
    /// currently only a rejected mutation. Cleared once it has been shown for
    /// `NOTICE_TTL`, so a transient failure doesn't pin the status line.
    static NOTICE: Mutex<Option<(String, Instant)>> = Mutex::new(None);
    const NOTICE_TTL: Duration = Duration::from_secs(8);

    fn set_notice(text: String) {
        *NOTICE.lock().unwrap() = Some((text, Instant::now()));
    }

    fn take_notice() -> Option<String> {
        let mut slot = NOTICE.lock().unwrap();
        match slot.as_ref() {
            Some((_, at)) if at.elapsed() >= NOTICE_TTL => {
                *slot = None;
                None
            }
            Some((text, _)) => Some(text.clone()),
            None => None,
        }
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

    /// The targets behind the current view, for the UI thread to seed the edit
    /// dialog and to slug new ids against. `AppView` deliberately carries only
    /// render-ready strings, and it is cloned on every paint — putting the
    /// full config here keeps that cheap. Written by `Model::rebuild`, the one
    /// funnel every publish passes through.
    static TARGETS: Mutex<Vec<Target>> = Mutex::new(Vec::new());

    fn targets_snapshot() -> Vec<Target> {
        TARGETS.lock().unwrap().clone()
    }

    // ---- "this device" identity, refreshed on network change ---------------

    static IDENTITY: Mutex<String> = Mutex::new(String::new());
    /// The structured form behind `IDENTITY`. The map needs the prefix length
    /// to decide whether a router is even routable from here, and it must
    /// track network changes: walking to another floor's wifi changes which
    /// routers we can legitimately claim anything about.
    static LOCAL_HOST: Mutex<Option<local_host::LocalHostInfo>> = Mutex::new(None);

    fn identity_snapshot() -> String {
        IDENTITY.lock().unwrap().clone()
    }

    fn local_host_snapshot() -> Option<local_host::LocalHostInfo> {
        LOCAL_HOST.lock().unwrap().clone()
    }

    fn refresh_identity() {
        let info = local_host::describe();
        *IDENTITY.lock().unwrap() = identity_line(&info);
        *LOCAL_HOST.lock().unwrap() = Some(info);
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
            if IN_PROMPT.load(Ordering::SeqCst) {
                dbg_log("  publish() from worker while prompt is up");
            }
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

    fn identity_line(info: &local_host::LocalHostInfo) -> String {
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
            // Keep history only for ids that survive *and* still point at the
            // same host. A re-pointed target is a different network entity, so
            // carrying its samples forward would plot latency that host never
            // had (C# `UpdateTargetAsync`'s host-changed reset) — and this
            // catches the edit whichever side made it, ours or the agent's.
            let keep = |id: &String| {
                targets.iter().any(|t| {
                    &t.id == id
                        && self
                            .targets
                            .iter()
                            .find(|old| &old.id == id)
                            .is_none_or(|old| old.host.eq_ignore_ascii_case(&t.host))
                })
            };
            self.hist.retain(|id, _| keep(id));
            self.latest_ping.retain(|id, _| keep(id));
            self.latest_ports.retain(|id, _| keep(id));

            self.targets = targets;
            self.interval_seconds = interval_seconds.max(1);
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

        /// Apply a config mutation locally — direct mode's equivalent of the
        /// agent's `mutate`. In agent mode the same edit comes back as a
        /// `ConfigChanged` broadcast instead, so this is not called there.
        /// Routing every change through `set_targets` keeps one owner of the
        /// history-pruning rules.
        fn mutate(&mut self, cmd: &UiCommand) {
            let mut targets = self.targets.clone();
            match cmd {
                UiCommand::Reorder(order) => {
                    targets.sort_by_key(|t| order.iter().position(|id| *id == t.id))
                }
                UiCommand::Add(target) => targets.push(target.clone()),
                UiCommand::Update(target) => {
                    if let Some(slot) = targets.iter_mut().find(|t| t.id == target.id) {
                        *slot = target.clone();
                    }
                }
                UiCommand::Remove(id) => targets.retain(|t| &t.id != id),
            }
            self.set_targets(targets, self.interval_seconds);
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
            *TARGETS.lock().unwrap() = self.targets.clone();

            if self.targets.is_empty() {
                return AppView {
                    tone: Tone::Yellow,
                    status: match take_notice() {
                        Some(notice) => notice,
                        None => format!("no targets · {}", self.source_label()),
                    },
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
            let (tone, status) = match take_notice() {
                Some(notice) => (Tone::Magenta, notice),
                None => (
                    g.tone,
                    format!(
                        "{} · {} targets · every {}s · {}",
                        g.label,
                        self.targets.len(),
                        self.interval_seconds,
                        self.source_label()
                    ),
                ),
            };
            AppView {
                cards,
                tone,
                status,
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
                let request_id = Some(next_request_id);
                next_request_id += 1;
                let msg = match cmd {
                    UiCommand::Reorder(order) => {
                        // Reorder alone applies optimistically: a drag must
                        // not visibly snap back for a pipe round trip. The
                        // add/edit/delete edits are rarer and already feel
                        // like a commit, so they wait for the agent's
                        // ConfigChanged — that keeps the widget from ever
                        // showing a target the agent rejected.
                        model.reorder(&order);
                        publish(model.rebuild());
                        ClientMessage::ReorderTargets { request_id, order }
                    }
                    UiCommand::Add(target) => ClientMessage::AddTarget { request_id, target },
                    UiCommand::Update(target) => ClientMessage::UpdateTarget { request_id, target },
                    UiCommand::Remove(target_id) => ClientMessage::RemoveTarget {
                        request_id,
                        target_id,
                    },
                };
                if write_message_flush(&mut pipe, &msg).is_err() {
                    return;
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
                Ok(Some(ServerMessage::Error { kind, message, .. })) => {
                    // A command was rejected (e.g. an edit raced a config
                    // change) — say so, then resync, since any optimistic
                    // state we applied may now be wrong.
                    set_notice(format!("agent rejected the change ({kind:?}): {message}"));
                    publish(model.rebuild());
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
        // locally with the same save-first policy as the agent: persist, and
        // only keep the change in the view if it reached disk — otherwise the
        // grid would show a target that vanishes on the next restart.
        let mut handle_commands = |model: &mut Model| {
            for cmd in drain_commands() {
                let before = model.targets.clone();
                model.mutate(&cmd);
                match cfg.as_mut() {
                    Some(cfg) => {
                        cfg.targets = model.targets.clone();
                        if let Err(e) = loader.save(cfg) {
                            set_notice(format!("could not save targets.json: {e}"));
                            cfg.targets = before.clone();
                            model.set_targets(before, model.interval_seconds);
                        }
                    }
                    // The config never loaded, so there is nothing to write
                    // into — roll back rather than show an edit that only
                    // exists until the next restart.
                    None => {
                        set_notice("config not loaded — edit not saved".into());
                        model.set_targets(before, model.interval_seconds);
                    }
                }
                publish(model.rebuild());
            }
        };

        let pinger = Pinger::new();
        let tcp = TcpPortProbe::new();
        let http = HttpServiceCheck::new();

        loop {
            if model.targets.is_empty() {
                // Nothing to probe; watch for the agent (which may have config
                // of its own) at a gentle cadence — but still drain commands,
                // or adding the very first target would never take effect.
                for _ in 0..20 {
                    handle_commands(model);
                    if !model.targets.is_empty() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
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

            // ADD sits first — it's the only control that creates state, and
            // the accent fill marks it as the primary action.
            let add_text = "+ ADD";
            let aw = p.measure(add_text, f_badge) + p.sc(20);
            let add_btn = Rect::new(cx, ct, cx + aw, cb);
            p.round_rect(add_btn, p.sc(6), ACCENT, None);
            p.text(add_text, add_btn, f_badge, BG, DT_CENTER | DT_VCENTER);
            hits.push((add_btn, HitAction::AddButton));
            cx = add_btn.right + p.sc(8);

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

            // View toggle. Only offered when there is a map to show — an
            // absent scenarios.json means the button would lead nowhere.
            let set = scenarios();
            if !set.is_empty() {
                let map_on = MAP_MODE.load(Ordering::Relaxed);
                let t = if map_on { "▦ CARDS" } else { "◈ MAP" };
                let w = p.measure(t, f_badge) + p.sc(20);
                let b = Rect::new(cx, ct, cx + w, cb);
                if map_on {
                    p.round_rect(b, p.sc(6), ACCENT, None);
                    p.text(t, b, f_badge, BG, DT_CENTER | DT_VCENTER);
                } else {
                    p.round_rect(b, p.sc(6), CARD_BG, Some(CARD_BORDER));
                    p.text(t, b, f_badge, TEXT, DT_CENTER | DT_VCENTER);
                }
                hits.push((b, HitAction::ToggleView));
                cx = b.right + p.sc(8);

                // In map mode the scenario picker replaces the tag chips:
                // the map is scoped to one building/floor at a time.
                if map_on {
                    let label = map::selected(&set, MAP_INDEX.load(Ordering::Relaxed))
                        .map(|s| s.label())
                        .unwrap_or_else(|| "—".into());
                    let t = format!("{label}  ▸");
                    let w = p.measure(&t, f_badge) + p.sc(20);
                    let b = Rect::new(cx, ct, cx + w, cb);
                    p.round_rect(b, p.sc(6), CARD_BG, Some(CARD_BORDER));
                    p.text(&t, b, f_badge, TEXT, DT_CENTER | DT_VCENTER);
                    hits.push((b, HitAction::NextScenario));
                }
            }

            let active = ACTIVE_TAGS.lock().unwrap().clone();
            for chip in &view.chips {
                if MAP_MODE.load(Ordering::Relaxed) {
                    break; // tag chips filter cards, not map nodes
                }
                let w = p.measure(chip, f_badge) + p.sc(16);
                if cx + w > client.right - pad {
                    break; // chip overflow: drop the rest this frame
                }
                let r = Rect::new(cx, ct, cx + w, cb);
                let selected = active.contains(chip);
                if selected {
                    p.round_rect(r, p.sc(10), ACCENT, None);
                    p.text(chip, r, f_badge, BG, DT_CENTER | DT_VCENTER);
                } else {
                    p.round_rect(r, p.sc(10), CARD_BG, Some(CARD_BORDER));
                    p.text(chip, r, f_badge, DIM, DT_CENTER | DT_VCENTER);
                }
                hits.push((r, HitAction::Chip(chip.clone())));
                cx = r.right + p.sc(6);
            }
        }

        // ---- network map (alternative body) ----
        let grid_top = bar_h + tb_h;
        if MAP_MODE.load(Ordering::Relaxed) {
            let set = scenarios();
            let body = Rect::new(client.left, grid_top, client.right, client.bottom);
            if let Some(sc) = map::selected(&set, MAP_INDEX.load(Ordering::Relaxed)) {
                // Probe results keyed by host: the map asserts nothing it did
                // not measure, so a router only goes green/red when a live
                // card for that address says so.
                let statuses: Vec<HostStatus> = view
                    .cards
                    .iter()
                    .map(|c| HostStatus {
                        host: c.sort_host.clone(),
                        badge: c.badge,
                        rtt_ms: c.rtt_key,
                    })
                    .collect();
                // Identity gate: a probe result names an address, not a
                // router, and this inventory reuses private gateways heavily.
                // ARP is consulted only for addresses that actually have a
                // result, so a repaint costs a handful of cached lookups.
                let shared = map::shared_addresses(&set);
                let nodes = map::resolve_nodes(
                    sc,
                    &statuses,
                    local_host_snapshot().as_ref(),
                    &pingy_core::util::arp::SystemArp,
                    &shared,
                );
                map::paint(&p, body, sc, &nodes);
            } else {
                p.text(
                    "no scenarios loaded",
                    body,
                    f_small,
                    DIM,
                    DT_CENTER | DT_VCENTER,
                );
            }
            *HIT_REGIONS.lock().unwrap() = hits;
            return;
        }

        // ---- card grid (wraps to the window width) ----
        let cw = p.sc(CARD_W);
        let ch = p.sc(CARD_H);
        let gap = p.sc(GAP);
        let cols = ((client.width() - gap) / (cw + gap)).max(1);

        let order = visible_order(&view.cards);
        if order.is_empty() {
            let msg = if view.cards.is_empty() {
                "no targets yet — press + ADD"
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
                    ACCENT,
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

    // ---- add / edit / delete ------------------------------------------------

    /// The scale the dialog should draw at — the window's DPI times the user's
    /// zoom, so the dialog matches the grid it opened over.
    unsafe fn ui_scale(hwnd: Hwnd) -> f32 {
        let dpi = GetDpiForWindow(hwnd);
        (if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }) * settings().zoom as f32
    }

    /// Open the dialog and turn its outcome into a queued command for the
    /// worker (which owns the pipe in agent mode and the config in direct
    /// mode — the UI thread never touches either).
    unsafe fn run_target_dialog(hwnd: Hwnd, form: TargetForm) {
        let editing_id = form.editing.as_ref().map(|t| t.id.clone());
        let Some(outcome) = dialog::open(hwnd, form, ui_scale(hwnd)) else {
            return;
        };
        match (outcome, editing_id) {
            (dialog::Outcome::Save(form), Some(id)) => {
                queue_command(UiCommand::Update(form.build(id)));
            }
            (dialog::Outcome::Save(form), None) => {
                let existing: Vec<String> = targets_snapshot().into_iter().map(|t| t.id).collect();
                let id = form::new_id(&form.label, &form.host, &existing);
                queue_command(UiCommand::Add(form.build(id)));
            }
            (dialog::Outcome::Delete, Some(id)) => queue_command(UiCommand::Remove(id)),
            // Delete is only offered in edit mode, so this cannot happen.
            (dialog::Outcome::Delete, None) => {}
        }
        InvalidateRect(hwnd, ptr::null(), 0);
    }

    unsafe fn add_target(hwnd: Hwnd) {
        run_target_dialog(hwnd, TargetForm::blank());
    }

    unsafe fn edit_target(hwnd: Hwnd, id: &str) {
        let Some(target) = targets_snapshot().into_iter().find(|t| t.id == id) else {
            return; // the target went away between the click and the lookup
        };
        run_target_dialog(hwnd, TargetForm::editing(&target));
    }

    /// The action under a mouse message's `lparam` point, if any.
    fn hit_test(lparam: isize) -> Option<HitAction> {
        let x = (lparam & 0xFFFF) as u16 as i16 as i32;
        let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
        HIT_REGIONS
            .lock()
            .unwrap()
            .iter()
            .find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
            .map(|(_, a)| a.clone())
    }

    /// Right-click menu on a card: Edit / Delete.
    unsafe fn card_menu(hwnd: Hwnd, id: &str) {
        const CMD_EDIT: usize = 200;
        const CMD_DELETE: usize = 201;

        let Some(target) = targets_snapshot().into_iter().find(|t| t.id == id) else {
            return;
        };
        let name = target.label.clone().unwrap_or_else(|| target.host.clone());

        let menu = CreatePopupMenu();
        let edit_label = wide("Edit…");
        AppendMenuW(menu, MF_STRING, CMD_EDIT, edit_label.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        let delete_label = wide("Delete…");
        AppendMenuW(menu, MF_STRING, CMD_DELETE, delete_label.as_ptr());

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
        ) as usize;
        DestroyMenu(menu);

        match cmd {
            CMD_EDIT => edit_target(hwnd, id),
            CMD_DELETE => {
                let text = wide(&format!("Delete target '{name}'?"));
                let caption = wide("Confirm delete");
                if MessageBoxW(
                    hwnd,
                    text.as_ptr(),
                    caption.as_ptr(),
                    MB_YESNO | MB_ICONWARNING,
                ) == IDYES
                {
                    queue_command(UiCommand::Remove(id.to_string()));
                }
            }
            _ => {}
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
        if IN_PROMPT.load(Ordering::SeqCst) {
            dbg_log(&format!(
                " MAIN msg=0x{msg:04X} w=0x{wparam:X} l=0x{lparam:X}"
            ));
        }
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
                    Some((_, HitAction::AddButton)) => add_target(hwnd),
                    Some((_, HitAction::Chip(name))) => {
                        toggle_chip(&name);
                        InvalidateRect(hwnd, ptr::null(), 0);
                    }
                    Some((_, HitAction::ToggleView)) => {
                        MAP_MODE.fetch_xor(true, Ordering::Relaxed);
                        InvalidateRect(hwnd, ptr::null(), 0);
                    }
                    Some((_, HitAction::NextScenario)) => {
                        let n = scenarios().scenarios.len();
                        if n > 0 {
                            let next = (MAP_INDEX.load(Ordering::Relaxed) + 1) % n;
                            MAP_INDEX.store(next, Ordering::Relaxed);
                        }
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
            // Double-click a card to edit it (the C# widget's edit gesture).
            WM_LBUTTONDBLCLK => {
                // A double-click also delivers WM_LBUTTONDOWN, which armed a
                // drag — cancel it so the dialog doesn't open mid-drag.
                if DRAG.lock().unwrap().take().is_some() {
                    ReleaseCapture();
                }
                if let Some(HitAction::Card(id)) = hit_test(lparam) {
                    edit_target(hwnd, &id);
                }
                0
            }
            // Right-click a card for Edit / Delete without opening the dialog
            // first — the same two actions, one step shorter.
            WM_RBUTTONDOWN => {
                if let Some(HitAction::Card(id)) = hit_test(lparam) {
                    card_menu(hwnd, &id);
                }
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
                // CS_DBLCLKS or WM_LBUTTONDBLCLK never arrives (double-click
                // a card = edit).
                style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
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
