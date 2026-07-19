# Rust Port — Progress Checklist

**Branch:** `rust-version` · **Plan:** [rust-port-plan.md](rust-port-plan.md) · **Last updated:** 2026-07-18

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

## ✅ Done — Phase 2 (`pingy-ipc` contracts)

Greenfield (C# `Pingy.Ipc` was an empty `Class1` placeholder — designed, not
ported). New crate `rust/crates/pingy-ipc`, added to the workspace; no new
vendored deps (serde + serde_json + path dep on `pingy-core`), air-gap tree
unchanged.

- [x] **Message vocabulary** (`messages.rs`): `ClientMessage` (widget→agent:
      `Hello`, `GetSnapshot`, `Subscribe`/`Unsubscribe`, `AddTarget`/
      `UpdateTarget`/`RemoveTarget`/`ReorderTargets`/`SetInterval`,
      `ProbeNow`) and `ServerMessage` (agent→widget: `Welcome`, `Snapshot`,
      `ConfigChanged`, `PingUpdate`/`PortUpdate`, `Ack`/`Error`). Domain
      payloads (`Target`, `PingResult`, `PortProbeResult`) reused verbatim
      from `pingy-core` — no duplicate DTOs. `#[serde(tag = "type",
      rename_all = "snake_case")]`; optional `request_id` correlates command
      → ack/error; `ErrorKind` is a typed enum so the widget branches in code
      not on strings. **Health stays off the wire** — agent streams raw
      results, each widget derives tiers via its own `CardHealth` (plan:
      "widget only owns rendering")
- [x] **Framing** (`frame.rs`): length-prefixed JSON (u32 LE + UTF-8 body)
      over any `std::io` `Read`/`Write` — synchronous, transport- and
      runtime-agnostic so pingy-ipc pulls no async dep (Phase 3 agent owns the
      pipe + tokio wiring). `MAX_FRAME_LEN` 8 MiB guard rejects a bogus length
      prefix before allocating; `try_read_message` returns `Ok(None)` on a
      clean frame-boundary EOF vs `UnexpectedEof` on a truncated frame
- [x] **`PROTOCOL_VERSION = 1`** handshake; wire tags pinned by test so a
      rename that would break a deployed pair fails CI
- [x] **12 tests green** (round-trips, tag stability, request_id omission,
      framing: self-delimiting stream, boundary vs truncated EOF, oversized
      length, malformed body) · clippy clean · `cargo fmt` clean · offline
      build verified. Workspace total now **93 tests** (81 core + 12 ipc)

**Phase 2 is complete** — the widget↔agent pipe has its contract; Phase 3
(`pingy-agent`) implements the server side over a real named pipe.

## ✅ Done — Phase 3 (`pingy-agent`), 2026-07-18

Zero new vendored deps throughout: hand-rolled kernel32 named-pipe FFI +
advapi32 SCM FFI, std threads only (no tokio — the plan's async-runtime row
turned out unnecessary at this scale).

- [x] **Settings store** (`pingy-core/config/settings_store.rs`): C#
      `SettingsStore`/`AppSettings` port — exe-relative
      `config/settings.json`, snake_case string enums, out-of-range
      opacity/zoom sanitize to defaults (never an invisible window), load
      degrades to defaults instead of erroring. 9 tests incl. parsing a
      C#-written file
- [x] **Named-pipe server** (`pipe.rs`): `CreateNamedPipeW`/
      `ConnectNamedPipe`/`PeekNamedPipe` FFI; accepted instances handed out
      as `std::fs::File` so the sync `pingy-ipc` framing works unchanged.
      Clients (tests, widget) need no FFI — `OpenOptions` on `\\.\pipe\...`
- [x] **Agent core** (`server.rs`): owns config + probe loop (scoped-thread
      fan-out per round, condvar-paced, `ProbeNow`/config-change pokes);
      per-client single-owner poll loop (peek-before-read sidesteps the
      sync-pipe read/write deadlock); save-first mutations via
      `JsonTargetLoader` with typed `ErrorKind` replies; broadcasts
      `PingUpdate`/`PortUpdate`/`ConfigChanged` to subscribers
