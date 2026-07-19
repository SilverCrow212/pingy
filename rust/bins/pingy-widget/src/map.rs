//! Network-map view — scenario routers as nodes, wired to this device.
//!
//! First slice: a static canvas. Nodes are laid out on a grid, links are
//! straight, and there is no pan/zoom/drag yet — the point is to prove the
//! data path (scenario → probe result → color) end to end before adding
//! interaction on top, which layers on without reworking any of this.
//!
//! The three-state model is the load-bearing part and is the same one the
//! `prototypes/network-map.html` curation page uses. "No reply" is not the
//! same claim as "down": every router NATs its own `192.168.x.0/24` behind
//! its WAN uplink, so from any one machine only the local subnet is routable.
//! Collapsing "not reachable from here" into "down" would mark ~206 of 207
//! routers as failed on every machine — the diagnosis-FSM failure mode
//! inverted, confidently wrong in the alarming direction.

use std::collections::{HashMap, HashSet};

use pingy_core::config::scenarios::{Scenario, ScenarioSet};
use pingy_core::health::Badge;
use pingy_core::util::arp::{ArpTable, Mac};
use pingy_core::util::local_host::LocalHostInfo;

use crate::paint::*;
use crate::win32::*;

/// What we are willing to assert about one router.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum NodeState {
    /// Answered a probe.
    Up,
    /// We had a route to its subnet and it stayed silent — a real fault.
    Down,
    /// No claim. Either outside every local subnet, or simply not probed.
    Unknown,
}

impl NodeState {
    pub fn color(self) -> u32 {
        match self {
            NodeState::Up => GOOD,
            NodeState::Down => DANGER,
            NodeState::Unknown => POOR,
        }
    }

    /// Badge wording. Mirrors the curation page: the label describes what the
    /// link is *doing*, so a silent router never reads as reassurance.
    pub fn badge_text(self, wired: bool) -> &'static str {
        match (self, wired) {
            (NodeState::Up, true) => "CONNECTED",
            (NodeState::Down, true) => "UNREACHABLE",
            (NodeState::Unknown, true) => "NOT VERIFIED",
            (NodeState::Up, false) => "UP",
            (NodeState::Down, false) => "NO REPLY",
            (NodeState::Unknown, false) => "",
        }
    }
}

/// A probe result keyed by host, lifted out of the card view so this module
/// does not depend on the card-grid types.
#[derive(Clone, Debug)]
pub struct HostStatus {
    pub host: String,
    pub badge: Badge,
    pub rtt_ms: f64,
}

#[derive(Clone, Debug)]
pub struct MapNode {
    pub name: String,
    pub lan: String,
    pub location: String,
    pub state: NodeState,
    /// Short reason shown under the name — why we are making this claim.
    pub note: String,
    /// Has a connection to the device endpoint in the scenario.
    pub wired: bool,
}

// ---- subnet math -----------------------------------------------------------

/// Dotted-quad to host-order u32. `None` for anything that is not four
/// 0-255 octets — router inventories are curated by hand in a browser with no
/// schema enforcement, so junk in this field is expected, not exceptional.
pub fn ipv4_to_u32(s: &str) -> Option<u32> {
    let mut octets = [0u32; 4];
    let mut count = 0;
    for part in s.trim().split('.') {
        if count == 4 || part.is_empty() || part.len() > 3 {
            return None;
        }
        let v: u32 = part.parse().ok()?;
        if v > 255 {
            return None;
        }
        octets[count] = v;
        count += 1;
    }
    if count != 4 {
        return None;
    }
    Some((octets[0] << 24) | (octets[1] << 16) | (octets[2] << 8) | octets[3])
}

