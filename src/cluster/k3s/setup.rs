//! Cluster setup utilities
//!
//! This module contains methods for setting up the cluster:
//! - API readiness checking
//! - Socat binary installation
//! - Kubeconfig management
//! - Deployment readiness waiting

use anyhow::{anyhow, Context, Result};
use std::time::Duration;
use tokio::fs;
use tokio::sync::mpsc;
use tokio::time::sleep;

use super::K3sManager;
use kube::config::Kubeconfig;

use crate::cluster::docker::DockerManager;
use crate::cluster::kube_ops::KubeOps;
use crate::cluster::platform::PlatformInfo;
use crate::cluster::ClusterConfig;
use crate::ui::components::OutputLine;

#[cfg(target_arch = "x86_64")]
const CRIPROXY_BINARY: &[u8] = include_bytes!("../../../assets/k3dev-criproxy-x86_64");

#[cfg(target_arch = "aarch64")]
const CRIPROXY_BINARY: &[u8] = include_bytes!("../../../assets/k3dev-criproxy-aarch64");

impl K3sManager {
    /// Wait for k3s API to become accessible
    /// Uses async HTTP client with exponential backoff for faster detection
    pub(super) async fn wait_for_api(&self, output_tx: &mpsc::Sender<OutputLine>) -> Result<()> {
        let _ = output_tx
            .send(OutputLine::info("Waiting for k3s API..."))
            .await;

        // Create HTTP client with short timeout and TLS disabled (self-signed
        // cert). A proxy could not reach the cluster.
        let client = reqwest::Client::builder()
            .no_proxy()
            .danger_accept_invalid_certs(true)
            .timeout(Duration::from_millis(500))
            .build()
            .context("Failed to create HTTP client")?;

        let start_time = std::time::Instant::now();
        let mut interval = Duration::from_millis(100); // Start fast
                                                       // Kept short: every start waits here, and with a longer interval for
                                                       // most of it after the API had come up
        let max_interval = Duration::from_millis(250);
        let max_attempts = 360; // About 90 seconds
        let mut last_progress_report = std::time::Instant::now();

        // Use remote host address when Docker is remote, otherwise localhost
        let api_host = PlatformInfo::docker_remote_host()
            .unwrap_or("127.0.0.1")
            .to_string();
        let api_port = self.config.live_api_port(&self.docker).await;

        for attempt in 0..max_attempts {
            match client
                .get(format!("https://{}:{}/healthz", api_host, api_port))
                .send()
                .await
            {
                Ok(resp) => {
                    // 200 OK or 401 Unauthorized both mean API is up
                    // 401 means auth is required but server is responding
                    if resp.status().is_success() || resp.status() == 401 {
                        let elapsed = start_time.elapsed();
                        tracing::debug!(
                            "API available after {} attempts ({}ms)",
                            attempt + 1,
                            elapsed.as_millis()
                        );
                        return Ok(());
                    }
                    tracing::debug!("API check: status {}", resp.status());
                }
                Err(e) => {
                    tracing::debug!("API check failed: {}", e);
                }
            }

            self.ensure_not_exited().await?;

            // Report progress every 5 seconds
            if last_progress_report.elapsed() >= Duration::from_secs(5) {
                let elapsed = start_time.elapsed();
                let _ = output_tx
                    .send(OutputLine::info(format!(
                        "Still waiting for API... ({}s elapsed)",
                        elapsed.as_secs()
                    )))
                    .await;
                last_progress_report = std::time::Instant::now();
            }

            sleep(interval).await;
            // 100ms, 200ms, then 250ms
            interval = std::cmp::min(interval * 2, max_interval);
        }

        Err(anyhow!("Timeout waiting for k3s API"))
    }

    /// Fail with the exit status and the last log lines once the cluster's
    /// container has exited: nothing restarts it, so its API will not come up.
    async fn ensure_not_exited(&self) -> Result<()> {
        let name = &self.config.container_name;
        let status = self.docker.container_status(name).await;
        if !matches!(status.as_deref(), Some("exited" | "dead")) {
            return Ok(());
        }
        let code = self.docker.container_exit_code(name).await;
        let log = self.docker.container_log_tail(name, 10).await;
        Err(anyhow!(exited_message(name, code, &log)))
    }

