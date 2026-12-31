use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;
use tokio::fs;
use tokio::sync::mpsc;

use super::config::{ClusterConfig, NODEPORT_HTTP, NODEPORT_HTTPS};
use super::docker::{name_port_settings, ContainerRunConfig, DockerManager, PortMapping};
use super::platform::PlatformInfo;
use crate::ui::components::OutputLine;

/// Name of the shared front-router container
pub const ROUTER_CONTAINER: &str = "k3dev-router";

/// Where the router reads its file-provider config from, inside the container
const DYNAMIC_DIR_IN_CONTAINER: &str = "/etc/traefik/dynamic";

/// Router entrypoint ports inside the router container. The host-side ports are
/// per-cluster config (`http_port` / `https_port`); these are fixed.
const ENTRYPOINT_HTTP: u16 = 80;
const ENTRYPOINT_HTTPS: u16 = 443;

/// Shared front-router: one Traefik container owning host :80/:443 that fans out
/// to every running cluster by Host header (HTTP) and SNI (HTTPS).
///
/// Each cluster contributes one file in a watched dynamic-config directory, so
/// clusters can start and stop independently without restarting the router.
///
/// The files are kept in k3dev's state directory and copied into the router's
/// own filesystem. A bind mount would not do: Traefik re-reads the directory
/// only on file events, and where Docker runs in a VM the mount is a network
/// filesystem that may carry none, or not be shared with the VM at all.
pub struct RouterManager {
    image: String,
}

impl RouterManager {
    pub fn new(image: String) -> Self {
        Self { image }
    }

    /// Host directory with the config files the router is meant to have
    fn dynamic_dir() -> PathBuf {
        ClusterConfig::state_dir().join("router").join("dynamic")
    }

    fn config_path(cluster_name: &str) -> PathBuf {
        Self::dynamic_dir().join(format!("{}.yml", cluster_name))
    }

    /// Cluster names that currently have a dynamic config file, as far as
    /// they are clusters of the daemon `docker` talks to.
    ///
    /// The state directory is one for every daemon this user works with, and
    /// each daemon has a router of its own. A cluster of another daemon is not
    /// running on this one, and is not stale for that.
    async fn configured_clusters(docker: &DockerManager) -> Vec<String> {
        let daemon = docker.daemon_id().await;
        let mut clusters = Vec::new();
        let Ok(mut entries) = fs::read_dir(Self::dynamic_dir()).await else {
            return clusters;
        };

        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("yml") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let content = fs::read_to_string(&path).await.unwrap_or_default();
            if is_of_daemon(&content, daemon.as_deref()) {
                clusters.push(stem.to_string());
            }
        }

