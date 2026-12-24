//! Preparing the node, once per start of the server container.

use std::fs;
use std::os::unix::fs::symlink;
use std::process::Command;

use serde_json::json;

use crate::addr::PodRange;
use crate::lease::Leases;

/// Where cri-dockerd looks when k3s runs with `--flannel-backend=none`
const CONF_DIR: &str = "/etc/cni/net.d";
const BIN_DIR: &str = "/opt/cni/bin";
/// The reference plugins the k3s image ships as one binary
const BUNDLED_PLUGINS: &str = "/bin/cni";

pub fn run(range: PodRange) -> Result<(), String> {
    Leases::open()
        .reset()
        .map_err(|e| format!("clearing address leases: {}", e))?;

    let gateway = format!("{}/32", range.gateway());
    let pods = range.to_string();
    // One address for the node on every pod's link. It sits on `lo`, so the
    // node has to answer ARP on one interface for an address of another. That
    // is the kernel's default, but the container starts with the host's
    // settings, and some hosts turn it off. New pod links copy `default`.
    for conf in ["all", "default"] {
        fs::write(format!("/proc/sys/net/ipv4/conf/{}/arp_ignore", conf), "0")
            .map_err(|e| format!("letting pods find their gateway: {}", e))?;
    }
    command("ip", &["addr", "replace", &gateway, "dev", "lo"])?;
    // Addresses no pod holds fail at once instead of leaving through eth0
    command("ip", &["route", "replace", "unreachable", &pods])?;
    // Pods reach everything outside through the node's own address
    let masquerade = [
        "POSTROUTING",
        "-s",
        &pods,
        "!",
        "-d",
        &pods,
        "-j",
        "MASQUERADE",
    ];
    let nat = ["-w", "-t", "nat"];
    if command("iptables", &[&nat[..], &["-C"], &masquerade[..]].concat()).is_err() {
        command("iptables", &[&nat[..], &["-A"], &masquerade[..]].concat())?;
    }
    fs::write("/proc/sys/net/ipv4/ip_forward", "1")
        .map_err(|e| format!("turning on IP forwarding: {}", e))?;

    install_cni(&pods).map_err(|e| format!("installing the CNI config: {}", e))
}

fn install_cni(pods: &str) -> std::io::Result<()> {
    let own = std::env::current_exe()?;
    for dir in [CONF_DIR, BIN_DIR] {
        // A leftover may be a symlink, which remove_dir_all refuses
        let _ = fs::remove_file(dir);
        let _ = fs::remove_dir_all(dir);
        fs::create_dir_all(dir)?;
    }
    symlink(own, format!("{}/k3dev-net", BIN_DIR))?;
    for plugin in ["loopback", "portmap"] {
        symlink(BUNDLED_PLUGINS, format!("{}/{}", BIN_DIR, plugin))?;
    }
    fs::write(format!("{}/10-k3dev.conflist", CONF_DIR), conflist(pods))
}

/// `portmap` serves pods that ask for a `hostPort`.
fn conflist(pods: &str) -> String {
    json!({
        "name": "k3dev",
        "cniVersion": "1.0.0",
        "plugins": [
            {"type": "k3dev-net", "subnet": pods},
            {"type": "portmap", "capabilities": {"portMappings": true}},
        ],
    })
    .to_string()
}

fn command(program: &str, args: &[&str]) -> Result<(), String> {
    let line = || format!("{} {}", program, args.join(" "));
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{}: {}", line(), e))?;
    if out.status.success() {
        return Ok(());
    }
    let why = String::from_utf8_lossy(&out.stderr);
    Err(format!("{}: {}", line(), why.trim()))
}
