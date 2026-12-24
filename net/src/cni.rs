//! The CNI plugin: wires one pod, once, and exits.
//!
//! `ADD` leases an address, creates a veth pair with the pod's end already
//! inside its namespace, and routes the address to it. `DEL` undoes that and
//! is happy when there is nothing left to undo, as the spec asks.

use std::fs::File;
use std::io::Read;
use std::net::Ipv4Addr;
use std::os::fd::AsRawFd;

use serde_json::{json, Value};

use crate::addr::PodRange;
use crate::lease::Leases;
use crate::netlink::{self, Hop, Socket};

const VERSIONS: [&str; 5] = ["0.3.0", "0.3.1", "0.4.0", "1.0.0", "1.1.0"];

/// Handle one CNI call. Returns the process's exit code.
pub fn run() -> i32 {
    let mut stdin = String::new();
    let _ = std::io::stdin().read_to_string(&mut stdin);
    let conf: Value = serde_json::from_str(&stdin).unwrap_or(Value::Null);
    let version = conf["cniVersion"].as_str().unwrap_or("1.0.0").to_string();
    match handle(&conf, &version) {
        Ok(reply) => {
            if let Some(reply) = reply {
                println!("{}", reply);
            }
            0
        }
        Err(msg) => {
            // 100 and up are the plugin's own error codes
            println!(
                "{}",
                json!({"cniVersion": version, "code": 100, "msg": msg})
            );
            1
        }
    }
}

fn env(name: &str) -> Result<String, String> {
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("{} is not set", name))
}

fn handle(conf: &Value, version: &str) -> Result<Option<Value>, String> {
    match env("CNI_COMMAND")?.as_str() {
        "ADD" => {
            let range: PodRange = conf["subnet"]
                .as_str()
                .ok_or("the network config has no 'subnet'")?
                .parse()?;
            let (container, ifname, netns) = (
                env("CNI_CONTAINERID")?,
                env("CNI_IFNAME")?,
                env("CNI_NETNS")?,
            );
            let pod = pod_name(&std::env::var("CNI_ARGS").unwrap_or_default());
            let ip = match add(range, &container, &ifname, &netns, &pod) {
                Ok(ip) => ip,
                Err(e) => {
                    let _ = delete(&container);
                    return Err(e);
                }
            };
            Ok(Some(result(
                version, range, ip, &container, &ifname, &netns,
            )))
        }
        "DEL" => delete(&env("CNI_CONTAINERID")?).map(|()| None),
        "CHECK" => {
            let container = env("CNI_CONTAINERID")?;
            let held = Leases::open().find(&container).map_err(|e| e.to_string())?;
            held.ok_or("the container has no address")?;
            netlink::index_of(&host_name(&container))
                .map_err(|e| format!("the pod's host interface: {}", e))?;
            Ok(None)
        }
        "VERSION" => Ok(Some(
            json!({"cniVersion": version, "supportedVersions": VERSIONS}),
        )),
        // STATUS and GC: always ready, nothing to collect
        _ => Ok(None),
    }
}

/// "namespace/pod" from the runtime's `K8S_POD_NAMESPACE=…;K8S_POD_NAME=…`
fn pod_name(args: &str) -> String {
    let get = |key: &str| {
        args.split(';')
            .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
            .unwrap_or("?")
    };
    format!("{}/{}", get("K8S_POD_NAMESPACE"), get("K8S_POD_NAME"))
}

/// The node's end of a pod's veth pair. Interface names stop at 15 bytes.
fn host_name(container: &str) -> String {
    format!("veth{}", container.chars().take(11).collect::<String>())
}

fn delete(container: &str) -> Result<(), String> {
    // The routes go with the interface, and its peer with it
    Socket::open(libc::NETLINK_ROUTE)
        .and_then(|s| netlink::delete_link(&s, &host_name(container)))
        .map_err(|e| format!("deleting the pod's interface: {}", e))?;
    Leases::open()
        .release(container)
        .map_err(|e| format!("releasing the pod's address: {}", e))
}

