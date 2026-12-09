//! Cilium: the cluster's CNI.
//!
//! An eBPF dataplane, with Hubble recording every flow between pods and
//! services. It is installed through k3s's helm-controller from a manifest in
//! the server's auto-deploy directory, so k3s applies it on every start.
//!
//! k3s runs with `--docker`, so the agent is a pod on the *host* Docker daemon
//! while kubelet, cri-dockerd and the CNI plugin run inside the server
//! container. That shapes the install:
//!
//! - The agent is a `hostNetwork` pod; the CRI proxy puts such pods in the
//!   server container's network namespace (see `k3dev-criproxy --node`), so
//!   the agent wires pod veths and loads its programs into the node, never
//!   into the developer's own network.
//! - Its hostPath volumes resolve on the host, so every directory the plugin
//!   or k3s also reads is given as a host path that the server container sees
//!   at the same place: the CNI directories through the rancher volume's data
//!   path, the agent's state under Docker's data root.
//! - Nothing is changed outside the cluster: no sysctl override file, no
//!   cgroup2 mount, no socket-level load balancer attached to the host's root
//!   cgroup. k3s keeps kube-proxy, which serves the node's own namespace too.
//!
//! Sizes are set for a single developer node rather than derived from host
//! memory: the default eBPF map sizing scales with RAM, and the Envoy proxy,
//! Hubble Relay and the health-check endpoints are turned off.

use super::config::ClusterConfig;

/// Cilium chart release
pub(crate) const VERSION: &str = "1.20.5";

/// Manifest path relative to the k3s data dir (the rancher volume)
pub(crate) const MANIFEST_PATH: &str = "server/manifests/k3dev-cilium.yaml";

/// Where the plugin looks for the agent's socket, inside the server container
const PLUGIN_RUN_DIR: &str = "/var/run/cilium";

/// CNI directories inside the server container, in the k3s data dir, where
/// the agent's hostPath volumes reach them through the rancher volume
const CNI_CONF_DIR: &str = "/var/lib/rancher/k3s/agent/etc/cni/net.d";
const CNI_BIN_DIR: &str = "/var/lib/rancher/k3s/data/cni";

/// API server port inside the server container's network namespace
const API_PORT: u16 = 6443;

/// Shell run in the server container before k3s starts.
///
/// - Mounts this cluster's bpffs instance in the host mount namespace (the
///   container runs with the host's PID namespace, so PID 1 is the host's
///   init), where the agent's `/sys/fs/bpf` volume picks it up. Pinned maps
///   then outlive agent restarts, and a host reboot only needs the next start.
///   Not fatal: without it the agent mounts a bpffs of its own, which only
///   lives as long as the agent container.
/// - Points the plugin's fixed socket directory at the agent's state dir.
/// - Points cri-dockerd's default CNI directories at the k3s ones. k3s only
///   passes its own directories to cri-dockerd while flannel is enabled; with
///   `--flannel-backend=none` cri-dockerd looks in the defaults.
pub(crate) fn prologue(config: &ClusterConfig, docker_root: &str) -> String {
    let bpf = config.cilium_bpf_root();
    let run = config.cilium_run_dir(docker_root);
    format!(
        "{{ nsenter --mount=/proc/1/ns/mnt -- sh -c '\
             grep -q \" /sys/fs/bpf bpf \" /proc/mounts || mount -t bpf bpf /sys/fs/bpf; \
             grep -q \" {bpf} bpf \" /proc/mounts || {{ mkdir -p {bpf} && mount -t bpf bpf {bpf}; }}' || \
           echo 'k3dev: could not mount {bpf}; Cilium keeps its maps only until the agent restarts'; }} && \
         mkdir -p {run} /etc/cni /opt/cni && \
         rm -rf {plugin} /etc/cni/net.d /opt/cni/bin && \
         ln -s {run} {plugin} && \
         ln -s {conf} /etc/cni/net.d && \
         ln -s {bin} /opt/cni/bin && ",
        bpf = bpf,
        run = run,
        plugin = PLUGIN_RUN_DIR,
        conf = CNI_CONF_DIR,
        bin = CNI_BIN_DIR,
    )
}