- [x] **SCM service wrapper** (`service.rs`): advapi32 FFI —
      `StartServiceCtrlDispatcherW`, ctrl handler (STOP/SHUTDOWN →
      `Agent::shutdown()` orderly unwind), `SetServiceStatus` lifecycle;
      `install`/`uninstall` verbs (`CreateServiceW` LocalSystem auto-start,
      binPath `"<exe>" --service`, `DeleteService`). Console mode stays the
      default for debuggable bring-up
- [x] **5 end-to-end tests** over real named pipes (handshake+snapshot,
      protocol-version reject, mutations ack/persist/validate, live
      subscriber updates, shutdown unwind) · clippy clean · fmt clean.
      Workspace total now **107 tests**. Live-verified: `--help`,
      `--service` from a console (friendly error-1063 message), console
      serve. *Not yet verified: an actual elevated `install` + `sc start`
      run — needs an admin shell*

**Phase 3 is complete** — the two-process split is real on the Rust side;
the widget's remaining half is consuming the pipe (Phase 4 parity list).

## 🟨 In progress — Phase 4 (`pingy-widget` UI), first slice 2026-07-18

**Toolkit decision:** neither Slint nor egui — both would add hundreds of
vendored crates and their `windows-sys` versions risk the windows-gnu dlltool
gap. The shell is **hand-rolled Win32/GDI FFI** (`libuser32.a`/`libgdi32.a`
ship with the toolchain), the same pattern as the icmp/schannel/local_host
probes: zero new vendored deps. Revisit with an ADR only if the widget
outgrows GDI painting.

- [x] `rust/bins/pingy-widget` — native window, **grid of live target cards**
      (wraps to window width): label/host+ports line, UP/NO PING/DOWN badge,
      tier-colored latency + accent strip, overall-rollup dot, avg/max,
      30-dot history strip; top bar with global rollup (`ALL UP`/`DEGRADED
      n/m`) + local-device identity. Direct-probe mode (parallel fan-out
      worker → mutex view → `WM_APP_REFRESH`), exe-relative config, per-
      monitor-v2 DPI aware, double-buffered painting, topmost. Verified live
      by screenshot (UP/DOWN/HTTPS-check cards + DEGRADED rollup all correct)
- [x] Console demo: `pingy-core/examples/monitor.rs` — same probe+health loop
      in the terminal (`cargo run --example monitor -- --help`)
