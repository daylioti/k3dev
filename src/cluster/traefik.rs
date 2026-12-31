use anyhow::{anyhow, Result};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::fs;
use tokio::sync::mpsc;
use tokio::time::sleep;

use super::config::{ClusterConfig, NODEPORT_HTTP, NODEPORT_HTTPS};
use super::docker::DockerManager;
use super::kube_ops::{KubeOps, ProbeTiming};
use super::local_ca;
use super::platform::PlatformInfo;
use crate::ui::components::OutputLine;

/// Traefik ingress controller manager
/// Configures K3s built-in Traefik with custom TLS certificates
pub struct TraefikManager {
    config: Arc<ClusterConfig>,
    kube_ops: KubeOps,
}

/// Selects Traefik's pods
const TRAEFIK_PODS: &str = "app.kubernetes.io/name=traefik";

/// The Job in which k3s installs and upgrades the Traefik chart
const CHART_JOB: &str = "helm-install-traefik";

impl TraefikManager {
    pub fn new(config: Arc<ClusterConfig>) -> Self {
        Self {
            kube_ops: KubeOps::for_cluster(&config),
            config,
        }
    }

    /// Configure Traefik ingress controller (K3s built-in)
    pub async fn deploy(&mut self, output_tx: mpsc::Sender<OutputLine>) -> Result<()> {
        let _ = output_tx
            .send(OutputLine::info(
                "Configuring Traefik ingress controller...",
            ))
            .await;

        // Setup TLS certificates
        let ca = self.setup_certificates(&output_tx).await?;

        // Create TLS secret
        self.create_tls_secret(&output_tx).await?;

        // Trust the CA while Traefik comes up: the sudo prompt may wait on the
        // user, and Traefik does not need it.
        let (_, configured) = tokio::join!(local_ca::ensure_trusted(&ca, &output_tx), async {
            // Apply HelmChartConfig to customize K3s built-in Traefik
            self.apply_traefik_config(&output_tx).await?;
            // Wait for Traefik to be ready
            self.wait_for_traefik(&output_tx).await
        });
        configured?;
        self.apply_dashboard_route().await?;
        self.wait_for_dashboard_route().await;

        let _ = output_tx
            .send(OutputLine::success("Traefik configured successfully"))
            .await;
        Ok(())
    }

    /// Make sure this cluster has a current TLS certificate signed by the
    /// k3dev root CA, regenerating whatever is missing, expiring, or no longer
    /// acceptable. Returns the CA.
    async fn setup_certificates(
        &self,
        output_tx: &mpsc::Sender<OutputLine>,
    ) -> Result<local_ca::CertKeyPem> {
        let certs_dir = self.config.certs_dir();
        fs::create_dir_all(&certs_dir).await?;

        let cert_path = certs_dir.join("local-cert.pem");
        let key_path = certs_dir.join("local-key.pem");
        let domain = &self.config.domain;

        let ca = local_ca::ensure_ca(output_tx).await?;

        if key_path.exists() {
            if let Ok(leaf) = fs::read_to_string(&cert_path).await {
                match local_ca::check_leaf(&leaf, &ca.cert, domain, chrono::Utc::now()) {
                    Ok(_) => {
                        let _ = output_tx
                            .send(OutputLine::info("Using existing certificates"))
                            .await;
                        return Ok(ca);
                    }
                    Err(reason) => {
                        let _ = output_tx
                            .send(OutputLine::info(format!(
                                "Regenerating TLS certificate (current one {})",
                                reason
                            )))
                            .await;
                    }
                }
            }
        }

        let _ = output_tx
            .send(OutputLine::info("Generating TLS certificates..."))
            .await;
        let leaf = local_ca::generate_leaf(&ca, domain, chrono::Utc::now())
            .map_err(|e| anyhow!("Failed to generate TLS certificate: {:#}", e))?;
        local_ca::write_private(&key_path, &leaf.key).await?;
        fs::write(&cert_path, &leaf.cert).await?;

        let _ = output_tx
            .send(OutputLine::success("Certificates generated"))
            .await;
        Ok(ca)
    }

