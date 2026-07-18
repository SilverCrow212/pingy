//! Console monitor demo — the closest thing to "running the Rust version"
//! before the Phase 4 widget exists. It wires the real ported pieces together:
//! load targets, probe them on an interval (ICMP + any TCP ports + optional
//! HTTP/HTTPS check), feed each result through the `health` rules, and print a
//! per-target dashboard with the UP / NO PING / DOWN badge and latency tier,
//! plus the global rollup line.
//!
//! ```text
//! cargo run --example monitor                       # targets from config/targets.json (seeded on first run)
//! cargo run --example monitor -- 192.168.0.1 example.com   # ICMP-probe the given hosts instead
//! cargo run --example monitor -- --interval 2 --rounds 5 192.168.0.1
//! ```
//!
//! Flags: `--interval <secs>` (`-i`), `--rounds <n>` (`-n`, 0 = forever),
//! `--no-color`, `--help` (`-h`). Positional args are hosts to ICMP-probe;
//! with none, the persisted config is used. Ctrl+C stops the loop.

#[cfg(not(windows))]
fn main() {
    eprintln!("The monitor demo is Windows-only (ICMP goes through the Win32 IcmpSendEcho API).");
}

#[cfg(windows)]
fn main() {
    std::process::exit(windows_main::run());
}

#[cfg(windows)]
mod windows_main {
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    use pingy_core::config::JsonTargetLoader;
    use pingy_core::health::{global_health, Badge, CardHealth, Tier, Tone};
    use pingy_core::models::{PingResult, PortHealth, ServiceCheckResult, Target, TcpProbeResult};
    use pingy_core::probing::{HttpServiceCheck, Pinger, TcpPortProbe};

    /// Per-probe timeout applied to ICMP, TCP, and the L7 check.
    const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

    struct Args {
        hosts: Vec<String>,
        interval: Option<u64>,
        rounds: u64, // 0 == forever
        color: bool,
    }

    pub fn run() -> i32 {
        let args = match parse_args() {
            Ok(Some(a)) => a,
            Ok(None) => return 0, // --help printed
            Err(msg) => {
                eprintln!("error: {msg}\ntry: cargo run --example monitor -- --help");
                return 2;
            }
        };

        if args.color {
            enable_vt();
        }

        // Targets: explicit hosts on the command line win; otherwise load the
        // persisted config (seeded to Host A / Host B on first run).
        let (targets, cfg_interval) = if args.hosts.is_empty() {
            match JsonTargetLoader::new(None).load() {
                Ok(cfg) => (cfg.targets, cfg.interval_seconds.max(1) as u64),
                Err(e) => {
                    eprintln!("could not load config: {e}");
                    return 1;
                }
            }
        } else {
            (args.hosts.iter().map(|h| host_target(h)).collect(), 5)
        };

        if targets.is_empty() {
            eprintln!("no targets to probe (config is empty and no hosts were given)");
            return 1;
        }

        let interval = Duration::from_secs(args.interval.unwrap_or(cfg_interval));
        let c = Paint::new(args.color);

        println!(
            "{}",
            c.bold(&format!(
                "pingy monitor — {} target(s), every {}s (Ctrl+C to stop)",
                targets.len(),
                interval.as_secs()
            ))
        );

        let pinger = Pinger::new();
        let tcp = TcpPortProbe::new();
        let http = HttpServiceCheck::new();

        // One health accumulator per target, keyed by id — the same ring-buffer
        // history the widget keeps per card.
        let mut health: HashMap<String, CardHealth> = HashMap::new();
        let started = Instant::now();

        let mut round: u64 = 0;
        loop {
            round += 1;
            let round_start = Instant::now();

            println!(
                "\n{}",
                c.dim(&format!(
                    "── round {round} · t+{}s ─────────────────────────────",
                    started.elapsed().as_secs()
                ))
            );

            let mut badges: Vec<Badge> = Vec::with_capacity(targets.len());

            for target in &targets {
                let ping = pinger.ping(target, PROBE_TIMEOUT);

                // Probe every configured port (TCP, then the L7 check if present)
                // and reduce each to a PortHealth for the rollup.
                let port_health: Vec<PortHealth> = target
                    .ports
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .map(|port| {
                        let tcp_res = tcp.probe(target, port.number, PROBE_TIMEOUT);
                        let l7 = port
                            .check
                            .as_ref()
                            .map(|_| http.check(target, port, PROBE_TIMEOUT));
                        classify_port(&tcp_res, l7.as_ref())
                    })
                    .collect();

                let card = health.entry(target.id.clone()).or_default();
                card.push(ping.success, ping.rtt_ms);

                let badge = card.badge(&port_health);
                let tiers = card.evaluate(&port_health);
                let stats = card.stats();
                badges.push(badge);

                println!(
                    "  {}",
                    render_row(&c, target, &ping, badge, tiers.accent, &stats)
                );
            }

            let g = global_health(&badges);
            println!("  {}", c.tone(g.tone, &format!("overall: {}", g.label)));

            if args.rounds != 0 && round >= args.rounds {
                break;
            }
            // Keep a steady cadence: subtract the time this round's probes took.
            let elapsed = round_start.elapsed();
            if elapsed < interval {
                std::thread::sleep(interval - elapsed);
            }
        }
        0
    }

