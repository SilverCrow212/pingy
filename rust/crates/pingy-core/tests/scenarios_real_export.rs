//! The scenarios loader against a **real** export from
//! `prototypes/network-map.html`, not a hand-written fixture.
//!
//! `tests/fixtures/network-map-export.json` was produced by replaying the
//! prototype's own Export JSON logic over its embedded 207-router inventory
//! (extracted from `Wifi Routers update me.xlsx`, credentials excluded) with
//! no manual floor reassignments and no drawn wires — i.e. the file a curator
//! gets on day one, before touching anything.
//!
//! The unit tests in `config::scenarios` pin the *format*; this pins the
//! loader against the real data's shape and scale, including the edge cases
//! the spreadsheet actually contains (blank LAN cells, SSIDs repeated inside
//! one floor, `&` and `/` in building and floor names).

use pingy_core::config::{ScenarioIssue, ScenarioSet, ScenarioStore};

const REAL_EXPORT: &str = include_str!("fixtures/network-map-export.json");

fn load() -> ScenarioSet {
    serde_json::from_str(REAL_EXPORT).expect("the real prototype export must parse")
}

#[test]
fn parses_the_whole_inventory() {
    let set = load();
    assert_eq!(set.source.as_deref(), Some("Wifi Routers update me.xlsx"));
    assert_eq!(set.scenarios.len(), 26, "one scenario per building+floor");

    let routers: usize = set.scenarios.iter().map(|s| s.routers.len()).sum();
    assert_eq!(routers, 207, "every inventory row survives the round trip");
}

#[test]
fn the_unassigned_bucket_is_the_curation_backlog() {
    // The checklist's "~113 routers have no floor hint" — the loader must
    // handle that bucket like any other, since it is by far the biggest.
    let set = load();
    let unassigned = set
        .by_key("Main Hospital||Ground / Unspecified")
        .expect("the catch-all bucket exists");
    assert_eq!(unassigned.routers.len(), 113);
    assert_eq!(unassigned.slug(), "main-hospital-ground-unspecified");
}

#[test]
fn building_and_floor_names_with_punctuation_still_slug_cleanly() {
    let set = load();
    let grounds = set
        .by_key("Grounds & Cottages||Ground / Unspecified")
        .expect("ampersand building exists");
    assert_eq!(grounds.slug(), "grounds-cottages-ground-unspecified");
    assert_eq!(grounds.label(), "Grounds & Cottages · Ground / Unspecified");

    // Slugs must stay unique across all 26 scenarios, or a widget that
    // persists "last scenario" by slug would restore the wrong floor.
    let mut slugs: Vec<String> = set.scenarios.iter().map(|s| s.slug()).collect();
    slugs.sort();
    let before = slugs.len();
    slugs.dedup();
    assert_eq!(before, slugs.len(), "scenario slugs collide: {slugs:?}");
}

#[test]
fn buildings_list_matches_the_real_estate() {
    let set = load();
    let mut buildings = set.buildings();
    buildings.sort();
    assert_eq!(
        buildings,
        [
            "Cancer Center",
            "Flavier Building",
            "Grounds & Cottages",
            "IDB",
            "Main Hospital",
            "ODTRC",
            "OPD Building",
            "Psychiatry Complex",
        ]
    );
}

#[test]
fn every_scenario_converts_to_targets_without_panicking() {
    // 26 scenarios x up to 113 routers is the realistic upper bound for what
    // a scenario picker will ask for; ids must stay unique within each.
    let set = load();
    for s in &set.scenarios {
        let targets = s.to_targets();

        let mut ids: Vec<&str> = targets.iter().map(|t| t.id.as_str()).collect();
        let before = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(before, ids.len(), "duplicate target ids in {}", s.key());

        for t in &targets {
            assert!(!t.host.trim().is_empty(), "a target must have a host");
            assert_eq!(t.kind, "router");
        }
    }
}

#[test]
fn routers_without_a_lan_address_are_reported_and_skipped() {
    // The real spreadsheet has exactly two rows with a blank LAN column.
    let set = load();
    let issues = set.validate();
    let no_lan = issues
        .iter()
        .filter(|i| matches!(i, ScenarioIssue::RouterWithoutLan { .. }))
        .count();
    assert_eq!(no_lan, 2, "two inventory rows have no LAN address");

    // ...and they are skipped rather than becoming permanently-DOWN cards.
    let total_routers: usize = set.scenarios.iter().map(|s| s.routers.len()).sum();
    let total_targets: usize = set.scenarios.iter().map(|s| s.to_targets().len()).sum();
    assert_eq!(total_targets, total_routers - 2);
}

#[test]
fn a_virgin_export_has_no_dangling_references() {
    // No wires drawn yet, so the only complaints should be the two missing
    // LAN addresses — nothing structural.
    let issues = load().validate();
    assert!(
        issues
            .iter()
            .all(|i| matches!(i, ScenarioIssue::RouterWithoutLan { .. })),
        "unexpected structural issues: {issues:?}"
    );
}

#[test]
fn survives_a_save_load_round_trip_at_full_size() {
    let dir = std::env::temp_dir().join(format!(
        "pingy-scenarios-real-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let store = ScenarioStore::new(Some(dir.join("config").join("scenarios.json")));
    let set = load();

    store.save(&set).expect("saves the full inventory");
    let reloaded = store.load().expect("reloads it");
    assert_eq!(reloaded, set, "207 routers must survive our own writer");

    std::fs::remove_dir_all(&dir).ok();
}