/// Is `addr` on the same on-link prefix as `local`?
///
/// A prefix outside 1..=32 means the fallback path could not determine one, in
/// which case we refuse to guess — every host reads as unreachable-from-here
/// rather than being silently declared down.
pub fn same_subnet(local_ip: &str, prefix: u8, addr: &str) -> bool {
    if !(1..=32).contains(&prefix) {
        return false;
    }
    let (Some(a), Some(b)) = (ipv4_to_u32(local_ip), ipv4_to_u32(addr)) else {
        return false;
    };
    // Shift in 64-bit: `u32 << 32` is undefined-ish/panics in debug, and
    // prefix==32 is a legitimate host route.
    let mask = ((0xFFFF_FFFFu64 << (32 - prefix as u64)) & 0xFFFF_FFFF) as u32;
    (a & mask) == (b & mask)
}

// ---- model -----------------------------------------------------------------

/// Addresses claimed by more than one router across the whole set.
///
/// Reused private gateways are the norm in this inventory — three routers all
/// claim `192.168.0.1`, each on its own NATed subnet — so a probe of such an
/// address identifies an address, never a router. Attribution to a *shared*
/// address needs corroborating identity; to a unique one it does not.
pub fn shared_addresses(set: &ScenarioSet) -> HashSet<String> {
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for sc in &set.scenarios {
        for r in &sc.routers {
            if let Some(lan) = r.lan_address() {
                *seen.entry(lan).or_insert(0) += 1;
            }
        }
    }
    seen.into_iter()
        .filter(|(_, n)| *n > 1)
        .map(|(a, _)| a.to_string())
        .collect()
}

/// Does the device answering at `lan` prove to be the router we think it is?
///
/// `Some(true)`  — ARP matched the inventory MAC. This really is that router.
/// `Some(false)` — ARP returned a *different* MAC. Something else is here.
/// `None`        — no evidence either way (blank inventory MAC, off-segment
///                 address, or no ARP reply).
fn identity_matches(inventory_mac: &str, lan: &str, arp: &dyn ArpTable) -> Option<bool> {
    let want = Mac::parse(inventory_mac)?;
    let got = arp.mac_of(lan)?;
    Some(want == got)
}

/// Resolve one scenario's routers into paintable nodes.
///
/// Precedence is deliberate: a real probe result always wins, because it is
/// evidence. Only when we have none do we fall back to reasoning about routes,
/// and that reasoning can only ever produce `Unknown` — never `Down`, since
/// "I did not look" is not a fault.
///
/// A probe result is about an **address**; a node is a **router**. Turning one
/// into the other is an attribution, and this is where it gets checked. On a
/// shared address we refuse to attribute without a MAC match, because the
/// common case is exactly the one that misleads: a machine whose own gateway
/// sits at `192.168.0.1` would otherwise paint a router three floors away
/// green on the strength of its own router answering.
pub fn resolve_nodes(
    scenario: &Scenario,
    statuses: &[HostStatus],
    local: Option<&LocalHostInfo>,
    arp: &dyn ArpTable,
    shared: &HashSet<String>,
) -> Vec<MapNode> {
    let wired_names: Vec<&str> = scenario
        .connections
        .iter()
        .flat_map(|c| [c.from.router_name(), c.to.router_name()])
        .flatten()
        .collect();

    scenario
        .routers
        .iter()
        .map(|r| {
            let lan = r.lan_address().unwrap_or_default().to_string();
            let probed = statuses.iter().find(|s| !lan.is_empty() && s.host == lan);

            let (state, note) = match probed {
                Some(s) => {
                    // Identity gate. A result tells us about the address; we
                    // only pin it on this router if we can show it is this
                    // router, or if nothing else claims the same address.
                    let ident = identity_matches(&r.mac, &lan, arp);
                    match ident {
                        Some(false) => (
                            NodeState::Unknown,
                            "another device answers here".to_string(),
                        ),
                        None if shared.contains(&lan) => (
                            NodeState::Unknown,
                            "shared address · unconfirmed".to_string(),
                        ),
                        // Some(true) = MAC confirmed, or None on an address
                        // nothing else claims: attribute the result.
                        _ => match s.badge {
                            Badge::Up => (
                                NodeState::Up,
                                if ident == Some(true) {
                                    format!("{:.0} ms · confirmed", s.rtt_ms)
                                } else {
                                    format!("{:.0} ms", s.rtt_ms)
                                },
                            ),
                            Badge::Down | Badge::NoPing => {
                                (NodeState::Down, "no reply".to_string())
                            }
                            Badge::Init => (NodeState::Unknown, "probing…".to_string()),
                        },
                    }
                }
                None if lan.is_empty() => (NodeState::Unknown, "no LAN address".to_string()),
                None => match local.and_then(|l| l.ipv4.as_ref().map(|ip| (l, ip))) {
                    Some((l, ip)) if same_subnet(ip, l.prefix_length, &lan) => {
                        (NodeState::Unknown, "not probed".to_string())
                    }
                    _ => (NodeState::Unknown, "not reachable from here".to_string()),
                },
            };

            MapNode {
                name: r.display_name(),
                lan,
                location: r.location.clone(),
                state,
                note,
                wired: wired_names.contains(&r.name.as_str()),
            }
        })
        .collect()
}

