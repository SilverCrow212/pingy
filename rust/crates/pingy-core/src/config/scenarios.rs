//! Network-map scenarios — `config/scenarios.json` schema + store.
//!
//! Greenfield (no C# counterpart): this is the persistence half of the Network
//! Map feature (plan §9). The wire format is **exactly what
//! `prototypes/network-map.html` writes from its Export JSON button**, so a
//! curated export drops straight in with no reshaping:
//!
//! ```json
//! {
//!   "generated": "2026-07-19T10:00:00.000Z",
//!   "source": "Wifi Routers update me.xlsx",
//!   "scenarios": [
//!     {
//!       "building": "Main Hospital",
//!       "floor": "2nd Floor",
//!       "routers": [
//!         { "name": "p3dia", "location": "Neurology Ward",
//!           "lan": "192.168.0.1", "wan": "DHCP",
//!           "mac": "AC:84:C6:75:52:DE", "brand": "TP-Link TL-WR841HP" }
//!       ],
//!       "connections": [{ "from": "device", "to": "p3dia" }]
//!     }
//!   ]
//! }
//! ```
//!
//! Two shape details the prototype forces and this module honors rather than
//! "improves":
//!
//! - **Node positions are not exported.** The canvas keeps them in
//!   `localStorage`; the file carries topology only. A future widget canvas
//!   lays out from the graph, so nothing here stores x/y.
//! - **Connections reference router *names*, not ids**, and `from` may be the
//!   literal `"device"` meaning "this machine". [`ConnectionEnd`] makes that
//!   a typed enum so callers branch in code, not on strings — the same
//!   discipline as `pingy_ipc::ErrorKind` — while still serializing as the
//!   plain string the prototype reads and writes.
//!
//! Scenarios are identified by `building` + `floor` (the prototype's own
//! compound key); there is no id column to trust, so [`Scenario::key`] and
//! [`Scenario::slug`] derive stable handles from that pair.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::config::lenient;
use crate::config::ConfigError;
use crate::models::Target;
use crate::util::host_normalizer;

/// Root of `config/scenarios.json`.
///
/// `generated`/`source` are provenance the prototype stamps; they are optional
/// so a hand-written file stays valid, and preserved on save so a round trip
/// never silently drops where the data came from.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScenarioSet {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default)]
    pub scenarios: Vec<Scenario>,
}

impl ScenarioSet {
    pub fn is_empty(&self) -> bool {
        self.scenarios.is_empty()
    }

    /// Find a scenario by its `building||floor` key.
    pub fn by_key(&self, key: &str) -> Option<&Scenario> {
        self.scenarios.iter().find(|s| s.key() == key)
    }

    /// Find a scenario by its slug (`Scenario::slug`).
    pub fn by_slug(&self, slug: &str) -> Option<&Scenario> {
        self.scenarios.iter().find(|s| s.slug() == slug)
    }

    /// Buildings in file order, de-duplicated — the first level of a
    /// two-level picker.
    pub fn buildings(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for s in &self.scenarios {
            if !out.contains(&s.building.as_str()) {
                out.push(&s.building);
            }
        }
        out
    }
}

/// One building+floor's worth of routers and how they hang together.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Scenario {
    #[serde(default)]
    pub building: String,
    #[serde(default)]
    pub floor: String,
    #[serde(default)]
    pub routers: Vec<Router>,
    #[serde(default)]
    pub connections: Vec<Connection>,
}

impl Scenario {
    /// The prototype's compound key, byte-identical to its `keyOf()` so an
    /// exported file and the canvas agree on identity.
    pub fn key(&self) -> String {
        format!("{}||{}", self.building, self.floor)
    }

    /// Filename/id-safe handle for the same pair — what the widget persists
    /// when it remembers "the floor I was last looking at". Uses the shared
    /// slugifier, so it collapses punctuation the same way target ids do.
    pub fn slug(&self) -> String {
        host_normalizer::slugify(&format!("{} {}", self.building, self.floor))
    }

    /// Human label for a picker row: `Main Hospital · 2nd Floor`.
    pub fn label(&self) -> String {
        match (self.building.trim(), self.floor.trim()) {
            ("", "") => "(unnamed)".to_string(),
            (b, "") => b.to_string(),
            ("", f) => f.to_string(),
            (b, f) => format!("{b} · {f}"),
        }
    }

