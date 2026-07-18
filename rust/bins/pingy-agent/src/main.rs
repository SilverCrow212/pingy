//! Pingy agent host — console mode by default, Windows service via
//! `--service` (Phase 3).
//!
//! Console mode runs the same probe loop + pipe server as the service and is
//! the debuggable bring-up path; `install`/`uninstall` register the SCM
//! service (elevated shell required).

#[cfg(not(windows))]
fn main() {
    eprintln!("pingy-agent is Windows-only (named pipes + IcmpSendEcho probing).");
}

#[cfg(windows)]
fn main() {
    let mode = std::env::args().nth(1);
    let result = match mode.as_deref() {
        None => run_console(),
        Some("--service") => pingy_agent::service::run(),
        Some("install") => pingy_agent::service::install(),
        Some("uninstall") => pingy_agent::service::uninstall(),
        Some("--help" | "-h" | "help") => {
            print_usage();
            Ok(())
        }
        Some(other) => {
            eprintln!("unknown argument: {other}\n");
            print_usage();
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("pingy-agent: {e}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
fn print_usage() {
    println!(
        "pingy-agent — probe loop + named-pipe status server\n\n\
         usage: pingy-agent [command]\n\n\
         (no args)   run in the console (foreground, Ctrl+C to stop)\n\
         --service   run under the Service Control Manager (used by binPath)\n\
         install     register the Windows service (elevated shell)\n\
         uninstall   remove the Windows service (elevated shell)"
    );
}

#[cfg(windows)]
fn run_console() -> Result<(), String> {
    use pingy_agent::server::{serve, Agent};
    use pingy_core::config::JsonTargetLoader;

    let loader = JsonTargetLoader::new(None);
    let config_path = loader.config_path().display().to_string();
    let agent = Agent::new(loader).map_err(|e| format!("cannot load config: {e}"))?;

    println!("pingy-agent (console mode — run `pingy-agent install` for the service)");
    println!("  config : {config_path}");
    println!(
        "  probing: {} target(s), every {}s",
        agent.target_count(),
        agent.interval_seconds()
    );
    println!("  pipe   : {}", pingy_ipc::PIPE_NAME);

    serve(agent, pingy_ipc::PIPE_NAME).map_err(|e| format!("pipe server failed: {e}"))
}