        clusters
    }

    /// Register a cluster with the router and make sure the router is up
    pub async fn ensure(
        &self,
        docker: &DockerManager,
        config: &ClusterConfig,
        output_tx: &mpsc::Sender<OutputLine>,
    ) -> Result<()> {
        let dir = Self::dynamic_dir();
        fs::create_dir_all(&dir)
            .await
            .with_context(|| format!("Failed to create router config dir {}", dir.display()))?;

        let path = Self::config_path(&config.cluster_name);
        let daemon = docker.daemon_id().await;
        fs::write(
            &path,
            with_daemon(daemon.as_deref(), &dynamic_config_yaml(config)),
        )
        .await
        .with_context(|| format!("Failed to write router config {}", path.display()))?;

        if self.ensure_container(docker, config, output_tx).await? {
            Self::push_all(docker).await?;
            Self::attach_all(docker).await;
        } else {
            Self::push_config(docker, &config.cluster_name).await?;
        }

        docker
            .connect_network(&config.network_name, ROUTER_CONTAINER)
            .await
            .with_context(|| {
                format!("Failed to attach router to network {}", config.network_name)
            })?;

        // An existing router keeps the ports it was created with
        let http = docker.published_host_port(ROUTER_CONTAINER, ENTRYPOINT_HTTP);
        let https = docker.published_host_port(ROUTER_CONTAINER, ENTRYPOINT_HTTPS);
        let ports = [
            http.await.unwrap_or(config.http_port),
            https.await.unwrap_or(config.https_port),
        ];
        let check = Self::check_ports(docker, config, ports, Duration::from_secs(10)).await;
        if let Some(conflict) = check.conflict() {
            anyhow::bail!(
                "{}, so k3dev does not serve {} there.\n\nTo fix:\n\
                 - Stop the other program. If no process listens on the port, look for another \
                 Kubernetes on this machine: some publish ports with packet filter rules only\n\
                 - Or stop every k3dev cluster, set `infrastructure.http_port` and \
                 `infrastructure.https_port` to free ports, and start again",
                conflict,
                config.domain
            );
        }
        let line = if check.unconfirmed.is_empty() {
            OutputLine::success(format!(
                "Router serving {} on ports {}/{}",
                config.domain, ports[0], ports[1]
            ))
        } else {
            OutputLine::warning(format!(
                "The router is up, but requests from this machine to {} could not be confirmed \
                 to reach it",
                join_ports(&check.unconfirmed)
            ))
        };
        let _ = output_tx.send(line).await;

        Ok(())
    }

    /// Copy a cluster's config file into the running router
    async fn push_config(docker: &DockerManager, cluster: &str) -> Result<()> {
        let path = Self::config_path(cluster);
        let content = match fs::read_to_string(&path).await {
            Ok(content) => content,
            // Released by another k3dev process in the meantime
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("Failed to read router config {}", path.display()))
            }
        };
        docker
            .exec_in_container(
                ROUTER_CONTAINER,
                &[
                    "/bin/sh",
                    "-c",
                    PUSH_SCRIPT,
                    "sh",
                    &path_in_container(cluster),
                    content.trim_end(),
                ],
            )
            .await
            .with_context(|| format!("Failed to pass the router its config for {}", cluster))?;
        Ok(())
    }

    /// Give a router that has just come up the config of every cluster, and
    /// drop what it kept of clusters released while it was down
    async fn push_all(docker: &DockerManager) -> Result<()> {
        let list = format!("mkdir -p {0} && ls {0}", DYNAMIC_DIR_IN_CONTAINER);
        let present = docker
            .exec_in_container(ROUTER_CONTAINER, &["/bin/sh", "-c", &list])
            .await
            .context("Failed to list the router's config")?;
        // Read after the listing: a cluster another process has just added to
        // the router is among them, since its file here is written first
        let configured = Self::configured_clusters(docker).await;

        for cluster in present
            .lines()
            .filter_map(|f| f.trim().strip_suffix(".yml"))
        {
            if !configured.iter().any(|c| c == cluster) {
                Self::drop_config(docker, cluster).await?;
            }
        }
        for cluster in &configured {
            Self::push_config(docker, cluster).await?;
        }
        Ok(())
    }

    /// Attach a router that has just come up to the network of every cluster
    /// it has a config for. A router that was only stopped has kept them; one
    /// created anew, in place of a router that could not go on, has none.
    async fn attach_all(docker: &DockerManager) {
        for cluster in Self::configured_clusters(docker).await {
            let network = format!("{}-net", cluster);
            // Not there for a cluster that is stopped, or one starting right
            // now, which attaches the router itself
            if let Err(e) = docker.connect_network(&network, ROUTER_CONTAINER).await {
                tracing::debug!("Router not attached to {}: {:#}", network, e);
            }
        }
    }

    /// Whether the existing router was created on a network that is gone.
    ///
    /// Docker looks that network up whenever such a container is started or
    /// attached to another network, and refuses both without it. Routers from
    /// before this check were created on the network of the cluster that
    /// started first, which goes away with that cluster.
    async fn lost_home_network(docker: &DockerManager) -> bool {
        match docker.inspect_network_mode(ROUTER_CONTAINER).await {
            Ok(Some(mode)) if !is_builtin_network_mode(&mode) => {
                !docker.network_exists(&mode).await
            }
            _ => false,
        }
    }

    /// Delete a cluster's config file inside the running router
    async fn drop_config(docker: &DockerManager, cluster: &str) -> Result<()> {
        docker
            .exec_in_container(ROUTER_CONTAINER, &["rm", "-f", &path_in_container(cluster)])
            .await
            .with_context(|| format!("Failed to remove {} from the router", cluster))?;
        Ok(())
    }

    /// Create the router container, or start it if it exists but is stopped.
    /// Returns whether this call brought it up.
    async fn ensure_container(
        &self,
        docker: &DockerManager,
        config: &ClusterConfig,
        output_tx: &mpsc::Sender<OutputLine>,
    ) -> Result<bool> {
        let mut exists = docker.container_exists(ROUTER_CONTAINER).await;
        if exists && Self::lost_home_network(docker).await {
            let _ = output_tx
                .send(OutputLine::info(
                    "Recreating the shared router: the network it was created on is gone",
                ))
                .await;
            docker
                .remove_container(ROUTER_CONTAINER, true)
                .await
                .context("Failed to remove the router container")?;
            exists = false;
        }
        if exists {
            let stopped = !docker.container_running(ROUTER_CONTAINER).await;
            if stopped {
                let _ = output_tx
                    .send(OutputLine::info("Starting shared router..."))
                    .await;
                docker
                    .start_container(ROUTER_CONTAINER)
                    .await
                    .context("Failed to start router container")?;
            }
            // The router is shared, so its host ports are whichever cluster
            // created it. A later cluster asking for different ones is not
            // served on them — say so instead of failing silently.
            Self::warn_on_port_mismatch(docker, config, output_tx).await;
            return Ok(stopped);
        }

        if !docker.image_exists(&self.image).await {
            let _ = output_tx
                .send(OutputLine::info(format!(
                    "Pulling router image {}...",
                    self.image
                )))
                .await;
            docker
                .pull_image(&self.image)
                .await
                .with_context(|| format!("Failed to pull router image {}", self.image))?;
        }

        let _ = output_tx
            .send(OutputLine::info("Creating shared router..."))
            .await;

        let mut labels = HashMap::new();
        labels.insert("k3dev.role".to_string(), "router".to_string());

        let run_config = ContainerRunConfig {
            name: ROUTER_CONTAINER.to_string(),
            hostname: Some(ROUTER_CONTAINER.to_string()),
            image: self.image.clone(),
            detach: true,
            privileged: false,
            ports: vec![
                PortMapping::new(config.http_port, ENTRYPOINT_HTTP),
                PortMapping::new(config.https_port, ENTRYPOINT_HTTPS),
            ],
            volumes: Vec::new(),
            env: Vec::new(),
            // Docker's default network, which is always there. The network of
            // the cluster that happens to start first would not do: Docker
            // refuses to start the container, or attach it to another network,
            // once the one it was created on is removed.
            network: None,
            cgroupns_host: false,
            pid_host: false,
            entrypoint: Some(String::new()),
            command: Some(router_command()),
            security_opt: Vec::new(),
            labels,
            auto_remove: false,
            cgroup_parent: None,
        };

        if let Err(e) = docker.run_container(&run_config).await {
            // Two clusters starting at once both find no router and both try to
            // create it; the loser gets a name conflict. The router is shared,
            // so the winner's container is exactly what this call wanted. Docker
            // reserves the name before the winner's container can be inspected,
            // so on a conflict wait for it instead of checking once.
            let created = if is_name_conflict(&e) {
                Self::wait_for_concurrent_router(docker).await
            } else {
                docker.container_exists(ROUTER_CONTAINER).await
            };
            if !created {
                let e = name_port_settings(e, |port| config.router_port_settings(port));
                return Err(e).context("Failed to create router container");
            }
            tracing::debug!("Router already created concurrently: {:#}", e);
            if !docker.container_running(ROUTER_CONTAINER).await {
                docker
                    .start_container(ROUTER_CONTAINER)
                    .await
                    .context("Failed to start router container")?;
            }
        }

        Ok(true)
    }

    /// Wait for a router that another k3dev process is creating to come up.
    /// Returns whether it exists by the deadline; it may still be stopped.
    async fn wait_for_concurrent_router(docker: &DockerManager) -> bool {
        for _ in 0..50 {
            if docker.container_running(ROUTER_CONTAINER).await {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        docker.container_exists(ROUTER_CONTAINER).await
    }

    /// Report ports this cluster asked for that the existing router does not own
    async fn warn_on_port_mismatch(
        docker: &DockerManager,
        config: &ClusterConfig,
        output_tx: &mpsc::Sender<OutputLine>,
    ) {
        for (wanted, entrypoint, scheme) in [
            (config.http_port, ENTRYPOINT_HTTP, "HTTP"),
            (config.https_port, ENTRYPOINT_HTTPS, "HTTPS"),
        ] {
            let actual = docker
                .published_host_port(ROUTER_CONTAINER, entrypoint)
                .await;
            if let Some(actual) = actual {
                if actual != wanted {
                    let _ = output_tx
                        .send(OutputLine::warning(port_mismatch(scheme, actual, wanted)))
                        .await;
                }
            }
        }
    }

    /// Unregister a cluster from the router.
    ///
    /// Must run *before* the caller removes the cluster network: while the
    /// router still holds an endpoint on it, `remove_network` fails with
    /// "has active endpoints".
    pub async fn release(
        &self,
        docker: &DockerManager,
        config: &ClusterConfig,
        output_tx: &mpsc::Sender<OutputLine>,
    ) -> Result<()> {
        self.forget_cluster(docker, &config.cluster_name, &config.network_name)
            .await;
        self.remove_if_idle(docker, output_tx).await;
        Ok(())
    }

    /// Drop router state for clusters whose server container is gone.
    ///
    /// Runs on startup so a crash mid-teardown does not leave the router
    /// advertising dead clusters. Never creates anything.
    pub async fn reconcile(
        &self,
        docker: &DockerManager,
        output_tx: &mpsc::Sender<OutputLine>,
    ) -> Result<()> {
        // Not knowing which clusters run is not the same as none running:
        // every route would go, and the router with them.
        let running = match docker.running_cluster_servers().await {
            Ok(running) => running,
            Err(e) => {
                tracing::warn!("Router state left as it is: {:#}", e);
                return Ok(());
            }
        };

        for cluster in Self::configured_clusters(docker).await {
            if running.contains(&cluster) {
                continue;
            }

            let network = format!("{}-net", cluster);
            self.forget_cluster(docker, &cluster, &network).await;
            let _ = output_tx
                .send(OutputLine::warning(format!(
                    "Router: dropped stale route for cluster '{}'",
                    cluster
                )))
                .await;
        }

        self.remove_if_idle(docker, output_tx).await;
        Ok(())
    }

    /// Remove a cluster's dynamic config and detach the router from its network
    async fn forget_cluster(&self, docker: &DockerManager, cluster: &str, network: &str) {
        // A stopped router catches up when it is started again. In a running
        // one first: with the directory bind-mounted, as in a router created
        // before it was copied, only a deletion inside raises an event.
        if docker.container_running(ROUTER_CONTAINER).await {
            if let Err(e) = Self::drop_config(docker, cluster).await {
                tracing::warn!("{:#}", e);
            }
        }
        let path = Self::config_path(cluster);
        if let Err(e) = fs::remove_file(&path).await {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("Failed to remove {}: {}", path.display(), e);
            }
        }

        // Best effort: the network may already be gone, which is not an error here
        if let Err(e) = docker.disconnect_network(network, ROUTER_CONTAINER).await {
            tracing::debug!("Router detach from {} failed: {}", network, e);
        }
    }

    /// Tear the router down once no cluster routes remain
    async fn remove_if_idle(&self, docker: &DockerManager, output_tx: &mpsc::Sender<OutputLine>) {
        if !Self::configured_clusters(docker).await.is_empty() {
            return;
        }
        if !docker.container_exists(ROUTER_CONTAINER).await {
            return;
        }

        match docker.remove_container(ROUTER_CONTAINER, true).await {
            Ok(()) => {
                let _ = output_tx
                    .send(OutputLine::info("Removed shared router (no clusters left)"))
                    .await;
            }
            Err(e) => {
                let _ = output_tx
                    .send(OutputLine::warning(format!(
                        "Failed to remove router container: {}",
                        e
                    )))
                    .await;
            }
        }
    }

    /// Whether the router container is currently running
    pub async fn is_healthy(&self, docker: &DockerManager) -> bool {
        docker.container_running(ROUTER_CONTAINER).await
    }

    /// Whether the shared router is what publishes `host_port`.
    ///
    /// In router mode the cluster container deliberately does not publish
    /// HTTP/HTTPS, so "port already bound" on those is the expected state
    /// rather than a conflict — as long as it is the router holding them.
    pub async fn owns_host_port(&self, docker: &DockerManager, host_port: u16) -> bool {
        for entrypoint in [ENTRYPOINT_HTTP, ENTRYPOINT_HTTPS] {
            if docker
                .published_host_port(ROUTER_CONTAINER, entrypoint)
                .await
                == Some(host_port)
            {
                return true;
            }
        }
        false
    }

    /// Find out whether requests from this machine to the router's HTTP and
    /// HTTPS host ports end at the router.
    ///
    /// Publishing a port proves nothing: another program can redirect it with
    /// packet filter rules, without a socket that Docker's bind would collide
    /// with. So this asks for the marker route of the cluster's config, the way
    /// a browser here would connect. A missing marker is only held against
    /// another program once the router itself, asked from inside its container,
    /// has it: until then the router may still be starting, or run without the
    /// route. Waits up to `patience` for a clear answer.
    pub async fn check_ports(
        docker: &DockerManager,
        config: &ClusterConfig,
        ports: [u16; 2],
        patience: Duration,
    ) -> PortCheck {
        let unconfirmed = || PortCheck {
            unconfirmed: ports.to_vec(),
            ..Default::default()
        };
        // Every request has to be a new connection: packet filter rules are
        // only consulted for those. A proxy would answer in the router's place.
        // The certificate is Traefik's self-signed one; the marker is what
        // identifies the router, and the request carries nothing secret.
        let client = match reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .http1_only()
            .pool_max_idle_per_host(0)
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .redirect(reqwest::redirect::Policy::none())
            .build()
        {
            Ok(client) => client,
            Err(e) => {
                tracing::warn!("No HTTP client to check the router with: {}", e);
                return unconfirmed();
            }
        };

        let cluster = &config.cluster_name;
        let deadline = tokio::time::Instant::now() + patience;
        let mut interval = Duration::from_millis(50);
        let mut router_ready = false;
        loop {
            let (http, https) = tokio::join!(
                ask_port(&client, "http", ports[0], cluster),
                ask_port(&client, "https", ports[1], cluster),
            );
            let answers = [(ports[0], http), (ports[1], https)];
            if answers.iter().all(|(_, a)| *a == Answer::Router) {
                return PortCheck::default();
            }
            // Before and after the answers, so that a config reload in between
            // does not pass for another program
            let was_ready = router_ready;
            router_ready = Self::has_marker_route(docker, cluster).await;
            let conclusive = was_ready && router_ready;
            if conclusive && answers.iter().any(|(_, a)| *a == Answer::Other) {
                return PortCheck::judge(&answers);
            }
            if tokio::time::Instant::now() >= deadline {
                return if conclusive {
                    PortCheck::judge(&answers)
                } else {
                    unconfirmed()
                };
            }
            tokio::time::sleep(interval).await;
            interval = (interval * 2).min(Duration::from_millis(500));
        }
    }

    /// Whether the router answers for a cluster when asked inside its container
    async fn has_marker_route(docker: &DockerManager, cluster: &str) -> bool {
        // BusyBox wget keeps the headers of an error status to itself
        let request = format!(
            "printf 'GET / HTTP/1.0\\r\\nHost: {}\\r\\n\\r\\n' | nc 127.0.0.1 {}",
            marker_host(cluster),
            ENTRYPOINT_HTTP
        );
        let command = ["sh", "-c", &request];
        let ask = docker.exec_in_container(ROUTER_CONTAINER, &command);
        match tokio::time::timeout(Duration::from_secs(2), ask).await {
            Ok(Ok(response)) => response.to_lowercase().contains(MARKER_HEADER),
            _ => false,
        }
    }
}