    /// Create Kubernetes TLS secret
    async fn create_tls_secret(&mut self, output_tx: &mpsc::Sender<OutputLine>) -> Result<()> {
        let certs_dir = self.config.certs_dir();
        let cert_path = certs_dir.join("local-cert.pem");
        let key_path = certs_dir.join("local-key.pem");

        if !cert_path.exists() || !key_path.exists() {
            let _ = output_tx
                .send(OutputLine::warning(
                    "Certificates not found, skipping TLS secret",
                ))
                .await;
            return Ok(());
        }

        let _ = output_tx
            .send(OutputLine::info("Creating TLS secret..."))
            .await;

        // Read certificate files
        let cert_data = fs::read(&cert_path).await?;
        let key_data = fs::read(&key_path).await?;

        // Create TLS secret using kube API
        self.kube_ops
            .create_tls_secret("traefik-tls", "kube-system", cert_data, key_data)
            .await?;

        Ok(())
    }

    /// Apply HelmChartConfig to customize K3s built-in Traefik
    async fn apply_traefik_config(&mut self, output_tx: &mpsc::Sender<OutputLine>) -> Result<()> {
        let _ = output_tx
            .send(OutputLine::info("Applying Traefik configuration..."))
            .await;

        // HelmChartConfig to customize K3s built-in Traefik.
        // These nodePorts are *in-cluster* and stay 80/443 for every cluster —
        // `http_port`/`https_port` are host-side only, mapped by the router or a
        // direct publish. Conflating them would give a cluster on host 8080 a
        // NodePort of 8080.
        //
        // Nothing here may depend on the cluster. The k3s image ships with this
        // chart installed (see docker/base-snapshot), and any difference makes
        // k3s run the Helm install again.
        //
        // The chart takes the Service's type from its `spec` and ignores a
        // `service.type`. Its default is a LoadBalancer, which would wait for
        // an address forever: ServiceLB is disabled.
        //
        // No check for new Traefik versions: the version comes with k3s.
        let helm_chart_config = format!(
            r#"apiVersion: helm.cattle.io/v1
kind: HelmChartConfig
metadata:
  name: traefik
  namespace: kube-system
spec:
  valuesContent: |-
    global:
      checkNewVersion: false
    ports:
      web:
        nodePort: {http_port}
      websecure:
        nodePort: {https_port}
    service:
      spec:
        type: NodePort
    tlsStore:
      default:
        defaultCertificate:
          secretName: traefik-tls
    providers:
      kubernetesCRD:
        allowExternalNameServices: true
        allowEmptyServices: true
    ingressRoute:
      dashboard:
        enabled: false
"#,
            http_port = NODEPORT_HTTP,
            https_port = NODEPORT_HTTPS,
        );

        // Apply via kube API
        let job_before = self.kube_ops.job_uid(CHART_JOB, "kube-system").await;
        if self.kube_ops.apply_yaml(&helm_chart_config).await? {
            let _ = output_tx
                .send(OutputLine::info(
                    "Waiting for k3s to bring Traefik to this configuration...",
                ))
                .await;
            self.wait_for_chart_upgrade(job_before.ok().flatten()).await;
        }

        Ok(())
    }

    /// Wait for k3s to upgrade the chart to values that have just changed. It
    /// runs the chart's Job again a moment after the change, and the upgrade
    /// puts everything in the Deployment back to what the chart says.
    ///
    /// That includes the readiness probe: set before the upgrade, it would be
    /// undone by it right away, with the pod that had it, and set once more by
    /// the next start, replacing the pod again.
    ///
    /// No error when it takes long: the wait for Traefik comes next.
    async fn wait_for_chart_upgrade(&mut self, job_before: Option<String>) {
        const LIMIT: Duration = Duration::from_secs(90);

        let upgraded = self
            .kube_ops
            .wait_for_job_after(CHART_JOB, "kube-system", job_before.as_deref(), LIMIT)
            .await;
        if !matches!(upgraded, Ok(true)) {
            tracing::warn!("Traefik chart not upgraded yet: {:?}", upgraded);
        }
    }

