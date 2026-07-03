//! Card-health logic — pure Rust port of the health rules embedded in
//! `Pingy.Widget/ViewModels/TargetStatusViewModel.cs`, plus the global rollup
//! from `MainViewModel.RecomputeHealth`.
//!
//! In C# this logic is tangled with WPF brushes; here it emits [`Tier`] and
//! [`Badge`] values and the GUI maps them to colors (plan: "the widget rewrite
//! then only owns rendering"). Two separate signals come out of the same
//! 60-sample analysis window:
//!
//! * **accent** — DEVICE health only (ICMP latency tiers + the timeout rule).
//!   Drives the top bar, the latency number, and the chart line. Port health
//!   is deliberately excluded: an unreachable port must not paint the whole
//!   card red while the device itself is responding.
//! * **overall** — accent merged with port health (worst wins). Drives the
//!   at-a-glance rollup dot only.
//!
//! Port health enters every function here as `ports: &[PortHealth]` — the
//! latest health of each watched port **that has produced a result** (the C#
//! side filters on `HasResult`). Ports without a result yet must not be in
//! the slice.

use std::collections::VecDeque;

use crate::models::PortHealth;

/// Ring-buffer capacity (C# `HistoryCapacity`).
pub const HISTORY_CAPACITY: usize = 90;
/// Dot count in full mode (C# `FullDotsCount`) — also the analysis window.
pub const FULL_DOTS_COUNT: usize = 60;
/// Dot count in mini mode (C# `MiniDotsCount`).
pub const MINI_DOTS_COUNT: usize = 30;

/// The single window used for the chart, the color rule, and the max/avg
/// stats (C# `Window`).
pub const WINDOW: usize = FULL_DOTS_COUNT;

/// Run of >= this many consecutive timeouts in the window -> red (C# `RtoRedRun`).
pub const RTO_RED_RUN: usize = 3;
/// >= this many total timeouts in the window -> red (C# `RtoRedTotal`).
pub const RTO_RED_TOTAL: usize = 6;

/// Latency tiers, ascending severity (C# `TargetStatusViewModel.Tier`).
///
/// Declaration order matters: `Unknown` first mirrors the C# `Unknown = -1`
/// so that the derived `Ord` reproduces the C# integer comparisons
/// (`s.Tier > worstLatency`, `overall < Tier.Poor`).
///
/// Reference colors used by the C# widget (for the Phase 4 painter):
/// Lan cyan `#00F0FF`, Good green `#22C55E`, Fair yellow `#FFE600`,
/// Poor orange `#FF8C00`, Bad/Fail red `#FF2E63`, Unknown yellow `#FFE600`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    /// No data yet (C# `Unknown = -1`, painted yellow).
    Unknown,
    /// < 10 ms — excellent: LAN/local, instant.
    Lan,
    /// < 100 ms — healthy, normal.
    Good,
    /// < 200 ms — tolerable: noticeable lag.
    Fair,
    /// < 350 ms — warning: degraded, investigate.
    Poor,
    /// >= 350 ms — alert: unusable.
    Bad,
    /// Timed out.
    Fail,
}

/// Tier for one probe outcome (C# `ComputeTier`).
pub fn compute_tier(success: bool, rtt_ms: Option<f64>) -> Tier {
    if !success {
        return Tier::Fail;
    }
    let rtt = rtt_ms.unwrap_or(0.0);
    if rtt < 10.0 {
        Tier::Lan
    } else if rtt < 100.0 {
        Tier::Good
    } else if rtt < 200.0 {
        Tier::Fair
    } else if rtt < 350.0 {
        Tier::Poor
    } else {
        Tier::Bad
    }
}

/// Status badge (C# `StateBadge` string). A ping failure is only a red
/// `Down` when nothing else answers — if a configured port is reachable the
/// device is alive (ICMP is just blocked/filtered), so it reads `NoPing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Badge {
    /// No probe result yet (C# initial `"—"`).
    Init,
    Up,
    NoPing,
    Down,
}