    /// Install socat in the k3s container using embedded static binary.
    /// Uses docker cp for reliable transfer of large binaries.
    pub(super) async fn install_socat(&self) -> Result<()> {
        #[cfg(target_arch = "x86_64")]
        const SOCAT_BINARY: &[u8] = include_bytes!("../../../assets/socat-x86_64");

        #[cfg(target_arch = "aarch64")]
        const SOCAT_BINARY: &[u8] = include_bytes!("../../../assets/socat-aarch64");

        if self
            .docker
            .exec_in_container(&self.config.container_name, &["which", "socat"])
            .await
            .is_ok()
        {
            return Ok(());
        }

        self.install_binary_via_docker_cp(SOCAT_BINARY, "socat", "/usr/local/bin/socat")
            .await
            .context("Failed to install socat")?;

        self.docker
            .exec_in_container(&self.config.container_name, &["socat", "-V"])
            .await
            .context("socat verification failed")?;

        Ok(())
    }

    /// Install k3dev-agent in the k3s container using embedded static binary.
    pub(super) async fn install_agent(&self) -> Result<()> {
        ensure_agent(&self.docker, &self.config.container_name).await
    }

    /// Install k3dev-criproxy in the k3s container using embedded static binary.
    ///
    /// Unlike socat and the stats agent this runs *before* k3s does — the
    /// container entrypoint waits for it — so it is uploaded straight after the
    /// container starts rather than after the API comes up.
    pub(super) async fn install_criproxy(&self) -> Result<()> {
        let expected = format!("k3dev-criproxy {}", Self::CRIPROXY_VERSION);
        if let Ok(out) = self
            .docker
            .exec_in_container(
                &self.config.container_name,
                &["/usr/local/bin/k3dev-criproxy", "--version"],
            )
            .await
        {
            if out.trim() == expected {
                return Ok(());
            }
        }

        self.install_binary_via_docker_cp(
            CRIPROXY_BINARY,
            "k3dev-criproxy",
            "/usr/local/bin/k3dev-criproxy",
        )
        .await
        .context("Failed to install k3dev-criproxy")?;

        // The container entrypoint blocks on this binary's socket, so a broken
        // upload (a build placeholder, a mismatched arch) would stall startup
        // until the API wait times out with an unrelated message. Fail here
        // instead, while the cause is still obvious.
        let installed = self
            .docker
            .exec_in_container(
                &self.config.container_name,
                &["/usr/local/bin/k3dev-criproxy", "--version"],
            )
            .await
            .context("k3dev-criproxy verification failed")?;
        if installed.trim() != expected {
            return Err(anyhow!(
                "k3dev-criproxy reports '{}', expected '{}'",
                installed.trim(),
                expected
            ));
        }

        Ok(())
    }

    /// Upload the embedded k3dev-criproxy into a stopped container.
    ///
    /// Nothing can run in it to report the installed version, so the binary is
    /// always replaced.
    pub(super) async fn upload_criproxy(&self) -> Result<()> {
        // A build without the cross-compiled helpers embeds a text placeholder;
        // never put that over a working proxy.
        if !CRIPROXY_BINARY.starts_with(b"\x7fELF") {
            return Err(anyhow!(
                "this k3dev build embeds a placeholder instead of k3dev-criproxy"
            ));
        }
        self.docker
            .copy_to_container(
                &self.config.container_name,
                "k3dev-criproxy",
                CRIPROXY_BINARY,
                "/usr/local/bin",
            )
            .await
    }

    /// Whether the running container's k3dev-criproxy is older than the one
    /// this k3dev embeds. Unknown counts as not outdated.
    pub(super) async fn criproxy_outdated(&self) -> bool {
        let Ok(out) = self
            .docker
            .exec_in_container(
                &self.config.container_name,
                &["/usr/local/bin/k3dev-criproxy", "--version"],
            )
            .await
        else {
            return false;
        };
        let installed = out
            .trim()
            .strip_prefix("k3dev-criproxy ")
            .and_then(|v| v.parse::<u32>().ok());
        let embedded = Self::CRIPROXY_VERSION.parse::<u32>().ok();
        matches!((installed, embedded), (Some(i), Some(e)) if i < e)
    }

