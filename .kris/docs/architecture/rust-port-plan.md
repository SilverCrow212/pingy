# Rust Port Plan — `pingy-windows`

**Status:** Phase 1 in progress · **Branch:** `rust-version` · **Author:** planning pass 2026-07-02

## Progress checklist (updated 2026-07-02)

### ✅ Done — setup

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

### ✅ Done — Phase 1 (`pingy-core`), commits `35560b9`→`02e54a0`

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
- [x] **44 tests green** · clippy clean · `cargo fmt` clean

### ⬜ Remaining — Phase 1 tail

- [ ] Card-health logic module (tiers, timeout-red rule, accent-vs-overall,
      proof-of-life, avg/max) — pure Rust, table-driven tests; de-risks Phase 4
- [ ] `LocalHost` port — `GetAdaptersAddresses` FFI (gateway-preferring NIC
      pick, CIDR prefix, DNS fallback)
- [ ] HTTPS for the service check — TLS decision: schannel w/ pinned
      `windows-sys 0.52` (lean) vs rustls (`ring` C-build risk on windows-gnu);
      until then https checks report `HttpsNotSupported`
- [ ] IPv6 ICMP via `Icmp6SendEcho2` (v6 literals report `Ipv6NotSupported`)

### ⬜ Not started — Phases 2–6

- [ ] Phase 2: `pingy-ipc` contracts (serde-framed pipe records)
- [ ] Phase 3: `pingy-agent` (Windows service, probe loop moves here)
- [ ] Phase 4: `pingy-widget` UI rewrite (pre-spike gate: frameless +
      translucent + topmost + drag + tray in Slint, else egui)
- [ ] Phase 5: `pingy-doctor` CLI stub
- [ ] Phase 6: cutover & packaging (portable layout, retire `client/`)

---

Convert the .NET 8 / WPF Windows client to Rust while preserving the locked
product decisions (air-gap-first, two-process Agent+Widget split, portable
exe-relative config). This is a **rewrite, not a transpile** — WPF has no
line-for-line Rust equivalent, so the domain core ports faithfully and the UI is
rebuilt against a Rust GUI toolkit.

> ⚠️ This is a large effort. Before committing, weigh it against the actual
> motivation (single-binary distribution? memory footprint? no .NET runtime
> dependency? cross-platform later?). Rust buys a self-contained native binary
> and lower idle RAM; it costs a full UI rewrite. If the driver is only
> "single-file exe," .NET already offers `PublishSingleFile` + `PublishTrimmed`
> at a fraction of this cost. Decision gate below (§0).

---

## 0. Decision gate (do this first)

| Motivation | Does a Rust rewrite actually serve it? |
|---|---|
| Single self-contained binary, no .NET runtime | ✅ yes — but so does .NET `PublishSingleFile`/AOT |
| Lower idle memory / no GC pauses on a widget | ✅ yes, materially |
| Cross-platform (Linux/macOS agent) later | ✅ yes — WPF is Windows-only; Rust GUI toolkits are cross-platform |
| "Rewrite for its own sake" | ❌ 5k+ lines of working UI thrown away |

**Recommendation:** proceed only if cross-platform and/or footprint are real
goals. Otherwise stop here and note the decision in an ADR.

---

## 1. Current surface being ported (source of truth)

| C# project | Lines | Rust disposition |
|---|---|---|
| `Pingy.Core` (domain: probing, config, models, util) | ~530 | **Direct port** → `pingy-core` crate. Highest value, lowest risk. |
| `Pingy.Ipc` (named-pipe contracts, placeholder) | ~6 | Define now → `pingy-ipc` crate (serde records over pipe). |
| `Pingy.Agent` (Worker Service skeleton) | ~30 | → `pingy-agent` bin, `windows-service` crate. |
| `Pingy.Doctor` (support CLI stub) | ~2 | → `pingy-doctor` bin (trivial). |
| `Pingy.Widget` (WPF UI + VMs) | ~5064 C# + ~2891 XAML | **Rewrite** → `pingy-widget` bin on a Rust GUI toolkit. The hard 80%. |

Concrete behaviors that must survive the port (these are the acceptance surface):

- **ICMP ping** (`Pinger.cs`): 32-byte payload, DontFragment, timeout → RTT ms +
  status string; exceptions become `{ success:false, status:<ExceptionName> }`.
- **TCP port probe** (`TcpPortProbe.cs`): connect-with-timeout, `SocketError` →
  friendly status (`Refused`/`DnsFailure`/`Timeout`/`Unreachable`).
- **HTTP(S) service check** (`HttpServiceCheck.cs`): reused clients (strict + a
  self-signed-accepting one), no auto-redirect, assert expected status code,
  distinguish `CertInvalid`/`Timeout`/`HttpError`.