impl Badge {
    /// The exact badge text the C# widget shows.
    pub fn as_str(self) -> &'static str {
        match self {
            Badge::Init => "—",
            Badge::Up => "UP",
            Badge::NoPing => "NO PING",
            Badge::Down => "DOWN",
        }
    }

    /// Sort key for the STATUS sort mode (C# `StatusSortKey`):
    /// DOWN first (0), then everything else (1), UP last (2).
    pub fn status_sort_key(self) -> i32 {
        match self {
            Badge::Down => 0,
            Badge::Up => 2,
            _ => 1,
        }
    }
}

/// The two color signals computed from one window scan (C# `RecomputeAccent`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HealthTiers {
    /// Device accent — ICMP only, ports excluded.
    pub accent: Tier,
    /// Overall rollup — accent merged with port health, worst wins.
    pub overall: Tier,
}

/// Max + average over the successful pings in the window (C# `RecomputeStats`).
/// Timeouts are excluded entirely so one blip can't wreck the average.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowStats {
    pub avg_ms: Option<f64>,
    pub max_ms: Option<f64>,
}

/// One successful sample positioned in the chart window (slot 0 = oldest).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChartPoint {
    pub slot: usize,
    pub rtt_ms: f64,
}

/// Success-only latency series for the sparkline (C# `BuildLatencyGeometry`,
/// minus the WPF geometry). Each run is a contiguous stretch of successes;
/// timeouts split runs so they render as true gaps. A run of length 1 is an
/// isolated success — the C# painter draws it as a tiny nub so it stays
/// visible. `min_ms`/`max_ms` bound the successful pings in the window for
/// Y auto-scaling.
#[derive(Debug, Clone, PartialEq)]
pub struct ChartSeries {
    pub runs: Vec<Vec<ChartPoint>>,
    pub min_ms: f64,
    pub max_ms: f64,
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    rtt_ms: f64,
    ok: bool,
    tier: Tier,
}

#[derive(Debug, Clone, Copy)]
struct LastResult {
    success: bool,
    rtt_ms: Option<f64>,
}

/// Per-target sample history + the health rules over it. The pure core of
/// C# `TargetStatusViewModel` — feed it probe outcomes, ask it for tiers,
/// badge, stats, and viz buffers.
#[derive(Debug, Default)]
pub struct CardHealth {
    samples: VecDeque<Sample>,
    last: Option<LastResult>,
}