/// Writes `$2` to the file `$1`, unless it is there already: emptying the file
/// first would take the cluster's routes down for a moment. The `touch` still
/// raises an event, for a router created with the directory bind-mounted.
const PUSH_SCRIPT: &str = r#"mkdir -p "${1%/*}" &&
if [ "$(cat "$1" 2>/dev/null)" = "$2" ]; then touch "$1"; else printf '%s\n' "$2" > "$1"; fi"#;

fn path_in_container(cluster: &str) -> String {
    format!("{}/{}.yml", DYNAMIC_DIR_IN_CONTAINER, cluster)
}

/// Traefik gives up on the file provider if the directory does not exist.
///
/// The router starts without any config and gets it right after, and Traefik
/// holds a config change back for its throttle duration when one was applied
/// just before; by default that is long enough to notice on every new router.
///
/// By default Traefik also asks its vendor for newer versions. Nothing acts on
/// the answer: the router runs the image that is configured.
fn router_command() -> Vec<String> {
    vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        format!(
            "mkdir -p {dir} && exec traefik --global.checknewversion=false \
             --providers.file.directory={dir} \
             --providers.file.watch=true --providers.providersThrottleDuration=100ms \
             --entrypoints.web.address=:{ENTRYPOINT_HTTP} \
             --entrypoints.websecure.address=:{ENTRYPOINT_HTTPS}",
            dir = DYNAMIC_DIR_IN_CONTAINER,
        ),
    ]
}