    /// TCP + optional L7 outcome -> the PortHealth the rollup consumes. Matches
    /// the doc contract on `models::PortHealth`: no TCP connection is `Down`
    /// (proof of nothing); connected with a failing L7 check is `Degraded`;
    /// otherwise `Ok`.
    fn classify_port(tcp: &TcpProbeResult, l7: Option<&ServiceCheckResult>) -> PortHealth {
        if !tcp.connected {
            PortHealth::Down
        } else if matches!(l7, Some(r) if !r.ok) {
            PortHealth::Degraded
        } else {
            PortHealth::Ok
        }
    }

    fn host_target(host: &str) -> Target {
        Target {
            id: host.to_owned(),
            host: host.to_owned(),
            kind: "host".into(),
            label: None,
            tags: None,
            ports: None,
            owner: None,
        }
    }

    fn render_row(
        c: &Paint,
        target: &Target,
        ping: &PingResult,
        badge: Badge,
        accent: Tier,
        stats: &pingy_core::health::WindowStats,
    ) -> String {
        let label = target.label.clone().unwrap_or_else(|| target.host.clone());
        let badge_cell = c.badge(badge, &format!("{:<7}", badge.as_str()));

        // Latency + tier, or the raw status string when the ping failed.
        let latency = if ping.success {
            let rtt = ping.rtt_ms.unwrap_or(0.0);
            format!(
                "{:>7.1} ms  {}",
                rtt,
                c.tier(accent, &format!("[{}]", tier_label(accent)))
            )
        } else {
            format!("{:>10}  {}", "—", c.dim(&format!("({})", ping.status)))
        };

        let stat_cell = match (stats.avg_ms, stats.max_ms) {
            (Some(avg), Some(max)) => c.dim(&format!("avg {avg:>5.1}  max {max:>5.1}")),
            _ => c.dim("avg   -    max   -"),
        };

        format!(
            "{:<16.16} {:<20.20} {}  {}   {}",
            label, target.host, badge_cell, latency, stat_cell
        )
    }