    /// Install a binary into the container via bollard upload (tar stream).
    async fn install_binary_via_docker_cp(
        &self,
        binary: &[u8],
        name: &str,
        dest: &str,
    ) -> Result<()> {
        // Ensure target directory exists
        let _ = self
            .docker
            .exec_in_container(
                &self.config.container_name,
                &["mkdir", "-p", "/usr/local/bin"],
            )
            .await;

        // Extract just the filename from dest path (e.g. "/usr/local/bin/agent" -> "agent")
        let file_name = std::path::Path::new(dest)
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or(name);
        let dest_dir = std::path::Path::new(dest)
            .parent()
            .and_then(|p| p.to_str())
            .unwrap_or("/usr/local/bin");

        tracing::info!(name = %file_name, dest = %dest_dir, "uploading binary to container");

        self.docker
            .copy_to_container(&self.config.container_name, file_name, binary, dest_dir)
            .await
            .with_context(|| format!("Failed to upload {} to container", name))?;

        Ok(())
    }

    /// Merge this cluster's credentials into `~/.kube/config`.
    ///
    /// k3s emits a kubeconfig whose cluster, user and context are all literally
    /// `default`. Copying that file over `~/.kube/config` — which is what k3dev
    /// used to do — destroys every unrelated context the user has. Instead the
    /// entries are renamed to the cluster name and merged in by name, so several
    /// k3dev clusters (and any pre-existing contexts) coexist.
    pub(super) async fn setup_kubeconfig(&self) -> Result<()> {
        let kubeconfig_path = self.config.user_kubeconfig_path();
        if let Some(dir) = kubeconfig_path.parent() {
            fs::create_dir_all(dir).await?;
        }
        let api_port = self.config.live_api_port(&self.docker).await;

        // Wait for k3s to generate kubeconfig
        let max_retries = 30;
        for _ in 0..max_retries {
            let result = self
                .docker
                .exec_in_container(
                    &self.config.container_name,
                    &["cat", "/etc/rancher/k3s/k3s.yaml"],
                )
                .await;

            if let Ok(content) = result {
                if !content.is_empty() && content.contains("clusters:") {
                    let name = self.config.context_name();
                    let host = PlatformInfo::docker_remote_host().unwrap_or("127.0.0.1");
                    let server = format!("https://{}:{}", host, api_port);

                    let generated = Kubeconfig::from_yaml(&content)
                        .context("Failed to parse kubeconfig emitted by k3s")?;
                    let standalone = KubeOps::rename_kubeconfig_entries(generated, &name, &server)?;

                    KubeOps::write_kubeconfig(&self.config.pinned_kubeconfig_path(), &standalone)
                        .await
                        .context("Failed to write pinned kubeconfig")?;

                    KubeOps::merge_kubeconfig_entries(&kubeconfig_path, &standalone, &name).await?;

                    return Ok(());
                }
            }

            sleep(Duration::from_secs(1)).await;
        }

        Err(anyhow!("Timeout waiting for kubeconfig"))
    }

