//! k3dev-net: the pod network of a k3dev cluster, and its traffic watcher.
//!
//! Runs inside the k3s server container, which is the cluster's only node.
//! Three roles in one binary:
//!
//! - `k3dev-net setup` prepares the node once, before k3s starts: the gateway
//!   address, the masquerade rule and the CNI config (`setup.rs`).
//! - Called by the kubelet's runtime with `CNI_COMMAND` set, it is the CNI
//!   plugin that wires one pod (`cni.rs`).
//! - `k3dev-net watch` prints who talks to whom, one JSON line a second, for
//!   as long as its stdin stays open (`watch.rs`).
//!
//! The network is plain routing: each pod has one veth pair and the node has a
//! /32 route to it. No bridge, overlay, policy engine or daemon. Everything a
//! pod sends crosses the node's IP stack, so kube-proxy's Service rules apply
//! without the host's br_netfilter module, and the kernel's connection table
//! knows every connection.

mod addr;
mod cni;
mod conntrack;
mod flows;
mod lease;
mod netlink;
mod packet;
mod setup;
mod watch;

/// Bump whenever the CLI contract, the pod wiring or the output format
/// changes, in lockstep with `K3sManager::NET_VERSION`. An integer: the
/// container entrypoint compares it numerically.
const VERSION: &str = "2";

fn main() {
    if std::env::var_os("CNI_COMMAND").is_some() {
        std::process::exit(cni::run());
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("--version") => {
            println!("k3dev-net {}", VERSION);
            Ok(())
        }
        Some("setup") => pod_range(&args).and_then(setup::run),
        Some("watch") => pod_range(&args).and_then(watch::run),
        _ => Err(USAGE.to_string()),
    };
    if let Err(e) = result {
        eprintln!("k3dev-net: {}", e);
        std::process::exit(1);
    }
}

const USAGE: &str = "usage: k3dev-net setup|watch POD_CIDR | --version";

fn pod_range(args: &[String]) -> Result<addr::PodRange, String> {
    args.get(1).ok_or(USAGE)?.parse()
}
