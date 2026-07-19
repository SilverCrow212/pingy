//! The add/edit target form — pure state, parsing and `Target` construction.
//!
//! Port of the C# `AddTargetWindow`'s field parsing (`CollectPorts`,
//! `CollectChecks`, `CollectTags`) plus `MainViewModel.BuildTarget` and its
//! id/slug rules. Deliberately free of Win32: `dialog.rs` owns the window and
//! only moves strings in and out of here, which keeps every forgiving-parser
//! rule (the part that actually decides what lands in `targets.json`) unit
//! testable without opening a window.

use pingy_core::models::{ServiceCheck, Target, TargetPort};
use pingy_core::util::host_normalizer;

/// The C# dialog's preset tag chips, same order.
pub const PRESET_TAGS: [&str; 14] = [
    "pc",
    "laptop",
    "phone",
    "tablet",
    "web-server",
    "db-server",
    "app-server",
    "gateway",
    "router",
    "dns",
    "printer",
    "iot",
    "tv",
    "nas",
];

/// Quick-add port chips (C# `PortChip_Click`): clicking appends the number to
/// the PORTS field unless it is already listed.
pub const PRESET_PORTS: [u16; 8] = [22, 53, 80, 443, 445, 3389, 8080, 8443];

/// Every editable field of the dialog, as text. `editing` distinguishes an
/// edit (id fixed, DELETE offered) from an add.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TargetForm {
    /// `Some` when editing an existing target — carries the original so an
    /// unchanged round-trip preserves JSON-only fields (e.g. `timeout_ms`).
    pub editing: Option<Target>,
    pub label: String,
    pub owner: String,
    pub host: String,
    pub custom_tags: String,
    pub ports: String,
    pub checks: String,
    /// Preset chips currently toggled on.
    pub selected: Vec<String>,
}

impl TargetForm {
    pub fn blank() -> Self {
        Self::default()
    }

    /// Populate from an existing target (C# edit-mode constructor): preset
    /// tags become checked chips, anything else lands in the custom-tags box.
    pub fn editing(target: &Target) -> Self {
        let existing: Vec<String> = target
            .tags
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|t| t.to_lowercase())
            .collect();
        let selected: Vec<String> = PRESET_TAGS
            .iter()
            .filter(|p| existing.iter().any(|t| t == *p))
            .map(|p| p.to_string())
            .collect();
        let extras: Vec<&str> = existing
            .iter()
            .filter(|t| !PRESET_TAGS.contains(&t.as_str()))
            .map(|s| s.as_str())
            .collect();