    /// Cleanup kubeconfig entries
    pub(super) async fn cleanup_kubeconfig(&self) -> Result<()> {
        // Ignore errors as entries might not exist
        let name = self.config.context_name();
        let _ =
            KubeOps::cleanup_kubeconfig_entries(&self.config.user_kubeconfig_path(), &name).await;
        // The pinned copy holds the keys of a cluster that is gone. Hooks and
        // host commands are still pointed at its path, and reach no cluster.
        let pinned = self.config.pinned_kubeconfig_path();
        if let Err(e) = tokio::fs::remove_file(&pinned).await {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("Failed to remove {}: {}", pinned.display(), e);
            }
        }
        Ok(())
    }

    /// Wait for cluster to be fully ready
    pub(super) async fn wait_for_cluster_ready(
        &mut self,
        output_tx: &mpsc::Sender<OutputLine>,
    ) -> Result<()> {
        let _ = output_tx
            .send(OutputLine::info("Waiting for cluster components..."))
            .await;

        // Wait for core deployments in parallel for faster startup
        // Note: metrics-server and servicelb are disabled
        // We create separate KubeOps instances to avoid borrow checker issues
        let tx1 = output_tx.clone();
        let tx2 = output_tx.clone();
        let kubeconfig = self.config.kubeconfig.clone();
        let context = self.config.context.clone();
        let (kubeconfig2, context2) = (kubeconfig.clone(), context.clone());

        let coredns_task = tokio::spawn(async move {
            let _ = tx1.send(OutputLine::info("Waiting for coredns...")).await;
            let mut kube_ops = KubeOps::with_context(kubeconfig, context);
            match kube_ops
                .wait_for_deployment_ready("coredns", "kube-system", 60)
                .await
            {
                Ok(true) => Ok::<(), anyhow::Error>(()),
                Ok(false) => {
                    let _ = tx1
                        .send(OutputLine::warning(
                            "coredns not ready after 60s, continuing...",
                        ))
                        .await;
                    Ok(())
                }
                Err(_) => {
                    let _ = tx1
                        .send(OutputLine::warning(
                            "coredns not ready after 60s, continuing...",
                        ))
                        .await;
                    Ok(())
                }
            }
        });

        let provisioner_task = tokio::spawn(async move {
            let _ = tx2
                .send(OutputLine::info("Waiting for local-path-provisioner..."))
                .await;
            let mut kube_ops = KubeOps::with_context(kubeconfig2, context2);
            match kube_ops
                .wait_for_deployment_ready("local-path-provisioner", "kube-system", 60)
                .await
            {
                Ok(true) => Ok::<(), anyhow::Error>(()),
                Ok(false) => {
                    let _ = tx2
                        .send(OutputLine::warning(
                            "local-path-provisioner not ready after 60s, continuing...",
                        ))
                        .await;
                    Ok(())
                }
                Err(_) => {
                    let _ = tx2
                        .send(OutputLine::warning(
                            "local-path-provisioner not ready after 60s, continuing...",
                        ))
                        .await;
                    Ok(())
                }
            }
        });

        // Wait for both tasks to complete
        let (coredns_result, provisioner_result) = tokio::join!(coredns_task, provisioner_task);
        coredns_result??;
        provisioner_result??;

        Ok(())
    }
}

/// Wait until the cluster's DNS answers. A start of a cluster that was there
/// before waits for nothing else that would tell: CoreDNS can come up after
/// Traefik, and until then no pod can look up a name.
///
/// Asked from the cluster's container at the Service address, the way a pod's
/// lookups go. After a restart an answer is not all, see
/// `KubeOps::pod_ready_since`.
///
/// No error after the limit: the cluster is up either way.
pub(crate) async fn wait_for_dns(config: &ClusterConfig, output_tx: &mpsc::Sender<OutputLine>) {
    const LIMIT: Duration = Duration::from_secs(60);
    const REPORT_LIMIT: Duration = Duration::from_secs(20);

    let Ok(docker) = DockerManager::from_default_socket() else {
        return;
    };
    let mut kube_ops = KubeOps::for_cluster(config);
    let node_started = docker.container_started_at(&config.container_name).await;
    let dns = config.cluster_dns();
    let lookup = ["nslookup", "kubernetes.default.svc.cluster.local", &dns];
    let start = std::time::Instant::now();
    let mut answered: Option<std::time::Instant> = None;

    while start.elapsed() < LIMIT {
        let answer = docker.exec_status(&config.container_name, &lookup);
        if matches!(
            tokio::time::timeout(Duration::from_secs(5), answer).await,
            Ok(Ok(true))
        ) {
            let reported = match (node_started, answered) {
                // Not held up by what cannot be told, nor for long
                (None, _) => true,
                (_, Some(at)) if at.elapsed() >= REPORT_LIMIT => true,
                (Some(since), _) => kube_ops
                    .pod_ready_since("kube-system", "k8s-app=kube-dns", since)
                    .await
                    .unwrap_or(true),
            };
            if reported {
                return;
            }
            answered.get_or_insert_with(std::time::Instant::now);
        }
        sleep(Duration::from_millis(250)).await;
    }

    let _ = output_tx
        .send(OutputLine::warning(format!(
            "The cluster's DNS did not answer within {}s, continuing...",
            LIMIT.as_secs()
        )))
        .await;
}

