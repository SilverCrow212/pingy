//! Prints the local host snapshot — manual sanity check for the
//! `GetAdaptersAddresses` FFI (`cargo run --example local_host`).

fn main() {
    let info = pingy_core::util::local_host::describe();
    println!("device_name : {}", info.device_name);
    println!("ipv4        : {:?}", info.ipv4);
    println!("prefix      : {}", info.prefix_length);
    println!("cidr        : {:?}", info.cidr());
    println!("gateway     : {:?}", info.gateway);
    println!("adapter     : {:?}", info.adapter_name);
}