fn add(
    range: PodRange,
    container: &str,
    ifname: &str,
    netns: &str,
    pod: &str,
) -> Result<Ipv4Addr, String> {
    let at = |step: &'static str| move |e: std::io::Error| format!("{}: {}", step, e);
    let gateway = range.gateway();
    let ns = File::open(netns).map_err(at("opening the pod's network namespace"))?;
    let ip = Leases::open()
        .take(range, container, pod)
        .map_err(at("leasing an address"))?;

    let host = host_name(container);
    let node = Socket::open(libc::NETLINK_ROUTE).map_err(at("opening netlink"))?;
    netlink::delete_link(&node, &host).map_err(at("clearing a leftover interface"))?;
    netlink::add_veth(&node, &host, ifname, &ns, uplink_mtu())
        .map_err(at("creating the veth pair"))?;
    let index = netlink::index_of(&host).map_err(at("finding the veth"))?;
    netlink::set_up(&node, index).map_err(at("bringing the veth up"))?;
    netlink::add_route(&node, index, Some(ip), Hop::Direct(Some(gateway)))
        .map_err(at("routing to the pod"))?;

    // The rest happens inside the pod; the process exits right after
    // SAFETY: `ns` is an open namespace descriptor
    if unsafe { libc::setns(ns.as_raw_fd(), libc::CLONE_NEWNET) } != 0 {
        return Err(at("entering the pod's network namespace")(
            std::io::Error::last_os_error(),
        ));
    }
    let inside = Socket::open(libc::NETLINK_ROUTE).map_err(at("opening netlink in the pod"))?;
    let index = netlink::index_of(ifname).map_err(at("finding the pod's interface"))?;
    netlink::add_address(&inside, index, ip).map_err(at("setting the pod's address"))?;
    netlink::set_up(&inside, index).map_err(at("bringing the pod's interface up"))?;
    netlink::add_route(&inside, index, Some(gateway), Hop::Direct(None))
        .map_err(at("routing to the node"))?;
    netlink::add_route(&inside, index, None, Hop::Via(gateway))
        .map_err(at("setting the pod's default route"))?;
    Ok(ip)
}

/// The MTU of the node's way out, so pods never send what it can't carry
fn uplink_mtu() -> u32 {
    std::fs::read_to_string("/sys/class/net/eth0/mtu")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(1500)
}

fn result(
    version: &str,
    range: PodRange,
    ip: Ipv4Addr,
    container: &str,
    ifname: &str,
    netns: &str,
) -> Value {
    let mut address = json!({
        "address": format!("{}/32", ip),
        "gateway": range.gateway().to_string(),
        "interface": 1,
    });
    // Required before 1.0, gone since
    if version.starts_with("0.") {
        address["version"] = json!("4");
    }
    json!({
        "cniVersion": version,
        "interfaces": [
            {"name": host_name(container)},
            {"name": ifname, "sandbox": netns},
        ],
        "ips": [address],
        "routes": [{"dst": "0.0.0.0/0", "gw": range.gateway().to_string()}],
        "dns": {},
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_pods_and_interfaces() {
        let args = "IgnoreUnknown=1;K8S_POD_NAMESPACE=demo;K8S_POD_NAME=web-1;K8S_POD_INFRA_CONTAINER_ID=ab";
        assert_eq!(pod_name(args), "demo/web-1");
        assert_eq!(pod_name(""), "?/?");
        let name = host_name("0123456789abcdef0123");
        assert_eq!(name, "veth0123456789a");
        assert!(name.len() <= 15);
    }

    #[test]
    fn results_follow_the_requested_spec_version() {
        let range = "10.42.0.0/24".parse().unwrap();
        let ip = Ipv4Addr::new(10, 42, 0, 7);
        let new = result("1.0.0", range, ip, "abc", "eth0", "/proc/1/ns/net");
        assert_eq!(new["ips"][0]["address"], "10.42.0.7/32");
        assert_eq!(new["ips"][0]["gateway"], "10.42.0.1");
        assert_eq!(new["interfaces"][1]["sandbox"], "/proc/1/ns/net");
        assert!(new["ips"][0].get("version").is_none());
        let old = result("0.4.0", range, ip, "abc", "eth0", "/x");
        assert_eq!(old["ips"][0]["version"], "4");
    }
}
