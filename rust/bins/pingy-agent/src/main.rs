//! Console-mode host for the Pingy agent (Phase 3 first slice).
//!
//! Runs the probe loop and serves `pingy-ipc` over the well-known named pipe.
//! The Windows-service (SCM) wrapper is the remaining Phase 3 work — running
//! as a plain console process first keeps bring-up debuggable, mirroring how
//! `Pingy.Agent` was a plain Worker Service skeleton on the C# side.

#[cfg(not(windows))]
fn main() {
    eprintln!("pingy-agent is Windows-only (named pipes + IcmpSendEcho probing).");
}

#[cfg(windows)]
fn main() {
    use pingy_agent::server::{serve, Agent};
    use pingy_core::config::JsonTargetLoader;

    let loader = JsonTargetLoader::new(None);
    let config_path = loader.config_path().display().to_string();
    let agent = match Agent::new(loader) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("pingy-agent: cannot load config: {e}");
            std::process::exit(1);
        }
    };

    println!("pingy-agent (console mode — SCM service wrapper is later Phase 3 work)");
    println!("  config : {config_path}");
    println!(
        "  probing: {} target(s), every {}s",
        agent.target_count(),
        agent.interval_seconds()
    );
    println!("  pipe   : {}", pingy_ipc::PIPE_NAME);

    if let Err(e) = serve(agent, pingy_ipc::PIPE_NAME) {
        eprintln!("pingy-agent: pipe server failed: {e}");
        std::process::exit(1);
    }
}