/// Install the embedded k3dev-agent in `container` unless the one there
/// already speaks this build's protocol. The prebuilt k3s image bakes in an
/// agent, and a running cluster keeps the one an older k3dev installed, so
/// either may predate the CLI contract this build expects.
pub(crate) async fn ensure_agent(docker: &DockerManager, container: &str) -> Result<()> {
    #[cfg(target_arch = "x86_64")]
    const AGENT_BINARY: &[u8] = include_bytes!("../../../assets/k3dev-agent-x86_64");

    #[cfg(target_arch = "aarch64")]
    const AGENT_BINARY: &[u8] = include_bytes!("../../../assets/k3dev-agent-aarch64");

    let expected = format!("k3dev-agent {}", K3sManager::AGENT_VERSION);
    if let Ok(out) = docker
        .exec_in_container(container, &["/usr/local/bin/k3dev-agent", "--version"])
        .await
    {
        if out.trim() == expected {
            return Ok(());
        }
    }

    let _ = docker
        .exec_in_container(container, &["mkdir", "-p", "/usr/local/bin"])
        .await;
    tracing::info!(
        name = "k3dev-agent",
        dest = "/usr/local/bin",
        "uploading binary to container"
    );
    docker
        .copy_to_container(container, "k3dev-agent", AGENT_BINARY, "/usr/local/bin")
        .await
        .context("Failed to install k3dev-agent")
}

/// Copy the embedded k3dev-net into `container`, which may be stopped.
pub(super) async fn upload_net(docker: &DockerManager, container: &str) -> Result<()> {
    #[cfg(target_arch = "x86_64")]
    const NET_BINARY: &[u8] = include_bytes!("../../../assets/k3dev-net-x86_64");

    #[cfg(target_arch = "aarch64")]
    const NET_BINARY: &[u8] = include_bytes!("../../../assets/k3dev-net-aarch64");

    tracing::info!(name = "k3dev-net", "uploading binary to container");
    docker
        .copy_to_container(container, "k3dev-net", NET_BINARY, "/usr/local/bin")
        .await
        .context("Failed to install k3dev-net")
}

/// Install the embedded k3dev-net in `container` unless the one there is
/// already this build's. Cluster start and the service map both need it.
pub(crate) async fn ensure_net(docker: &DockerManager, container: &str) -> Result<()> {
    const PATH: &str = "/usr/local/bin/k3dev-net";
    let expected = format!("k3dev-net {}", K3sManager::NET_VERSION);
    let installed = || async {
        docker
            .exec_in_container(container, &[PATH, "--version"])
            .await
            .is_ok_and(|out| out.trim() == expected)
    };
    if installed().await {
        return Ok(());
    }

    // The upstream k3s image doesn't have the directory
    let _ = docker
        .exec_in_container(container, &["mkdir", "-p", "/usr/local/bin"])
        .await;
    upload_net(docker, container).await?;
    // The entrypoint waits for it, so a build placeholder or a binary for
    // another architecture would otherwise surface as an API timeout
    anyhow::ensure!(
        installed().await,
        "The installed k3dev-net doesn't run (built without its Linux helpers, \
         or for another architecture)"
    );
    Ok(())
}

fn exited_message(name: &str, code: Option<i64>, log: &str) -> String {
    let code = code.map_or("unknown".to_string(), |c| c.to_string());
    let mut message = format!("k3s container {name} exited (status {code}) before its API came up");
    let log = log.trim();
    if !log.is_empty() {
        message.push_str(". The end of its log:\n");
        message.push_str(log);
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exited_container_is_reported_with_its_reason() {
        assert_eq!(
            exited_message("alpha-server", Some(1), "starting\nlevel=fatal\n"),
            "k3s container alpha-server exited (status 1) before its API came up. \
             The end of its log:\nstarting\nlevel=fatal"
        );
        assert_eq!(
            exited_message("alpha-server", None, "\n"),
            "k3s container alpha-server exited (status unknown) before its API came up"
        );
    }
}
