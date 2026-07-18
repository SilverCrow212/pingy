# Rust Port Plan — `pingy-windows`

**Status:** Phases 1–3 complete; Phase 4 (widget UI) in progress · **Branch:** `rust-version` · **Author:** planning pass 2026-07-02

> **Progress tracking** lives in [rust-port-checklist.md](rust-port-checklist.md)
> — tick items there as they land; this doc holds the why and the phase details.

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

---

## 9. Network Map — scenario canvas (NEW feature, added 2026-07-18)

**Not part of C# parity** — this is new product scope layered on top of the
port: an n8n-style node-based canvas where each **scenario = one floor of one
building**, router nodes live on the canvas, and the user draws a connection
from a "This Device" node to a specific router to model / drive which router
they're on.

### Data source

`Wifi Routers update me.xlsx` (repo root), sheet **" Wifi Router List (NEW)"**.
Column mapping: A=Location, **B=SSID (Wifi Name) → the router's display
name**, F=WAN, H=LAN gateway, I=Wifi MAC, J=Brand/Model. Columns C/D/E are
**credentials and must never be copied** into generated data, config, or UI.
Extraction (2026-07-18): **207 usable routers** after dropping empty rows,
"For IP Phone" reservations, and exact Location+SSID duplicates.

Buildings seen in the data: Main Hospital, OPD Building, Flavier Building,
Cancer Center, Psychiatry Complex, ODTRC, IDB, Grounds & Cottages. Floor is
inferred from free-text location (e.g. "Main bldg 2nd fl", "SPR 3F",
"IDB Basement"); ~113 routers have no floor hint and land in
"Ground / Unspecified" — the UI must support manual reassignment, and the
curated result is exported as JSON so the spreadsheet guesswork happens once.

### Prototype (done)

`prototypes/network-map.html` — a **self-contained, dependency-free HTML file**
(air-gap-clean, open directly in a browser) with the 207 routers embedded:

- Sidebar of scenarios grouped building → floor, with router counts.
- n8n-style canvas per scenario: dot grid, pan/zoom, draggable nodes, bezier
  wires with animated dashes; drag port→port to connect, click a wire to
  disconnect; "This Device" source node per scenario.
- Details panel per router (name, location, LAN/WAN, MAC, brand) with
  building/floor reassignment selects.
- Search across scenarios + node highlighting; layout persisted to
  `localStorage`; **Export JSON** producing the scenario/connection document.

The prototype is the UX spec for the eventual Rust implementation — iterate on
it (cheap) before committing Slint/egui work (expensive).

### How it feeds pingy

- The exported scenario JSON becomes a `scenarios.json` config next to
  `targets.json` (same snake_case + atomic-write rules, schema in
  `pingy-core`).
- Selecting a scenario + connected router seeds probe targets: the router's
  **LAN gateway IP** (and later its WAN hop) becomes an ICMP target, so the
  widget answers "is *my current* router healthy" per floor.
- Longer term the canvas is a widget view (Phase 4 toolkit): node canvas =
  custom-drawn surface — same custom-paint muscle as the sparklines, so it
  shares the Phase 4 pre-spike outcome.

### Sequencing

1. ✅ Extract + sanitize inventory; ship HTML prototype (2026-07-18).
2. Curate floor assignments in the prototype; export the JSON once reviewed.
3. `pingy-core`: `scenarios.json` schema (serde) + loader tests.
4. Widget (post-Phase-4 shell): scenario picker first (list UI, cheap), node
   canvas second (custom paint, expensive) — the picker alone already delivers
   "pick my floor → ping my router".