- **Config** (`JsonTargetLoader.cs`): snake_case JSON, comments+trailing commas
  tolerated on read, **atomic write** (`.tmp` + replace), exe-relative
  `config/targets.json`, one-time migration from `%LOCALAPPDATA%\Pingy`, seed
  defaults on first run.
- **Host normalize / slugify** (`HostNormalizer.cs`): URL→host, strip path/port;
  slug = lowercased, non-alnum→`-`, collapse `--`, GUID fallback.
- **Settings persistence** (`SettingsStore.cs`): `config/settings.json` next to
  the exe, same snake_case + atomic-write scheme, snake_case string enums,
  out-of-range values sanitized back to defaults (never an invisible window),
  load/save failures degrade to defaults — never crash over a settings file.
- **Card health logic** (`TargetStatusViewModel.cs` — pure logic, port verbatim):
  ring buffer of 90 samples, 60-sample analysis window; latency tiers
  `<10 LAN / <100 Good / <200 Fair / <350 Poor / ≥350 Bad / timeout Fail`;
  timeout rule (≥3 consecutive **or** ≥6 total in window → red, any → amber,
  never green with timeouts present); **two separate signals** — device accent
  (ICMP only, ports excluded) vs overall rollup (worst of device + port health);
  "proof of life" rule (ICMP dead but a port connects → `NO PING` amber, caps
  device tier at Fair, counts as *up* in the global rollup); avg/max computed
  over successes only; sparkline with true gaps at timeouts and nubs for
  isolated successes.
- **Widget UX**: translucent always-on-top window, mini/full modes, per-target
  live latency sparkline buffers, sort (7 modes) + tag-chip filter, manual
  drag-reorder (wins over sort), tray icon + close-prompt, settings panel,
  zoom/opacity, "this device" identity readout refreshed on network change,
  crash logging (`CrashLogger` → `tracing` file appender).

---

## 2. Target Rust workspace layout

Mirror the csproj dependency arrows as a Cargo workspace:

```
rust/                         # new top-level dir (keep C# in client/ until cutover)
  Cargo.toml                  # [workspace] members
  crates/
    pingy-core/               # pure domain — no GUI, no OS-service deps  (⇐ Pingy.Core)
    pingy-ipc/                # serde record contracts for the named pipe (⇐ Pingy.Ipc)
  bins/
    pingy-agent/              # Windows service, owns probing + upload    (⇐ Pingy.Agent)
    pingy-widget/             # per-user GUI over the pipe                (⇐ Pingy.Widget)
    pingy-doctor/             # support CLI                               (⇐ Pingy.Doctor)
  vendor/                     # `cargo vendor` output (air-gap, see §5)
  .cargo/config.toml          # offline + vendored-source config
```

`pingy-core` must stay free of GUI and `windows-service` deps — same discipline
as "keep `Pingy.Core` free of WPF" so the agent can share it unchanged.

---

## 3. Crate selection (air-gap-aware — every dep gets vendored, see §5)

| Need | C# mechanism | Rust crate | Notes |
|---|---|---|---|
| Async runtime | `Task`/`async` | **tokio** | multi-thread, fits the fan-out probe loop |
| ICMP ping (no admin) | `System.Net.NetworkInformation.Ping` | **`windows` crate → `IcmpSendEcho2`** (+ `Icmp6SendEcho2` for IPv6) | `.NET Ping` wraps these Win32 APIs; avoids raw-socket admin rights. `surge-ping` needs raw sockets (admin) — avoid. Note: `IcmpSendEcho2` takes an IP address, not a hostname — .NET resolves DNS internally, so the Rust probe must resolve first (`tokio::net::lookup_host`) and map resolution failure to a `DnsFailure`-style status. **Highest-risk item.** |
| TCP connect + timeout | `TcpClient` + linked CTS | `tokio::net::TcpStream` + `tokio::time::timeout` | 1:1 |
| HTTP(S) check | `HttpClient` ×2 | **hand-rolled over `TcpStream`** (done for http); TLS TBD for https | The C# check only ever read the status line (`ResponseHeadersRead`, no redirects), so plain http needs no HTTP library — implemented dep-free in `probing/http.rs`. **https is the open item**: `rustls` brings `ring` (C build, risky on windows-gnu) and `ureq`/`reqwest` bring it transitively; `native-tls`→schannel needs `windows-sys` pinned ≤0.52 (0.53+ is raw-dylib → dlltool gap). Current lean: schannel with pinned windows-sys 0.52. Until decided, https checks report `HttpsNotSupported`. |
| JSON config | `System.Text.Json` snake_case | **serde + serde_json** | `#[serde(rename_all = "snake_case")]`; `serde_json` tolerates trailing commas? **No** — use `json5` or preprocess if comments/trailing-commas must be honored on read. |
| Atomic file write | `.tmp` + `File.Replace` | **`tempfile` + `std::fs::rename`** or `atomicwrites` | rename-over on same volume is atomic on NTFS |
| MVVM observability | `CommunityToolkit.Mvvm` source-gen | n/a — GUI toolkit's own state model | biggest paradigm shift |
| GUI | WPF + XAML | **Slint** (recommended) or **egui** | see §4 |
| System tray | custom `TrayIcon.cs` | **`tray-icon`** crate | Win32 Shell_NotifyIcon wrapper |
| Windows service | `Microsoft.Extensions.Hosting.WindowsServices` | **`windows-service`** | SCM integration |
| Named-pipe IPC | (W2, unimplemented) | **`interprocess`** or `tokio` `NamedPipe*` | serde-framed records |
| Local host / gateway info | `LocalHost.Describe()` | **`windows` crate** (GetAdaptersAddresses) or `netdev` | Must reproduce the gateway-preferring NIC selection (real LAN NIC over VPN/virtual), prefix length for the CIDR readout, and the DNS fallback path |
| Network-change refresh | `NetworkChange.NetworkAddressChanged` | **`windows` crate → `NotifyIpInterfaceChange`** | The widget re-resolves self-identity on Wi-Fi roam/dock — easy to forget, listed here so it isn't |
| SQLite (agent, future) | `Microsoft.Data.Sqlite` | **`rusqlite`** (bundled) | agent-side history/upload buffer |
| Logging | `CrashLogger` + `ILogger` | **`tracing`** + `tracing-subscriber` | |