        Self {
            label: target.label.clone().unwrap_or_else(|| target.host.clone()),
            owner: target.owner.clone().unwrap_or_default(),
            host: target.host.clone(),
            custom_tags: extras.join(", "),
            ports: format_ports(target.ports.as_deref()),
            checks: format_checks(target.ports.as_deref()),
            selected,
            editing: Some(target.clone()),
        }
    }

    pub fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    /// Host is the only required field (C# `TrySave`).
    pub fn is_valid(&self) -> bool {
        !self.host.trim().is_empty()
    }

    /// Toggle a preset chip.
    pub fn toggle_tag(&mut self, tag: &str) {
        match self.selected.iter().position(|t| t == tag) {
            Some(i) => {
                self.selected.remove(i);
            }
            None => self.selected.push(tag.to_string()),
        }
    }

    /// Append a quick-add port unless its number is already listed
    /// (C# `PortChip_Click`).
    pub fn add_port_chip(&mut self, port: u16) {
        let listed = self
            .ports
            .split([',', ';', ' ', '\t', '\n', '\r'])
            .filter(|s| !s.is_empty())
            .any(|tok| tok.split(':').next().unwrap_or("").trim() == port.to_string());
        if listed {
            return;
        }
        let trimmed = self
            .ports
            .trim_end()
            .trim_end_matches([',', ';'])
            .trim_end();
        self.ports = if trimmed.is_empty() {
            port.to_string()
        } else {
            format!("{trimmed}, {port}")
        };
    }

    /// Selected chips + comma/semicolon-separated custom tags, lowercased and
    /// de-duplicated in first-seen order (C# `CollectTags`).
    pub fn collect_tags(&self) -> Vec<String> {
        let custom = self
            .custom_tags
            .split([',', ';'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let mut out: Vec<String> = Vec::new();
        for tag in self.selected.iter().cloned().chain(custom) {
            let tag = tag.to_lowercase();
            if !out.contains(&tag) {
                out.push(tag);
            }
        }
        out
    }

    /// Parse the PORTS field (`80, 443:https` — separators are any of
    /// `,;` whitespace), attaching any check parsed from the PORT CHECKS
    /// field. Invalid numbers, out-of-range ports and repeats are dropped
    /// silently, first occurrence winning (C# `CollectPorts`).
    pub fn collect_ports(&self) -> Vec<TargetPort> {
        let checks = self.collect_checks();
        let mut seen: Vec<u16> = Vec::new();
        let mut out = Vec::new();
        for token in self
            .ports
            .split([',', ';', ' ', '\t', '\n', '\r'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let (number_part, label) = match token.split_once(':') {
                Some((n, rest)) => {
                    let rest = rest.trim();
                    (n.trim(), (!rest.is_empty()).then(|| rest.to_string()))
                }
                None => (token, None),
            };
            let Ok(number) = number_part.parse::<u32>() else {
                continue;
            };
            if number == 0 || number > 65535 {
                continue;
            }
            let number = number as u16;
            if seen.contains(&number) {
                continue;
            }
            seen.push(number);
            let check = checks
                .iter()
                .find(|(n, _)| *n == number)
                .map(|(_, c)| c.clone());
            out.push(TargetPort {
                number,
                label,
                check,
            });
        }
        out
    }

    /// Parse the PORT CHECKS field. One check per line:
    /// `<port> <http|https> [/path] [status=NNN] [insecure]`. Forgiving —
    /// missing path/status default at probe time, unknown tokens are ignored,
    /// and a line without a valid port *and* kind is skipped entirely
    /// (C# `CollectChecks`).
    fn collect_checks(&self) -> Vec<(u16, ServiceCheck)> {
        let mut out: Vec<(u16, ServiceCheck)> = Vec::new();
        for line in self.checks.lines() {
            let mut tokens = line.split([' ', '\t']).filter(|s| !s.is_empty());
            let Some(port_tok) = tokens.next() else {
                continue;
            };
            let Some(kind_tok) = tokens.next() else {
                continue;
            };
            let Ok(port) = port_tok.parse::<u32>() else {
                continue;
            };
            if port == 0 || port > 65535 {
                continue;
            }
            let port = port as u16;
            let kind = kind_tok.to_lowercase();
            if kind != "http" && kind != "https" {
                continue;
            }

            let mut path: Option<String> = None;
            let mut expect_status: Option<i32> = None;
            let mut accept_self_signed = false;
            for t in tokens {
                if t.starts_with('/') {
                    path.get_or_insert_with(|| t.to_string());
                } else if let Some(rest) = strip_status_prefix(t) {
                    if let Ok(s) = rest.parse::<i32>() {
                        if s > 0 && s < 1000 {
                            expect_status = Some(s);
                        }
                    }
                } else if t.eq_ignore_ascii_case("insecure") {
                    accept_self_signed = true;
                }
                // unknown token — silently ignored
            }

            // Preserve a JSON-only timeout_ms across a dialog round-trip
            // (no UI for it in v1), same as the C# dialog.
            let timeout_ms = self
                .editing
                .as_ref()
                .and_then(|t| t.ports.as_deref())
                .unwrap_or(&[])
                .iter()
                .find(|p| p.number == port)
                .and_then(|p| p.check.as_ref())
                .and_then(|c| c.timeout_ms);

            let check = ServiceCheck {
                kind,
                path,
                expect_status,
                accept_self_signed,
                timeout_ms,
            };
            // Last line for a port wins (C# dictionary assignment).
            match out.iter_mut().find(|(n, _)| *n == port) {
                Some(slot) => slot.1 = check,
                None => out.push((port, check)),
            }
        }
        out
    }

    /// Build the `Target` this form describes (C# `BuildTarget`). `id` is the
    /// caller's: fixed when editing, freshly slugged when adding.
    pub fn build(&self, id: String) -> Target {
        let tags = self.collect_tags();
        let kind = tags.first().cloned().unwrap_or_else(|| "host".to_string());
        let ports = self.collect_ports();
        let label = self.label.trim();
        let owner = self.owner.trim();
        Target {
            id,
            host: self.host.trim().to_string(),
            kind,
            label: Some(if label.is_empty() {
                self.host.trim().to_string()
            } else {
                label.to_string()
            }),
            tags: Some(tags),
            ports: (!ports.is_empty()).then_some(ports),
            owner: (!owner.is_empty()).then(|| owner.to_string()),
        }
    }

    /// Change-detection fingerprint over every editable field. U+001F can't be
    /// typed into a text box, so field contents never collide (C# `Snapshot`).
    pub fn fingerprint(&self) -> String {
        let sep = '\u{1f}';
        format!(
            "{}{sep}{}{sep}{}{sep}{}{sep}{}{sep}{}{sep}{}",
            self.label,
            self.owner,
            self.host,
            self.custom_tags,
            self.ports,
            self.checks,
            self.selected.join(",")
        )
    }
}

/// `status=NNN`, case-insensitively (C# used `StringComparison.OrdinalIgnoreCase`).
fn strip_status_prefix(token: &str) -> Option<&str> {
    let (head, rest) = token.split_at_checked(7)?;
    head.eq_ignore_ascii_case("status=").then_some(rest)
}

/// Slug from the label (C# `MainViewModel.AddTargetAsync`), with a short
/// suffix when the slug is already taken.
pub fn new_id(label: &str, host: &str, existing: &[String]) -> String {
    let basis = if label.trim().is_empty() { host } else { label };
    let id = host_normalizer::slugify(basis);
    if !existing.iter().any(|e| e == &id) {
        return id;
    }
    // The C# appended 4 chars of a fresh GUID purely to break the collision.
    // `slugify("")` returns `target-<8 hex>` from the same dependency-free
    // randomness source (`RandomState` + clock, chosen to avoid `getrandom`
    // and the windows-gnu dlltool gap) — its hex tail serves the same purpose.
    for _ in 0..64 {
        let random = host_normalizer::slugify("");
        let suffix = &random[random.len() - 4..];
        let candidate = format!("{id}-{suffix}");
        if !existing.iter().any(|e| e == &candidate) {
            return candidate;
        }
    }
    // Pathological (a caller holding thousands of collisions): a counter can
    // never return a duplicate, so the function always terminates with a
    // usable id rather than risking one the agent would reject.
    (2..)
        .map(|n| format!("{id}-{n}"))
        .find(|c| !existing.iter().any(|e| e == c))
        .expect("the counter is unbounded")
}

fn format_ports(ports: Option<&[TargetPort]>) -> String {
    ports
        .unwrap_or(&[])
        .iter()
        .map(|p| match p.label.as_deref().map(str::trim) {
            Some(l) if !l.is_empty() => format!("{}:{l}", p.number),
            _ => p.number.to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_checks(ports: Option<&[TargetPort]>) -> String {
    ports
        .unwrap_or(&[])
        .iter()
        .filter_map(|p| p.check.as_ref().map(|c| (p.number, c)))
        .map(|(number, c)| {
            let kind = if c.kind.eq_ignore_ascii_case("https") {
                "https"
            } else {
                "http"
            };
            let path = match c.path.as_deref().map(str::trim) {
                Some(p) if !p.is_empty() => p,
                _ => "/",
            };
            let mut line = format!(
                "{number} {kind} {path} status={}",
                c.expect_status.unwrap_or(200)
            );
            if c.accept_self_signed {
                line.push_str(" insecure");
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(ports: &str, checks: &str) -> TargetForm {
        TargetForm {
            host: "box.local".into(),
            ports: ports.into(),
            checks: checks.into(),
            ..TargetForm::blank()
        }
    }

    #[test]
    fn ports_parse_labels_and_separators() {
        let f = form("80:web, 443;22\t8080", "");
        let got: Vec<(u16, Option<String>)> = f
            .collect_ports()
            .into_iter()
            .map(|p| (p.number, p.label))
            .collect();
        assert_eq!(
            got,
            vec![
                (80, Some("web".into())),
                (443, None),
                (22, None),
                (8080, None),
            ]
        );
    }

    #[test]
    fn ports_drop_invalid_out_of_range_and_duplicates() {
        // "0" and "70000" are out of range, "abc" unparseable, second 80 a dupe
        // keeping the *first* occurrence's label.
        let f = form("80:first, abc, 0, 70000, 80:second", "");
        let got: Vec<(u16, Option<String>)> = f
            .collect_ports()
            .into_iter()
            .map(|p| (p.number, p.label))
            .collect();
        assert_eq!(got, vec![(80, Some("first".into()))]);
    }

    #[test]
    fn checks_attach_to_their_port_and_default_leniently() {
        let f = form(
            "80, 443",
            "80 http\r\n443 https /health status=204 insecure",
        );
        let ports = f.collect_ports();

        let c80 = ports[0].check.as_ref().expect("check on 80");
        assert_eq!(c80.kind, "http");
        assert_eq!(c80.path, None); // defaults to "/" at probe time
        assert_eq!(c80.expect_status, None); // defaults to 200 at probe time
        assert!(!c80.accept_self_signed);

        let c443 = ports[1].check.as_ref().expect("check on 443");
        assert_eq!(c443.kind, "https");
        assert_eq!(c443.path.as_deref(), Some("/health"));
        assert_eq!(c443.expect_status, Some(204));
        assert!(c443.accept_self_signed);
    }

    #[test]
    fn checks_skip_malformed_lines() {
        // no kind / bad kind / bad port / out-of-range status → all ignored,
        // and an unknown token doesn't sink an otherwise good line.
        let f = form(
            "80, 81, 82, 83",
            "80\n81 ftp /x\nnope https /x\n83 http /ok status=9999 wat",
        );
        let ports = f.collect_ports();
        assert!(ports[0].check.is_none(), "80: no kind");
        assert!(ports[1].check.is_none(), "81: unknown kind");
        assert!(ports[2].check.is_none(), "82: line named a bad port");
        let c83 = ports[3].check.as_ref().expect("83 survives a junk token");
        assert_eq!(c83.path.as_deref(), Some("/ok"));
        assert_eq!(c83.expect_status, None, "9999 is out of range → default");
    }

    #[test]
    fn checks_without_a_listed_port_are_dropped() {
        // A check line for a port that isn't in PORTS has nothing to attach to.
        let f = form("80", "8443 https /x");
        let ports = f.collect_ports();
        assert_eq!(ports.len(), 1);
        assert!(ports[0].check.is_none());
    }

    #[test]
    fn tags_merge_chips_and_custom_lowercased_and_deduped() {
        let f = TargetForm {
            selected: vec!["router".into(), "gateway".into()],
            custom_tags: " Floor-3 ,, ROUTER; edge ".into(),
            ..TargetForm::blank()
        };
        assert_eq!(
            f.collect_tags(),
            vec!["router", "gateway", "floor-3", "edge"]
        );
    }

    #[test]
    fn build_maps_the_csharp_target_shape() {
        let f = TargetForm {
            label: "  Core Switch  ".into(),
            owner: "  netops  ".into(),
            host: "  10.0.0.1  ".into(),
            selected: vec!["router".into()],
            custom_tags: "edge".into(),
            ports: "443".into(),
            checks: "443 https /health".into(),
            ..TargetForm::blank()
        };
        let t = f.build("core-switch".into());
        assert_eq!(t.id, "core-switch");
        assert_eq!(t.host, "10.0.0.1", "trimmed");
        assert_eq!(t.label.as_deref(), Some("Core Switch"), "trimmed");
        assert_eq!(t.owner.as_deref(), Some("netops"), "trimmed");
        assert_eq!(t.kind, "router", "first tag becomes kind");
        assert_eq!(t.tags.unwrap(), vec!["router", "edge"]);
        assert_eq!(t.ports.unwrap().len(), 1);
    }

    #[test]
    fn build_falls_back_to_host_and_omits_empties() {
        let f = TargetForm {
            host: "10.0.0.9".into(),
            ..TargetForm::blank()
        };
        let t = f.build("x".into());
        assert_eq!(t.label.as_deref(), Some("10.0.0.9"), "blank label → host");
        assert_eq!(t.kind, "host", "no tags → kind 'host'");
        assert_eq!(t.owner, None, "blank owner omitted, not empty-string");
        assert_eq!(t.ports, None, "no ports → absent, not an empty array");
    }

    #[test]
    fn editing_round_trip_is_lossless() {
        let original = Target {
            id: "sw-1".into(),
            host: "10.0.0.1".into(),
            kind: "router".into(),
            label: Some("Core Switch".into()),
            tags: Some(vec!["router".into(), "floor-3".into()]),
            ports: Some(vec![
                TargetPort {
                    number: 80,
                    label: Some("web".into()),
                    check: None,
                },
                TargetPort {
                    number: 443,
                    label: None,
                    check: Some(ServiceCheck {
                        kind: "https".into(),
                        path: Some("/health".into()),
                        expect_status: Some(204),
                        accept_self_signed: true,
                        timeout_ms: Some(2500),
                    }),
                },
            ]),
            owner: Some("netops".into()),
        };

        let f = TargetForm::editing(&original);
        assert_eq!(f.selected, vec!["router"], "preset chip checked");
        assert_eq!(f.custom_tags, "floor-3", "non-preset tag to the custom box");

        let rebuilt = f.build(original.id.clone());
        assert_eq!(
            rebuilt, original,
            "opening the dialog and saving unchanged must not mutate the target \
             (incl. the UI-less timeout_ms)"
        );
    }

    #[test]
    fn port_quick_add_appends_once() {
        let mut f = TargetForm::blank();
        f.add_port_chip(443);
        assert_eq!(f.ports, "443");
        f.add_port_chip(80);
        assert_eq!(f.ports, "443, 80");
        f.add_port_chip(443);
        assert_eq!(f.ports, "443, 80", "already listed → no-op");

        // A labelled entry still counts as listed — and an already-listed
        // port leaves the field untouched, punctuation and all (the C# also
        // returns before its tidy-up), so a click never edits what was typed.
        let mut f = TargetForm {
            ports: "443:api,".into(),
            ..TargetForm::blank()
        };
        f.add_port_chip(443);
        assert_eq!(f.ports, "443:api,");
        // ...but a port that isn't listed appends cleanly past that comma.
        f.add_port_chip(80);
        assert_eq!(f.ports, "443:api, 80");
    }

    #[test]
    fn fingerprint_tracks_every_field() {
        let base = TargetForm {
            label: "a".into(),
            host: "h".into(),
            ..TargetForm::blank()
        };
        let mut edited = base.clone();
        edited.checks = "80 http".into();
        assert_ne!(base.fingerprint(), edited.fingerprint());

        let mut chipped = base.clone();
        chipped.toggle_tag("router");
        assert_ne!(base.fingerprint(), chipped.fingerprint());
        chipped.toggle_tag("router");
        assert_eq!(
            base.fingerprint(),
            chipped.fingerprint(),
            "toggle is a toggle"
        );
    }

    #[test]
    fn ids_slug_the_label_and_break_collisions() {
        assert_eq!(new_id("Core Switch", "10.0.0.1", &[]), "core-switch");
        assert_eq!(
            new_id("", "10.0.0.1", &[]),
            host_normalizer::slugify("10.0.0.1"),
            "blank label falls back to the host"
        );

        let taken = vec!["core-switch".to_string()];
        let id = new_id("Core Switch", "10.0.0.1", &taken);
        assert_ne!(id, "core-switch");
        assert!(id.starts_with("core-switch-"), "got {id}");
    }

    #[test]
    fn host_is_the_only_required_field() {
        assert!(!TargetForm::blank().is_valid());
        let mut f = TargetForm::blank();
        f.host = "   ".into();
        assert!(!f.is_valid(), "whitespace-only host is not a host");
        f.host = "10.0.0.1".into();
        assert!(f.is_valid());
    }
}