    pub fn router(&self, name: &str) -> Option<&Router> {
        self.routers.iter().find(|r| r.name == name)
    }

    /// Turn this floor's routers into pingable [`Target`]s — the payoff the
    /// plan describes as "pick floor → ping my router's LAN gateway".
    ///
    /// Only routers with a usable `lan` address become targets: a blank LAN
    /// column is an inventory gap, and inventing a host for it would produce
    /// a card that is permanently, confidently DOWN for no real reason.
    /// Ids are slugged from the router name and de-duplicated within the
    /// scenario, so two routers sharing an SSID still get distinct cards.
    pub fn to_targets(&self) -> Vec<Target> {
        let mut ids: Vec<String> = Vec::new();
        let mut out = Vec::new();
        for r in &self.routers {
            let Some(lan) = r.lan_address() else { continue };

            let base = host_normalizer::slugify(&r.name);
            let mut id = base.clone();
            let mut n = 2;
            while ids.contains(&id) {
                id = format!("{base}-{n}");
                n += 1;
            }
            ids.push(id.clone());

            let mut tags = vec!["router".to_string()];
            for extra in [&self.building, &self.floor] {
                let t = host_normalizer::slugify(extra);
                if !t.is_empty() && !tags.contains(&t) {
                    tags.push(t);
                }
            }

            out.push(Target {
                id,
                host: lan.to_string(),
                kind: "router".to_string(),
                label: Some(r.display_name()),
                tags: Some(tags),
                ports: None,
                owner: r.location_opt().map(str::to_string),
            });
        }
        out
    }
}

/// A router row, mirroring the spreadsheet columns the prototype exports.
/// Every field is optional on read and defaults to `""` — the source
/// spreadsheet has real gaps (blank MAC, blank brand), and a missing column
/// must not fail the whole file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Router {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub location: String,
    /// LAN/gateway address — the pingable one.
    #[serde(default)]
    pub lan: String,
    /// WAN description, free text (`"DHCP (VLAN 210)"`), not an address.
    #[serde(default)]
    pub wan: String,
    #[serde(default)]
    pub mac: String,
    #[serde(default)]
    pub brand: String,
}

impl Router {
    /// `lan` if it is actually set. The export writes `""` for a blank cell,
    /// so emptiness is the "absent" signal rather than a missing key.
    pub fn lan_address(&self) -> Option<&str> {
        non_blank(&self.lan)
    }

    pub fn location_opt(&self) -> Option<&str> {
        non_blank(&self.location)
    }

    pub fn brand_opt(&self) -> Option<&str> {
        non_blank(&self.brand)
    }

    pub fn mac_opt(&self) -> Option<&str> {
        non_blank(&self.mac)
    }

    /// Name for display, falling back to the location and then a placeholder —
    /// some inventory rows have an empty SSID.
    pub fn display_name(&self) -> String {
        non_blank(&self.name)
            .or_else(|| non_blank(&self.location))
            .unwrap_or("(unnamed router)")
            .to_string()
    }
}

fn non_blank(s: &str) -> Option<&str> {
    let t = s.trim();
    (!t.is_empty()).then_some(t)
}

/// A wire on the canvas: `from` feeds `to`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    pub from: ConnectionEnd,
    pub to: ConnectionEnd,
}

/// One end of a [`Connection`]. Serializes as a bare string: either the
/// literal `"device"` or a router name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionEnd {
    /// The machine running Pingy — the prototype's synthetic root node.
    Device,
    /// A router, by the `name` used in this scenario's `routers` list.
    Router(String),
}

/// The reserved name the prototype writes for the device node.
pub const DEVICE_ENDPOINT: &str = "device";

impl ConnectionEnd {
    pub fn as_str(&self) -> &str {
        match self {
            ConnectionEnd::Device => DEVICE_ENDPOINT,
            ConnectionEnd::Router(name) => name,
        }
    }

    pub fn is_device(&self) -> bool {
        matches!(self, ConnectionEnd::Device)
    }

    /// The router name, or `None` for the device end.
    pub fn router_name(&self) -> Option<&str> {
        match self {
            ConnectionEnd::Device => None,
            ConnectionEnd::Router(name) => Some(name),
        }
    }
}

impl From<&str> for ConnectionEnd {
    fn from(s: &str) -> Self {
        if s == DEVICE_ENDPOINT {
            ConnectionEnd::Device
        } else {
            ConnectionEnd::Router(s.to_string())
        }
    }
}