impl CardHealth {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one ICMP probe outcome (C# `Update`). Failed probes store an
    /// RTT of 0, which never leaks into stats/chart — they filter on `ok`.
    pub fn push(&mut self, success: bool, rtt_ms: Option<f64>) {
        let rtt = if success { rtt_ms.unwrap_or(0.0) } else { 0.0 };
        self.samples.push_back(Sample {
            rtt_ms: rtt,
            ok: success,
            tier: compute_tier(success, rtt_ms),
        });
        while self.samples.len() > HISTORY_CAPACITY {
            self.samples.pop_front();
        }
        self.last = Some(LastResult { success, rtt_ms });
    }

    pub fn has_result(&self) -> bool {
        self.last.is_some()
    }

    pub fn last_was_success(&self) -> bool {
        self.last.is_some_and(|l| l.success)
    }

    pub fn last_rtt_ms(&self) -> Option<f64> {
        self.last.and_then(|l| l.rtt_ms)
    }

    /// Sort key for the latency sort modes (C# `RttSortKey`): failed or
    /// missing results sort to the end.
    pub fn rtt_sort_key(&self) -> f64 {
        match self.last {
            Some(LastResult {
                success: true,
                rtt_ms: Some(r),
            }) => r,
            _ => f64::MAX,
        }
    }

    /// Status badge (C# `RefreshState`).
    pub fn badge(&self, ports: &[PortHealth]) -> Badge {
        if !self.has_result() {
            Badge::Init
        } else if self.last_was_success() {
            Badge::Up
        } else if any_port_reachable(ports) {
            Badge::NoPing
        } else {
            Badge::Down
        }
    }

    /// Accent + overall from one scan of the window (C# `RecomputeAccent`).
    ///
    /// Timeout rule (over the most-recent [`WINDOW`] samples):
    /// run of >= [`RTO_RED_RUN`] consecutive timeouts, OR >= [`RTO_RED_TOTAL`]
    /// total -> red; any timeout(s) below those thresholds -> amber (>= Fair);
    /// no timeouts -> worst latency tier.
    ///
    /// Proof of life: if ICMP is failing outright but a configured port is
    /// reachable, the device IS alive — the penalty is capped at Fair so the
    /// device-level visuals don't scream red for a healthy box.
    pub fn evaluate(&self, ports: &[PortHealth]) -> HealthTiers {
        if self.samples.is_empty() {
            // C# returns before merging port health — parity kept on purpose.
            return HealthTiers {
                accent: Tier::Unknown,
                overall: Tier::Unknown,
            };
        }

        let mut total_timeouts = 0usize;
        let mut run = 0usize;
        let mut longest_run = 0usize;
        let mut worst_latency = Tier::Lan;
        let mut saw_success = false;
        for s in self.window() {
            if !s.ok {
                total_timeouts += 1;
                run += 1;
                longest_run = longest_run.max(run);
            } else {
                run = 0;
                saw_success = true;
                if s.tier > worst_latency {
                    worst_latency = s.tier;
                }
            }
        }

        let mut device = if longest_run >= RTO_RED_RUN || total_timeouts >= RTO_RED_TOTAL {
            Tier::Fail
        } else if total_timeouts > 0 {
            if saw_success && worst_latency > Tier::Fair {
                worst_latency
            } else {
                Tier::Fair
            }
        } else if saw_success {
            worst_latency
        } else {
            Tier::Unknown
        };

        if device == Tier::Fail && any_port_reachable(ports) {
            device = Tier::Fair;
        }

        // Port health folds into the overall rollup here, and ONLY here.
        // A Down port (TCP refused/timeout) is a hard failure; a Degraded
        // port (TCP up, L7 check failing) bumps to Poor when the device
        // itself is reachable.
        let mut overall = device;
        let any_port_down = ports.contains(&PortHealth::Down);
        let any_port_degraded = ports.contains(&PortHealth::Degraded);
        if any_port_down {
            overall = Tier::Fail;
        } else if any_port_degraded && self.last_was_success() && overall < Tier::Poor {
            overall = Tier::Poor;
        }

        HealthTiers {
            accent: device,
            overall,
        }
    }

    /// Avg/max over successful pings in the window (C# `RecomputeStats`).
    pub fn stats(&self) -> WindowStats {
        let mut sum = 0.0f64;
        let mut max = f64::MIN;
        let mut n = 0usize;
        for s in self.window() {
            if !s.ok {
                continue;
            }
            sum += s.rtt_ms;
            max = max.max(s.rtt_ms);
            n += 1;
        }
        if n > 0 {
            WindowStats {
                avg_ms: Some(sum / n as f64),
                max_ms: Some(max),
            }
        } else {
            WindowStats {
                avg_ms: None,
                max_ms: None,
            }
        }
    }

    /// Tier per dot slot for a fixed-length dot strip (C# `FillDotSlice`):
    /// the most recent `count` samples left-aligned, `None` (transparent)
    /// filling the unused tail. Pass [`FULL_DOTS_COUNT`] or [`MINI_DOTS_COUNT`].
    pub fn recent_tiers(&self, count: usize) -> Vec<Option<Tier>> {
        let start = self.samples.len().saturating_sub(count);
        let mut out = vec![None; count];
        for (i, s) in self.samples.iter().skip(start).enumerate() {
            out[i] = Some(s.tier);
        }
        out
    }

    /// One bool per chart slot (oldest..newest), true where the ping timed
    /// out (C# `RebuildTimeoutFlags`) — drives the "x" marker overlay.
    /// Always [`WINDOW`] long.
    pub fn timeout_flags(&self) -> Vec<bool> {
        let start = self.samples.len().saturating_sub(WINDOW);
        let mut out = vec![false; WINDOW];
        for (i, s) in self.samples.iter().skip(start).enumerate() {
            out[i] = !s.ok;
        }
        out
    }

    /// Success-only latency series for the sparkline, `None` when the window
    /// holds no successful ping (C# `BuildLatencyGeometry` returned
    /// `Geometry.Empty`).
    pub fn chart_series(&self) -> Option<ChartSeries> {
        let start = self.samples.len().saturating_sub(WINDOW);
        let mut runs: Vec<Vec<ChartPoint>> = Vec::new();
        let mut min = f64::MAX;
        let mut max = f64::MIN;
        let mut prev_slot: Option<usize> = None;
        for (slot, s) in self.samples.iter().skip(start).enumerate() {
            if !s.ok {
                continue;
            }
            min = min.min(s.rtt_ms);
            max = max.max(s.rtt_ms);
            let contiguous = prev_slot == Some(slot.wrapping_sub(1));
            if !contiguous {
                runs.push(Vec::new());
            }
            runs.last_mut().unwrap().push(ChartPoint {
                slot,
                rtt_ms: s.rtt_ms,
            });
            prev_slot = Some(slot);
        }
        if runs.is_empty() {
            None
        } else {
            Some(ChartSeries {
                runs,
                min_ms: min,
                max_ms: max,
            })
        }
    }

    fn window(&self) -> impl Iterator<Item = &Sample> {
        let start = self.samples.len().saturating_sub(WINDOW);
        self.samples.iter().skip(start)
    }
}

/// A port is proof-of-life if TCP connected — `Ok` or `Degraded` (`Degraded`
/// = TCP up, only the L7 check failing). `Down` = TCP refused/timed out,
/// which is proof of nothing (C# `AnyPortReachable`).
fn any_port_reachable(ports: &[PortHealth]) -> bool {
    ports
        .iter()
        .any(|h| matches!(h, PortHealth::Ok | PortHealth::Degraded))
}

/// Global health tone for the status bar (the C# widget's cyan/yellow/magenta
/// `HealthBrush`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Cyan,
    Yellow,
    Magenta,
}