/// HelmChart that installs Cilium for this cluster. Part of the snapshot
/// hash: a snapshot carries the manifest that was current when it was taken.
pub(crate) fn helm_chart(config: &ClusterConfig, docker_root: &str) -> String {
    let root = docker_root.trim_end_matches('/');
    let k3s_data = format!("{}/volumes/{}/_data", root, config.rancher_volume_name());
    format!(
        r#"apiVersion: helm.cattle.io/v1
kind: HelmChart
metadata:
  name: cilium
  namespace: kube-system
spec:
  repo: https://helm.cilium.io
  chart: cilium
  version: {version}
  targetNamespace: kube-system
  # Runs the install job on the host network before any pod network exists
  bootstrap: true
  valuesContent: |-
    k8sServiceHost: 127.0.0.1
    k8sServicePort: {api_port}
    kubeProxyReplacement: false
    socketLB:
      enabled: false
    routingMode: native
    ipv4NativeRoutingCIDR: {cluster_cidr}
    enableIPv4Masquerade: true
    ipam:
      mode: kubernetes
    cni:
      binPath: {k3s_data}/data/cni
      confPath: {k3s_data}/agent/etc/cni/net.d
    daemon:
      runPath: {run_dir}
    bpf:
      root: {bpf_root}
      ctTcpMax: 65536
      ctAnyMax: 32768
      natMax: 65536
      neighMax: 32768
      lbMapMax: 16384
      # Byte counters on conntrack entries, read by the service map for
      # throughput; sized into the maps when the agent starts
      ctAccounting: true
    cgroup:
      autoMount:
        enabled: false
      hostRoot: /sys/fs/cgroup
    sysctlfix:
      enabled: false
    l7Proxy: false
    envoy:
      enabled: false
    healthChecking: false
    endpointHealthChecking:
      enabled: false
    # Collect garbage at half the default heap growth: a smaller agent heap
    # for a percent or two of CPU
    extraEnv:
      - name: GOGC
        value: "50"
    hubble:
      enabled: true
      # Flows kept for `hubble observe` history; a live consumer follows the stream
      eventBufferCapacity: "1023"
      relay:
        enabled: false
      ui:
        enabled: false
    operator:
      replicas: 1
      extraEnv:
        - name: GOGC
          value: "50"
      prometheus:
        enabled: false
"#,
        version = VERSION,
        api_port = API_PORT,
        cluster_cidr = config.cluster_cidr(),
        k3s_data = k3s_data,
        run_dir = config.cilium_run_dir(docker_root),
        bpf_root = config.cilium_bpf_root(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(cluster: &str, index: u16) -> ClusterConfig {
        ClusterConfig {
            cluster_name: cluster.to_string(),
            cluster_index: index,
            ..ClusterConfig::default()
        }
    }

    #[test]
    fn host_paths_are_per_cluster_and_visible_to_the_server_container() {
        let chart = helm_chart(&named("alpha", 1), "/var/lib/docker/");
        assert!(
            chart.contains("binPath: /var/lib/docker/volumes/alpha-rancher-data/_data/data/cni")
        );
        assert!(chart.contains(
            "confPath: /var/lib/docker/volumes/alpha-rancher-data/_data/agent/etc/cni/net.d"
        ));
        assert!(chart.contains("runPath: /var/lib/docker/cilium-alpha"));
        assert!(chart.contains("root: /sys/fs/bpf/k3dev-alpha"));
        assert!(chart.contains("ipv4NativeRoutingCIDR: 10.44.0.0/16"));
    }

    #[test]
    fn values_parse_as_yaml() {
        let chart: serde_yml::Value =
            serde_yml::from_str(&helm_chart(&named("alpha", 0), "/var/lib/docker")).unwrap();
        let values: serde_yml::Value =
            serde_yml::from_str(chart["spec"]["valuesContent"].as_str().unwrap()).unwrap();
        assert_eq!(
            values["bpf"]["root"].as_str(),
            Some("/sys/fs/bpf/k3dev-alpha")
        );
        assert_eq!(values["envoy"]["enabled"].as_bool(), Some(false));
        assert_eq!(values["bpf"]["ctAccounting"].as_bool(), Some(true));
        assert_eq!(values["extraEnv"][0]["value"].as_str(), Some("50"));
        assert_eq!(
            values["operator"]["extraEnv"][0]["value"].as_str(),
            Some("50")
        );
        assert_eq!(chart["spec"]["bootstrap"].as_bool(), Some(true));
    }

    #[test]
    fn prologue_mounts_the_cluster_bpffs_and_links_the_plugin_socket_dir() {
        let script = prologue(&named("alpha", 0), "/var/lib/docker");
        assert!(script.contains("mount -t bpf bpf /sys/fs/bpf/k3dev-alpha"));
        assert!(script.contains("ln -s /var/lib/docker/cilium-alpha /var/run/cilium"));
        assert!(script.contains("ln -s /var/lib/rancher/k3s/agent/etc/cni/net.d /etc/cni/net.d"));
        assert!(script.contains("ln -s /var/lib/rancher/k3s/data/cni /opt/cni/bin"));
        assert!(script.ends_with("&& "));
    }

    #[test]
    fn prologue_is_valid_shell() {
        let script = format!("{}true", prologue(&named("alpha", 0), "/var/lib/docker"));
        let status = std::process::Command::new("sh")
            .args(["-n", "-c", &script])
            .status()
            .unwrap();
        assert!(status.success(), "sh -n rejected: {}", script);
    }
}