/// Escape a domain for use inside a Go regexp — only dots matter for hostnames
fn escape_domain(domain: &str) -> String {
    domain.replace('.', "\\.")
}

/// Build the Traefik file-provider dynamic config for one cluster.
///
/// HTTP is routed normally, HTTPS is a TCP router with TLS passthrough so each
/// cluster's own Traefik keeps terminating TLS with its own certificate.
/// Traefik v3 cannot express wildcards in `Host()`, hence the regexp form for
/// subdomains plus a literal match for the apex. Rules are single-quoted YAML
/// scalars so the regexp backslashes survive verbatim.
pub(crate) fn dynamic_config_yaml(config: &ClusterConfig) -> String {
    let name = &config.cluster_name;
    let domain = &config.domain;
    let pattern = format!("^.+\\.{}$", escape_domain(domain));
    let backend = &config.container_name;

    format!(
        r#"# Managed by k3dev - cluster '{name}'
http:
  routers:
    {name}:
      rule: 'HostRegexp(`{pattern}`) || Host(`{domain}`)'
      entryPoints:
        - web
      service: {name}
    # Lets k3dev recognize this router's answers
    {name}-marker:
      rule: 'Host(`{marker_host}`)'
      entryPoints:
        - web
      middlewares:
        - {name}-marker
      service: noop@internal
    {name}-marker-tls:
      rule: 'Host(`{marker_host}`)'
      entryPoints:
        - websecure
      middlewares:
        - {name}-marker
      service: noop@internal
      tls: {{}}
  middlewares:
    {name}-marker:
      headers:
        customResponseHeaders:
          {marker_header}: '{name}'
  services:
    {name}:
      loadBalancer:
        servers:
          - url: 'http://{backend}:{http_port}'
tcp:
  routers:
    {name}:
      rule: 'HostSNIRegexp(`{pattern}`) || HostSNI(`{domain}`)'
      entryPoints:
        - websecure
      service: {name}
      tls:
        passthrough: true
  services:
    {name}:
      loadBalancer:
        servers:
          - address: '{backend}:{https_port}'
"#,
        name = name,
        domain = domain,
        pattern = pattern,
        backend = backend,
        marker_host = marker_host(name),
        marker_header = MARKER_HEADER,
        http_port = NODEPORT_HTTP,
        https_port = NODEPORT_HTTPS,
    )
}