impl Serialize for ConnectionEnd {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ConnectionEnd {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // The prototype emits `null` for an endpoint whose router was deleted
        // after the wire was drawn (`ROUTERS.find(...)` misses, `.name` on the
        // fallback `{}` is undefined). Treat that as an unnamed router rather
        // than failing the whole file — `validate` reports it precisely.
        let raw = Option::<String>::deserialize(d)?.unwrap_or_default();
        Ok(ConnectionEnd::from(raw.as_str()))
    }
}

impl fmt::Display for ConnectionEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A referential-integrity complaint from [`ScenarioSet::validate`].
///
/// Curation happens in a browser prototype with no schema enforcement, so a
/// reviewed export can still name a router that was later renamed or removed.
/// These are reported, never fatal: a widget should show the floors it *can*
/// and say what is off, not refuse to open the file.
#[derive(Debug, Clone, PartialEq)]
pub enum ScenarioIssue {
    /// A connection names a router this scenario doesn't list.
    UnknownRouter { scenario: String, name: String },
    /// A connection endpoint came through blank (deleted router).
    BlankEndpoint { scenario: String },
    /// Two scenarios share a building+floor key.
    DuplicateScenario { key: String },
    /// A router row has no LAN address, so it can never be probed.
    RouterWithoutLan { scenario: String, name: String },
}

impl fmt::Display for ScenarioIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScenarioIssue::UnknownRouter { scenario, name } => {
                write!(f, "{scenario}: connection names unknown router '{name}'")
            }
            ScenarioIssue::BlankEndpoint { scenario } => {
                write!(f, "{scenario}: connection has a blank endpoint")
            }
            ScenarioIssue::DuplicateScenario { key } => {
                write!(f, "duplicate scenario '{key}'")
            }
            ScenarioIssue::RouterWithoutLan { scenario, name } => {
                write!(f, "{scenario}: router '{name}' has no LAN address")
            }
        }
    }
}

impl ScenarioSet {
    /// Check referential integrity. An empty result means the file is fully
    /// consistent; see [`ScenarioIssue`] for why this never errors.
    pub fn validate(&self) -> Vec<ScenarioIssue> {
        let mut issues = Vec::new();
        let mut seen: Vec<String> = Vec::new();

        for s in &self.scenarios {
            let key = s.key();
            if seen.contains(&key) {
                issues.push(ScenarioIssue::DuplicateScenario { key: key.clone() });
            } else {
                seen.push(key.clone());
            }

            for r in &s.routers {
                if r.lan_address().is_none() {
                    issues.push(ScenarioIssue::RouterWithoutLan {
                        scenario: key.clone(),
                        name: r.display_name(),
                    });
                }
            }

            for c in &s.connections {
                for end in [&c.from, &c.to] {
                    match end.router_name() {
                        None => {} // device end is always valid
                        Some("") => issues.push(ScenarioIssue::BlankEndpoint {
                            scenario: key.clone(),
                        }),
                        Some(name) if s.router(name).is_none() => {
                            issues.push(ScenarioIssue::UnknownRouter {
                                scenario: key.clone(),
                                name: name.to_string(),
                            })
                        }
                        Some(_) => {}
                    }
                }
            }
        }
        issues
    }
}

/// File-backed store for `config/scenarios.json`, same portable/atomic/lenient
/// posture as [`crate::config::JsonTargetLoader`].
///
/// One deliberate difference: a **missing file is not an error**. Scenarios are
/// an optional feature fed by an external curation step, so absence means "no
/// network map configured yet" and [`load`](ScenarioStore::load) returns an
/// empty set. There is no seeding — inventing fake buildings would be worse
/// than showing nothing.
#[derive(Debug)]
pub struct ScenarioStore {
    path: PathBuf,
}

