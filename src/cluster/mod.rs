pub(crate) mod config;
pub(crate) mod config_registry;
pub mod diagnostics;
pub(crate) mod docker;
pub mod docker_relay;
mod ingress;
pub(crate) mod k3s;
pub(crate) mod kube_ops;
mod local_ca;
pub(crate) mod network;
mod platform;
mod port_forward;
pub(crate) mod registry;
mod router;
mod traefik;

pub use config::ClusterConfig;
#[allow(unused_imports)]
pub use docker::ContainerRunConfig;
pub use docker::{ContainerPullProgress, ContainerStats, DockerManager, PullPhase};
pub use ingress::{
    hosts_file_path, HostsUpdateResult, IngressEntry, IngressHealthChecker, IngressHealthStatus,
    IngressManager, PendingHosts, ASKING_FOR_ROOT,
};
pub(crate) use k3s::ensure_agent;
pub use k3s::{ClusterStatus, K3sManager};
#[cfg(test)]
pub(crate) use platform::test_env;
pub use platform::PlatformInfo;
pub use port_forward::PortForwardDetector;
pub use router::{RouterManager, ROUTER_CONTAINER};
pub use traefik::TraefikManager;

use anyhow::{Context, Result};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::HookEvent;
use crate::hooks::HookExecutor;
use crate::ui::components::OutputLine;

/// What a start sets up around a cluster that is already usable: the shared
/// router, and the background deployment of Traefik with the hooks after it.
#[derive(Default)]
struct Services {
    router_failure: Option<String>,
    deployment: Option<JoinHandle<Result<()>>>,
}

impl Services {
    /// Wait for the deployment to end; an error names everything that failed.
    /// The details, which can run over several lines, are in the output by then.
    async fn wait(self) -> Result<()> {
        let mut failures = Vec::from_iter(self.router_failure);
        if let Some(deployment) = self.deployment {
            let result = deployment
                .await
                .context("Service deployment broke off")
                .and_then(|deployed| deployed);
            if let Err(e) = result {
                failures.push(format!("{:#}", e));
            }
        }
        if !failures.is_empty() {
            let summaries: Vec<&str> = failures.iter().filter_map(|f| f.lines().next()).collect();
            anyhow::bail!("{}", summaries.join("; "));
        }
        Ok(())
    }
}

/// Unified cluster manager that orchestrates all cluster operations
pub struct ClusterManager {
    config: Arc<ClusterConfig>,
    k3s: Option<K3sManager>,
    ingress: IngressManager,
    router: RouterManager,
    platform: PlatformInfo,
    services: Services,
}

impl ClusterManager {
    /// Create a new ClusterManager from a shared config
    pub async fn new(config: Arc<ClusterConfig>) -> Result<Self> {
        let platform = PlatformInfo::detect()?;

        // Try to create K3sManager, but don't fail if Docker isn't available yet
        let k3s = K3sManager::new(Arc::clone(&config)).await.ok();

        // IngressManager without sudo - auto hosts update will try non-interactive
        let ingress = IngressManager::for_cluster(&config);
        let router = RouterManager::new(config.router_image.clone());

        Ok(Self {
            config,
            k3s,
            ingress,
            router,
            platform,
            services: Services::default(),
        })
    }

    /// Make sure there is a Docker daemon to act on. `new` tolerates a missing
    /// one, so that the status can be asked for without it.
    async fn connect(&mut self) -> Result<()> {
        if self.k3s.is_none() {
            self.k3s = Some(K3sManager::new(Arc::clone(&self.config)).await?);
        }
        if let Some(k3s) = &self.k3s {
            k3s.ensure_docker().await?;
        }
        Ok(())
    }

    /// Wait for what the last `start` left running in the background, and fail
    /// if any of it, or the router, failed. The cluster itself is up either way.
    ///
    /// For callers that report one final result. The interactive ones follow
    /// the output instead.
    pub async fn wait_for_services(&mut self) -> Result<()> {
        std::mem::take(&mut self.services).wait().await
    }

    /// Get cluster status
    pub async fn get_status(&self) -> ClusterStatus {
        if let Some(k3s) = &self.k3s {
            k3s.get_status().await
        } else {
            ClusterStatus::RuntimeNotRunning
        }
    }