/// Tally in **routers**, matching what the canvas draws and what
/// `probe-status.ps1` reports. Addresses are the work done; routers are the
/// answer, and several routers can share a LAN gateway.
pub fn counts(nodes: &[MapNode]) -> (usize, usize, usize) {
    let up = nodes.iter().filter(|n| n.state == NodeState::Up).count();
    let down = nodes.iter().filter(|n| n.state == NodeState::Down).count();
    (up, down, nodes.len() - up - down)
}

/// Index of the scenario to show, clamped into range. Kept here so the picker
/// and the painter cannot disagree about what "selected" means.
pub fn selected(set: &ScenarioSet, idx: usize) -> Option<&Scenario> {
    if set.scenarios.is_empty() {
        None
    } else {
        set.scenarios.get(idx.min(set.scenarios.len() - 1))
    }
}

// ---- painting --------------------------------------------------------------

const NODE_W: i32 = 200;
const NODE_H: i32 = 78;
const NODE_GAP: i32 = 20;
const DEVICE_W: i32 = 150;
/// Legend strip at the top of the canvas.
const LEGEND_H: i32 = 22;

/// Paint the canvas into `body` (the region under the top bar + toolbar).
pub fn paint(p: &Painter, body: Rect, scenario: &Scenario, nodes: &[MapNode]) {
    let f_title = p.font(13, FW_SEMIBOLD);
    let f_small = p.font(10, FW_NORMAL);
    let f_badge = p.font(9, FW_BOLD);

    // Legend: counts in ROUTERS, matching what the canvas draws and what
    // probe-status.ps1 reports. Addresses are the work done; routers are the
    // answer, and several routers can share a LAN gateway.
    let (up, down, unknown) = counts(nodes);
    let legend = format!("{up} up · {down} down · {unknown} unknown");
    p.text(
        &legend,
        Rect::new(
            body.left + p.sc(14),
            body.top,
            body.right - p.sc(14),
            body.top + p.sc(LEGEND_H),
        ),
        f_small,
        DIM,
        DT_LEFT | DT_VCENTER,
    );
    let body = Rect::new(
        body.left,
        body.top + p.sc(LEGEND_H),
        body.right,
        body.bottom,
    );

    let nw = p.sc(NODE_W);
    let nh = p.sc(NODE_H);
    let gap = p.sc(NODE_GAP);
    let dw = p.sc(DEVICE_W);

    // Device sits at the left edge, vertically centred; routers column to its
    // right. Straight links for now — bezier arrives with the pan/zoom slice.
    let dev = Rect::new(
        body.left + gap,
        body.top + (body.height() - nh) / 2,
        body.left + gap + dw,
        body.top + (body.height() - nh) / 2 + nh,
    );
    p.round_rect(dev, p.sc(8), CARD_BG, Some(ACCENT));
    p.text(
        "This Device",
        Rect::new(dev.left + p.sc(10), dev.top, dev.right, dev.bottom),
        f_title,
        TEXT,
        DT_LEFT | DT_VCENTER,
    );

    let col_x = dev.right + gap * 3;
    let avail_h = body.height() - gap;
    let per_col = ((avail_h / (nh + gap)).max(1)) as usize;

    for (i, n) in nodes.iter().enumerate() {
        let col = i / per_col;
        let row = i % per_col;
        let x = col_x + col as i32 * (nw + gap * 2);
        let y = body.top + gap / 2 + row as i32 * (nh + gap);
        if x + nw > body.right {
            break; // overflow: the pan/zoom slice removes this limit
        }
        let r = Rect::new(x, y, x + nw, y + nh);
        let color = n.state.color();

        // Link first so the node card paints over its endpoint.
        if n.wired {
            let pen = unsafe { CreatePen(PS_SOLID, p.sc(2).max(2), color) };
            let old = unsafe { SelectObject(p.hdc, pen) };
            let pts = [
                Point {
                    x: dev.right,
                    y: dev.top + nh / 2,
                },
                Point {
                    x: r.left,
                    y: y + nh / 2,
                },
            ];
            unsafe {
                Polyline(p.hdc, pts.as_ptr(), 2);
                SelectObject(p.hdc, old);
                DeleteObject(pen);
            }
        }

        p.round_rect(r, p.sc(8), CARD_BG, Some(color));
        p.text(
            &n.name,
            Rect::new(
                r.left + p.sc(9),
                r.top + p.sc(6),
                r.right - p.sc(24),
                r.top + p.sc(24),
            ),
            f_title,
            TEXT,
            DT_LEFT | DT_VCENTER,
        );
        let sub = if n.lan.is_empty() {
            n.note.clone()
        } else {
            format!("{} · {}", n.lan, n.note)
        };
        p.text(
            &sub,
            Rect::new(
                r.left + p.sc(9),
                r.top + p.sc(22),
                r.right - p.sc(8),
                r.top + p.sc(40),
            ),
            f_small,
            DIM,
            DT_LEFT | DT_VCENTER,
        );
        // Where the thing physically is — the reason you walk somewhere.
        p.text(
            &n.location,
            Rect::new(
                r.left + p.sc(9),
                r.top + p.sc(40),
                r.right - p.sc(8),
                r.bottom - p.sc(4),
            ),
            f_small,
            DIM,
            DT_LEFT | DT_VCENTER | DT_END_ELLIPSIS | DT_SINGLELINE,
        );
        // Status pip, top-right — same vocabulary as the card grid's badge.
        p.circle(r.right - p.sc(12), r.top + p.sc(13), p.sc(4).max(3), color);

        let badge = n.state.badge_text(n.wired);
        if !badge.is_empty() {
            let bw = p.measure(badge, f_badge) + p.sc(10);
            let br = Rect::new(
                r.right - bw - p.sc(6),
                r.top - p.sc(7),
                r.right - p.sc(6),
                r.top + p.sc(7),
            );
            p.round_rect(br, p.sc(7), color, None);
            p.text(badge, br, f_badge, BG, DT_CENTER | DT_VCENTER);
        }
    }

    if nodes.is_empty() {
        p.text(
            &format!("{} — no routers", scenario.label()),
            body,
            f_title,
            DIM,
            DT_CENTER | DT_VCENTER,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dotted_quads() {
        assert_eq!(ipv4_to_u32("0.0.0.0"), Some(0));
        assert_eq!(ipv4_to_u32("255.255.255.255"), Some(u32::MAX));
        assert_eq!(ipv4_to_u32("192.168.0.1"), Some(0xC0A8_0001));
        assert_eq!(ipv4_to_u32(" 192.168.0.1 "), Some(0xC0A8_0001));
    }

    #[test]
    fn rejects_junk_addresses() {
        // Curation happens in a browser with no schema enforcement, so these
        // are ordinary inputs rather than exceptional ones.
        for s in [
            "",
            "192.168.0",
            "192.168.0.1.5",
            "192.168.0.256",
            "DHCP (VLAN 210)",
            "a.b.c.d",
            "192.168.0.-1",
            "192.168.0.0001",
        ] {
            assert_eq!(ipv4_to_u32(s), None, "{s} should not parse");
        }
    }

    #[test]
    fn same_subnet_respects_prefix() {
        assert!(same_subnet("192.168.0.105", 24, "192.168.0.1"));
        assert!(!same_subnet("192.168.0.105", 24, "192.168.1.1"));
        assert!(same_subnet("192.168.0.105", 16, "192.168.1.1"));
        assert!(same_subnet("192.168.0.105", 32, "192.168.0.105"));
        assert!(!same_subnet("192.168.0.105", 32, "192.168.0.106"));
    }

    #[test]
    fn unknown_prefix_never_claims_reachability() {
        // 0 is the "could not determine" sentinel from the DNS fallback path.
        assert!(!same_subnet("192.168.0.105", 0, "192.168.0.1"));
        assert!(!same_subnet("192.168.0.105", 33, "192.168.0.1"));
    }

    /// ARP table that answers from a fixed list. The interesting cases —
    /// mismatch, no reply, blank inventory MAC — are miserable to reproduce
    /// against real hardware, so they are pinned here instead.
    struct FakeArp(Vec<(String, String)>);

    impl FakeArp {
        fn none() -> Self {
            FakeArp(Vec::new())
        }
        fn with(ip: &str, mac: &str) -> Self {
            FakeArp(vec![(ip.into(), mac.into())])
        }
    }

    impl ArpTable for FakeArp {
        fn mac_of(&self, ipv4: &str) -> Option<Mac> {
            self.0
                .iter()
                .find(|(ip, _)| ip == ipv4)
                .and_then(|(_, m)| Mac::parse(m))
        }
    }

    fn no_shared() -> HashSet<String> {
        HashSet::new()
    }

    fn shared_of(addrs: &[&str]) -> HashSet<String> {
        addrs.iter().map(|s| s.to_string()).collect()
    }

    fn scen(routers: &[(&str, &str)], conns: &[&str]) -> Scenario {
        scen_mac(
            &routers
                .iter()
                .map(|(n, l)| (*n, *l, ""))
                .collect::<Vec<_>>(),
            conns,
        )
    }

    fn scen_mac(routers: &[(&str, &str, &str)], conns: &[&str]) -> Scenario {
        use pingy_core::config::scenarios::{Connection, ConnectionEnd, Router};
        Scenario {
            building: "B".into(),
            floor: "F".into(),
            routers: routers
                .iter()
                .map(|(n, lan, mac)| Router {
                    name: (*n).into(),
                    lan: (*lan).into(),
                    mac: (*mac).into(),
                    ..Default::default()
                })
                .collect(),
            connections: conns
                .iter()
                .map(|n| Connection {
                    from: ConnectionEnd::Device,
                    to: ConnectionEnd::Router((*n).into()),
                })
                .collect(),
        }
    }

    fn local(ip: &str, prefix: u8) -> LocalHostInfo {
        LocalHostInfo {
            device_name: "T".into(),
            ipv4: Some(ip.into()),
            prefix_length: prefix,
            gateway: None,
            adapter_name: None,
        }
    }

    #[test]
    fn probe_result_beats_route_reasoning() {
        let s = scen(&[("R", "192.168.0.1")], &[]);
        let st = [HostStatus {
            host: "192.168.0.1".into(),
            badge: Badge::Up,
            rtt_ms: 3.0,
        }];
        let n = resolve_nodes(
            &s,
            &st,
            Some(&local("192.168.0.105", 24)),
            &FakeArp::none(),
            &no_shared(),
        );
        assert_eq!(n[0].state, NodeState::Up);
        assert_eq!(n[0].note, "3 ms");
    }

    #[test]
    fn silence_is_down_only_with_evidence() {
        let s = scen(&[("R", "192.168.0.1")], &[]);
        let st = [HostStatus {
            host: "192.168.0.1".into(),
            badge: Badge::Down,
            rtt_ms: 0.0,
        }];
        let n = resolve_nodes(
            &s,
            &st,
            Some(&local("192.168.0.105", 24)),
            &FakeArp::none(),
            &no_shared(),
        );
        assert_eq!(n[0].state, NodeState::Down);
    }

    #[test]
    fn unprobed_is_never_down() {
        // The whole point of the third state: an unprobed router off our
        // subnet must not read as a fault.
        let s = scen(&[("R", "192.168.99.1")], &[]);
        let n = resolve_nodes(
            &s,
            &[],
            Some(&local("192.168.0.105", 24)),
            &FakeArp::none(),
            &no_shared(),
        );
        assert_eq!(n[0].state, NodeState::Unknown);
        assert_eq!(n[0].note, "not reachable from here");

        // ...and neither does one that IS on our subnet but was never probed.
        let s2 = scen(&[("R", "192.168.0.7")], &[]);
        let n2 = resolve_nodes(
            &s2,
            &[],
            Some(&local("192.168.0.105", 24)),
            &FakeArp::none(),
            &no_shared(),
        );
        assert_eq!(n2[0].state, NodeState::Unknown);
        assert_eq!(n2[0].note, "not probed");
    }

    #[test]
    fn blank_lan_is_unknown_not_down() {
        let s = scen(&[("R", "")], &[]);
        let n = resolve_nodes(
            &s,
            &[],
            Some(&local("192.168.0.105", 24)),
            &FakeArp::none(),
            &no_shared(),
        );
        assert_eq!(n[0].state, NodeState::Unknown);
        assert_eq!(n[0].note, "no LAN address");
    }

    #[test]
    fn wired_flag_follows_connections() {
        let s = scen(&[("A", "10.0.0.1"), ("B", "10.0.0.2")], &["A"]);
        let n = resolve_nodes(&s, &[], None, &FakeArp::none(), &no_shared());
        assert!(n[0].wired);
        assert!(!n[1].wired);
    }

    #[test]
    fn counts_are_in_routers() {
        let s = scen(&[("A", "192.168.0.1"), ("B", "192.168.0.1")], &[]);
        // Two routers share one address: both take the single result, and the
        // tally counts routers, so it reports 2 rather than 1.
        let st = [HostStatus {
            host: "192.168.0.1".into(),
            badge: Badge::Up,
            rtt_ms: 1.0,
        }];
        let n = resolve_nodes(&s, &st, None, &FakeArp::none(), &no_shared());
        assert_eq!(counts(&n), (2, 0, 0));
    }

    /// The exact bug this gate exists for. `p3dia` is a 2nd-floor router that
    /// happens to reuse `192.168.0.1`; the dev box's *own* gateway sits at
    /// that address with a different MAC. Without the check the map painted
    /// p3dia green on the strength of an unrelated device answering.
    #[test]
    fn shared_address_with_wrong_mac_is_not_up() {
        let s = scen_mac(&[("p3dia", "192.168.0.1", "AC:84:C6:75:52:DE")], &[]);
        let st = [HostStatus {
            host: "192.168.0.1".into(),
            badge: Badge::Up,
            rtt_ms: 0.0,
        }];
        // The real gateway answers, but it is not p3dia.
        let arp = FakeArp::with("192.168.0.1", "A8:42:A1:2F:E4:35");
        let n = resolve_nodes(&s, &st, None, &arp, &shared_of(&["192.168.0.1"]));
        assert_eq!(n[0].state, NodeState::Unknown);
        assert_eq!(n[0].note, "another device answers here");
    }

    #[test]
    fn matching_mac_confirms_identity() {
        let s = scen_mac(&[("p3dia", "192.168.0.1", "AC:84:C6:75:52:DE")], &[]);
        let st = [HostStatus {
            host: "192.168.0.1".into(),
            badge: Badge::Up,
            rtt_ms: 4.0,
        }];
        // Same MAC, spelled differently — normalization must not defeat it.
        let arp = FakeArp::with("192.168.0.1", "ac-84-c6-75-52-de");
        let n = resolve_nodes(&s, &st, None, &arp, &shared_of(&["192.168.0.1"]));
        assert_eq!(n[0].state, NodeState::Up);
        assert_eq!(n[0].note, "4 ms · confirmed");
    }

    #[test]
    fn shared_address_without_evidence_stays_unconfirmed() {
        // RDRouter's mac column is blank, so nothing can corroborate it and
        // two other routers claim the same address. Refuse to attribute.
        let s = scen_mac(&[("RDRouter", "192.168.0.1", "")], &[]);
        let st = [HostStatus {
            host: "192.168.0.1".into(),
            badge: Badge::Up,
            rtt_ms: 1.0,
        }];
        let n = resolve_nodes(
            &s,
            &st,
            None,
            &FakeArp::none(),
            &shared_of(&["192.168.0.1"]),
        );
        assert_eq!(n[0].state, NodeState::Unknown);
        assert_eq!(n[0].note, "shared address · unconfirmed");
    }

    #[test]
    fn unique_address_needs_no_corroboration() {
        // Nothing else claims this address, so there is no one to confuse it
        // with — demanding a MAC here would only lose real signal.
        let s = scen_mac(&[("Solo", "192.168.41.1", "")], &[]);
        let st = [HostStatus {
            host: "192.168.41.1".into(),
            badge: Badge::Up,
            rtt_ms: 2.0,
        }];
        let n = resolve_nodes(&s, &st, None, &FakeArp::none(), &no_shared());
        assert_eq!(n[0].state, NodeState::Up);
        assert_eq!(n[0].note, "2 ms");
    }

    #[test]
    fn wrong_mac_suppresses_down_too() {
        // Attribution is attribution: if this is not the router, we cannot
        // report it as failing any more than we could report it as healthy.
        let s = scen_mac(&[("p3dia", "192.168.0.1", "AC:84:C6:75:52:DE")], &[]);
        let st = [HostStatus {
            host: "192.168.0.1".into(),
            badge: Badge::Down,
            rtt_ms: 0.0,
        }];
        let arp = FakeArp::with("192.168.0.1", "A8:42:A1:2F:E4:35");
        let n = resolve_nodes(&s, &st, None, &arp, &shared_of(&["192.168.0.1"]));
        assert_eq!(n[0].state, NodeState::Unknown);
    }

    #[test]
    fn shared_addresses_finds_the_reused_gateways() {
        let set = ScenarioSet {
            scenarios: vec![
                scen_mac(&[("A", "192.168.0.1", ""), ("B", "10.0.0.1", "")], &[]),
                scen_mac(&[("C", "192.168.0.1", "")], &[]),
            ],
            ..Default::default()
        };
        let sh = shared_addresses(&set);
        assert!(sh.contains("192.168.0.1"));
        assert!(!sh.contains("10.0.0.1"));
    }

    #[test]
    fn badge_never_reassures_when_silent() {
        assert_eq!(NodeState::Up.badge_text(true), "CONNECTED");
        assert_eq!(NodeState::Down.badge_text(true), "UNREACHABLE");
        assert_eq!(NodeState::Unknown.badge_text(true), "NOT VERIFIED");
    }
}