### GUI decision (§4 detail) — recommend **Slint**

| Option | Fit for this widget | Trade-off |
|---|---|---|
| **Slint** ✅ | Declarative `.slint` markup maps mentally to XAML; property bindings ≈ MVVM; supports translucent/frameless windows, custom drawing for sparklines. Pure-Rust renderer (no webview) → air-gap-clean. | New DSL to learn; smaller ecosystem than web. |
| **egui** | Fastest to prototype; immediate-mode is great for live dashboards/sparklines; pure Rust. | Frameless+translucent+native drag+tray are more manual; look is less "designed" than the current polished widget. |
| **Tauri** ❌ | Could reuse a web UI. | Needs WebView2 runtime + JS/CSS toolchain at build time — **conflicts with air-gap-first** build constraint. Reject. |
| **iced** | Elm-style, pure Rust, capable. | Custom-draw sparklines and frameless drag rougher than Slint. |

**Pick Slint** for closest XAML→Rust mental model and clean air-gap story; keep
egui as fallback if frameless/translucent window control proves fiddly.

---

## 4. Phased execution (F-thread / B-thread style)

Each phase is independently shippable and verifiable. Keep the C# app fully
working in `client/` until Phase 6 cutover — no big-bang.

### Phase 1 — `pingy-core` domain port  *(foundation, ~1–2 wks)*
- Port models as serde structs (`Target`, `TargetPort`, `TargetsConfig`,
  `PingResult`, `TcpProbeResult`, `PortProbeResult`, `ServiceCheckResult`).
- Port `HostNormalizer` (normalize + slugify) — **pure, unit-testable, do first**.
- Port `JsonTargetLoader`: load/seed/migrate/atomic-save. Decide comment/
  trailing-comma handling (json5 vs preprocess) up front.
- Port the three probes: ICMP (spike `IcmpSendEcho2` **before** committing to the
  approach — this is the schedule risk), TCP connect, HTTP check.
- **Verification:** port the existing xUnit tests to Rust `#[test]`/
  `tokio::test`. Existing coverage is `TcpPortProbe` (loopback listen/refused/
  invalid-port), `HttpServiceCheck` (8 cases incl. self-signed accept/reject —
  needs a small local test HTTP server in Rust), and `LocalHost`. **`Pinger`,
  `HostNormalizer`, and `JsonTargetLoader` have no C# tests today** — write new
  ones during the port (normalize/slugify tables, seed/migrate/atomic-save
  round-trip, status-string mapping). This crate has no UI so it can reach
  parity fast.
- Extract the card-health logic (§1: tiers, timeout rule, accent-vs-overall,
  proof-of-life, avg/max) out of the C# ViewModel into a **pure `pingy-core`
  module** with table-driven tests. In C# it's tangled with WPF brushes; in Rust
  it should emit tier enums and let the GUI map tiers → colors. This de-risks
  Phase 4 significantly: the widget rewrite then only owns rendering.

### Phase 2 — `pingy-ipc` contracts  *(small)*
- Define the record contracts as serde types (the C# side never implemented
  these — greenfield). Frame as length-prefixed JSON or bincode over the pipe.

### Phase 3 — `pingy-agent`  *(medium)*
- Windows service scaffold via `windows-service`; hosts the probe loop
  (`PeriodicTimer` → `tokio::time::interval`), fans out to all targets in
  parallel (`join_all`), owns config + (future) SQLite + HTTPS upload.