impl ScenarioStore {
    pub fn new(override_path: Option<PathBuf>) -> Self {
        Self {
            path: override_path.unwrap_or_else(Self::default_path),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `<exe dir>/config/scenarios.json`, beside `targets.json`.
    pub fn default_path() -> PathBuf {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        exe_dir.join("config").join("scenarios.json")
    }

    /// Load the set; an absent file yields an empty set. Malformed JSON is a
    /// real error — that is a curation mistake worth surfacing loudly, unlike
    /// a file that was never created.
    pub fn load(&self) -> Result<ScenarioSet, ConfigError> {
        if !self.path.exists() {
            return Ok(ScenarioSet::default());
        }
        let raw = fs::read_to_string(&self.path)?;
        let set: ScenarioSet = serde_json::from_str(&lenient::strip(&raw))?;
        Ok(set)
    }

    /// Load, degrading to an empty set on *any* failure. For call sites that
    /// must not fail to start (the widget) — pair it with `validate` when you
    /// want to tell the user what went wrong.
    pub fn load_or_default(&self) -> ScenarioSet {
        self.load().unwrap_or_default()
    }

    /// Persist atomically (`.tmp` + rename), like every other config write.
    pub fn save(&self, set: &ScenarioSet) -> Result<(), ConfigError> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_string_pretty(set)?)?;
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verbatim shape of `prototypes/network-map.html`'s Export JSON output
    /// (two scenarios, a device→router wire, a router→router wire, blank
    /// mac/brand cells). This must deserialize unchanged — it is the whole
    /// contract between the curation prototype and the client.
    const PROTOTYPE_EXPORT: &str = r#"{
  "generated": "2026-07-19T02:11:45.123Z",
  "source": "Wifi Routers update me.xlsx",
  "scenarios": [
    {
      "building": "Main Hospital",
      "floor": "2nd Floor",
      "routers": [
        {
          "name": "p3dia",
          "location": "Neurology Ward Conference Room (Main bldg 2nd fl)",
          "lan": "192.168.0.1",
          "wan": "DHCP",
          "mac": "AC:84:C6:75:52:DE",
          "brand": "TP-Link TL-WR841HP"
        },
        {
          "name": "MainLab Recep",
          "location": "MAIN LAB RECEPTION",
          "lan": "192.168.5.1",
          "wan": "DHCP",
          "mac": "50:0F:F5:9A:7B:30",
          "brand": "TENDA NOVA MW6"
        }
      ],
      "connections": [
        { "from": "device", "to": "p3dia" },
        { "from": "p3dia", "to": "MainLab Recep" }
      ]
    },
    {
      "building": "Grounds & Cottages",
      "floor": "Ground / Unspecified",
      "routers": [
        {
          "name": "NO WIFI HERE/ NO WIFI HERE GUEST",
          "location": "FMO Cottage",
          "lan": "192.168.1.1",
          "wan": "DHCP (VLAN 230)",
          "mac": "",
          "brand": "Tenda"
        }
      ],
      "connections": []
    }
  ]
}"#;

    fn parse(s: &str) -> ScenarioSet {
        serde_json::from_str(&lenient::strip(s)).expect("parses")
    }

    #[test]
    fn prototype_export_deserializes_unchanged() {
        let set = parse(PROTOTYPE_EXPORT);
        assert_eq!(set.source.as_deref(), Some("Wifi Routers update me.xlsx"));
        assert_eq!(set.scenarios.len(), 2);

        let s = &set.scenarios[0];
        assert_eq!(s.building, "Main Hospital");
        assert_eq!(s.floor, "2nd Floor");
        assert_eq!(s.routers.len(), 2);
        assert_eq!(s.routers[0].lan, "192.168.0.1");
        assert_eq!(s.routers[0].brand, "TP-Link TL-WR841HP");
        assert_eq!(s.connections.len(), 2);
        assert_eq!(s.connections[0].from, ConnectionEnd::Device);
        assert_eq!(
            s.connections[0].to,
            ConnectionEnd::Router("p3dia".to_string())
        );
        assert_eq!(
            s.connections[1].from,
            ConnectionEnd::Router("p3dia".to_string())
        );

        // A blank cell survives as an empty string, not a parse failure.
        assert_eq!(set.scenarios[1].routers[0].mac, "");
        assert_eq!(set.scenarios[1].routers[0].mac_opt(), None);
    }