fn port_mismatch(scheme: &str, actual: u16, wanted: u16) -> String {
    format!(
        "Router already listens on {} port {}, not {} — recreate it (stop every cluster) to \
         change {} ports",
        scheme, actual, wanted, scheme
    )
}

/// Response header that only the router sends, on its marker routes. Carries the
/// name of the cluster whose config the route is from.
const MARKER_HEADER: &str = "x-k3dev-router";

/// Host name of a cluster's marker route; `.invalid` never belongs to anyone
fn marker_host(cluster_name: &str) -> String {
    format!("{}.k3dev-router.invalid", cluster_name)
}

/// What a request for the marker route got
#[derive(Debug, Clone, Copy, PartialEq)]
enum Answer {
    Router,
    /// A response without the marker
    Other,
    Nothing,
}

impl Answer {
    fn classify(marker: Option<&str>, cluster: &str) -> Self {
        if marker == Some(cluster) {
            Answer::Router
        } else {
            Answer::Other
        }
    }
}

/// Request a cluster's marker route on a host port
async fn ask_port(client: &reqwest::Client, scheme: &str, port: u16, cluster: &str) -> Answer {
    let host = PlatformInfo::docker_remote_host().unwrap_or("127.0.0.1");
    let request = client
        .get(format!("{}://{}:{}/", scheme, host, port))
        .header(reqwest::header::HOST, marker_host(cluster));
    match request.send().await {
        Ok(response) => {
            let marker = response.headers().get(MARKER_HEADER);
            Answer::classify(marker.and_then(|value| value.to_str().ok()), cluster)
        }
        Err(e) => {
            tracing::debug!("No answer on router port {}: {}", port, e);
            Answer::Nothing
        }
    }
}

