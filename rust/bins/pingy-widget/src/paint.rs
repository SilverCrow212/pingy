//! Shared GDI painting helpers + the widget palette.
//!
//! Lifted out of `main.rs` when the target dialog landed: the dialog paints
//! its own chrome (tag chips, owner-drawn buttons) with the same primitives
//! and the same colors as the card grid, so both live here rather than being
//! duplicated or reached for across module boundaries.

#![allow(dead_code)]

use pingy_core::health::{Badge, ChartPoint, ChartSeries, Tier, Tone, WINDOW};

use crate::win32::*;

// ---- palette ---------------------------------------------------------------
//
// Single source of truth: the `:root` block of `prototypes/network-map.html`.
// The scenario canvas is the design spec for where this UI is going, so the
// widget tracks *its* palette rather than the old C# dark theme — otherwise the
// two halves of the same product read as different apps. Keep these in sync by
// hand; the prototype is a standalone curation tool (see the checklist note on
// the rejected WebView2 embed), so nothing enforces it at build time.
//
// Surface hierarchy, darkest first — mirrors the prototype's stacking:
//   BG (canvas) < PANEL (chrome) < CARD_BG (node) < FIELD_BG (input/hover)

/// `--bg` — window canvas, the darkest surface.
pub const BG: u32 = rgb(26, 29, 36);
/// `--panel` — sidebar / header chrome, one step above the canvas.
pub const PANEL: u32 = rgb(34, 38, 47);
/// `--node` — a target card, the prototype's router node.
pub const CARD_BG: u32 = rgb(38, 43, 54);
/// `--node-border`
pub const CARD_BORDER: u32 = rgb(65, 74, 92);
/// `--border` — divider rules between chrome regions (dimmer than a node edge).
pub const BORDER: u32 = rgb(58, 65, 80);
/// `--text`
pub const TEXT: u32 = rgb(232, 234, 240);
/// `--muted`
pub const DIM: u32 = rgb(139, 147, 165);
/// `--accent` ("pingy cyan") — selection / focus, the LAN tier, drop indicator.
/// Softer than the old `#00f0ff`: the prototype desaturates it so a canvas full
/// of accented wires stays readable.
pub const ACCENT: u32 = rgb(35, 208, 200);
/// `--bad` — destructive-action accent (delete button) and the failure tiers.
pub const DANGER: u32 = rgb(240, 86, 154);
/// `--panel-2` — edit-control background: a touch lighter than a card so fields
/// read as input surfaces against the dialog body.
pub const FIELD_BG: u32 = rgb(42, 47, 58);

/// `--warn` — the caution rung of the health ramp.
pub const WARN: u32 = rgb(245, 201, 92);
/// Healthy. The prototype has no green (it only draws topology, never status),
/// so this is ours — but kept at the accent's lightness rather than the old
/// `#22c55e`'s so it sits in the same family as the borrowed colors.
pub const GOOD: u32 = rgb(52, 199, 123);
/// Between `WARN` and `DANGER` on the ramp, interpolated in HSL to land in the
/// prototype's saturation band instead of the old full-blast `#ff8c00`.
pub const POOR: u32 = rgb(242, 153, 90);

pub fn tier_color(t: Tier) -> u32 {
    match t {
        Tier::Lan => ACCENT,
        Tier::Good => GOOD,
        Tier::Fair | Tier::Unknown => WARN,
        Tier::Poor => POOR,
        Tier::Bad | Tier::Fail => DANGER,
    }
}

pub fn badge_color(b: Badge) -> u32 {
    match b {
        Badge::Up => GOOD,
        Badge::NoPing => WARN,
        Badge::Down => DANGER,
        Badge::Init => DIM,
    }
}

pub fn tone_color(t: Tone) -> u32 {
    match t {
        Tone::Cyan => ACCENT,
        Tone::Yellow => WARN,
        // The old theme split magenta (`#ff2e99`) from danger red (`#ff2e63`);
        // the prototype has a single `--bad`, so they converge here.
        Tone::Magenta => DANGER,
    }
}

pub struct Painter {
    pub hdc: Hdc,
    pub scale: f32,
}

impl Painter {
    pub fn sc(&self, v: i32) -> i32 {
        (v as f32 * self.scale).round() as i32
    }

    pub fn font(&self, height: i32, weight: i32) -> Handle {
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

    pub fn fill(&self, r: Rect, color: u32) {
        unsafe {
            let b = CreateSolidBrush(color);
            FillRect(self.hdc, &r, b);
            DeleteObject(b);
        }
    }

    pub fn round_rect(&self, r: Rect, radius: i32, fill: u32, border: Option<u32>) {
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

    pub fn circle(&self, cx: i32, cy: i32, radius: i32, color: u32) {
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
    pub fn chart(&self, r: Rect, series: &ChartSeries, color: u32) {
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
    pub fn outline(&self, r: Rect, radius: i32, color: u32, width: i32) {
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
    pub fn measure(&self, s: &str, font: Handle) -> i32 {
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

    pub fn text(&self, s: &str, mut r: Rect, font: Handle, color: u32, flags: u32) {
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