    /// Fail where `start` would refuse before it creates anything, for callers
    /// that keep something of their own once a start goes ahead
    pub async fn ensure_can_start(&mut self) -> Result<()> {
        self.connect().await?;
        if let Some(k3s) = &self.k3s {
            k3s.docker.check_engine().await?;
        }
        Ok(())
    }

    /// Refuse to bring this cluster up on the index of another one that
    /// exists: they would share their networks and their API port.
    ///
    /// The registry is what keeps indexes apart, and it does not always know
    /// every cluster. Whatever exists is recorded here; a cluster that was
    /// given the index of one of them gets another, which its configuration,
    /// built before, does not hold yet.
    ///
    /// Returns whether this cluster exists with another index than its
    /// configuration holds: the container's is the one it runs with.
    async fn keep_clear_of_existing_clusters(&self) -> Result<bool> {
        let Some(k3s) = &self.k3s else {
            return Ok(false);
        };
        let existing = k3s.docker.cluster_indexes().await;
        registry::adopt_existing(&existing)?;

        let name = &self.config.cluster_name;
        let index = self.config.cluster_index;
        if let Some(own) = existing.get(name) {
            // If another cluster is on the same index, both are there
            // already; what collides is reported where it does
            return Ok(*own != index);
        }
        let Some((other, _)) = existing.iter().find(|(_, taken)| **taken == index) else {
            return Ok(false);
        };
        anyhow::bail!(
            "Cluster '{}' already uses cluster index {}, which '{}' was about to take. '{}' has \
             been given index {} instead: start it again. If its configuration sets \
             `cluster_index`, change it there",
            other,
            index,
            name,
            name,
            registry::lookup_index(name)?
        );
    }