/// The router's host ports on which requests did not end at the router
#[derive(Debug, Default, PartialEq)]
pub struct PortCheck {
    /// Something else answers
    taken: Vec<u16>,
    /// No usable answer, or the router itself does not have the marker route
    unconfirmed: Vec<u16>,
}

impl PortCheck {
    /// Sort the answers of a router that is known to have the marker route
    fn judge(answers: &[(u16, Answer)]) -> Self {
        let mut check = Self::default();
        for (port, answer) in answers {
            match answer {
                Answer::Router => {}
                Answer::Other => check.taken.push(*port),
                Answer::Nothing => check.unconfirmed.push(*port),
            }
        }
        check
    }

    /// Say which ports something else answers on, if any
    pub fn conflict(&self) -> Option<String> {
        (!self.taken.is_empty()).then(|| {
            format!(
                "another program, not {}, answers on {}",
                ROUTER_CONTAINER,
                join_ports(&self.taken)
            )
        })
    }
}

fn join_ports(ports: &[u16]) -> String {
    let ports: Vec<String> = ports.iter().map(|port| format!("port {}", port)).collect();
    ports.join(" and ")
}

/// Docker's 409: the container name is already taken
/// Network modes that name no network a cluster could take away with it
fn is_builtin_network_mode(mode: &str) -> bool {
    matches!(mode, "" | "default" | "bridge" | "host" | "none") || mode.starts_with("container:")
}