- [x] Widget consumes the agent pipe with direct-probe fallback (2026-07-18):
      handshake → snapshot → subscribe → live update stream folded into one
      `Model`; hot-swaps to direct probing when the pipe drops and back when
      it returns, health ring buffers surviving the switch (pings deduped by
      probe timestamp so reconnect snapshots don't double-count). Status bar
      names the active source. Live-verified by screenshot: agent mode,
      kill-agent fallback, reconnect, and a second pipe client's
      `set_interval` → `ConfigChanged` reaching the widget live. Verify
      recipe persisted as `rust/.claude/skills/verify`
- [x] Shell UX slice (2026-07-18): frameless chrome (WS_POPUP+THICKFRAME,
      `WM_NCCALCSIZE`-claimed frame — edge resize/shadow/Win11 rounded
      corners kept, top bar = drag handle), layered translucency + zoom from
      `SettingsStore` (Ctrl+wheel zoom, Ctrl+Shift+wheel opacity, both
      persisted), tray icon (`Shell_NotifyIconW`; left-click show/hide,
      right-click menu w/ persisted Always-on-top, Exit), close-behavior
      parity (Ask→remembered pick / minimize-to-tray / exit). Zero new
      vendored deps (shell32 ships; DwmSetWindowAttribute resolved at
      runtime). Live-verified by screenshot incl. hide-to-tray +
      tray-restore. Bonus: verifying flushed out a real core bug — the
      lenient JSON reader now strips a leading UTF-8 BOM (C# StreamReader
      parity; PowerShell/Notepad-written configs silently failed before)
- [x] Sparkline + identity refresh (2026-07-18): per-card latency line chart
      (GDI `Polyline` per `chart_series` run — timeout gaps, isolated-success
      nubs, min..max Y auto-scale, flat-series mid-band); network-change
      identity refresh via new `local_host::wait_for_address_change`
      (`NotifyAddrChange` FFI) + debounced watcher thread. Live-verified by
      screenshot: jagged internet-target line, flat-with-spike gateway, no
      line on the dead host
- [x] Sort + filter (2026-07-18): the C# 7 `SortChoices` as a toolbar sort
      button (popup-menu picker) + multi-select tag chips (OR-match,
      empty = all; rollup still counts all targets). Cards publish in
      manual order with sort keys attached; the painter applies filter +
      sort per frame (instant response, stable sort keeps manual order on
      ties). Hit-region plumbing (paint publishes rects, WM_LBUTTONDOWN
      hit-tests) is the base for future card interactions. Live-verified
      by driven clicks + keyboard-driven menu pick
- [x] Drag-reorder (2026-07-18): both locked rules honored (threshold-cross
      resets sort to MANUAL ORDER; drag refused while a filter chip is
      active). First widget-side pipe mutation — the agent session became a
      peek-before-read poll loop (client-side `PeekNamedPipe`) draining a
      UI→worker command queue; drop = optimistic view+model reorder +
      `ReorderTargets` (Error reply → `GetSnapshot` resync); direct mode
      applies the same queue locally with save-first. Live-verified by
      posted mouse input: view + agent-persisted `targets.json` both
      reorder; chip-active drag leaves disk untouched
- [ ] Remaining Phase 4 parity: add/edit/delete dialogs (over the pipe:
      AddTarget/UpdateTarget/RemoveTarget + Ack/Error plumbing — the
      command-queue path is now in place), settings panel UI, mini mode

## ⬜ Not started — Phases 5, 6

- [ ] Phase 5: `pingy-doctor` CLI stub
- [ ] Phase 6: cutover & packaging (portable layout, retire `client/`)

## 🔶 New feature — Network Map scenario canvas (plan §9, added 2026-07-18)

- [x] Router inventory extracted from `Wifi Routers update me.xlsx`
      (sheet " Wifi Router List (NEW)", name = SSID column): 207 routers,
      credentials columns excluded, building/floor inferred from location text
- [x] n8n-style node-canvas prototype shipped: `prototypes/network-map.html`
      (self-contained, air-gap-clean; scenarios per building/floor, drag-to-
      connect wires, details panel with floor reassignment, localStorage
      layout, JSON export)
- [ ] Curate floor assignments in the prototype (~113 routers have no floor
      hint in the spreadsheet) and export the reviewed scenario JSON
- [x] `pingy-core`: `scenarios.json` schema + loader (2026-07-19) —
      `config/scenarios.rs`. Schema is **the prototype's Export JSON verbatim**
      (`generated`/`source` provenance + `scenarios[{building, floor, routers,
      connections}]`), so a curated export drops in with no reshaping. Two
      shapes the prototype forces and we honor rather than "improve": node
      positions are *not* exported (localStorage-only — the file is topology
      only), and connections reference router **names** with a reserved
      `"device"` endpoint — modelled as a typed `ConnectionEnd` enum that
      serializes as the bare string (same discipline as `ipc::ErrorKind`).
      `ScenarioStore` matches the other config stores (exe-relative, lenient
      read incl. BOM, atomic `.tmp`+rename) with one deliberate difference: a
      **missing file is not an error** (scenarios are optional and externally
      curated — no seeding, since inventing buildings beats nothing only in
      the wrong direction). `Scenario::to_targets()` delivers the plan's "pick
      floor → ping my router's LAN gateway": LAN address becomes the host,
      building+floor become tags so the existing chip filter just works,
      ids de-duplicated for repeated SSIDs, and routers with a blank LAN are
      **skipped** rather than becoming permanently-DOWN cards.
      `validate()` reports dangling/duplicate/blank references without ever
      being fatal (curation happens in a browser with no schema enforcement).
      **38 tests** — 16 unit + 8 integration against a *real* 26-scenario /
      207-router export replayed from the prototype's own data
      (`tests/fixtures/network-map-export.json`), which carries the genuine
      edge cases: 2 blank-LAN rows, repeated SSIDs inside one floor, and `&`
      and `/` in building/floor names. Workspace total now **145 tests**
- [x] Widget: scenario picker + node canvas, **first slice** (2026-07-19) —
      `bins/pingy-widget/src/map.rs`. A second view (`◈ MAP` toggle in the
      toolbar) beside the card grid, not a replacement; the picker cycles
      scenarios. Static canvas by design: grid layout, straight links, no
      pan/zoom/drag — the slice proves the data path (scenario → probe result
      → color) end to end, and interaction layers on without reworking it.
      Reuses `local_host` for the on-link prefix, now cached in `LOCAL_HOST`
      and refreshed by the existing network-change watcher, so walking to
      another floor's wifi re-scopes what we can legitimately claim.
      Same three-state model as the curation page, with precedence that
      matters: **a probe result always wins (it is evidence); route reasoning
      can only ever produce `Unknown`, never `Down`, because "I did not look"
      is not a fault.** 11 unit tests, widget total 24.
- [x] **Map: shared LAN gateways disambiguated by MAC** (2026-07-19) —
      `pingy-core/src/util/arp.rs` + the identity gate in `map.rs`. The first
      slice attributed a probe result by LAN address alone, so `p3dia`
      (2nd Floor, `192.168.0.1`) rendered green purely because the dev box's
      *own* gateway at that address answered — a different physical device.
      Unlike the HTML side this was not fixable with a scope list: the
      router's LAN genuinely is inside our subnet.
      `SendARP` (one `iphlpapi` import, hand-rolled FFI like `local_host`,
      no new deps) resolves the address to a MAC, compared against the
      inventory's `mac` column via a `Mac` newtype that normalizes every
      spelling people use. Verified against ground truth: Windows `arp -a`
      and our FFI both report `A8:42:A1:2F:E4:35` for the gateway, which
      matches none of the three routers claiming that address.
      **Rule:** a probe result names an *address*; a node is a *router*, and
      turning one into the other is an attribution that now has to be earned.
      MAC match → attribute (note reads "· confirmed"); MAC mismatch →
      `Unknown`, "another device answers here"; no evidence *and* the address
      is claimed by more than one router → `Unknown`, "shared address ·
      unconfirmed"; no evidence but nothing else claims it → attribute, since
      there is nothing to confuse it with and demanding a MAC would only lose
      real signal. The gate suppresses a wrongly-attributed `Down` as well as
      a wrongly-attributed `Up` — if it is not that router, we cannot report
      it failing any more than we can report it healthy.
      `ArpTable` is a trait so the mismatch/no-reply/blank-MAC cases are unit
      tested without hardware. 6 new widget tests (30 total), 6 core tests
      plus one `#[ignore]`d live gateway smoke test (113 core total).
- [ ] Map: pan / zoom / node drag + bezier links (`PolyBezier` is one extern
      away, or evaluate the cubic into the already-bound `Polyline`), and
      persist node positions — the curation export deliberately omits them
- [x] Prototype: three-state probe status on nodes + wires (2026-07-19).
      `probe-status.ps1` writes `status.json`; the page loads it via button or
      drag-drop and colors node borders, header pips and the bezier edge (an
      edge takes the state of the router it points at). **`-Scenarios <export>`
      probes only wired routers** — the wire is the statement "this is a path I
      care about", so it is also the statement of what to ping, and it cuts a
      197-address sweep to the handful actually drawn. The wires live in
      `localStorage`, which no script can read, so the page's own Export JSON is
      the only way out: wire → export → run with `-Scenarios` → drag back.
      Unwired routers are omitted from `status.json` entirely and render
      unstyled, so the file records `scope: wired|inventory` and the page prints
      "wired only" — otherwise a canvas of uncolored nodes looks like a failed
      load. Blank-LAN and dangling connection names warn rather than vanish.
      **Counts are in routers on both sides, never addresses.** They disagreed
      at first (script 1, page 3) and the gap was not cosmetic: `hosts` is keyed
      by address, and three routers claim `192.168.0.1`, so wiring one of them
      lit up the other two — asserting reachability for devices never tested.
      Fixed by having the export-driven run emit a `routers` list naming exactly
      what was in scope (`building||floor||name`, since names repeat across
      floors); the page attributes a result only to those, and tallies through
      `statusOf` so the number always equals the set of nodes it actually
      colored. Absent `routers` (inventory scope) means "attribute freely". The link badge names
      what the wire is *doing* rather than that it merely exists —
      `CONNECTED` / `UNREACHABLE` / `NOT VERIFIED`, colored to match — because
      a wired-but-silent router displaying "CONNECTED" reads as reassurance at
      the exact moment it is wrong. **The three states are
      the load-bearing part.** "No reply" is not the same claim as "down":
      every router NATs its own `192.168.x.0/24` behind its WAN uplink, so
      from any one machine exactly one of those subnets is routable. Measured
      on the dev box (`192.168.0.105/24`): **1 up, 0 down, 196 unknown** — only
      the local gateway answers. A two-state map would therefore paint ~206 of
      207 routers red on *every* machine, which is the diagnosis-FSM failure
      mode inverted (confidently wrong in the alarming direction) and trains
      the reader to ignore red. So `unknown` means "outside every local subnet,
      never probed, no claim made" and renders orange, distinct from a red
      `down` that we actually have a route to. The WAN column cannot substitute
      for this: only **8 of 207** rows hold a literal IP, 189 are descriptive
      text like `DHCP (VLAN 210)`, 10 blank. Caveat: 13 routers share a LAN
      gateway with another, so those necessarily report identical status —
      an inventory property, not a probe bug. `status.json` is generated
      output; don't commit it if `prototypes/` is ever tracked.
- [x] **Embedding the prototype via WebView2 — evaluated and rejected**
      (2026-07-19). Recorded here so it isn't re-litigated. The motivating
      premise was that the Rust port would let the UI "use CSS" — it does not:
      CSS requires an HTML rendering engine, and no language grants one.
      Rust has no more access to CSS than C# did, and if styling flexibility
      were the goal the port moved *away* from it (WPF/XAML styles and control
      templates are the closest real analogue). Hosting Edge WebView2 was the
      only way to run the prototype's stylesheet for real, and it loses on
      three counts: (1) it contradicts port-plan §5 ("pure-Rust GUI >
      Tauri/webview") and would need an ADR; (2) it buys less than it looks —
      `network-map.html` has **zero live-status rendering**, it is a topology
      *curation* tool, so the cards-go-red-as-probes-land layer must be built
      either way and WebView2 only changes the language it's written in;
      (3) COM vtable FFI for the async environment/controller handlers, plus
      `WebView2Loader.dll`, against a toolchain already working around the
      windows-gnu dlltool gap. **Decision: the prototype stays a standalone
      browser tool** that exports `scenarios.json`; the widget stays GDI.
      No ADR needed — this keeps the locked plan rather than deviating.
- [x] Widget palette re-based on the prototype's `:root` (2026-07-19) — the
      cheap part of "make the UI look like the prototype", and the part that
      needed no architecture change. `paint.rs` had drifted into a separate,
      near-neon dark theme (`#0a0d17` bg, `#00f0ff` accent) while the
      prototype ran a softer one (`#1a1d24`, `#23d0c8`); that mismatch was
      most of why the two read as different apps. Constants now name their
      CSS custom property, with `PANEL`/`BORDER` added and the two hardcoded
      `rgb(0, 240, 255)` literals in `main.rs` folded into `ACCENT`. Two
      colors are ours because the prototype draws topology and never status,
      so it has no green: `GOOD` and `POOR` are pinned to the borrowed
      palette's saturation/lightness band rather than the old full-blast
      values. `Tone::Magenta` and `DANGER` converge — the prototype has a
      single `--bad`. **Layout** (bezier wires, pan/zoom, node cards) is not
      addressed and remains custom-paint work for the canvas view above.