    /// Start the cluster and all services.
    ///
    /// Returns once the cluster is usable, with Traefik still being deployed.
    /// `wait_for_services` tells how that, and the router setup, ended.
    pub async fn start(&mut self, output_tx: mpsc::Sender<OutputLine>) -> Result<()> {
        self.connect().await?;
        self.services = Services::default();
        // An interactive app keeps its config over a destroy, which gave the
        // index back. Not over the index its container was created with.
        if !self.keep_clear_of_existing_clusters().await? {
            registry::reserve_index(&self.config.cluster_name, self.config.cluster_index)?;
        }

        // Start k3s cluster (core components only)
        let k3s = self
            .k3s
            .as_mut()
            .context("Failed to initialize cluster manager")?;
        let is_new = k3s.get_status().await == ClusterStatus::NotCreated;
        let outcome = match k3s.start(output_tx.clone()).await {
            Ok(outcome) => outcome,
            Err(e) => {
                if is_new {
                    k3s.report_leftovers(&output_tx).await;
                }
                return Err(e);
            }
        };

        // Bring the shared front router in line with what is actually running.
        // reconcile() first so a crash mid-teardown does not leave the router
        // advertising a cluster that no longer exists.
        if self.config.use_router {
            if let Some(k3s) = &self.k3s {
                if let Err(e) = self.router.reconcile(&k3s.docker, &output_tx).await {
                    tracing::warn!(error = %e, "Router reconcile failed");
                }
                if let Err(e) = self
                    .router
                    .ensure(&k3s.docker, &self.config, &output_tx)
                    .await
                {
                    let failure = format!("Router setup failed: {:#}", e);
                    let _ = output_tx.send(OutputLine::error(failure.clone())).await;
                    self.services.router_failure = Some(failure);
                }
            }
        }

        // Determine if we need to create a deep snapshot after Traefik + hooks
        let needs_deep_snapshot =
            matches!(outcome, k3s::StartOutcome::FreshCreated) && self.config.speedup.use_snapshot;

        // Deploy Traefik (ingress controller) in background for faster cluster availability
        let _ = output_tx
            .send(OutputLine::info(
                "Deploying Traefik ingress in background (cluster is usable now)...",
            ))
            .await;

        let mut traefik_manager = TraefikManager::new(Arc::clone(&self.config));
        let config = Arc::clone(&self.config);
        let socket_path = self.platform.docker_socket_path().await?;
        let tx = output_tx.clone();

        // Spawn background task for Traefik deployment and post-deployment tasks
        self.services.deployment = Some(tokio::spawn(async move {
            // Deploy Traefik. The cluster's DNS comes up in that time too
            let (deployed, _) = tokio::join!(
                traefik_manager.deploy(tx.clone()),
                k3s::wait_for_dns(&config, &tx)
            );
            if let Err(e) = deployed.context("Traefik deployment failed") {
                let _ = tx.send(OutputLine::error(format!("{:#}", e))).await;
                return Err(e);
            }

            // Execute on_services_deployed hooks
            if config.hooks.has_hooks() {
                let hook_executor = HookExecutor::new(
                    config.hooks.clone(),
                    config.pinned_kubeconfig(),
                    config.context_name(),
                );
                if let Err(e) = hook_executor
                    .execute_hooks(HookEvent::OnServicesDeployed, tx.clone())
                    .await
                    .context("Hook execution failed")
                {
                    let _ = tx.send(OutputLine::error(format!("{:#}", e))).await;
                    return Err(e);
                }
            }

            let _ = tx
                .send(OutputLine::success("All services deployed successfully!"))
                .await;

            // Create deep snapshot after all services are deployed
            if needs_deep_snapshot {
                TraefikManager::new(Arc::clone(&config))
                    .settle_for_snapshot()
                    .await;
                match DockerManager::new(socket_path) {
                    Ok(docker) => {
                        let docker_root = docker.get_docker_root_dir().await;
                        let snapshot_image =
                            K3sManager::compute_snapshot_image_name(&config, &docker_root);

                        if let Err(e) = K3sManager::create_deep_snapshot(
                            &config.container_name,
                            &docker,
                            &config,
                            &tx,
                        )
                        .await
                        {
                            tracing::warn!(error = %e, "Deep snapshot creation failed");
                            let _ = tx
                                .send(OutputLine::warning(format!(
                                    "Deep snapshot creation failed: {}",
                                    e
                                )))
                                .await;
                        } else {
                            // Execute on_snapshot_created hooks
                            if config.hooks.has_hooks() {
                                let hook_executor = HookExecutor::new(
                                    config.hooks.clone(),
                                    config.pinned_kubeconfig(),
                                    config.context_name(),
                                );
                                if let Err(e) = hook_executor
                                    .execute_hooks(HookEvent::OnSnapshotCreated, tx.clone())
                                    .await
                                {
                                    let _ = tx
                                        .send(OutputLine::warning(format!(
                                            "Hook execution failed: {}",
                                            e
                                        )))
                                        .await;
                                }
                            }

                            if config.speedup.snapshot_auto_cleanup {
                                if let Err(e) = K3sManager::cleanup_old_snapshots_static(
                                    &docker,
                                    &config.snapshot_prefix(),
                                    &config.cluster_name,
                                    &snapshot_image,
                                    &tx,
                                )
                                .await
                                {
                                    tracing::warn!(error = %e, "Snapshot cleanup failed");
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "Failed to create DockerManager for deep snapshot");
                    }
                }
            }

            // A snapshot only speeds up later starts, so failing to take one,
            // or its hooks, is not a failure of this start
            Ok(())
        }));

        let _ = output_tx
            .send(OutputLine::success("Cluster started successfully!"))
            .await;
        Ok(())
    }

    /// Stop the cluster
    pub async fn stop(&mut self, output_tx: mpsc::Sender<OutputLine>) -> Result<()> {
        self.connect().await?;
        if let Some(k3s) = &self.k3s {
            // Drop the router entry first so it stops advertising a backend that
            // is about to disappear; `start` re-registers it. Whatever the
            // config says now: the cluster may have been started with the
            // router and `router.enabled` turned off since.
            if let Err(e) = self
                .router
                .release(&k3s.docker, &self.config, &output_tx)
                .await
            {
                tracing::warn!(error = %e, "Router release failed");
            }
            k3s.stop(output_tx).await?;
            docker_relay::remove_if_idle(&k3s.docker).await;
        }
        Ok(())
    }

    /// Restart the cluster
    pub async fn restart(&mut self, output_tx: mpsc::Sender<OutputLine>) -> Result<()> {
        self.stop(output_tx.clone()).await?;
        self.start(output_tx).await
    }

    /// Delete the cluster and cleanup. `delete_snapshots` also removes the
    /// snapshot images (opt-in: `k3dev destroy --all`).
    pub async fn delete(
        &mut self,
        output_tx: mpsc::Sender<OutputLine>,
        delete_snapshots: bool,
    ) -> Result<()> {
        self.connect().await?;

        // Skip Traefik uninstall - resources live inside k3s container which is being deleted
        // This saves ~2-3 seconds since we don't need to wait for K8s API calls

        // Delete k3s cluster
        if let Some(k3s) = &self.k3s {
            // Must detach the router before k3s::delete removes the network,
            // otherwise `remove_network` fails with "has active endpoints".
            // Also for a cluster whose config has the router turned off: it
            // may have been started while it was on.
            if let Err(e) = self
                .router
                .release(&k3s.docker, &self.config, &output_tx)
                .await
            {
                tracing::warn!(error = %e, "Router release failed");
            }
            k3s.delete(output_tx.clone(), delete_snapshots).await?;
            docker_relay::remove_if_idle(&k3s.docker).await;
        }

        // Note: /etc/hosts is left to the caller, which owns the elevated-write
        // path (the rewrite may need root, and that must not fail the destroy).

        Ok(())
    }

    /// Delete all snapshot images
    pub async fn delete_snapshots(&mut self, output_tx: mpsc::Sender<OutputLine>) -> Result<()> {
        self.connect().await?;
        if let Some(k3s) = &self.k3s {
            k3s.delete_snapshots(&output_tx).await?;
        }
        Ok(())
    }

    /// Get cluster info
    pub async fn info(&mut self, output_tx: mpsc::Sender<OutputLine>) -> Result<()> {
        // Platform info
        let _ = output_tx.send(OutputLine::info("=== Platform ===")).await;
        let _ = output_tx
            .send(OutputLine::info(format!("OS: {}", PlatformInfo::os_name())))
            .await;
        let _ = output_tx
            .send(OutputLine::info(format!("Arch: {:?}", self.platform.arch)))
            .await;

        // Check prerequisites
        let missing = self.platform.get_missing_prerequisites().await;
        if !missing.is_empty() {
            let _ = output_tx
                .send(OutputLine::warning(format!(
                    "Missing: {}",
                    missing.join(", ")
                )))
                .await;
        }

        // K3s info
        self.connect().await?;
        if let Some(k3s) = &mut self.k3s {
            k3s.info(output_tx.clone()).await?;
        }

        // Show ingress hosts
        self.ingress.show_hosts(output_tx).await?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn services(router_failure: Option<&str>, deployment: Result<()>) -> Services {
        Services {
            router_failure: router_failure.map(str::to_string),
            deployment: Some(tokio::spawn(async move { deployment })),
        }
    }

    #[tokio::test]
    async fn services_that_came_up_are_a_success() {
        assert!(services(None, Ok(())).wait().await.is_ok());
        // An action that deploys nothing has nothing to wait for
        assert!(Services::default().wait().await.is_ok());
    }

    #[tokio::test]
    async fn every_service_failure_is_named() {
        let hook = anyhow::anyhow!("Hook 'x' failed").context("Hook execution failed");
        let e = services(Some("Router setup failed\n\nTo fix: ..."), Err(hook))
            .wait()
            .await
            .unwrap_err();
        assert_eq!(
            e.to_string(),
            "Router setup failed; Hook execution failed: Hook 'x' failed"
        );

        let e = services(Some("Router setup failed"), Ok(()))
            .wait()
            .await
            .unwrap_err();
        assert_eq!(e.to_string(), "Router setup failed");
    }

    #[tokio::test]
    async fn a_deployment_that_never_finished_is_a_failure() {
        let deployment = tokio::spawn(std::future::pending::<Result<()>>());
        deployment.abort();
        let services = Services {
            router_failure: None,
            deployment: Some(deployment),
        };
        assert!(services.wait().await.is_err());
    }
}