/// At-a-glance rollup across all targets (C# `MainViewModel.RecomputeHealth`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalHealth {
    pub tone: Tone,
    /// Exact label text the C# widget shows: `EMPTY`, `ALL UP`, `ALL DOWN`,
    /// `DEGRADED n/total`, `INIT`.
    pub label: String,
}

/// Roll all target badges up into one line. `NoPing` counts as up — ICMP is
/// blocked but a port answered, so the device is alive.
pub fn global_health(badges: &[Badge]) -> GlobalHealth {
    let mut up = 0usize;
    let mut down = 0usize;
    let mut init = 0usize;
    for b in badges {
        match b {
            Badge::Up | Badge::NoPing => up += 1,
            Badge::Down => down += 1,
            Badge::Init => init += 1,
        }
    }

    if badges.is_empty() {
        GlobalHealth {
            tone: Tone::Yellow,
            label: "EMPTY".into(),
        }
    } else if down == 0 && init == 0 {
        GlobalHealth {
            tone: Tone::Cyan,
            label: "ALL UP".into(),
        }
    } else if up == 0 && init == 0 {
        GlobalHealth {
            tone: Tone::Magenta,
            label: "ALL DOWN".into(),
        }
    } else if down > 0 {
        GlobalHealth {
            tone: Tone::Yellow,
            label: format!("DEGRADED {down}/{}", badges.len()),
        }
    } else {
        GlobalHealth {
            tone: Tone::Yellow,
            label: "INIT".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card_with(outcomes: &[Option<f64>]) -> CardHealth {
        let mut c = CardHealth::new();
        for o in outcomes {
            c.push(o.is_some(), *o);
        }
        c
    }

    const OK10: Option<f64> = Some(10.0); // Good tier
    const TO: Option<f64> = None; // timeout

    // ---- tier thresholds -------------------------------------------------

    #[test]
    fn tier_thresholds_match_csharp_boundaries() {
        let cases: &[(f64, Tier)] = &[
            (0.0, Tier::Lan),
            (9.9, Tier::Lan),
            (10.0, Tier::Good),
            (99.9, Tier::Good),
            (100.0, Tier::Fair),
            (199.9, Tier::Fair),
            (200.0, Tier::Poor),
            (349.9, Tier::Poor),
            (350.0, Tier::Bad),
            (5000.0, Tier::Bad),
        ];
        for (rtt, want) in cases {
            assert_eq!(compute_tier(true, Some(*rtt)), *want, "rtt {rtt}");
        }
        assert_eq!(compute_tier(false, None), Tier::Fail);
        assert_eq!(compute_tier(false, Some(42.0)), Tier::Fail);
        // C# `r.RttMs ?? 0` on a success with no RTT.
        assert_eq!(compute_tier(true, None), Tier::Lan);
    }

    #[test]
    fn tier_ordering_matches_csharp_integers() {
        // Unknown = -1 sorts below everything; Fail = 5 above everything.
        assert!(Tier::Unknown < Tier::Lan);
        assert!(Tier::Lan < Tier::Good);
        assert!(Tier::Good < Tier::Fair);
        assert!(Tier::Fair < Tier::Poor);
        assert!(Tier::Poor < Tier::Bad);
        assert!(Tier::Bad < Tier::Fail);
    }

    // ---- timeout rule (accent) --------------------------------------------

    #[test]
    fn no_samples_is_unknown_and_ignores_ports() {
        let c = CardHealth::new();
        // C# returns early before the port merge — even a Down port stays Unknown.
        let t = c.evaluate(&[PortHealth::Down]);
        assert_eq!(t.accent, Tier::Unknown);
        assert_eq!(t.overall, Tier::Unknown);
    }

    #[test]
    fn all_success_takes_worst_latency_tier() {
        let c = card_with(&[Some(2.0), Some(150.0), Some(30.0)]);
        assert_eq!(c.evaluate(&[]).accent, Tier::Fair);
    }

    #[test]
    fn three_consecutive_timeouts_go_red() {
        let c = card_with(&[OK10, TO, TO, TO, OK10]);
        assert_eq!(c.evaluate(&[]).accent, Tier::Fail);
    }

    #[test]
    fn two_consecutive_timeouts_stay_amber() {
        let c = card_with(&[OK10, TO, TO, OK10]);
        assert_eq!(c.evaluate(&[]).accent, Tier::Fair);
    }

    #[test]
    fn six_scattered_timeouts_go_red() {
        let mut outcomes = Vec::new();
        for _ in 0..6 {
            outcomes.push(TO);
            outcomes.push(OK10);
        }
        let c = card_with(&outcomes);
        assert_eq!(c.evaluate(&[]).accent, Tier::Fail);
    }

    #[test]
    fn five_scattered_timeouts_stay_amber() {
        let mut outcomes = Vec::new();
        for _ in 0..5 {
            outcomes.push(TO);
            outcomes.push(OK10);
        }
        let c = card_with(&outcomes);
        assert_eq!(c.evaluate(&[]).accent, Tier::Fair);
    }

    #[test]
    fn timeouts_present_never_read_green() {
        // One timeout among Lan-tier pings: worst latency (Lan) < Fair,
        // so the accent floors at Fair (amber), never cyan/green.
        let c = card_with(&[Some(1.0), TO, Some(1.0)]);
        assert_eq!(c.evaluate(&[]).accent, Tier::Fair);
    }

    #[test]
    fn timeouts_with_worse_latency_keep_the_worse_tier() {
        // worstLatency (Poor) > Fair wins over the amber floor.
        let c = card_with(&[Some(300.0), TO, Some(1.0)]);
        assert_eq!(c.evaluate(&[]).accent, Tier::Poor);
    }

    #[test]
    fn timeout_rule_only_sees_the_window() {
        // 6 timeouts, then WINDOW successes push them out of the analysis
        // window (they're still inside the 90-cap history).
        let mut outcomes = vec![TO; RTO_RED_TOTAL];
        outcomes.extend(std::iter::repeat_n(OK10, WINDOW));
        let c = card_with(&outcomes);
        assert_eq!(c.evaluate(&[]).accent, Tier::Good);
    }

    // ---- proof of life -----------------------------------------------------

    #[test]
    fn proof_of_life_caps_accent_at_fair() {
        let c = card_with(&[TO, TO, TO, TO]);
        for reachable in [PortHealth::Ok, PortHealth::Degraded] {
            let t = c.evaluate(&[reachable]);
            assert_eq!(t.accent, Tier::Fair, "{reachable:?}");
            assert_eq!(t.overall, Tier::Fair, "{reachable:?}");
        }
        // A Down port is proof of nothing — stays red.
        assert_eq!(c.evaluate(&[PortHealth::Down]).accent, Tier::Fail);
        assert_eq!(c.evaluate(&[]).accent, Tier::Fail);
    }

    // ---- overall rollup ----------------------------------------------------

    #[test]
    fn down_port_fails_overall_but_not_accent() {
        let c = card_with(&[OK10, OK10]);
        let t = c.evaluate(&[PortHealth::Ok, PortHealth::Down]);
        assert_eq!(t.accent, Tier::Good);
        assert_eq!(t.overall, Tier::Fail);
    }

    #[test]
    fn degraded_port_bumps_overall_to_poor_when_device_is_up() {
        let c = card_with(&[Some(1.0)]);
        let t = c.evaluate(&[PortHealth::Degraded]);
        assert_eq!(t.accent, Tier::Lan);
        assert_eq!(t.overall, Tier::Poor);
    }

    #[test]
    fn degraded_port_does_not_soften_a_worse_device_tier() {
        let c = card_with(&[Some(500.0)]);
        let t = c.evaluate(&[PortHealth::Degraded]);
        assert_eq!(t.overall, Tier::Bad); // overall < Poor is false
    }

    #[test]
    fn degraded_bump_requires_last_ping_success() {
        // Last probe timed out (single timeout -> amber device); the Degraded
        // bump is gated on LastWasSuccess in C#.
        let c = card_with(&[OK10, TO]);
        let t = c.evaluate(&[PortHealth::Degraded]);
        assert_eq!(t.accent, Tier::Fair);
        assert_eq!(t.overall, Tier::Fair);
    }

    // ---- badge -------------------------------------------------------------

    #[test]
    fn badge_state_machine() {
        let c = CardHealth::new();
        assert_eq!(c.badge(&[]), Badge::Init);

        let c = card_with(&[OK10]);
        assert_eq!(c.badge(&[]), Badge::Up);
        assert_eq!(c.badge(&[PortHealth::Down]), Badge::Up);

        let c = card_with(&[TO]);
        assert_eq!(c.badge(&[]), Badge::Down);
        assert_eq!(c.badge(&[PortHealth::Down]), Badge::Down);
        assert_eq!(c.badge(&[PortHealth::Ok]), Badge::NoPing);
        assert_eq!(c.badge(&[PortHealth::Degraded]), Badge::NoPing);
    }

    #[test]
    fn badge_strings_and_sort_keys_match_csharp() {
        assert_eq!(Badge::Init.as_str(), "—");
        assert_eq!(Badge::Up.as_str(), "UP");
        assert_eq!(Badge::NoPing.as_str(), "NO PING");
        assert_eq!(Badge::Down.as_str(), "DOWN");

        assert_eq!(Badge::Down.status_sort_key(), 0);
        assert_eq!(Badge::Init.status_sort_key(), 1);
        assert_eq!(Badge::NoPing.status_sort_key(), 1);
        assert_eq!(Badge::Up.status_sort_key(), 2);
    }

    #[test]
    fn rtt_sort_key_sends_failures_to_the_end() {
        assert_eq!(card_with(&[Some(42.0)]).rtt_sort_key(), 42.0);
        assert_eq!(card_with(&[TO]).rtt_sort_key(), f64::MAX);
        assert_eq!(CardHealth::new().rtt_sort_key(), f64::MAX);
    }

    // ---- stats ---------------------------------------------------------------

    #[test]
    fn stats_exclude_timeouts_entirely() {
        let c = card_with(&[Some(10.0), TO, Some(30.0)]);
        let s = c.stats();
        assert_eq!(s.avg_ms, Some(20.0));
        assert_eq!(s.max_ms, Some(30.0));
    }

    #[test]
    fn stats_are_none_without_a_success() {
        let s = card_with(&[TO, TO]).stats();
        assert_eq!(s.avg_ms, None);
        assert_eq!(s.max_ms, None);
        assert_eq!(CardHealth::new().stats().avg_ms, None);
    }

    #[test]
    fn stats_only_see_the_window() {
        // One 1000 ms outlier pushed out of the window by WINDOW 10s.
        let mut outcomes = vec![Some(1000.0)];
        outcomes.extend(std::iter::repeat_n(OK10, WINDOW));
        let s = card_with(&outcomes).stats();
        assert_eq!(s.avg_ms, Some(10.0));
        assert_eq!(s.max_ms, Some(10.0));
    }

    // ---- history / viz buffers -------------------------------------------

    #[test]
    fn history_caps_at_capacity() {
        let c = card_with(&vec![OK10; HISTORY_CAPACITY + 20]);
        assert_eq!(c.samples.len(), HISTORY_CAPACITY);
    }

    #[test]
    fn recent_tiers_left_aligns_and_pads_with_none() {
        let c = card_with(&[Some(1.0), Some(150.0)]);
        let dots = c.recent_tiers(FULL_DOTS_COUNT);
        assert_eq!(dots.len(), FULL_DOTS_COUNT);
        assert_eq!(dots[0], Some(Tier::Lan));
        assert_eq!(dots[1], Some(Tier::Fair));
        assert!(dots[2..].iter().all(Option::is_none));
    }

    #[test]
    fn recent_tiers_mini_takes_the_most_recent_slice() {
        let mut outcomes = vec![Some(500.0)]; // Bad — must fall off the mini strip
        outcomes.extend(std::iter::repeat_n(OK10, MINI_DOTS_COUNT));
        let dots = card_with(&outcomes).recent_tiers(MINI_DOTS_COUNT);
        assert_eq!(dots.len(), MINI_DOTS_COUNT);
        assert!(dots.iter().all(|d| *d == Some(Tier::Good)));
    }

    #[test]
    fn timeout_flags_mark_slots_in_window_order() {
        let c = card_with(&[OK10, TO, OK10]);
        let flags = c.timeout_flags();
        assert_eq!(flags.len(), WINDOW);
        assert_eq!(&flags[..3], &[false, true, false]);
        assert!(flags[3..].iter().all(|f| !f));
    }

    // ---- chart series ------------------------------------------------------

    #[test]
    fn chart_series_breaks_runs_at_timeouts() {
        let c = card_with(&[Some(10.0), Some(20.0), TO, Some(30.0), TO, TO, Some(40.0)]);
        let series = c.chart_series().unwrap();
        assert_eq!(series.min_ms, 10.0);
        assert_eq!(series.max_ms, 40.0);
        assert_eq!(series.runs.len(), 3);
        assert_eq!(
            series.runs[0],
            vec![
                ChartPoint {
                    slot: 0,
                    rtt_ms: 10.0
                },
                ChartPoint {
                    slot: 1,
                    rtt_ms: 20.0
                },
            ]
        );
        // Isolated successes come out as length-1 runs (the painter's "nub").
        assert_eq!(series.runs[1].len(), 1);
        assert_eq!(series.runs[1][0].slot, 3);
        assert_eq!(series.runs[2][0].slot, 6);
    }

    #[test]
    fn chart_series_is_none_without_successes() {
        assert_eq!(card_with(&[TO, TO]).chart_series(), None);
        assert_eq!(CardHealth::new().chart_series(), None);
    }

    // ---- global rollup ---------------------------------------------------

    #[test]
    fn global_health_matches_csharp_cases() {
        use Badge::*;
        let cases: &[(&[Badge], Tone, &str)] = &[
            (&[], Tone::Yellow, "EMPTY"),
            (&[Up, Up], Tone::Cyan, "ALL UP"),
            // NO PING counts as up for the rollup.
            (&[Up, NoPing], Tone::Cyan, "ALL UP"),
            (&[Down, Down], Tone::Magenta, "ALL DOWN"),
            (&[Up, Down, Down], Tone::Yellow, "DEGRADED 2/3"),
            // A down target outranks pending inits.
            (&[Init, Down], Tone::Yellow, "DEGRADED 1/2"),
            (&[Init, Init], Tone::Yellow, "INIT"),
            (&[Up, Init], Tone::Yellow, "INIT"),
        ];
        for (badges, tone, label) in cases {
            let g = global_health(badges);
            assert_eq!(g.tone, *tone, "{badges:?}");
            assert_eq!(g.label, *label, "{badges:?}");
        }
    }
}
