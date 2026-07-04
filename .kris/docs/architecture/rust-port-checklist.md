# Rust Port — Progress Checklist

**Branch:** `rust-version` · **Plan:** [rust-port-plan.md](rust-port-plan.md) · **Last updated:** 2026-07-03

Living status tracker for the C# → Rust conversion. Tick items here as they
land; keep one commit-worthy line per item. The plan doc holds the *why* and
the phase details — this file only tracks *what's done*.

---

## ✅ Done — setup

- [x] `rust-version` branch created
- [x] Plan written, then verified against the full C# codebase (gaps fixed:
      settings persistence, card-health rules, network-change refresh, ICMP
      DNS-resolve nuance, Phase 4 pre-spike gate)
- [x] Rust toolchain installed: `stable-x86_64-pc-windows-gnu` 1.96.1
      (no MSVC on the box; GNU host with self-contained linker)
      + `rustfmt` + `clippy` components
- [x] Cargo workspace scaffold under `rust/` (`crates/pingy-core`)
- [x] Air-gap compliance live from day one: 11 crates vendored under
      `rust/vendor/` (6.6 MB), `.cargo/config.toml` pins
      `offline = true` + vendored sources; clean offline rebuild verified

## ✅ Done — Phase 1 (`pingy-core`), commits `35560b9`→`02e54a0`

- [x] **Models** (`models.rs`): serde structs for `TargetsConfig`, `Target`,
      `TargetPort`, `ServiceCheck` + probe result types. Byte-level JSON
      contract parity with C# verified by tests (snake_case, absent-vs-null
      optionals, `accept_self_signed: false` written not omitted)
- [x] **HostNormalizer** (`util/host_normalizer.rs`): `normalize` (URL→host,
      path/port strip, C# `> 0` guards) + `slugify` (Unicode-aware, collapse,
      random fallback via std `RandomState` — `getrandom` dropped to dodge the
      windows-gnu dlltool gap)
- [x] **ICMP probe** (`probing/icmp.rs`) — **plan risk #1 RESOLVED**:
      hand-rolled `IcmpSendEcho` FFI against `libiphlpapi.a` (ships with the
      toolchain), zero new deps, non-admin verified by live loopback test;
      .NET `IPStatus` names as status strings; DNS resolved before send
- [x] **TCP port probe** (`probing/tcp.rs`): overall deadline across all
      resolved addresses, C# status vocabulary. Documented verified platform
      truth: Windows' ~2s SYN-retry means closed ports read `Timeout` under
      the 1500 ms default — identical in the C# client
- [x] **Config loader** (`config/json_target_loader.rs`): exe-relative
      `config/targets.json`, first-run seed identical to C#, one-time
      `%LOCALAPPDATA%` migration (copy), atomic `.tmp`+rename save
- [x] **Lenient-JSON preprocessor** (`config/lenient.rs`): string-aware
      comment + trailing-comma stripping (C# `JsonCommentHandling.Skip` /
      `AllowTrailingCommas` parity) without vendoring `json5`
- [x] **HTTP service check** (`probing/http.rs`): dep-free GET +
      status-line parse over `TcpStream` under one deadline; all C# test
      cases ported (path routing, expect mismatch, hang timeout, refused)
- [x] **Card-health module** (`health.rs`): pure port of the
      `TargetStatusViewModel` rules — latency tiers, timeout-red rule
      (≥3 run / ≥6 total → red, any → amber floor), accent-vs-overall split,
      proof-of-life cap, UP/NO PING/DOWN badge, avg/max over successes,
      dot/flag viz buffers, sparkline runs (gaps + nub semantics), plus the
      `MainViewModel.RecomputeHealth` global rollup. Emits `Tier`/`Badge`
      enums (GUI maps to colors) — de-risks Phase 4. 29 table-driven tests
- [x] **LocalHost** (`util/local_host.rs`): `GetAdaptersAddresses` FFI
      (truncated x64 struct with offset-asserting tests), gateway-preferring
      stable NIC pick, loopback/tunnel/down filters, CIDR prefix, 0.0.0.0
      gateway exclusion, hostname-resolve fallback; `GetComputerNameW` for
      the device name; live-verified via `examples/local_host.rs`
- [x] **IPv6 ICMP** (`probing/icmp.rs`): `Icmp6SendEcho2` FFI — packed
      `IPV6_ADDRESS_EX` (pshpack1, 26 B) reply layout asserted by tests,
      unspecified-source send, scope-id passthrough for link-local; hostnames
      still prefer IPv4, v6 literals / v6-only hosts go v6. `::1` live-verified
- [x] **HTTPS service check** (`probing/tls.rs` + `http.rs`) — **TLS decision
      RESOLVED**: hand-rolled schannel/SSPI FFI (`libsecur32.a` ships with the
      toolchain), zero new vendored deps — beat both planned options (pinned
      windows-sys, rustls). `TlsStream` slots between the socket and the
      existing parser: same single deadline (re-armed before every internal
      socket op), strict = schannel auto-validation → `CertInvalid`,
      `accept_self_signed` = `SCH_CRED_MANUAL_CRED_VALIDATION` (C# lax-client
      parity), TLS 1.3 session tickets handled via handshake re-drive. C# TLS
      test cases ported (PowerShell SslStream responder,
      `tests/tls_test_server.ps1`); live-verified strict/cert-invalid/lax
      against example.com + self-signed.badssl.com. Bonus parity fix: the
      check now walks all resolved A/AAAA addresses like HttpClient (it
      previously stopped at the first)
- [x] **81 tests green** · clippy clean · `cargo fmt` clean

**Phase 1 is complete** — `pingy-core` covers models, config, all probes
(ICMP v4/v6, TCP, HTTP/HTTPS), health rules, and local-host identity.

## ⬜ Not started — Phases 2–6

- [ ] Phase 2: `pingy-ipc` contracts (serde-framed pipe records)
- [ ] Phase 3: `pingy-agent` (Windows service, probe loop moves here)
- [ ] Phase 4: `pingy-widget` UI rewrite (pre-spike gate: frameless +
      translucent + topmost + drag + tray in Slint, else egui)
- [ ] Phase 5: `pingy-doctor` CLI stub
- [ ] Phase 6: cutover & packaging (portable layout, retire `client/`)
