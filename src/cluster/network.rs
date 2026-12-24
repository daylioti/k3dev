//! The pod network: `k3dev-net` (see `net/`), a CNI plugin that gives each
//! pod a veth pair and a route on the node. No policies, no overlay, nothing
//! running in the cluster.
//!
//! k3s's own flannel is off. Besides being more than one node needs, it joins
//! pods through a bridge, where Services only work with the br_netfilter
//! module loaded on the Docker host.

use super::config::ClusterConfig;
use super::k3s::K3sManager;

/// CNI config that `k3dev-net setup` writes, inside the server container
pub(crate) const CONFLIST: &str = "/etc/cni/net.d/10-k3dev.conflist";

/// Shell run in the server container before k3s starts.
///
/// The helper is uploaded right after the container starts, so wait for it:
/// for this k3dev's version or newer, and after 30s for whichever is there,
/// the way the CRI proxy is waited for. A failed setup stops the container
/// with the reason in its log; without a network no pod would ever start.
pub(crate) fn prologue(config: &ClusterConfig) -> String {
    format!(
        "i=0; until v=$(/usr/local/bin/k3dev-net --version 2>/dev/null) && \
           [ \"${{v#k3dev-net }}\" -ge {version} ] 2>/dev/null || \
           {{ [ $i -ge 150 ] && [ -x /usr/local/bin/k3dev-net ]; }}; \
         do sleep 0.2; i=$((i+1)); done; \
         /usr/local/bin/k3dev-net setup {pods} || exit 1; ",
        version = K3sManager::NET_VERSION,
        pods = config.pod_cidr(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prologue_waits_for_the_helper_and_is_valid_shell() {
        let config = ClusterConfig {
            cluster_index: 1,
            ..ClusterConfig::default()
        };
        let script = prologue(&config);
        assert!(script.contains("k3dev-net setup 10.44.0.0/24 || exit 1"));
        assert!(script.contains(&format!("-ge {} ]", K3sManager::NET_VERSION)));
        let status = std::process::Command::new("sh")
            .args(["-n", "-c", &format!("{}true", script)])
            .status()
            .unwrap();
        assert!(status.success(), "sh -n rejected: {}", script);
    }

    #[test]
    fn net_version_matches_the_helper_source() {
        // A mismatch would make every start wait out the prologue's gate
        let source = include_str!("../../net/src/main.rs");
        let expected = format!("const VERSION: &str = \"{}\";", K3sManager::NET_VERSION);
        assert!(source.contains(&expected), "bump both versions together");
    }
}