    /// Publish the Traefik dashboard on this cluster's domain. Not left to the
    /// chart, whose values are the same for every cluster.
    async fn apply_dashboard_route(&mut self) -> Result<()> {
        let route = format!(
            r#"apiVersion: traefik.io/v1alpha1
kind: IngressRoute
metadata:
  name: k3dev-dashboard
  namespace: kube-system
spec:
  entryPoints:
    - websecure
  routes:
    - kind: Rule
      match: "Host(`{domain}`) && (PathPrefix(`/dashboard`) || PathPrefix(`/api`))"
      services:
        - kind: TraefikService
          name: api@internal
"#,
            domain = self.config.traefik_dashboard_domain(),
        );
        self.kube_ops.apply_yaml(&route).await?;
        Ok(())
    }

    /// Give Traefik a moment to take up the dashboard route, asked the way a
    /// browser would ask. It answers before it has read its routes from the
    /// cluster, and until then every host is a 404: the dashboard's, and those
    /// of whatever else the cluster serves.
    ///
    /// Only a moment, and no error after it: the cluster is up either way.
    async fn wait_for_dashboard_route(&self) {
        const LIMIT: Duration = Duration::from_secs(5);

        let domain = self.config.traefik_dashboard_domain();
        let port = self.config.https_port;
        let host = PlatformInfo::docker_remote_host().unwrap_or("127.0.0.1");
        let Ok(address) = tokio::net::lookup_host((host, port))
            .await
            .map(|mut found| found.next())
        else {
            return;
        };
        let Some(address) = address else { return };
        let Ok(client) = reqwest::Client::builder()
            .no_proxy()
            .danger_accept_invalid_certs(true)
            .resolve(&domain, address)
            .connect_timeout(Duration::from_secs(1))
            .timeout(Duration::from_secs(2))
            .redirect(reqwest::redirect::Policy::none())
            .build()
        else {
            return;
        };
        let url = format!("https://{}:{}/dashboard/", domain, port);
        let asked = std::time::Instant::now();
        while asked.elapsed() < LIMIT {
            if let Ok(answer) = client.get(&url).send().await {
                if answer.status() != reqwest::StatusCode::NOT_FOUND {
                    return;
                }
            }
            sleep(Duration::from_millis(100)).await;
        }
        tracing::debug!("The dashboard route was not served within {:?}", LIMIT);
    }

    /// Wait until Traefik answers on the cluster's HTTP port.
    ///
    /// Asked there and not of the API: after a restart, or a start from a
    /// snapshot, the API goes on listing the pods as they were before, ready,
    /// until the kubelet reports again. An answer takes a ready pod and its
    /// route through the Service, which is all the router needs too.
    async fn wait_for_traefik(&mut self, output_tx: &mpsc::Sender<OutputLine>) -> Result<()> {
        let _ = output_tx
            .send(OutputLine::info("Waiting for Traefik to be ready..."))
            .await;

        let docker = DockerManager::from_default_socket()?;
        let timeout = Duration::from_secs(180);
        let start = Instant::now();
        let mut last_progress_report = Instant::now();
        let mut probe = ProbeTiming::NoProbe;
        // An answer is not all after a restart: the kubelet has yet to report
        // the pod that gave it, and reports it as not ready first. See
        // `KubeOps::pod_ready_since`.
        const REPORT_LIMIT: Duration = Duration::from_secs(20);
        let node_started = docker
            .container_started_at(&self.config.container_name)
            .await;
        let mut answered: Option<Instant> = None;

        while start.elapsed() < timeout {
            // In a new cluster the Deployment appears a moment after the API
            if probe == ProbeTiming::NoProbe {
                probe = self.tune_readiness_probe().await;
                if probe == ProbeTiming::Changed {
                    // The pod that answers now is about to be replaced, and
                    // for a moment at the end of that nothing may answer
                    self.wait_for_new_pods().await;
                }
            }
            if self.traefik_answers(&docker).await {
                let reported = match (node_started, answered) {
                    // Not held up by what cannot be told, nor for long
                    (None, _) => true,
                    (_, Some(at)) if at.elapsed() >= REPORT_LIMIT => true,
                    (Some(since), _) => self
                        .kube_ops
                        .pod_ready_since("kube-system", TRAEFIK_PODS, since)
                        .await
                        .unwrap_or(true),
                };
                if reported {
                    return Ok(());
                }
                answered.get_or_insert_with(Instant::now);
            }

            if last_progress_report.elapsed() >= Duration::from_secs(30) {
                let _ = output_tx
                    .send(OutputLine::info(format!(
                        "Still waiting for Traefik... ({}/{}s)",
                        start.elapsed().as_secs(),
                        timeout.as_secs()
                    )))
                    .await;
                last_progress_report = Instant::now();
            }

            sleep(Duration::from_millis(250)).await;
        }

        Err(anyhow!(
            "Traefik did not become ready within {}s",
            timeout.as_secs()
        ))
    }

