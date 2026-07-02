//! Rust port of C# `HostNormalizer` (normalize + slugify).
//!
//! `normalize` extracts a probe-able host from loose user input: a full URL
//! yields its host; otherwise anything after the first `/` (path) or `:`
//! (port) is stripped. The C# original used `Uri.TryCreate` for the URL case;
//! here the URL form is parsed by hand to avoid pulling the heavyweight `url`
//! crate into the vendored tree (air-gap, plan §5). Known shared limitation:
//! bare IPv6 addresses (no brackets, no scheme) get truncated at the first
//! colon — exactly as the C# colon-strip did.

/// Extract a host from user input: URL → host; otherwise strip path/port.
pub fn normalize(input: &str) -> String {
    let s = input.trim();
    if s.is_empty() {
        return String::new();
    }

    // URL form: scheme://[userinfo@]host[:port][/path...]
    if let Some(idx) = s.find("://") {
        let rest = &s[idx + 3..];
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..end];
        // Strip userinfo ("user:pass@host") — keep everything after the last '@'.
        let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let host = if let Some(inner) = host_port.strip_prefix('[') {
            // Bracketed IPv6: keep the address, drop brackets and any :port.
            inner.split_once(']').map_or(host_port, |(h, _)| h)
        } else {
            host_port.split_once(':').map_or(host_port, |(h, _)| h)
        };
        if !host.is_empty() {
            return host.to_string();
        }
        // Empty host (e.g. "http://") — fall through to the plain-string path,
        // mirroring C#'s Uri.TryCreate failure branch.
    }

    // Plain form: strip at the first '/' then the first ':' (both only when
    // not at position 0, matching the C# `> 0` guards).
    let mut s = s;
    if let Some(idx) = s.find('/') {
        if idx > 0 {
            s = &s[..idx];
        }
    }
    if let Some(idx) = s.find(':') {
        if idx > 0 {
            s = &s[..idx];
        }
    }
    s.to_string()
}

/// Lowercase, non-alphanumeric → '-', collapse runs, trim; random fallback
/// for inputs that slug to nothing (C# used a GUID fragment).
pub fn slugify(label: &str) -> String {
    let s = label.trim().to_lowercase();
    if s.is_empty() {
        return fallback_slug();
    }

    let mapped: String = s
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    let mut slug = mapped.trim_matches('-').to_string();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }

    if slug.is_empty() {
        fallback_slug()
    } else {
        slug
    }
}

/// `target-` + 8 random hex chars — same shape as the C# GUID-fragment fallback.
///
/// Uniqueness source without an RNG dependency: std's `RandomState` is seeded
/// from OS randomness (plus a per-instance counter), mixed with the clock.
/// The C# original used a GUID fragment — only uniqueness matters here, not
/// unpredictability, so this avoids pulling `getrandom` into the vendored
/// tree (its raw-dylib bindings also need `dlltool` on windows-gnu).
fn fallback_slug() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::time::{SystemTime, UNIX_EPOCH};

    let seeded = RandomState::new().build_hasher().finish();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0) as u64;
    format!("target-{:08x}", (seeded ^ nanos) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_table() {
        // (input, expected) — mirrors C# HostNormalizer.Normalize behavior.
        let cases: &[(&str, &str)] = &[
            ("", ""),
            ("   ", ""),
            ("192.168.1.10", "192.168.1.10"),
            ("  example.com  ", "example.com"),
            ("example.com/path/to/thing", "example.com"),
            ("example.com:8080", "example.com"),
            ("example.com:8080/path", "example.com"),
            ("http://example.com", "example.com"),
            ("https://example.com/", "example.com"),
            ("https://example.com:8443/health?x=1", "example.com"),
            ("http://user:pass@example.com:80/p", "example.com"),
            ("https://[::1]:8080/x", "::1"),
            // C# Uri parse fails on these; falls through to manual stripping.
            ("localhost:9000", "localhost"),
            ("host/", "host"),
        ];
        for (input, expected) in cases {
            assert_eq!(normalize(input), *expected, "input: {input:?}");
        }
    }

    #[test]
    fn normalize_leading_separator_is_not_stripped() {
        // C# guards with `idx > 0` — a leading '/' or ':' is left alone.
        assert_eq!(normalize("/weird"), "/weird");
        assert_eq!(normalize(":weird"), ":weird");
    }

    #[test]
    fn slugify_table() {
        let cases: &[(&str, &str)] = &[
            ("Host A", "host-a"),
            ("  My   Server!  ", "my-server"),
            ("db.prod.local", "db-prod-local"),
            ("UPPER_case 42", "upper-case-42"),
            ("--already--dashed--", "already-dashed"),
            ("a", "a"),
        ];
        for (input, expected) in cases {
            assert_eq!(slugify(input), *expected, "input: {input:?}");
        }
    }

    #[test]
    fn slugify_empty_and_symbol_only_fall_back_to_random() {
        for input in ["", "   ", "!!!", "---"] {
            let slug = slugify(input);
            assert!(
                slug.starts_with("target-") && slug.len() == "target-".len() + 8,
                "input {input:?} gave {slug:?}"
            );
            assert!(slug["target-".len()..]
                .chars()
                .all(|c| c.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn slugify_unicode_letters_survive_like_char_isletterordigit() {
        // C# char.IsLetterOrDigit is Unicode-aware; Rust is_alphanumeric matches.
        assert_eq!(slugify("Café Server"), "café-server");
    }
}
