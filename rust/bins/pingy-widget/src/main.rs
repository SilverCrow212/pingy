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
//! Architecture mirrors the C# widget's direct-probe mode (the documented
//! bring-up path while the Phase 3 agent doesn't exist yet): a background
//! worker loads `config/targets.json` (exe-relative, seeded on first run),
//! probes all targets in parallel each interval via `pingy-core`, publishes a
//! render-ready view under a mutex, and posts `WM_APP_REFRESH`; the UI thread
//! only paints that view.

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
    use std::ptr;
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::Mutex;
    use std::thread;
    use std::time::{Duration, Instant};

    use pingy_core::config::JsonTargetLoader;
    use pingy_core::health::{global_health, Badge, CardHealth, Tier, Tone, MINI_DOTS_COUNT};
    use pingy_core::models::{PortHealth, ServiceCheckResult, TcpProbeResult};
    use pingy_core::probing::{HttpServiceCheck, Pinger, TcpPortProbe};
    use pingy_core::util::local_host;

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
        title: String,
        sub: String,
        badge: Badge,
        accent: Tier,
        overall: Tier,
        rtt: String,
        info: String,
        dots: Vec<Option<Tier>>,
    }

    #[derive(Clone)]
    struct AppView {
        cards: Vec<CardView>,
        tone: Tone,
        status: String,
        identity: String,
    }

    impl Default for AppView {
        fn default() -> Self {
            Self {
                cards: Vec::new(),
                tone: Tone::Yellow,
                status: "starting…".into(),
                identity: String::new(),
            }
        }
    }

    static VIEW: Mutex<Option<AppView>> = Mutex::new(None);
    static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);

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

    // ---- probe worker ------------------------------------------------------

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

    fn worker() {
        let loader = JsonTargetLoader::new(None);
        let cfg = match loader.load() {
            Ok(cfg) => cfg,
            Err(e) => {
                publish(AppView {
                    tone: Tone::Magenta,
                    status: format!("config error: {e}"),
                    identity: identity_line(),
                    ..Default::default()
                });
                return;
            }
        };
        let targets = cfg.targets;
        let interval = Duration::from_secs(cfg.interval_seconds.max(1) as u64);
        let identity = identity_line();

        if targets.is_empty() {
            publish(AppView {
                tone: Tone::Yellow,
                status: "no targets — edit config/targets.json next to the exe".into(),
                identity,
                ..Default::default()
            });
            return;
        }

        publish(AppView {
            tone: Tone::Yellow,
            status: format!("probing {} targets…", targets.len()),
            identity: identity.clone(),
            ..Default::default()
        });

        let pinger = Pinger::new();
        let tcp = TcpPortProbe::new();
        let http = HttpServiceCheck::new();
        let mut hist: HashMap<String, CardHealth> = HashMap::new();

        loop {
            let round_start = Instant::now();

            // Fan out to all targets in parallel, like the C# widget's probe
            // loop; results come back in target order.
            let results: Vec<_> = thread::scope(|sc| {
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
                                    let l7 =
                                        p.check.as_ref().map(|_| http.check(t, p, PROBE_TIMEOUT));
                                    (p.number, classify_port(&tcp_res, l7.as_ref()))
                                })
                                .collect();
                            (ping, ports)
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });

            let mut cards = Vec::with_capacity(targets.len());
            let mut badges = Vec::with_capacity(targets.len());

            for (target, (ping, ports)) in targets.iter().zip(&results) {
                let card = hist.entry(target.id.clone()).or_default();
                card.push(ping.success, ping.rtt_ms);

                let port_health: Vec<PortHealth> = ports.iter().map(|(_, h)| *h).collect();
                let badge = card.badge(&port_health);
                let tiers = card.evaluate(&port_health);
                let stats = card.stats();
                badges.push(badge);

                let mut sub = target.host.clone();
                for (num, h) in ports {
                    let mark = match h {
                        PortHealth::Ok => "✓",
                        PortHealth::Degraded => "!",
                        PortHealth::Down => "✗",
                    };
                    sub.push_str(&format!("  :{num}{mark}"));
                }

                let rtt = if ping.success {
                    format!("{:.1} ms", ping.rtt_ms.unwrap_or(0.0))
                } else {
                    "—".into()
                };
                let info = if ping.success {
                    match (stats.avg_ms, stats.max_ms) {
                        (Some(avg), Some(max)) => format!("avg {avg:.1} · max {max:.1}"),
                        _ => String::new(),
                    }
                } else {
                    ping.status.clone()
                };

                cards.push(CardView {
                    title: target.label.clone().unwrap_or_else(|| target.host.clone()),
                    sub,
                    badge,
                    accent: tiers.accent,
                    overall: tiers.overall,
                    rtt,
                    info,
                    dots: card.recent_tiers(MINI_DOTS_COUNT),
                });
            }

            let g = global_health(&badges);
            publish(AppView {
                cards,
                tone: g.tone,
                status: format!(
                    "{} · {} targets · every {}s",
                    g.label,
                    targets.len(),
                    interval.as_secs()
                ),
                identity: identity.clone(),
            });

            let elapsed = round_start.elapsed();
            if elapsed < interval {
                thread::sleep(interval - elapsed);
            }
        }
    }

    // ---- painting ----------------------------------------------------------

    /// Card geometry in 96-dpi units; scaled at paint time.
    const CARD_W: i32 = 270;
    const CARD_H: i32 = 132;
    const GAP: i32 = 12;
    const PAD: i32 = 12;
    const TOPBAR_H: i32 = 40;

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
        p.text(&view.identity, bar, f_small, DIM, DT_RIGHT | DT_VCENTER);

        // ---- card grid (wraps to the window width) ----
        let cw = p.sc(CARD_W);
        let ch = p.sc(CARD_H);
        let gap = p.sc(GAP);
        let cols = ((client.width() - gap) / (cw + gap)).max(1);

        if view.cards.is_empty() {
            let r = Rect::new(client.left, bar_h, client.right, client.bottom);
            p.text("no cards yet", r, f_small, DIM, DT_CENTER | DT_VCENTER);
        }

        for (i, card) in view.cards.iter().enumerate() {
            let col = (i as i32) % cols;
            let row = (i as i32) / cols;
            let x = gap + col * (cw + gap);
            let y = bar_h + gap + row * (ch + gap);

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

        unsafe {
            DeleteObject(f_brand);
            DeleteObject(f_title);
            DeleteObject(f_big);
            DeleteObject(f_small);
            DeleteObject(f_badge);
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
                let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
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
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_APPWINDOW,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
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
            ShowWindow(hwnd, SW_SHOW);

            thread::spawn(worker);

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