- Serves current status to the widget over the named pipe (`pingy-ipc`).
- **This is where the two-process split finally becomes real** — today the C#
  widget probes directly (W2 debt). The Rust port is the natural moment to move
  probing into the agent. Note as an ADR if scope changes.

### Phase 4 — `pingy-widget` UI rewrite  *(the big one, ~3–5 wks)*
- **Pre-spike (gate):** before building anything, prove the window shell in
  Slint — frameless + translucent + always-on-top + native drag-move + tray
  icon coexisting on one Win32 event loop. If any of those fight the toolkit,
  fall back to egui *now*, not three weeks in.
- Build the Slint UI: frameless translucent always-on-top window, mini/full
  toggle, per-target cards with live sparkline (custom paint from fixed-length
  ring buffers, same as `TargetStatusViewModel`), health rollup color
  (cyan/yellow/magenta), status bar with "this device" identity.
- Interaction parity: 7 sort modes + tag-chip filter, **manual drag-reorder
  wins over sort**, add/edit/delete target dialogs, settings panel (interval,
  zoom, opacity, animations, mini-dots), tray icon + close-prompt.
- State: replace CommunityToolkit `[ObservableProperty]` with Slint property
  bindings / a central model struct. This is a **paradigm re-architecture**, not
  a translation — budget accordingly.
- Widget consumes status from the agent over the pipe (falls back to probing via
  `pingy-core` directly if the pipe is down, mirroring today's direct-probe path
  during bring-up).

### Phase 5 — `pingy-doctor`  *(trivial)*
- Support CLI; grows later. Stub to parity.

### Phase 6 — Cutover & packaging
- `cargo build --release` → single native exe per bin, no .NET runtime.
- Preserve **portable layout**: config/data resolved relative to the exe
  (`std::env::current_exe()`), not `%LOCALAPPDATA%`. Keep the legacy-path
  migration.
- Retire `client/` (or keep archived on a tag). Update `CLAUDE.md`,
  `ONBOARDING.md`, and build/run instructions.

---

## 5. Air-gap compliance (non-negotiable — ONBOARDING §5)

The whole project bans public-internet build/runtime deps. Rust's default is to
pull crates from crates.io — that **must** be neutralized:

- Run `cargo vendor vendor/` once on a connected machine; commit `vendor/`.
- Add `.cargo/config.toml` with `[source.crates-io] replace-with = "vendored"`
  and `[net] offline = true` so builds never touch the network.
- Prefer **lean, few-dependency crates** to keep the vendored tree auditable
  (this is why `ureq` > `reqwest`, pure-Rust GUI > Tauri/webview).
- Pin exact versions — commit `Cargo.lock` at the workspace root from day one.
- No build scripts that download (`openssl-sys` → use `rustls`; `rusqlite` →
  `bundled` feature so no system SQLite fetch).

---

## 6. Top risks

1. **ICMP without admin.** ~~`.NET Ping` transparently uses `IcmpSendEcho`. In
   Rust, most ping crates want raw sockets (admin).~~ **RESOLVED (spike done):**
   `pingy-core/src/probing/icmp.rs` calls `IcmpSendEcho` via hand-rolled FFI —
   `libiphlpapi.a` ships with the Rust GNU toolchain, so no `windows-sys` dep
   (whose raw-dylib linking would hit the `dlltool` gap on windows-gnu) and no
   admin rights. Live loopback test green. Remaining follow-up: IPv6 via
   `Icmp6SendEcho2` (v6 literals currently report `Ipv6NotSupported`).
2. **UI rewrite scope.** 5k C# + 2.9k XAML of polished, interactive widget is the
   bulk of the effort and the least mechanical. Drag-reorder + translucent
   frameless + tray + custom sparklines are each non-trivial in any Rust toolkit.
3. **Air-gap vendoring drift.** Every added crate multiplies the vendored tree;
   keep the dep count deliberately small and audited.
4. **Behavior parity in status strings.** Downstream UX (health rollup, badges)
   keys off exact status strings (`NO PING`, `Refused`, `CertInvalid`). Port the
   mapping tables verbatim and test them.
5. **Two-process IPC is greenfield.** It was never built in C#; the Rust port
   both ports *and* designs it — don't let that hide in the widget phase.

---

## 7. What NOT to port

- `MainWindow.xaml` (v1, dead) — only port `MainWindowV2` behavior.
- `.claude/skills/` Laravel skills — stale carryover, irrelevant.
- `publish/` prebuilt exe — build artifact.

---

## 8. Suggested first commit on this branch

Land the scaffold only (no behavior yet), so the workspace compiles empty:

```
rust/Cargo.toml, rust/.cargo/config.toml
rust/crates/pingy-core (models + HostNormalizer + tests)
```

Then iterate Phase 1 to parity before touching the GUI.