    /// Have Traefik's readiness probed every second from its start, where
    /// the chart says every ten seconds, after two. Returns whether the
    /// Deployment has that now.
    ///
    /// A kubelet that has just started puts every first probe off by a random
    /// part of its period, so that they do not all come at once. Only a ready
    /// pod gets requests, so with the chart's period a start of the cluster
    /// waited for Traefik up to ten seconds longer than Traefik took.
    ///
    /// Set on the Deployment and not through the chart's values: those have
    /// to stay as the image was built with, see `apply_traefik_config`. The
    /// first time, this replaces the pod with one that has the new probe.
    async fn tune_readiness_probe(&mut self) -> ProbeTiming {
        const PERIOD_SECONDS: i32 = 1;
        // The chart's single failure would now mean one slow second
        const FAILURE_THRESHOLD: i32 = 3;
        match self
            .kube_ops
            .set_readiness_probe_timing(
                "traefik",
                "kube-system",
                "traefik",
                PERIOD_SECONDS,
                FAILURE_THRESHOLD,
            )
            .await
        {
            Ok(done) => done,
            Err(e) => {
                tracing::debug!("Traefik readiness probe not tuned yet: {:#}", e);
                ProbeTiming::NoProbe
            }
        }
    }

    /// Bring Traefik to the state a snapshot should hold: no rollout under
    /// way, and the readiness probe as k3dev sets it.
    ///
    /// Traefik answers as soon as one pod does, which can be in the middle of
    /// a rollout: where the image did not come with k3dev's chart values, the
    /// chart is upgraded to them, and that upgrade also puts the probe back to
    /// the chart's. A snapshot taken then would go through the rest of it, and
    /// the probe change after it, on every start.
    pub async fn settle_for_snapshot(&mut self) {
        self.wait_for_new_pods().await;
        if self.tune_readiness_probe().await == ProbeTiming::Changed {
            self.wait_for_new_pods().await;
        }
    }

    /// Wait for the rollout that a change to the Deployment has started. Its
    /// state is the API's to tell even right after a restart: the pods of the
    /// new revision did not exist before.
    async fn wait_for_new_pods(&mut self) {
        let settled = self
            .kube_ops
            .wait_for_rollout("traefik", "kube-system", Duration::from_secs(90))
            .await;
        if !matches!(settled, Ok(true)) {
            tracing::warn!("Traefik rollout not finished: {:?}", settled);
        }
    }

    /// Whether anything answers HTTP on the NodePorts the router forwards to.
    /// A 404 will do: that is Traefik without a route for the request, which
    /// is also what it has to say to plain HTTP on its HTTPS port.
    ///
    /// Runs inside the cluster's container, whose address the host cannot
    /// always reach, and which publishes no HTTP port when there is a router.
    async fn traefik_answers(&self, docker: &DockerManager) -> bool {
        let request = format!(
            "for port in {} {}; do \
               wget -S -T 1 -Y off -O /dev/null http://{}:$port/ 2>&1 | grep -q HTTP/ || exit 1; \
             done",
            NODEPORT_HTTP, NODEPORT_HTTPS, self.config.container_name
        );
        let command = ["sh", "-c", &request];
        let exec = docker.exec_in_container(&self.config.container_name, &command);
        matches!(
            tokio::time::timeout(Duration::from_secs(5), exec).await,
            Ok(Ok(_))
        )
    }
}