    fn tier_label(t: Tier) -> &'static str {
        match t {
            Tier::Unknown => "??",
            Tier::Lan => "LAN",
            Tier::Good => "GOOD",
            Tier::Fair => "FAIR",
            Tier::Poor => "POOR",
            Tier::Bad => "BAD",
            Tier::Fail => "FAIL",
        }
    }

    // ---- arg parsing (no clap dep — air-gap tree stays small) ----------------

    fn parse_args() -> Result<Option<Args>, String> {
        let mut hosts = Vec::new();
        let mut interval = None;
        let mut rounds = 0u64;
        let mut color = true;

        let mut it = std::env::args().skip(1);
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "-h" | "--help" => {
                    print_help();
                    return Ok(None);
                }
                "--no-color" => color = false,
                "-i" | "--interval" => {
                    let v = it.next().ok_or("--interval needs a value (seconds)")?;
                    interval = Some(v.parse().map_err(|_| format!("bad --interval: {v}"))?);
                }
                "-n" | "--rounds" => {
                    let v = it.next().ok_or("--rounds needs a value")?;
                    rounds = v.parse().map_err(|_| format!("bad --rounds: {v}"))?;
                }
                s if s.starts_with('-') => return Err(format!("unknown flag: {s}")),
                s => hosts.push(s.to_string()),
            }
        }
        Ok(Some(Args {
            hosts,
            interval,
            rounds,
            color,
        }))
    }

    fn print_help() {
        println!(
            "pingy monitor — console demo of the Rust pingy-core probes\n\n\
             USAGE:\n  \
             cargo run --example monitor -- [OPTIONS] [HOST...]\n\n\
             With no HOST, targets come from config/targets.json (seeded on first run).\n\
             Each HOST given is ICMP-probed instead.\n\n\
             OPTIONS:\n  \
             -i, --interval <secs>   seconds between rounds (default: config, else 5)\n  \
             -n, --rounds <n>        stop after n rounds (default: 0 = run forever)\n      \
             --no-color          disable ANSI colors\n  \
             -h, --help              show this help"
        );
    }

    // ---- ANSI color (optional; VT enabled on Windows) ------------------------

    struct Paint {
        on: bool,
    }

    impl Paint {
        fn new(on: bool) -> Self {
            Self { on }
        }
        fn wrap(&self, code: &str, s: &str) -> String {
            if self.on {
                format!("\x1b[{code}m{s}\x1b[0m")
            } else {
                s.to_string()
            }
        }
        fn bold(&self, s: &str) -> String {
            self.wrap("1", s)
        }
        fn dim(&self, s: &str) -> String {
            self.wrap("2", s)
        }
        fn badge(&self, b: Badge, s: &str) -> String {
            let code = match b {
                Badge::Up => "1;32",     // bold green
                Badge::NoPing => "1;33", // bold yellow
                Badge::Down => "1;31",   // bold red
                Badge::Init => "2",      // dim
            };
            self.wrap(code, s)
        }
        fn tier(&self, t: Tier, s: &str) -> String {
            let code = match t {
                Tier::Lan => "36",                  // cyan
                Tier::Good => "32",                 // green
                Tier::Fair | Tier::Unknown => "33", // yellow
                Tier::Poor => "38;5;208",           // orange (256-color)
                Tier::Bad | Tier::Fail => "31",     // red
            };
            self.wrap(code, s)
        }
        fn tone(&self, tone: Tone, s: &str) -> String {
            let code = match tone {
                Tone::Cyan => "1;36",
                Tone::Yellow => "1;33",
                Tone::Magenta => "1;35",
            };
            self.wrap(code, s)
        }
    }

    /// Turn on virtual-terminal (ANSI) processing for this console so the color
    /// codes render instead of printing literally. Best-effort — if it fails
    /// (e.g. output redirected to a file) colors simply may not show.
    fn enable_vt() {
        const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
        const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
        extern "system" {
            fn GetStdHandle(nStdHandle: u32) -> isize;
            fn GetConsoleMode(hConsoleHandle: isize, lpMode: *mut u32) -> i32;
            fn SetConsoleMode(hConsoleHandle: isize, dwMode: u32) -> i32;
        }
        unsafe {
            let h = GetStdHandle(STD_OUTPUT_HANDLE);
            if h == 0 || h == -1 {
                return;
            }
            let mut mode = 0u32;
            if GetConsoleMode(h, &mut mode) != 0 {
                SetConsoleMode(h, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            }
        }
    }
}
