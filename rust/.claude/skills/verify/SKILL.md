---
name: verify
description: Build, launch, and observe the Rust pingy agent + widget end-to-end on this Windows box — screenshot recipe included
---

# Verifying the Rust pingy binaries

Cargo may not be on PATH: `export PATH="$PATH:/c/Users/Client/.cargo/bin"` (bash).
Build from `rust/`: `cargo build -p pingy-agent -p pingy-widget` (offline/vendored — never touches the network).

Both exes land in `rust/target/debug/` and share the exe-relative `config/targets.json`
there (seeded on first run — 4 defaults incl. a dead host, 3s interval). Edit it to
shape scenarios.

## Launch

- Agent (console mode, background Bash): `./target/debug/pingy-agent.exe` — prints config path, target count, pipe name. Kill with `Stop-Process -Name pingy-agent -Force -Confirm:$false`.
- Widget (background Bash): `./target/debug/pingy-widget.exe` — Win32 GUI, `windows_subsystem = "windows"` so no console output. Window class `PingyWidget`, title `Pingy (Rust)`.
- The widget's **status bar tells you the data source**: `… · agent v<ver>` (fed over the pipe) vs `… · direct` (probing itself). Source switchover happens within one probe round.

## Screenshot (the observation channel)

`Get-Process pingy-widget` → `MainWindowHandle` → `GetWindowRect` + `Graphics.CopyFromScreen`,
save PNG, Read it. (`FindWindow(class, null)` from PowerShell was unreliable; go via the
process handle.) `SetForegroundWindow` first — the window is topmost but may be obscured
by other topmost windows.

## Driving the pipe without a widget

`System.IO.Pipes.NamedPipeClientStream(".", "pingy-agent", InOut)` + hand-rolled frame:
u32 LE length prefix + UTF-8 JSON body (e.g. `{"type":"set_interval","interval_seconds":5}`),
then read the reply frame the same way (`{"type":"ack"}`). No Hello required for one-shot
commands. Useful for triggering `ConfigChanged` broadcasts while watching the widget.

## Gotchas

- Killing a backgrounded exe makes its Bash task report "failed with exit code 127" — that's the kill, not a crash.
- Loopback/gateway pings are ~0 ms; `10.255.255.9` (seeded "Dead Host") gives a reliable DOWN/TimedOut card.
- An earlier live test may leave `interval_seconds` changed in `target/debug/config/targets.json` — check it before comparing status-bar text.