    #[test]
    fn round_trip_preserves_the_prototype_shape() {
        let set = parse(PROTOTYPE_EXPORT);
        let json = serde_json::to_string_pretty(&set).unwrap();
        assert_eq!(parse(&json), set, "re-reading our own output must match");

        // The device endpoint stays a bare string, not a tagged object.
        assert!(
            json.contains(r#""from": "device""#),
            "device endpoint must serialize as the plain string the \
             prototype reads back:\n{json}"
        );
    }

    #[test]
    fn provenance_is_optional_and_preserved() {
        let bare = parse(r#"{ "scenarios": [] }"#);
        assert_eq!(bare.generated, None);
        assert_eq!(bare.source, None);
        // Absent provenance is omitted, not written as null.
        let json = serde_json::to_string(&bare).unwrap();
        assert_eq!(json, r#"{"scenarios":[]}"#);

        let full = parse(PROTOTYPE_EXPORT);
        let back = parse(&serde_json::to_string(&full).unwrap());
        assert_eq!(back.generated, full.generated);
        assert_eq!(back.source, full.source);
    }

    #[test]
    fn lenient_read_tolerates_comments_trailing_commas_and_bom() {
        // The BOM matters: PowerShell's `-Encoding utf8` writes one, and it
        // silently broke settings loading once already.
        let raw = "\u{feff}{\n  // curated 2026-07-19\n  \"scenarios\": [\n    {\n      \"building\": \"A\",\n      \"floor\": \"1\",\n      \"routers\": [],\n      \"connections\": [],\n    },\n  ],\n}";
        let set: ScenarioSet = serde_json::from_str(&lenient::strip(raw)).expect("lenient parse");
        assert_eq!(set.scenarios.len(), 1);
        assert_eq!(set.scenarios[0].building, "A");
    }

    #[test]
    fn keys_labels_and_slugs() {
        let set = parse(PROTOTYPE_EXPORT);
        let s = &set.scenarios[0];
        assert_eq!(
            s.key(),
            "Main Hospital||2nd Floor",
            "prototype keyOf parity"
        );
        assert_eq!(s.label(), "Main Hospital · 2nd Floor");
        assert_eq!(s.slug(), "main-hospital-2nd-floor");

        // Punctuation-heavy pair still slugs to something file-safe.
        let g = &set.scenarios[1];
        assert_eq!(g.slug(), "grounds-cottages-ground-unspecified");

        assert!(set.by_key("Main Hospital||2nd Floor").is_some());
        assert!(set.by_slug("main-hospital-2nd-floor").is_some());
        assert!(set.by_key("Nope||Nope").is_none());
    }

    #[test]
    fn label_degrades_when_building_or_floor_is_blank() {
        let mut s = Scenario::default();
        assert_eq!(s.label(), "(unnamed)");
        s.building = "Annex".into();
        assert_eq!(s.label(), "Annex");
        s.building.clear();
        s.floor = "3rd".into();
        assert_eq!(s.label(), "3rd");
    }

    #[test]
    fn buildings_are_deduped_in_file_order() {
        let set = ScenarioSet {
            scenarios: vec![
                Scenario {
                    building: "B".into(),
                    floor: "1".into(),
                    ..Default::default()
                },
                Scenario {
                    building: "A".into(),
                    floor: "1".into(),
                    ..Default::default()
                },
                Scenario {
                    building: "B".into(),
                    floor: "2".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(set.buildings(), vec!["B", "A"]);
    }

    #[test]
    fn to_targets_maps_routers_to_pingable_cards() {
        let set = parse(PROTOTYPE_EXPORT);
        let targets = set.scenarios[0].to_targets();
        assert_eq!(targets.len(), 2);

        let t = &targets[0];
        assert_eq!(t.id, "p3dia");
        assert_eq!(t.host, "192.168.0.1", "the LAN address is the pingable one");
        assert_eq!(t.kind, "router");
        assert_eq!(t.label.as_deref(), Some("p3dia"));
        assert_eq!(
            t.tags.as_deref().unwrap(),
            ["router", "main-hospital", "2nd-floor"],
            "building + floor become tags so the existing chip filter works"
        );
        assert_eq!(
            t.owner.as_deref(),
            Some("Neurology Ward Conference Room (Main bldg 2nd fl)")
        );
        assert_eq!(t.ports, None);
    }

    #[test]
    fn to_targets_skips_routers_without_a_lan_address() {
        // A blank LAN column is an inventory gap; a card for it would be
        // permanently and misleadingly DOWN.
        let s = Scenario {
            building: "A".into(),
            floor: "1".into(),
            routers: vec![
                Router {
                    name: "has-lan".into(),
                    lan: "10.0.0.1".into(),
                    ..Default::default()
                },
                Router {
                    name: "no-lan".into(),
                    lan: "   ".into(),
                    ..Default::default()
                },
            ],
            connections: vec![],
        };
        let targets = s.to_targets();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].id, "has-lan");
    }

    #[test]
    fn to_targets_deduplicates_ids_for_repeated_ssids() {
        // Real inventory repeats SSIDs across floors and even within one.
        let s = Scenario {
            building: "A".into(),
            floor: "1".into(),
            routers: vec![
                Router {
                    name: "GUEST".into(),
                    lan: "10.0.0.1".into(),
                    ..Default::default()
                },
                Router {
                    name: "GUEST".into(),
                    lan: "10.0.0.2".into(),
                    ..Default::default()
                },
                Router {
                    name: "GUEST".into(),
                    lan: "10.0.0.3".into(),
                    ..Default::default()
                },
            ],
            connections: vec![],
        };
        let ids: Vec<String> = s.to_targets().into_iter().map(|t| t.id).collect();
        assert_eq!(ids, vec!["guest", "guest-2", "guest-3"]);
    }

    #[test]
    fn validate_accepts_a_clean_export() {
        assert_eq!(parse(PROTOTYPE_EXPORT).validate(), vec![]);
    }

    #[test]
    fn validate_reports_dangling_and_duplicate_references() {
        let set = parse(
            r#"{
              "scenarios": [
                {
                  "building": "A", "floor": "1",
                  "routers": [{ "name": "r1", "lan": "10.0.0.1" }],
                  "connections": [
                    { "from": "device", "to": "r1" },
                    { "from": "r1", "to": "ghost" },
                    { "from": null, "to": "r1" }
                  ]
                },
                {
                  "building": "A", "floor": "1",
                  "routers": [{ "name": "r2", "lan": "" }],
                  "connections": []
                }
              ]
            }"#,
        );
        let issues = set.validate();
        assert!(issues.contains(&ScenarioIssue::UnknownRouter {
            scenario: "A||1".into(),
            name: "ghost".into(),
        }));
        assert!(issues.contains(&ScenarioIssue::BlankEndpoint {
            scenario: "A||1".into()
        }));
        assert!(issues.contains(&ScenarioIssue::DuplicateScenario { key: "A||1".into() }));
        assert!(issues.contains(&ScenarioIssue::RouterWithoutLan {
            scenario: "A||1".into(),
            name: "r2".into(),
        }));
    }

    #[test]
    fn a_deleted_router_leaves_a_null_endpoint_that_still_parses() {
        // The prototype writes null when a wire outlives its router.
        let set = parse(
            r#"{ "scenarios": [{ "building": "A", "floor": "1", "routers": [],
                 "connections": [{ "from": "device", "to": null }] }] }"#,
        );
        assert_eq!(
            set.scenarios[0].connections[0].to,
            ConnectionEnd::Router(String::new())
        );
        assert!(matches!(
            set.validate().as_slice(),
            [ScenarioIssue::BlankEndpoint { .. }]
        ));
    }

