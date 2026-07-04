//! Manual HTTPS service-check probe — verifies the schannel path against a
//! real endpoint (`cargo run --example https_check -- host [port] [--lax]`).

use std::time::Duration;

use pingy_core::models::{ServiceCheck, Target, TargetPort};
use pingy_core::probing::HttpServiceCheck;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let host = args.first().map(String::as_str).unwrap_or("example.com");
    let port: u16 = args
        .iter()
        .filter_map(|a| a.parse().ok())
        .next()
        .unwrap_or(443);
    let lax = args.iter().any(|a| a == "--lax");

    let target = Target {
        id: "manual".into(),
        host: host.into(),
        kind: "host".into(),
        label: None,
        tags: None,
        ports: None,
        owner: None,
    };
    let target_port = TargetPort {
        number: port,
        label: None,
        check: Some(ServiceCheck {
            kind: "https".into(),
            path: None,
            expect_status: None,
            accept_self_signed: lax,
            timeout_ms: None,
        }),
    };

    let r = HttpServiceCheck::new().check(&target, &target_port, Duration::from_millis(10_000));
    println!("host    : {host}:{port} (lax={lax})");
    println!("ok      : {}", r.ok);
    println!("status  : {}", r.status);
    println!("rtt_ms  : {:?}", r.rtt_ms);
}