fn is_name_conflict(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<bollard::errors::Error>(),
        Some(bollard::errors::Error::DockerResponseServerError {
            status_code: 409,
            ..
        })
    )
}

/// Marks a config file with the Docker daemon its cluster runs on
const DAEMON_MARK: &str = "# k3dev-docker-daemon: ";

/// `yaml` as a config file of a cluster of `daemon`
fn with_daemon(daemon: Option<&str>, yaml: &str) -> String {
    match daemon {
        Some(daemon) => format!("{}{}\n{}", DAEMON_MARK, daemon, yaml),
        None => yaml.to_string(),
    }
}

/// Whether a config file is of a cluster of `daemon`. One that does not say,
/// written before files did, counts as such; so does every file while the
/// daemon does not say which one it is.
fn is_of_daemon(content: &str, daemon: Option<&str>) -> bool {
    let marked = content
        .lines()
        .next()
        .and_then(|line| line.strip_prefix(DAEMON_MARK));
    match (marked, daemon) {
        (Some(marked), Some(daemon)) => marked.trim() == daemon,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_config_file_belongs_to_the_daemon_it_names() {
        let ours = with_daemon(Some("AAAA"), "http: {}\n");
        assert!(ours.ends_with("http: {}\n"));
        assert!(is_of_daemon(&ours, Some("AAAA")));
        assert!(!is_of_daemon(&ours, Some("BBBB")));
        // Nothing to go by on one side or the other
        assert!(is_of_daemon(&ours, None));
        assert!(is_of_daemon("http: {}\n", Some("AAAA")));
        assert_eq!(with_daemon(None, "http: {}\n"), "http: {}\n");
    }

    /// The router is recreated when the network it was created on is gone;
    /// only a network a cluster owns can go
    #[test]
    fn only_a_named_network_can_be_lost() {
        for mode in ["", "default", "bridge", "host", "none", "container:abc"] {
            assert!(is_builtin_network_mode(mode), "{}", mode);
        }
        for mode in ["one-net", "bridge2", "k3dev-net"] {
            assert!(!is_builtin_network_mode(mode), "{}", mode);
        }
    }

    fn docker_error(status_code: u16) -> anyhow::Error {
        anyhow::Error::new(bollard::errors::Error::DockerResponseServerError {
            status_code,
            message: "boom".into(),
        })
        .context("Failed to create container k3dev-router")
    }

    #[test]
    fn a_taken_router_name_is_a_concurrent_create() {
        assert!(is_name_conflict(&docker_error(409)));
        assert!(!is_name_conflict(&docker_error(500)));
        assert!(!is_name_conflict(&anyhow::anyhow!("boom")));
    }

    fn alpha() -> ClusterConfig {
        ClusterConfig {
            cluster_name: "alpha".into(),
            domain: "a.dev".into(),
            container_name: "alpha-server".into(),
            network_name: "alpha-net".into(),
            ..Default::default()
        }
    }

    #[test]
    fn pushing_a_config_creates_keeps_and_replaces_the_file() {
        let dir = std::env::temp_dir().join(format!("k3dev-router-push-{}", std::process::id()));
        let file = dir.join("dynamic").join("alpha.yml");
        let push = |content: &str| {
            let status = std::process::Command::new("/bin/sh")
                .args(["-c", PUSH_SCRIPT, "sh"])
                .arg(&file)
                .arg(content)
                .status()
                .unwrap();
            assert!(status.success());
            std::fs::read_to_string(&file).unwrap()
        };

        let yaml = dynamic_config_yaml(&alpha());
        assert_eq!(push(yaml.trim_end()), yaml);
        assert_eq!(push(yaml.trim_end()), yaml);
        assert_eq!(push("other"), "other\n");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_port_mismatch_warning_is_one_plain_sentence() {
        assert_eq!(
            port_mismatch("HTTP", 80, 8080),
            "Router already listens on HTTP port 80, not 8080 — recreate it (stop every \
             cluster) to change HTTP ports"
        );
    }

    #[test]
    fn dynamic_config_escapes_domain_dots_in_regexes() {
        let yaml = dynamic_config_yaml(&alpha());

        assert!(yaml.contains("HostRegexp(`^.+\\.a\\.dev$`) || Host(`a.dev`)"));
        assert!(yaml.contains("HostSNIRegexp(`^.+\\.a\\.dev$`) || HostSNI(`a.dev`)"));
    }

    #[test]
    fn dynamic_config_points_at_cluster_nodeports() {
        let yaml = dynamic_config_yaml(&alpha());

        assert!(yaml.contains("url: 'http://alpha-server:80'"));
        assert!(yaml.contains("address: 'alpha-server:443'"));
        // HTTPS must stay end-to-end so the cluster's own Traefik terminates TLS
        assert!(yaml.contains("passthrough: true"));
    }

    #[test]
    fn dynamic_config_marks_answers_on_both_entrypoints() {
        let yaml: serde_yml::Value = serde_yml::from_str(&dynamic_config_yaml(&alpha())).unwrap();
        let http = &yaml["http"];

        for (router, entrypoint) in [("alpha-marker", "web"), ("alpha-marker-tls", "websecure")] {
            let router = &http["routers"][router];
            assert_eq!(router["rule"], "Host(`alpha.k3dev-router.invalid`)");
            assert_eq!(router["entryPoints"][0], entrypoint);
            assert_eq!(router["middlewares"][0], "alpha-marker");
        }
        let headers = &http["middlewares"]["alpha-marker"]["headers"]["customResponseHeaders"];
        assert_eq!(headers[MARKER_HEADER], "alpha");
    }

    #[test]
    fn only_the_marker_of_this_cluster_is_the_routers_answer() {
        assert_eq!(Answer::classify(Some("alpha"), "alpha"), Answer::Router);
        // Another Traefik's 404 looks like the router's own, but for the marker
        assert_eq!(Answer::classify(None, "alpha"), Answer::Other);
        assert_eq!(Answer::classify(Some("beta"), "alpha"), Answer::Other);
    }

    #[test]
    fn a_conflict_names_the_ports_that_something_else_answers_on() {
        let judge = |http, https| PortCheck::judge(&[(80, http), (443, https)]);

        assert_eq!(judge(Answer::Router, Answer::Router), PortCheck::default());
        assert_eq!(
            judge(Answer::Other, Answer::Other).conflict().as_deref(),
            Some("another program, not k3dev-router, answers on port 80 and port 443")
        );
        assert_eq!(
            judge(Answer::Router, Answer::Other).conflict().as_deref(),
            Some("another program, not k3dev-router, answers on port 443")
        );
    }

    /// A firewall or a port forward that is not up yet is no other program
    #[test]
    fn a_silent_port_is_not_a_conflict() {
        let check = PortCheck::judge(&[(80, Answer::Router), (443, Answer::Nothing)]);
        assert_eq!(check.conflict(), None);
        assert_eq!(check.unconfirmed, [443]);
    }
}