    // ---- store ----------------------------------------------------------

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pingy-scenarios-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_file_loads_an_empty_set_rather_than_erroring() {
        let dir = temp_dir("missing");
        let store = ScenarioStore::new(Some(dir.join("config").join("scenarios.json")));
        let set = store.load().expect("absence is not an error");
        assert!(set.is_empty());
        assert!(
            !store.path().exists(),
            "loading must not create the file (no seeding)"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_then_load_round_trips_through_a_real_file() {
        let dir = temp_dir("roundtrip");
        let store = ScenarioStore::new(Some(dir.join("config").join("scenarios.json")));
        let set = parse(PROTOTYPE_EXPORT);

        store.save(&set).expect("saves");
        assert!(store.path().exists());
        assert_eq!(store.load().expect("loads"), set);

        // The atomic write leaves no debris behind.
        assert!(!store.path().with_extension("json.tmp").exists());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn malformed_json_is_an_error_but_load_or_default_degrades() {
        let dir = temp_dir("malformed");
        let path = dir.join("scenarios.json");
        fs::write(&path, "{ not json at all ").unwrap();
        let store = ScenarioStore::new(Some(path));

        assert!(store.load().is_err(), "a curation mistake must be loud");
        assert!(
            store.load_or_default().is_empty(),
            "but a widget must still start"
        );
        fs::remove_dir_all(&dir).ok();
    }
}
