//! Docker container and network management
//!
//! This module provides Docker operations for k3dev:
//! - Container lifecycle (create, start, stop, remove)
//! - Network and volume management
//! - Image operations (pull, commit, remove)
//! - Command execution in containers

#![allow(deprecated)]

pub(crate) mod pull_progress;
mod stats;
mod subnet;
mod volumes;

pub use pull_progress::{ContainerPullProgress, PullPhase};
pub use stats::ContainerStats;

use anyhow::{anyhow, Context, Result};
use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
use bollard::models::{
    ContainerConfig, ContainerCreateBody, ContainerSummary, ContainerSummaryStateEnum, HostConfig,
    HostConfigCgroupnsModeEnum, Mount, MountBindOptions, MountBindOptionsPropagationEnum,
    MountType, NetworkConnectRequest, NetworkCreateRequest, NetworkDisconnectRequest, PortBinding,
    PortMap, SystemInfo, SystemInfoCgroupDriverEnum, SystemVersion, VolumeCreateRequest,
};
use bollard::query_parameters::{
    CommitContainerOptions, CreateContainerOptions, CreateImageOptions, InspectContainerOptions,
    InspectImageOptions, InspectNetworkOptions, ListContainersOptions, ListImagesOptions,
    LogsOptions, RemoveContainerOptions, RemoveImageOptions, RemoveVolumeOptions,
    StartContainerOptions, StopContainerOptions,
};
use bollard::ClientVersion;
use bollard::Docker;
use futures_util::StreamExt;
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::docker_relay::{self, RAW_DOCKER_SOCK};
use super::platform::PlatformInfo;

/// The way out for the user of an engine that no setting makes usable
const USE_ROOTFUL_DOCKER: &str = "\
Use Docker Engine running as a system service, with the 'cgroupfs' cgroup
driver, or Docker Desktop. If it is installed already, point k3dev at its
socket, for example:

  export DOCKER_HOST=unix:///var/run/docker.sock

To install it: https://docs.docker.com/engine/install/";

/// Docker container and network management
pub struct DockerManager {
    socket_path: PathBuf,
    pub(crate) client: Docker,
    /// CPU count of the daemon's machine, looked up on first use
    daemon_cpus: tokio::sync::OnceCell<f64>,
    /// Answer of `runs_in_vm`, looked up on first use
    in_vm: tokio::sync::OnceCell<bool>,
}

impl DockerManager {
    pub fn new(socket_path: PathBuf) -> Result<Self> {
        let client = Self::connect(&socket_path)?;

        Ok(Self {
            socket_path,
            client,
            daemon_cpus: tokio::sync::OnceCell::new(),
            in_vm: tokio::sync::OnceCell::new(),
        })
    }

    /// Build a DockerManager using the auto-detected host socket path.
    pub fn from_default_socket() -> Result<Self> {
        Self::new(crate::cluster::PlatformInfo::find_docker_socket_sync()?)
    }

    /// Build a DockerManager for a relay on a loopback port of this machine
    pub(crate) fn from_relay_port(port: u16) -> Result<Self> {
        let url = format!("tcp://127.0.0.1:{}", port);
        let client = Docker::connect_with_host(&url)
            .with_context(|| format!("Failed to connect to Docker at {}", url))?;

        Ok(Self {
            socket_path: PathBuf::new(),
            client,
            daemon_cpus: tokio::sync::OnceCell::new(),
            in_vm: tokio::sync::OnceCell::new(),
        })
    }

    /// Connect to Docker using the resolved socket path, or the URL of a
    /// TCP/remote endpoint. A socket that doesn't exist is an error: whatever
    /// else could be tried is another daemon.
    fn connect(socket_path: &Path) -> Result<Docker> {
        // The path is a placeholder then, and may still be that of another,
        // local daemon.
        if let Some(url) = crate::cluster::platform::docker_network_endpoint() {
            return Docker::connect_with_host(&url)
                .with_context(|| format!("Failed to connect to Docker at {}", url));
        }

        // `connect_with_host` leaves requests unversioned, so the daemon answers
        // at its own API version until `negotiate_api_version` pins one. An
        // explicit version is sent as a `/vX.Y` path prefix, which every daemon
        // older than that version rejects.
        let uri = format!("unix://{}", socket_path.display());
        Docker::connect_with_host(&uri).with_context(|| {
            format!(
                "Failed to connect to Docker socket at {}. Check DOCKER_HOST or that Docker is running",
                socket_path.display()
            )
        })
    }

    /// Negotiate Docker API version with the server.
    /// This ensures compatibility with older Docker versions that reject newer API requests.
    /// Should be called once after construction when async context is available.
    pub async fn negotiate_api_version(&mut self) -> Result<()> {
        let old_client = std::mem::replace(
            &mut self.client,
            Self::connect(&self.socket_path)
                .context("Failed to reconnect to Docker for version negotiation")?,
        );
        self.client = old_client
            .negotiate_version()
            .await
            .context("Failed to negotiate Docker API version")?;
        Ok(())
    }

    /// Check if the Docker daemon's architecture matches the k3dev binary's compile-time target_arch.
    /// Logs a warning if there's a mismatch (e.g., k3dev compiled for aarch64 but Docker reports x86_64
    /// under Rosetta, or vice versa). Does not block startup.
    pub async fn check_architecture_mismatch(&self) {
        let docker_arch = match self.client.info().await {
            Ok(info) => match info.architecture {
                Some(arch) => arch,
                None => return, // Can't detect, skip
            },
            Err(_) => return, // Can't query, skip
        };

        let binary_arch = if cfg!(target_arch = "x86_64") {
            "x86_64"
        } else if cfg!(target_arch = "aarch64") {
            "aarch64"
        } else {
            return; // Unknown arch, skip
        };

        // Normalize Docker's reported architecture for comparison
        let docker_arch_normalized = match docker_arch.as_str() {
            "x86_64" | "amd64" => "x86_64",
            "aarch64" | "arm64" => "aarch64",
            _ => docker_arch.as_str(),
        };

        if binary_arch != docker_arch_normalized {
            tracing::warn!(
                binary_arch = binary_arch,
                docker_arch = docker_arch.as_str(),
                "Architecture mismatch: k3dev binary is compiled for {} but Docker daemon reports {}. \
                 Embedded binaries (socat, agent) may not work in the container. \
                 Consider using a native {} build of k3dev.",
                binary_arch,
                docker_arch,
                docker_arch_normalized,
            );
        }
    }

    /// Get Docker's root directory (data-root)
    /// Returns the actual Docker data directory (e.g., "/var/lib/docker", "~/.local/share/docker/")
    /// Falls back to "/var/lib/docker" if detection fails
    pub async fn get_docker_root_dir(&self) -> String {
        match self.client.info().await {
            Ok(info) => info
                .docker_root_dir
                .unwrap_or_else(|| "/var/lib/docker".to_string()),
            Err(_) => "/var/lib/docker".to_string(),
        }
    }

    /// Whether the daemon runs in a VM of a desktop tool instead of on this
    /// machine. The socket k3dev connects to is then a forward, which has no
    /// counterpart at the same path in the VM and may hide pod containers, so
    /// the k3s container has to reach the daemon through the VM's own socket.
    ///
    /// The daemon needs a Linux kernel, so a client on another system never
    /// shares its machine. On Linux the daemon is asked, once.
    pub async fn runs_in_vm(&self) -> Result<bool> {
        if cfg!(not(target_os = "linux")) {
            return Ok(true);
        }
        self.in_vm
            .get_or_try_init(|| async {
                let info = self
                    .client
                    .info()
                    .await
                    .context("Failed to read Docker system info")?;
                let (kernel, memory) = PlatformInfo::local_machine();
                let in_vm = PlatformInfo::is_other_machine(&info, kernel.as_deref(), memory);
                tracing::debug!(
                    in_vm,
                    os = ?info.operating_system,
                    name = ?info.name,
                    kernel = ?info.kernel_version,
                    "Located the Docker daemon"
                );
                Ok(in_vm)
            })
            .await
            .copied()
    }

    /// Check if Docker is accessible.
    /// Retries briefly to handle systemd socket activation delays.
    pub async fn is_accessible(&self) -> bool {
        if self.client.ping().await.is_ok() {
            return true;
        }

        // Socket activation: daemon may be starting. Retry with short delays.
        for _ in 0..3 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if self.client.ping().await.is_ok() {
                return true;
            }
        }

        false
    }

    /// CPUs and memory (bytes) of the machine the daemon runs on: the host, or
    /// the VM of Docker Desktop. This is what each cluster's kubelet reports as
    /// its node's capacity.
    pub async fn host_capacity(&self) -> Result<(u64, u64)> {
        let info = self
            .client
            .info()
            .await
            .context("Failed to read Docker system info")?;
        match (info.ncpu, info.mem_total) {
            (Some(cpus), Some(memory)) if cpus > 0 && memory > 0 => {
                Ok((cpus as u64, memory as u64))
            }
            _ => Err(anyhow!("Docker reported no CPU count or memory size")),
        }
    }

    /// Refuse an engine k3s cannot work with.
    ///
    /// Shared by start and preflight, so that preflight never passes an engine
    /// that start refuses.
    pub async fn check_engine(&self) -> Result<()> {
        let (info, version) = tokio::join!(self.client.info(), self.client.version());
        // What the engine doesn't tell can't be detected, so it doesn't block
        Self::ensure_supported(&info.unwrap_or_default(), &version.unwrap_or_default())
    }

    /// Check that the engine is a rootful Docker with the cgroupfs driver.
    ///
    /// What the engine is comes before its cgroup driver: Podman, rootless Docker
    /// and Docker's snap don't read the system daemon's configuration, and no
    /// driver makes them work. The driver `none` only exists in rootless Docker.
    ///
    /// The snap's dockerd runs in a mount namespace where its data root is a
    /// slave mount, so Docker refuses the shared bind mount of it that pod
    /// volumes depend on. Sharing it by hand is not enough: under
    /// `no-new-privileges`, which kubelet sets for every pod sandbox, AppArmor
    /// denies the change from the snap's profile to the container's.
    ///
    /// k3s runs inside a container without systemd, so kubelet cannot use the
    /// systemd cgroup manager. Docker and kubelet must use the same driver.
    fn ensure_supported(info: &SystemInfo, version: &SystemVersion) -> Result<()> {
        let is_podman = version
            .components
            .iter()
            .flatten()
            .any(|c| c.name.starts_with("Podman"));
        if is_podman {
            anyhow::bail!(
                "The Docker API k3dev is using is served by Podman, which k3dev does not support.\n\n\
                 k3s runs in a privileged container and creates its pods through the same\n\
                 API. Podman's version of it behaves differently from Docker's, so the\n\
                 cluster would not start, whatever Podman's settings are.\n\n\
                 {}",
                USE_ROOTFUL_DOCKER
            );
        }

        let is_rootless = info
            .security_options
            .iter()
            .flatten()
            .any(|option| option.split(',').any(|part| part == "name=rootless"));
        if is_rootless {
            anyhow::bail!(
                "Docker is running in rootless mode, which k3dev does not support.\n\n\
                 k3s needs a privileged container that shares mounts and cgroups with the\n\
                 host. A rootless daemon has no right to give it either, whatever its\n\
                 cgroup driver is.\n\n\
                 {}",
                USE_ROOTFUL_DOCKER
            );
        }

        // snapd runs dockerd with its data root in the snap's own data directory
        let is_snap = info
            .docker_root_dir
            .as_deref()
            .is_some_and(|root| root.starts_with("/var/snap/"));
        if is_snap {
            anyhow::bail!(
                "Docker is installed as a snap, which k3dev does not support.\n\n\
                 The pods of a cluster are containers of the same Docker. The snap's\n\
                 confinement cannot share their volumes with it, and does not let it start\n\
                 containers with the 'no-new-privileges' option, which every pod has. No\n\
                 setting of the snap changes that.\n\n\
                 Use Docker Engine from Docker's repository or your distribution's package,\n\
                 with the 'cgroupfs' cgroup driver. It uses the same socket as the snap, so\n\
                 turn the snap off first (this stops its containers and keeps its data):\n\n\
                   sudo snap disable docker\n\n\
                 To install it: https://docs.docker.com/engine/install/"
            );
        }

        if info.cgroup_driver == Some(SystemInfoCgroupDriverEnum::SYSTEMD) {
            anyhow::bail!(
                "Docker is using the 'systemd' cgroup driver, which is incompatible with k3dev.\n\n\
                 k3s runs inside a Docker container without systemd as init, so kubelet\n\
                 cannot use the systemd cgroup manager. Both Docker and kubelet must use\n\
                 the 'cgroupfs' driver.\n\n\
                 To fix, create or edit /etc/docker/daemon.json:\n\n\
                   {{\n\
                     \"exec-opts\": [\"native.cgroupdriver=cgroupfs\"]\n\
                   }}\n\n\
                 Then restart Docker:\n\n\
                   sudo systemctl restart docker\n\n\
                 Note: This only affects cgroup accounting, not Docker functionality."
            );
        }
        Ok(())
    }

    // === Container Operations ===

    /// Check if a container exists
    pub async fn container_exists(&self, name: &str) -> bool {
        self.client
            .inspect_container(name, None::<InspectContainerOptions>)
            .await
            .is_ok()
    }

    /// Whether the daemon answers that there is no such container, as opposed
    /// to not answering
    pub async fn container_missing(&self, name: &str) -> bool {
        matches!(
            self.client
                .inspect_container(name, None::<InspectContainerOptions>)
                .await,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404,
                ..
            })
        )
    }

    /// Check if a container is running
    pub async fn container_running(&self, name: &str) -> bool {
        match self
            .client
            .inspect_container(name, None::<InspectContainerOptions>)
            .await
        {
            Ok(info) => info.state.and_then(|s| s.running).unwrap_or(false),
            Err(_) => false,
        }
    }

    /// What tells this Docker daemon from another one, if it says
    pub async fn daemon_id(&self) -> Option<String> {
        self.client
            .info()
            .await
            .ok()?
            .id
            .filter(|id| !id.is_empty())
    }

    /// When the container was last started, if it runs
    pub async fn container_started_at(&self, name: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        let info = self
            .client
            .inspect_container(name, None::<InspectContainerOptions>)
            .await
            .ok()?;
        let state = info.state?;
        if state.running != Some(true) {
            return None;
        }
        chrono::DateTime::parse_from_rfc3339(&state.started_at?)
            .ok()
            .map(|at| at.with_timezone(&chrono::Utc))
    }

    /// Host port a container publishes for `container_port`, if any.
    /// Reads the create-time binding, so it also answers for a stopped container.
    pub async fn published_host_port(&self, name: &str, container_port: u16) -> Option<u16> {
        let info = self
            .client
            .inspect_container(name, None::<InspectContainerOptions>)
            .await
            .ok()?;

        info.host_config?
            .port_bindings?
            .get(&format!("{}/tcp", container_port))?
            .as_ref()?
            .first()?
            .host_port
            .as_ref()?
            .parse()
            .ok()
    }

    /// Host ports a container is publishing, sorted by host port.
    /// Reads the live bindings, so a stopped container publishes none.
    pub async fn published_ports(&self, name: &str) -> Result<Vec<PublishedPort>> {
        let info = self
            .client
            .inspect_container(name, None::<InspectContainerOptions>)
            .await
            .with_context(|| format!("Failed to inspect container {}", name))?;

        let ports = info
            .network_settings
            .and_then(|network| network.ports)
            .unwrap_or_default();
        Ok(published_ports_of(name, &ports))
    }

    /// Get container status
    pub async fn container_status(&self, name: &str) -> Option<String> {
        self.client
            .inspect_container(name, None::<InspectContainerOptions>)
            .await
            .ok()
            .and_then(|info| info.state)
            .and_then(|state| state.status)
            .map(|s| s.to_string())
    }

    /// Exit code of a stopped container (`None` while it runs or when unknown)
    pub async fn container_exit_code(&self, name: &str) -> Option<i64> {
        self.client
            .inspect_container(name, None::<InspectContainerOptions>)
            .await
            .ok()
            .and_then(|info| info.state)
            .and_then(|state| state.exit_code)
    }

    /// Last `lines` lines a container wrote to stdout and stderr, best effort
    pub async fn container_log_tail(&self, name: &str, lines: usize) -> String {
        let options = LogsOptions {
            stdout: true,
            stderr: true,
            tail: lines.to_string(),
            ..Default::default()
        };
        self.client
            .logs(name, Some(options))
            .filter_map(|chunk| async { chunk.ok().map(|c| c.to_string()) })
            .collect()
            .await
    }

    /// Start a stopped container
    ///
    /// Docker publishes host ports at start, so this is where a port conflict
    /// surfaces; it comes back as a [`PortBindError`].
    pub async fn start_container(&self, name: &str) -> Result<()> {
        match self
            .client
            .start_container(name, None::<StartContainerOptions>)
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => Err(self.start_error(name, e).await),
        }
    }

    /// Explain a failed start, naming the port and its holder on a port conflict
    async fn start_error(&self, name: &str, err: bollard::errors::Error) -> anyhow::Error {
        // Docker Desktop ends its message with a newline
        let docker_error = err.to_string().trim_end().to_string();
        let Some(failure) = parse_bind_failure(&docker_error) else {
            return anyhow!(err).context(format!("Failed to start container {}", name));
        };

        // A container that publishes the port twice collides with itself, and
        // the full list is all there is to go on when Docker names no port.
        let own = self.published_host_ports(name).await;
        let reused = failure
            .host_port
            .is_some_and(|port| own.iter().filter(|p| **p == port).count() > 1);
        let holder = match failure.host_port {
            Some(port) if !reused => self.container_publishing(port, name).await,
            _ => None,
        };
        let mut published = own;
        published.dedup();

        anyhow::Error::new(PortBindError {
            container: name.to_string(),
            host_port: failure.host_port,
            denied: failure.denied,
            reused,
            holder,
            published,
            settings: Vec::new(),
            macos: cfg!(target_os = "macos"),
            docker_error,
        })
    }

    /// Fail with the [`PortBindError`] that starting container `name` would end
    /// in, if one of its host ports is taken.
    ///
    /// Binds each address the way Docker will, so it only answers for a daemon
    /// that publishes on this machine. A port this user may not bind can't be
    /// judged; whether it is taken shows when Docker binds it.
    pub async fn ensure_ports_free(&self, name: &str, ports: &[PortMapping]) -> Result<()> {
        let Some(port) = taken_port(ports) else {
            return Ok(());
        };
        Err(anyhow::Error::new(PortBindError {
            container: name.to_string(),
            host_port: Some(port),
            denied: false,
            reused: false,
            holder: self.container_publishing(port, name).await,
            published: Vec::new(),
            settings: Vec::new(),
            macos: cfg!(target_os = "macos"),
            docker_error: String::new(),
        }))
    }

    /// Running container, other than `except`, that publishes host port `port`
    async fn container_publishing(&self, port: u16, except: &str) -> Option<String> {
        let containers = self
            .client
            .list_containers(Some(ListContainersOptions::default()))
            .await
            .ok()?;
        publisher_of(&containers, port, except)
    }

    /// Host ports a container asks Docker to publish, sorted, one per binding
    async fn published_host_ports(&self, name: &str) -> Vec<u16> {
        let bindings = self
            .client
            .inspect_container(name, None::<InspectContainerOptions>)
            .await
            .ok()
            .and_then(|info| info.host_config)
            .and_then(|host| host.port_bindings)
            .unwrap_or_default();
        let mut ports: Vec<u16> = bindings
            .into_values()
            .flatten()
            .flatten()
            .filter_map(|b| b.host_port?.parse().ok())
            .filter(|port| *port != 0)
            .collect();
        ports.sort_unstable();
        ports
    }

    /// Stop a running container
    pub async fn stop_container(&self, name: &str) -> Result<()> {
        self.client
            .stop_container(
                name,
                Some(StopContainerOptions {
                    t: Some(10),
                    signal: None,
                }),
            )
            .await
            .map(|_| ())
            .with_context(|| format!("Failed to stop container {}", name))
    }

    /// Remove a container together with its anonymous volumes.
    ///
    /// All persistent k3dev state lives in *named* volumes, so the anonymous
    /// volumes Docker creates for the k3s image's `VOLUME` directories
    /// (`/var/lib/cni`, `/var/lib/kubelet`, `/var/log`) are throwaway. Without
    /// `v` they survive every container removal and pile up as dangling volumes.
    pub async fn remove_container(&self, name: &str, force: bool) -> Result<()> {
        self.client
            .remove_container(
                name,
                Some(RemoveContainerOptions {
                    force,
                    v: true,
                    ..Default::default()
                }),
            )
            .await
            .with_context(|| format!("Failed to remove container {}", name))
    }

    /// Get the image a container was created from
    pub async fn container_image(&self, name: &str) -> Option<String> {
        self.client
            .inspect_container(name, None::<InspectContainerOptions>)
            .await
            .ok()
            .and_then(|info| info.config)
            .and_then(|config| config.image)
    }

    /// Get the command a container was created with, as one string
    pub async fn container_command(&self, name: &str) -> Result<String> {
        let info = self
            .client
            .inspect_container(name, None::<InspectContainerOptions>)
            .await
            .with_context(|| format!("Failed to inspect container {}", name))?;
        Ok(info
            .config
            .and_then(|config| config.cmd)
            .unwrap_or_default()
            .join(" "))
    }

    /// Attach to a running container's multiplexed stdout/stderr stream.
    /// Returns the bollard `AttachContainerResults` whose `output` is a
    /// `Stream<LogOutput>` of stdout/stderr chunks. `input` is unused for
    /// capture but exposed for completeness.
    pub async fn attach_container_stream(
        &self,
        name: &str,
    ) -> Result<bollard::container::AttachContainerResults> {
        use bollard::query_parameters::AttachContainerOptions;
        self.client
            .attach_container(
                name,
                Some(AttachContainerOptions {
                    stream: true,
                    stdout: true,
                    stderr: true,
                    logs: false,
                    stdin: false,
                    detach_keys: None,
                }),
            )
            .await
            .with_context(|| format!("Failed to attach to container {}", name))
    }

    /// Inspect a container and return its `network_mode` string (e.g. "host",
    /// "bridge", "container:<id>"). Returns `None` if not set.
    pub async fn inspect_network_mode(&self, name: &str) -> Result<Option<String>> {
        let info = self
            .client
            .inspect_container(name, None::<InspectContainerOptions>)
            .await
            .with_context(|| format!("Failed to inspect container {}", name))?;
        Ok(info.host_config.and_then(|h| h.network_mode))
    }

    /// Find the pause container for a pod managed by k3s `--docker`.
    ///
    /// k3s names pause containers as `k8s_POD_<pod>_<namespace>_<uid>_<attempt>`;
    /// the pause container owns the pod's network namespace and outlives any
    /// individual workload container, making it the canonical target for
    /// network-namespace-shared sidecars (e.g. tcpdump capture).
    pub async fn find_pod_pause_container(
        &self,
        pod: &str,
        namespace: &str,
        k3s_container: &str,
        cgroup_root: &str,
    ) -> Result<String> {
        let prefix = format!("k8s_POD_{}_{}_", pod, namespace);
        let containers = self.list_pod_containers(k3s_container).await?;

        // Pod names collide freely across clusters (`kube-system/coredns-…`
        // exists in every one), and Docker labels carry no cluster identity.
        // The cgroup parent kubelet assigns does, so filter on it.
        for name in containers
            .iter()
            .map(first_name)
            .filter(|n| n.starts_with(&prefix))
        {
            if self.container_in_cgroup_root(&name, cgroup_root).await {
                return Ok(name);
            }
        }

        Err(anyhow!(
            "No pause container found for pod {}/{} in cluster cgroup {}",
            namespace,
            pod,
            cgroup_root
        ))
    }

    /// Does this container's kubelet-assigned cgroup parent sit under `cgroup_root`?
    /// This is the only cluster discriminator available on a shared daemon.
    pub(crate) async fn container_in_cgroup_root(&self, name: &str, cgroup_root: &str) -> bool {
        let root = format!("/{}", cgroup_root.trim_start_matches('/'));
        match self
            .client
            .inspect_container(name, None::<InspectContainerOptions>)
            .await
        {
            Ok(info) => info
                .host_config
                .and_then(|h| h.cgroup_parent)
                .is_some_and(|p| {
                    let p = format!("/{}", p.trim_start_matches('/'));
                    p == root || p.starts_with(&format!("{}/", root))
                }),
            Err(e) => {
                tracing::debug!(container = %name, error = %e, "cgroup parent lookup failed");
                false
            }
        }
    }

    /// Execute a command in a running container
    pub async fn exec_in_container(&self, container: &str, command: &[&str]) -> Result<String> {
        let exec = self
            .client
            .create_exec(
                container,
                CreateExecOptions {
                    cmd: Some(command.to_vec()),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    ..Default::default()
                },
            )
            .await
            .context("Failed to create exec")?;

        let exec_id = exec.id.clone();

        let output = self
            .client
            .start_exec(&exec_id, Some(StartExecOptions::default()))
            .await
            .context("Failed to start exec")?;

        let mut result = String::new();
        if let StartExecResults::Attached { mut output, .. } = output {
            while let Some(msg) = output.next().await {
                if let Ok(msg) = msg {
                    result.push_str(&msg.to_string());
                }
            }
        }

        // Check exit code
        let inspect = self.client.inspect_exec(&exec_id).await?;
        if let Some(code) = inspect.exit_code {
            if code != 0 {
                anyhow::bail!(
                    "Command {:?} exited with code {}: {}",
                    command,
                    code,
                    result.trim()
                );
            }
        }

        Ok(result)
    }

    /// Execute a command and return whether it exited 0. Errors propagate only
    /// when the exec itself couldn't be created/started — a non-zero exit is
    /// reported as `Ok(false)`.
    pub async fn exec_status(&self, container: &str, command: &[&str]) -> Result<bool> {
        let exec = self
            .client
            .create_exec(
                container,
                CreateExecOptions {
                    cmd: Some(command.to_vec()),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    ..Default::default()
                },
            )
            .await
            .context("Failed to create exec")?;

        let exec_id = exec.id.clone();

        let output = self
            .client
            .start_exec(&exec_id, Some(StartExecOptions::default()))
            .await
            .context("Failed to start exec")?;

        // Drain the output stream so the exec actually runs to completion;
        // otherwise bollard may report `exit_code: None`.
        if let StartExecResults::Attached { mut output, .. } = output {
            while let Some(msg) = output.next().await {
                let _ = msg;
            }
        }

        let inspect = self.client.inspect_exec(&exec_id).await?;
        Ok(inspect.exit_code == Some(0))
    }

    /// Copy a file into a container at the specified directory path.
    /// The file will be created with mode 0755 (executable).
    pub async fn copy_to_container(
        &self,
        container: &str,
        file_name: &str,
        data: &[u8],
        dest_dir: &str,
    ) -> Result<()> {
        // Build a tar archive in memory containing the file
        let mut tar_builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        tar_builder.append_data(&mut header, file_name, data)?;
        let tar_bytes = tar_builder.into_inner()?;

        self.client
            .upload_to_container(
                container,
                Some(bollard::query_parameters::UploadToContainerOptions {
                    path: dest_dir.to_string(),
                    ..Default::default()
                }),
                bollard::body_full(tar_bytes.into()),
            )
            .await
            .with_context(|| {
                format!("Failed to copy {} to {}:{}", file_name, container, dest_dir)
            })?;

        Ok(())
    }

    /// Get published port bindings for a container.
    /// Returns a map of container_port -> host_port.
    ///
    /// Reads the live bindings, so it also resolves ports Docker allocated.
    /// Only the Docker relay needs that.
    pub async fn get_container_ports(
        &self,
        container: &str,
    ) -> Result<std::collections::HashMap<u16, u16>> {
        let info = self
            .client
            .inspect_container(container, None::<InspectContainerOptions>)
            .await
            .with_context(|| format!("Failed to inspect container {}", container))?;

        let mut port_map = std::collections::HashMap::new();

        if let Some(network) = info.network_settings {
            if let Some(ports) = network.ports {
                for (container_port_str, bindings) in ports {
                    // container_port_str is like "2375/tcp"
                    let container_port: u16 = container_port_str
                        .split('/')
                        .next()
                        .and_then(|p| p.parse().ok())
                        .unwrap_or(0);
                    if container_port == 0 {
                        continue;
                    }
                    if let Some(binding_list) = bindings {
                        for binding in binding_list {
                            if let Some(ref host_port_str) = binding.host_port {
                                if let Ok(host_port) = host_port_str.parse::<u16>() {
                                    port_map.insert(container_port, host_port);
                                }
                            }
                        }
                    }
                }
            }
        }

        Ok(port_map)
    }

    /// List containers by name prefix.
    ///
    /// Docker's `name` filter matches a substring anywhere in the name, so the
    /// results are post-filtered on the real prefix - otherwise a `k8s_` lookup
    /// would also return unrelated containers like `my_k8s_thing`.
    pub async fn list_containers_by_prefix(&self, prefix: &str) -> Result<Vec<String>> {
        let mut filters = HashMap::new();
        filters.insert("name".to_string(), vec![prefix.to_string()]);

        let containers = self
            .client
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: Some(filters),
                ..Default::default()
            }))
            .await
            .context("Failed to list containers")?;

        let names: Vec<String> = containers
            .into_iter()
            .filter_map(|c| c.names)
            .flatten()
            .map(|n| n.trim_start_matches('/').to_string())
            .filter(|n| n.starts_with(prefix))
            .collect();

        Ok(names)
    }

    /// List k8s containers with their volume mount sources.
    /// Parses pod name + namespace from container name format `k8s_{container}_{pod}_{namespace}_{uid}_{attempt}`.
    pub async fn list_containers_with_mounts(
        &self,
        prefix: &str,
    ) -> Result<Vec<ContainerMountInfo>> {
        let mut filters = HashMap::new();
        filters.insert("name".to_string(), vec![prefix.to_string()]);

        let containers = self
            .client
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: Some(filters),
                ..Default::default()
            }))
            .await
            .context("Failed to list containers with mounts")?;

        Ok(container_mounts(containers))
    }

    /// The daemon's pod containers, running or not, of every cluster on it.
    ///
    /// The socket of a daemon in a VM may leave some out: Docker Desktop's
    /// hides every pod sandbox and all of `kube-system`, though it inspects
    /// and joins them by name. The running k3s container reaches the daemon's
    /// own socket, so the listing is asked for from inside it. Unlike a relay
    /// that opens no port and leaves no container behind, which matters for
    /// something the TUI does on its own every few seconds.
    async fn list_pod_containers(&self, k3s_container: &str) -> Result<Vec<ContainerSummary>> {
        if !docker_relay::needed_by(self).await? {
            return self
                .client
                .list_containers(Some(ListContainersOptions {
                    all: true,
                    filters: Some(HashMap::from([(
                        "name".to_string(),
                        vec!["k8s_".to_string()],
                    )])),
                    ..Default::default()
                }))
                .await
                .context("Failed to list pod containers");
        }

        // HTTP/1.0 has the daemon close the connection after an unchunked
        // answer. `shut-none` keeps socat from closing its half after the
        // request, which the daemon would take for a client that has gone.
        let script = format!(
            "printf 'GET /containers/json?all=1&filters=%s HTTP/1.0\\r\\n\\r\\n' '{}' \
             | socat -t 10 - UNIX-CONNECT:{},shut-none",
            "%7B%22name%22%3A%5B%22k8s_%22%5D%7D", RAW_DOCKER_SOCK,
        );
        let answer = self
            .exec_in_container(k3s_container, &["/bin/sh", "-c", &script])
            .await
            .with_context(|| format!("Failed to list pod containers from {}", k3s_container))?;
        parse_container_listing(&answer)
    }

    /// Force-remove the given containers in parallel (no need to stop first).
    /// Best effort: a failed removal is logged, not fatal.
    pub async fn remove_containers(&self, names: &[String]) {
        let futures: Vec<_> = names
            .iter()
            .map(|name| async move {
                if let Err(e) = self.remove_container(name, true).await {
                    tracing::warn!(container = %name, error = %e, "Failed to remove container");
                }
            })
            .collect();

        futures_util::future::join_all(futures).await;
    }

    /// Containers carrying every one of `labels` (`key` or `key=value` form).
    async fn list_containers_by_labels(
        &self,
        labels: Vec<String>,
        all: bool,
    ) -> Vec<ContainerSummary> {
        let mut filters = HashMap::new();
        filters.insert("label".to_string(), labels);

        match self
            .client
            .list_containers(Some(ListContainersOptions {
                all,
                filters: Some(filters),
                ..Default::default()
            }))
            .await
        {
            Ok(containers) => containers,
            Err(e) => {
                tracing::warn!(error = %e, "Failed to list containers by label");
                Vec::new()
            }
        }
    }

    /// The running k3s server containers by cluster, or why Docker did not
    /// say: for a caller that removes what belongs to a cluster not listed.
    pub async fn running_cluster_servers(&self) -> Result<Vec<String>> {
        let mut filters = HashMap::new();
        filters.insert("label".to_string(), vec!["k3dev.cluster".to_string()]);
        let containers = self
            .client
            .list_containers(Some(ListContainersOptions {
                all: false,
                filters: Some(filters),
                ..Default::default()
            }))
            .await
            .context("Failed to list the running clusters")?;
        Ok(containers
            .into_iter()
            .filter_map(|c| {
                let cluster = c.labels.as_ref()?.get("k3dev.cluster")?.clone();
                Self::is_cluster_server(&c, &cluster).then_some(cluster)
            })
            .collect())
    }

    /// The index every existing cluster was created with, running or not, as
    /// its k3s arguments tell it. A cluster whose arguments do not is left out.
    pub async fn cluster_indexes(&self) -> std::collections::BTreeMap<String, u16> {
        let mut indexes = std::collections::BTreeMap::new();
        let servers = self
            .list_containers_by_labels(vec!["k3dev.cluster".to_string()], true)
            .await;
        for container in servers {
            let Some(cluster) = container
                .labels
                .as_ref()
                .and_then(|l| l.get("k3dev.cluster"))
                .cloned()
            else {
                continue;
            };
            if !Self::is_cluster_server(&container, &cluster) {
                continue;
            }
            let Some(id) = container.id.as_deref() else {
                continue;
            };
            let Ok(details) = self
                .client
                .inspect_container(id, None::<InspectContainerOptions>)
                .await
            else {
                continue;
            };
            let args = details.config.and_then(|c| c.cmd).unwrap_or_default();
            if let Some(index) = args.iter().find_map(|arg| index_of_cluster_cidr(arg)) {
                indexes.insert(cluster, index);
            }
        }
        indexes
    }

    /// Cluster names taken from the `k3dev.cluster` label of running k3s server
    /// containers. Used to decide whether a host-wide cleanup would hit another
    /// cluster, and to mark clusters as up in the switcher.
    ///
    /// Telling the server apart from the rest is the whole job here: the CRI
    /// proxy stamps `k3dev.cluster` on every pod container too, and those keep
    /// running after their cluster is stopped, so the cluster label alone would
    /// report a stopped cluster as running. Either the server role or the
    /// `<cluster>-server` name settles it — the name also covers a container
    /// created before the role label existed, and under-reporting here would
    /// drop a live cluster's router route.
    pub async fn list_cluster_servers(&self) -> Vec<String> {
        self.list_containers_by_labels(vec!["k3dev.cluster".to_string()], false)
            .await
            .into_iter()
            .filter_map(|c| {
                let cluster = c.labels.as_ref()?.get("k3dev.cluster")?.clone();
                Self::is_cluster_server(&c, &cluster).then_some(cluster)
            })
            .collect()
    }

    /// Is this listed container the k3s server of `cluster`, as opposed to one
    /// of the pod containers carrying the same `k3dev.cluster` label?
    ///
    /// The role label answers it; the `<cluster>-server` name is the fallback
    /// for a container created before that label existed. Both the "which
    /// clusters are up" question and the pod-container sweep key on this, and
    /// they must agree: a server counted as a pod container would be swept.
    fn is_cluster_server(container: &ContainerSummary, cluster: &str) -> bool {
        let is_server_role = container
            .labels
            .as_ref()
            .and_then(|l| l.get("k3dev.role"))
            .map(String::as_str)
            == Some("server");

        let server_name = format!("{}-server", cluster);
        let named_server = container
            .names
            .iter()
            .flatten()
            .any(|n| n.trim_start_matches('/') == server_name);

        is_server_role || named_server
    }

    /// Names of one cluster's pod containers, running or not: everything the
    /// CRI proxy labelled for the cluster, minus the cluster's own server.
    ///
    /// Scoped to the label on purpose - the `k8s_*` names Docker shows carry no
    /// cluster identity, so a name sweep would reap another cluster's pods.
    pub async fn list_cluster_pod_containers(&self, cluster: &str) -> Vec<String> {
        self.list_containers_by_labels(vec![format!("k3dev.cluster={}", cluster)], true)
            .await
            .into_iter()
            .filter(|c| !Self::is_cluster_server(c, cluster))
            .filter_map(|c| c.names)
            .flatten()
            .map(|n| n.trim_start_matches('/').to_string())
            .collect()
    }

    // === Network Operations ===

    /// Create a Docker network
    pub async fn create_network(&self, name: &str) -> Result<()> {
        // Check if network exists
        if self
            .client
            .inspect_network(name, None::<InspectNetworkOptions>)
            .await
            .is_ok()
        {
            return Ok(()); // Already exists
        }

        self.client
            .create_network(NetworkCreateRequest {
                name: name.to_string(),
                ..Default::default()
            })
            .await
            .with_context(|| format!("Failed to create network {}", name))?;

        // Docker checks its pick only against the main routing table
        if let Some((subnet, route)) = self.network_shadowed_by(name).await {
            self.recreate_on_free_subnet(name, subnet, &route).await?;
        }

        Ok(())
    }

    /// Check if a network exists
    pub async fn network_exists(&self, name: &str) -> bool {
        self.client
            .inspect_network(name, None::<InspectNetworkOptions>)
            .await
            .is_ok()
    }

    /// Remove a Docker network
    pub async fn remove_network(&self, name: &str) -> Result<()> {
        // Ignore errors - network might not exist
        let _ = self.client.remove_network(name).await;
        Ok(())
    }

    /// Attach a container to a network (no-op if already attached)
    pub async fn connect_network(&self, network: &str, container: &str) -> Result<()> {
        match self
            .client
            .connect_network(
                network,
                NetworkConnectRequest {
                    container: container.to_string(),
                    ..Default::default()
                },
            )
            .await
        {
            Ok(()) => Ok(()),
            // 403 is Docker's "endpoint already exists on this network"
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 403, ..
            }) => Ok(()),
            Err(e) => Err(e)
                .with_context(|| format!("Failed to connect {} to network {}", container, network)),
        }
    }

    /// Re-attach a stopped container to its network if its endpoint is gone.
    ///
    /// Docker drops a container's endpoints when a start fails to publish its
    /// ports (a host port already taken). Every later start then boots it with
    /// loopback only, and k3s exits with "no default routes found".
    pub async fn ensure_attached(&self, network: &str, container: &str) -> Result<()> {
        let info = self
            .client
            .inspect_container(container, None::<InspectContainerOptions>)
            .await
            .with_context(|| format!("Failed to inspect container {}", container))?;
        let attached = info
            .network_settings
            .and_then(|settings| settings.networks)
            .is_some_and(|networks| networks.contains_key(network));
        if attached {
            return Ok(());
        }
        tracing::warn!(
            container,
            network,
            "Container lost its network endpoint, re-attaching"
        );
        self.connect_network(network, container).await
    }

    /// Detach a container from a network (no-op if not attached)
    pub async fn disconnect_network(&self, network: &str, container: &str) -> Result<()> {
        // Errors here are always "not attached" or "no such network" — both mean
        // the endpoint is already gone, which is what the caller wanted.
        let _ = self
            .client
            .disconnect_network(
                network,
                NetworkDisconnectRequest {
                    container: container.to_string(),
                    force: Some(true),
                },
            )
            .await;
        Ok(())
    }

    // === Volume Operations ===

    /// Create a Docker volume
    pub async fn create_volume(&self, name: &str) -> Result<()> {
        self.client
            .create_volume(VolumeCreateRequest {
                name: Some(name.to_string()),
                ..Default::default()
            })
            .await
            .with_context(|| format!("Failed to create volume {}", name))?;

        Ok(())
    }

    /// Check if a volume exists
    pub async fn volume_exists(&self, name: &str) -> bool {
        self.client.inspect_volume(name).await.is_ok()
    }

    /// Remove a Docker volume.
    ///
    /// The k3dev volume names are shared constants, so a stale container left
    /// over from a previous cluster (e.g. a differently-named config) can pin
    /// the volume and make removal fail with "volume is in use". Any container
    /// referencing these volumes belongs to k3dev, so force-remove them first
    /// to guarantee the volume (and its etcd/PV state) is actually deleted.
    ///
    /// Docker releases a volume's reference count asynchronously after a
    /// container is removed, so removal can still report "in use" immediately
    /// after force-removing the holder. Retry a few times to absorb that lag.
    pub async fn remove_volume(&self, name: &str) -> Result<()> {
        for attempt in 0..5 {
            // Force-remove any container still referencing this volume.
            let mut filters = HashMap::new();
            filters.insert("volume".to_string(), vec![name.to_string()]);
            if let Ok(containers) = self
                .client
                .list_containers(Some(ListContainersOptions {
                    all: true,
                    filters: Some(filters),
                    ..Default::default()
                }))
                .await
            {
                let names: Vec<String> = containers
                    .into_iter()
                    .filter_map(|c| c.names)
                    .flatten()
                    .map(|n| n.trim_start_matches('/').to_string())
                    .collect();
                for container in names {
                    let _ = self.remove_container(&container, true).await;
                }
            }

            match self
                .client
                .remove_volume(name, Some(RemoveVolumeOptions { force: true }))
                .await
            {
                // Success, or the volume doesn't exist — nothing more to do.
                Ok(()) => return Ok(()),
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                }) => return Ok(()),
                Err(e) => {
                    if attempt == 4 {
                        // Not passed over: a volume that stays holds the
                        // cluster's state, which the next start would take up
                        // again as if nothing had been deleted
                        return Err(e).with_context(|| format!("Failed to remove volume {}", name));
                    }
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
        }
        Ok(())
    }

    // === Image Operations ===

    /// Pull a Docker image
    pub async fn pull_image(&self, image: &str) -> Result<()> {
        let options = Some(CreateImageOptions {
            from_image: Some(pull_reference(image)),
            ..Default::default()
        });

        let mut stream = self.client.create_image(options, None, None);

        while let Some(result) = stream.next().await {
            result.with_context(|| format!("Failed to pull image {}", image))?;
        }

        Ok(())
    }

    /// Check if an image exists locally
    pub async fn image_exists(&self, image: &str) -> bool {
        self.client
            .inspect_image(image, None::<InspectImageOptions>)
            .await
            .is_ok()
    }

    /// Get the architecture of a Docker image (e.g., "amd64", "arm64")
    pub async fn get_image_architecture(&self, image: &str) -> Option<String> {
        self.client
            .inspect_image(image, None::<InspectImageOptions>)
            .await
            .ok()
            .and_then(|info| info.architecture)
    }

    /// Get image architectures for all running k8s pod containers.
    /// Returns a map of "namespace/pod_name" → image architecture string.
    pub async fn get_pod_image_architectures(
        &self,
        k3s_container: &str,
        cgroup_root: &str,
    ) -> HashMap<String, String> {
        let containers = match self.list_pod_containers(k3s_container).await {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!("No image architectures: {:#}", e);
                return HashMap::new();
            }
        };

        // Collect unique images and map pod keys to image names
        let mut pod_to_image: HashMap<String, String> = HashMap::new();
        let mut unique_images: HashSet<String> = HashSet::new();

        for container in &containers {
            if container.state != Some(ContainerSummaryStateEnum::RUNNING) {
                continue;
            }
            let name = first_name(container);

            // Only k8s workload containers (skip pause containers)
            if !name.starts_with("k8s_") || name.starts_with("k8s_POD_") {
                continue;
            }

            let image = container.image.clone().unwrap_or_default();
            if image.is_empty() {
                continue;
            }

            // Skip pods owned by another cluster on this daemon
            if !self.container_in_cgroup_root(&name, cgroup_root).await {
                continue;
            }

            // Parse pod name and namespace from k8s_{container}_{pod}_{namespace}_{uid}_{attempt}
            let parts: Vec<&str> = name.split('_').collect();
            if parts.len() >= 4 {
                let pod_key = format!("{}/{}", parts[3], parts[2]);
                unique_images.insert(image.clone());
                pod_to_image.insert(pod_key, image);
            }
        }

        // Inspect each unique image for architecture
        let mut image_arch: HashMap<String, String> = HashMap::new();
        for image in &unique_images {
            if let Some(arch) = self.get_image_architecture(image).await {
                image_arch.insert(image.clone(), arch);
            }
        }

        // Map pod keys to their image's architecture
        let mut result = HashMap::new();
        for (pod_key, image) in &pod_to_image {
            if let Some(arch) = image_arch.get(image) {
                result.insert(pod_key.clone(), arch.clone());
            }
        }

        result
    }

    /// Get labels from a Docker image
    pub async fn get_image_labels(&self, image: &str) -> HashMap<String, String> {
        match self
            .client
            .inspect_image(image, None::<InspectImageOptions>)
            .await
        {
            Ok(info) => info.config.and_then(|c| c.labels).unwrap_or_default(),
            Err(_) => HashMap::new(),
        }
    }

    /// Commit a running container to a new image
    pub async fn commit_container(
        &self,
        container: &str,
        image: &str,
        labels: HashMap<String, String>,
    ) -> Result<()> {
        let options = CommitContainerOptions {
            container: Some(container.to_string()),
            repo: Some(image.to_string()),
            tag: Some(String::new()),
            comment: Some("k3dev snapshot".to_string()),
            author: Some("k3dev".to_string()),
            pause: false, // Don't pause container during commit
            changes: None,
        };

        let config = ContainerConfig {
            labels: Some(labels),
            ..Default::default()
        };

        // The commit moves the name to the new image. What it named before
        // stays behind without a name, where no cleanup that goes by name
        // finds it again.
        let replaced = self.image_id(image).await;

        self.client
            .commit_container(options, config)
            .await
            .with_context(|| {
                format!(
                    "Failed to commit container {} to image {}",
                    container, image
                )
            })?;

        tracing::info!(container = %container, image = %image, "Container committed to image");

        if let Some(replaced) = replaced {
            if self.image_id(image).await.as_deref() != Some(replaced.as_str()) {
                self.remove_image_if_unnamed(&replaced).await;
            }
        }
        Ok(())
    }

    /// The id of the image a name stands for
    async fn image_id(&self, image: &str) -> Option<String> {
        self.client
            .inspect_image(image, None::<InspectImageOptions>)
            .await
            .ok()
            .and_then(|info| info.id)
    }

    /// Remove an image by id, unless a name still points at it or a container
    /// uses it. Returns whether it was removed.
    async fn remove_image_if_unnamed(&self, id: &str) -> bool {
        let Ok(info) = self
            .client
            .inspect_image(id, None::<InspectImageOptions>)
            .await
        else {
            return false;
        };
        if info.repo_tags.is_some_and(|tags| !tags.is_empty()) {
            return false;
        }
        // Not forced: Docker then refuses an image that is still in use
        match self
            .client
            .remove_image(id, None::<RemoveImageOptions>, None)
            .await
        {
            Ok(_) => {
                tracing::debug!(image = %id, "Unnamed image removed");
                true
            }
            Err(e) => {
                tracing::debug!(image = %id, "Unnamed image kept: {}", e);
                false
            }
        }
    }

    /// Remove this cluster's snapshot images that no name points at any more,
    /// and that nothing uses. Earlier versions left one behind whenever a
    /// snapshot was replaced under the same name. Returns how many went.
    pub async fn remove_unnamed_snapshots(&self, cluster: &str) -> usize {
        let mut filters = HashMap::new();
        filters.insert("dangling".to_string(), vec!["true".to_string()]);
        filters.insert(
            "label".to_string(),
            vec![format!("k3dev.cluster={}", cluster)],
        );
        let options = Some(ListImagesOptions {
            all: false,
            filters: Some(filters),
            ..Default::default()
        });
        let images = match self.client.list_images(options).await {
            Ok(images) => images,
            Err(e) => {
                tracing::debug!("Failed to list unnamed snapshot images: {}", e);
                return 0;
            }
        };

        let mut removed = 0;
        for image in images {
            // Checked again here: the filters are the daemon's to apply
            let is_snapshot = image.labels.get("k3dev.cluster").map(String::as_str)
                == Some(cluster)
                && image.labels.contains_key("k3dev.snapshot.created");
            if is_snapshot && self.remove_image_if_unnamed(&image.id).await {
                removed += 1;
            }
        }
        removed
    }

    /// List this cluster's images whose tag starts with `pattern`.
    /// Scoped by the `k3dev.cluster` image label, not by name alone.
    pub async fn list_images_by_pattern(
        &self,
        pattern: &str,
        cluster: &str,
    ) -> Result<Vec<String>> {
        let options = Some(ListImagesOptions {
            all: false,
            ..Default::default()
        });

        let images = self
            .client
            .list_images(options)
            .await
            .context("Failed to list images")?;

        let mut matching_images = Vec::new();
        for image in images {
            // The name prefix alone is ambiguous: `k3dev-snapshot-one-` is also a
            // prefix of cluster `one-two`'s images, so a sweep scoped by name
            // would delete another cluster's snapshots. The label is exact.
            if image.labels.get("k3dev.cluster").map(String::as_str) != Some(cluster) {
                continue;
            }
            for tag in &image.repo_tags {
                if tag.starts_with(pattern) {
                    matching_images.push(tag.clone());
                }
            }
        }

        Ok(matching_images)
    }

    /// Remove an image
    pub async fn remove_image(&self, image: &str) -> Result<()> {
        let options = Some(RemoveImageOptions {
            force: true,
            noprune: false,
            platforms: None,
        });

        self.client
            .remove_image(image, options, None)
            .await
            .with_context(|| format!("Failed to remove image {}", image))?;

        tracing::debug!(image = %image, "Image removed");
        Ok(())
    }

    // === Container Run Operations ===

    /// Exposed ports and their host bindings for `config.ports`.
    ///
    /// A host port of 0 is left out of the binding so Docker allocates one:
    /// probing for a free port from here is racy, and on macOS the probe can't
    /// see ports Docker Desktop holds on the wildcard address.
    #[allow(clippy::type_complexity)]
    fn port_bindings(
        config: &ContainerRunConfig,
    ) -> (Vec<String>, HashMap<String, Option<Vec<PortBinding>>>) {
        let mut exposed_ports: Vec<String> = Vec::new();
        let mut port_bindings: HashMap<String, Option<Vec<PortBinding>>> = HashMap::new();

        for port in &config.ports {
            let container_port = format!("{}/tcp", port.container);
            let host_ip = if port.loopback {
                "127.0.0.1"
            } else {
                "0.0.0.0"
            };
            if !exposed_ports.contains(&container_port) {
                exposed_ports.push(container_port.clone());
            }
            // Added to, not replaced: several host ports may lead to one
            // container port
            port_bindings
                .entry(container_port)
                .or_insert_with(|| Some(Vec::new()))
                .get_or_insert_with(Vec::new)
                .push(PortBinding {
                    host_ip: Some(host_ip.to_string()),
                    host_port: (port.host != 0).then(|| port.host.to_string()),
                });
        }

        (exposed_ports, port_bindings)
    }

    /// Run a new container
    pub async fn run_container(&self, config: &ContainerRunConfig) -> Result<()> {
        let (exposed_ports, port_bindings) = Self::port_bindings(config);

        let env: Vec<String> = config
            .env
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect();

        let mut binds = Vec::new();
        let mut mounts = Vec::new();

        for (src, dst, options) in &config.volumes {
            if options.is_empty() {
                // Simple volume mount
                binds.push(format!("{}:{}", src, dst));
            } else if options == "volume" {
                // Named Docker volume
                binds.push(format!("{}:{}", src, dst));
            } else if options.starts_with("bind-propagation=") {
                // Bind mount with propagation
                let propagation_str = options
                    .strip_prefix("bind-propagation=")
                    .unwrap_or("rprivate");
                let propagation = match propagation_str {
                    "private" => MountBindOptionsPropagationEnum::PRIVATE,
                    "rprivate" => MountBindOptionsPropagationEnum::RPRIVATE,
                    "shared" => MountBindOptionsPropagationEnum::SHARED,
                    "rshared" => MountBindOptionsPropagationEnum::RSHARED,
                    "slave" => MountBindOptionsPropagationEnum::SLAVE,
                    "rslave" => MountBindOptionsPropagationEnum::RSLAVE,
                    _ => MountBindOptionsPropagationEnum::RPRIVATE,
                };
                mounts.push(Mount {
                    target: Some(dst.clone()),
                    source: Some(src.clone()),
                    typ: Some(MountType::BIND),
                    bind_options: Some(MountBindOptions {
                        propagation: Some(propagation),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
            } else {
                // Bind mount with other options
                mounts.push(Mount {
                    target: Some(dst.clone()),
                    source: Some(src.clone()),
                    typ: Some(MountType::BIND),
                    ..Default::default()
                });
            }
        }

        let host_config = HostConfig {
            port_bindings: Some(port_bindings),
            binds: if binds.is_empty() { None } else { Some(binds) },
            mounts: if mounts.is_empty() {
                None
            } else {
                Some(mounts)
            },
            privileged: Some(config.privileged),
            network_mode: config.network.clone(),
            cgroupns_mode: if config.cgroupns_host {
                // HostConfigCgroupnsModeEnum was added in Docker API v1.41 (Docker 20.10+).
                // Older Docker versions reject container creation when this option is set.
                let api_v141 = ClientVersion {
                    major_version: 1,
                    minor_version: 41,
                };
                if self.client.client_version() >= api_v141 {
                    Some(HostConfigCgroupnsModeEnum::HOST)
                } else {
                    tracing::warn!(
                        "Docker API version {} < 1.41: skipping cgroupns_mode (not supported)",
                        self.client.client_version()
                    );
                    None
                }
            } else {
                None
            },
            pid_mode: if config.pid_host {
                Some("host".to_string())
            } else {
                None
            },
            security_opt: if config.security_opt.is_empty() {
                None
            } else {
                Some(config.security_opt.clone())
            },
            auto_remove: if config.auto_remove { Some(true) } else { None },
            cgroup_parent: config.cgroup_parent.clone(),
            ..Default::default()
        };

        let container_config = ContainerCreateBody {
            image: Some(config.image.clone()),
            hostname: config.hostname.clone(),
            env: if env.is_empty() { None } else { Some(env) },
            exposed_ports: if exposed_ports.is_empty() {
                None
            } else {
                Some(exposed_ports)
            },
            host_config: Some(host_config),
            entrypoint: config.entrypoint.as_ref().map(|e| {
                if e.is_empty() {
                    vec![]
                } else {
                    vec![e.clone()]
                }
            }),
            cmd: config.command.clone(),
            labels: if config.labels.is_empty() {
                None
            } else {
                Some(config.labels.clone())
            },
            ..Default::default()
        };

        self.client
            .create_container(
                Some(CreateContainerOptions {
                    name: Some(config.name.clone()),
                    ..Default::default()
                }),
                container_config,
            )
            .await
            .with_context(|| format!("Failed to create container {}", config.name))?;

        if config.detach {
            // A container whose first start failed never had its networking set
            // up. Left behind, it blocks the name, and a later plain start
            // brings it up without its ports or network, so remove it.
            if let Err(e) = self.start_container(&config.name).await {
                if let Err(rm) = self.remove_container(&config.name, true).await {
                    tracing::warn!(
                        container = %config.name,
                        error = %rm,
                        "Failed to remove container after failed start"
                    );
                }
                return Err(e);
            }
        }

        Ok(())
    }
}

/// First name of a listed container, without Docker's leading slash
fn first_name(container: &ContainerSummary) -> String {
    container
        .names
        .as_ref()
        .and_then(|n| n.first())
        .map(|n| n.trim_start_matches('/').to_string())
        .unwrap_or_default()
}

/// Read the HTTP/1.0 answer to a container listing
fn parse_container_listing(answer: &str) -> Result<Vec<ContainerSummary>> {
    let (head, body) = answer
        .split_once("\r\n\r\n")
        .ok_or_else(|| anyhow!("No answer from the Docker daemon: {}", answer.trim()))?;
    let status = head.lines().next().unwrap_or_default();
    if status.split(' ').nth(1) != Some("200") {
        anyhow::bail!("Docker daemon answered {}: {}", status, body.trim());
    }
    serde_json::from_str(body).context("Failed to parse the container listing")
}

/// The volume mounts of listed containers, with the pod each belongs to.
/// Parses the pod name from the container name format `k8s_{container}_{pod}_{namespace}_{uid}_{attempt}`.
fn container_mounts(containers: Vec<ContainerSummary>) -> Vec<ContainerMountInfo> {
    let mut result = Vec::new();
    for c in containers {
        let container_name = first_name(&c);

        // Parse pod name from k8s container name
        let parts: Vec<&str> = container_name.split('_').collect();
        if parts.len() < 4 {
            continue;
        }
        let pod_name = parts[2].to_string();

        // Extract mount sources
        let mounts = c
            .mounts
            .unwrap_or_default()
            .into_iter()
            .filter_map(|m| Some(MountSource { source: m.source? }))
            .collect();

        result.push(ContainerMountInfo {
            container_name,
            pod_name,
            mounts,
        });
    }
    result
}

/// Container with parsed pod info and volume mounts
pub struct ContainerMountInfo {
    pub container_name: String,
    pub pod_name: String,
    pub mounts: Vec<MountSource>,
}

/// A single mount source from a container
pub struct MountSource {
    pub source: String,
}

/// A container port published on the host
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortMapping {
    /// Host port; 0 lets Docker pick a free one
    pub host: u16,
    pub container: u16,
    /// Bind only the host's loopback address instead of every interface
    pub loopback: bool,
}

impl PortMapping {
    /// Published on every host interface
    pub fn new(host: u16, container: u16) -> Self {
        Self {
            host,
            container,
            loopback: false,
        }
    }

    /// Published on the host's loopback address only
    pub fn loopback(host: u16, container: u16) -> Self {
        Self {
            host,
            container,
            loopback: true,
        }
    }
}

/// A host port Docker is publishing from a running container
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PublishedPort {
    pub host_port: u16,
    /// Name of the container that publishes it
    pub container: String,
    pub container_port: u16,
}

/// Configuration for running a Docker container
#[derive(Debug, Clone, Default)]
pub struct ContainerRunConfig {
    pub name: String,
    pub hostname: Option<String>,
    pub image: String,
    pub detach: bool,
    pub privileged: bool,
    pub ports: Vec<PortMapping>,
    pub volumes: Vec<(String, String, String)>, // (src, dst, options)
    pub env: Vec<(String, String)>,
    pub network: Option<String>,
    pub cgroupns_host: bool,
    pub pid_host: bool,
    pub entrypoint: Option<String>,
    pub command: Option<Vec<String>>,
    /// Security options (e.g., "apparmor=unconfined", "seccomp=unconfined")
    pub security_opt: Vec<String>,
    /// Container labels (used for filtering/cleanup)
    pub labels: HashMap<String, String>,
    /// Auto-remove the container when it exits
    pub auto_remove: bool,
    /// Cgroup to create the container under instead of Docker's own
    pub cgroup_parent: Option<String>,
}

/// Docker could not publish one of a container's host ports at start.
///
/// Its `Display` is the whole message for the user: the CLI prints only the
/// outermost error, so wrapping this in context would hide it.
#[derive(Debug)]
pub struct PortBindError {
    container: String,
    /// The host port Docker's message names, when it could be parsed
    host_port: Option<u16>,
    /// The bind was refused (a privileged port), not found taken
    denied: bool,
    /// The container itself publishes `host_port` more than once
    reused: bool,
    /// Running container that already publishes `host_port`
    holder: Option<String>,
    /// Host ports the container publishes, for when `host_port` is unknown
    published: Vec<u16>,
    /// Config settings that chose `host_port`, see [`name_port_settings`]
    settings: Vec<String>,
    macos: bool,
    /// Empty when the port was found taken before Docker was asked
    docker_error: String,
}

impl std::error::Error for PortBindError {}

impl std::fmt::Display for PortBindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = &self.container;
        let Some(port) = self.host_port else {
            write!(
                f,
                "Failed to start container '{}': a host port could not be bound.\n\n\
                 Docker error: {}",
                name, self.docker_error
            )?;
            if !self.published.is_empty() {
                let ports: Vec<String> = self.published.iter().map(u16::to_string).collect();
                write!(f, "\n\nHost ports it publishes: {}", ports.join(", "))?;
            }
            if self.denied && self.published.iter().any(|p| *p < 1024) {
                write!(f, "\n\nIf a port below 1024 is the one refused:")?;
                write!(f, "\n- {}", privileged_port_fix(self.macos))?;
            }
            return Ok(());
        };

        let privileged = self.denied && port < 1024;
        let freeing = if self.denied {
            write!(
                f,
                "Failed to start container '{}': not allowed to bind host port {}.",
                name, port
            )?;
            privileged.then(|| privileged_port_fix(self.macos).to_string())
        } else if self.reused {
            write!(
                f,
                "Failed to start container '{}': it publishes host port {} more than once.",
                name, port
            )?;
            None
        } else if let Some(holder) = &self.holder {
            write!(
                f,
                "Failed to start container '{}': host port {} is already used by container '{}'.",
                name, port, holder
            )?;
            Some(format!("Stop container '{}'", holder))
        } else {
            write!(
                f,
                "Failed to start container '{}': host port {} is already in use on this host.",
                name, port
            )?;
            Some(format!(
                "Stop the process holding it (find it with: sudo lsof -nP -iTCP:{} -sTCP:LISTEN)",
                port
            ))
        };
        let moving = if self.settings.is_empty() {
            None
        } else if self.reused && !privileged {
            Some(format!(
                "Give {} different host ports",
                self.settings.join(" and ")
            ))
        } else {
            let target = if privileged {
                "a host port above 1023"
            } else {
                "a free host port"
            };
            Some(format!(
                "Change {} to {}",
                self.settings.join(" or "),
                target
            ))
        };
        // The holder is often another cluster or the shared router, so moving
        // off the port comes first. A refused port below 1024 is usually
        // 80/443 on purpose, so allowing it comes first.
        let fixes = if privileged {
            [freeing, moving]
        } else {
            [moving, freeing]
        };

        if !self.docker_error.is_empty() {
            write!(f, "\n\nDocker error: {}", self.docker_error)?;
        }
        for (i, fix) in fixes.iter().flatten().enumerate() {
            if i == 0 {
                write!(f, "\n\nTo fix:\n- {}", fix)?;
            } else {
                // Every fix starts with an ASCII capital
                let (first, rest) = fix.split_at(1);
                write!(f, "\n- Or {}{}", first.to_lowercase(), rest)?;
            }
        }
        Ok(())
    }
}

/// The one image that running `image` uses. Without a tag or digest a container
/// gets `latest`, while Docker's pull API fetches every tag of the repository.
fn pull_reference(image: &str) -> String {
    // A colon before the last slash belongs to the registry's port
    let name = image.rsplit('/').next().unwrap_or(image);
    if name.contains([':', '@']) {
        image.to_string()
    } else {
        format!("{}:latest", image)
    }
}

fn privileged_port_fix(macos: bool) -> &'static str {
    if macos {
        "Enable privileged port mapping in Docker Desktop → Settings → Advanced"
    } else {
        "Let the Docker daemon bind ports below 1024 (rootless Docker: \
         lower net.ipv4.ip_unprivileged_port_start)"
    }
}

/// Point a [`PortBindError`] at the config settings that chose its host port,
/// so the message says what to change. Other errors pass through.
///
/// Only for containers created from the current config: an existing container
/// keeps the ports it was created with, so changing a setting would not help.
pub fn name_port_settings(
    mut err: anyhow::Error,
    settings_for: impl FnOnce(u16) -> Vec<String>,
) -> anyhow::Error {
    if let Some(bind) = err.downcast_mut::<PortBindError>() {
        bind.settings = bind.host_port.map(settings_for).unwrap_or_default();
    }
    err
}

/// What a failed start says about publishing a host port
#[derive(Debug, PartialEq)]
struct BindFailure {
    host_port: Option<u16>,
    denied: bool,
}

/// Phrases Docker puts right before the host `address:port` it failed to bind.
/// Docker Engine and Docker Desktop word this differently, and so do releases.
const BIND_ADDRESS_MARKERS: &[&str] = &[
    // Another container already publishes it
    "bind for ",
    // Docker Engine 28: `<host ip>:<host port>:<container ip>:<port>/tcp`
    "bind host port for ",
    // Docker Engine 29+: `<host ip>:<host port>/tcp`
    "bind host port ",
    // Docker Desktop, before the inner `listen tcp` error
    "exposing port tcp ",
    "exposing port udp ",
    // Userland proxy, rootlesskit and Docker Desktop: `listen tcp4 0.0.0.0:80`
    "listen tcp",
    "listen udp",
];

/// Recognize a failed start as a host port problem, and find the port
fn parse_bind_failure(message: &str) -> Option<BindFailure> {
    let lower = message.to_lowercase();
    let host_port = BIND_ADDRESS_MARKERS.iter().find_map(|marker| {
        let rest = &lower[lower.find(marker)? + marker.len()..];
        // `listen tcp4 0.0.0.0:80` puts the address family first
        let address = rest.split_whitespace().take(2).find(|w| w.contains(':'))?;
        host_port_of(address)
    });

    // The port can't always be parsed, but these say it is a port problem.
    // "permission denied" alone is not enough: a mount can fail with it too.
    let port_problem = host_port.is_some()
        || [
            "port is already allocated",
            "address already in use",
            "ports are not available",
        ]
        .iter()
        .any(|phrase| lower.contains(phrase));

    port_problem.then(|| BindFailure {
        host_port,
        denied: lower.contains("permission denied"),
    })
}

/// The host port in an address Docker printed. Anything may follow the port
/// (`/tcp`, `:`, or the container side), so it is read after the host IP.
fn host_port_of(address: &str) -> Option<u16> {
    let after_ip = match address.strip_prefix('[') {
        Some(bracketed) => bracketed.split_once("]:")?.1,
        None => match address.split_once(':')? {
            (ip, rest) if ip.contains('.') => rest,
            // No host IP at all
            (port, _) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => port,
            // Unbracketed IPv6, as in `Bind for :::80`: the port comes last
            _ => address.trim_end_matches(':').rsplit_once(':')?.1,
        },
    };
    let digits = after_ip
        .find(|c: char| !c.is_ascii_digit())
        .map_or(after_ip, |end| &after_ip[..end]);
    digits.parse().ok().filter(|port| *port != 0)
}

/// The first host port in `ports` that something on this machine listens on
fn taken_port(ports: &[PortMapping]) -> Option<u16> {
    ports.iter().find_map(|mapping| {
        let ip = if mapping.loopback {
            Ipv4Addr::LOCALHOST
        } else {
            Ipv4Addr::UNSPECIFIED
        };
        let err = TcpListener::bind((ip, mapping.host)).err()?;
        (err.kind() == ErrorKind::AddrInUse).then_some(mapping.host)
    })
}

/// Name of the container, other than `except`, that publishes host port `port`
fn publisher_of(containers: &[ContainerSummary], port: u16, except: &str) -> Option<String> {
    containers.iter().find_map(|c| {
        let publishes = c
            .ports
            .as_ref()?
            .iter()
            .any(|p| p.public_port == Some(port));
        let name = c.names.as_ref()?.first()?.trim_start_matches('/');
        (publishes && name != except).then(|| name.to_string())
    })
}

/// One entry per host port → container port in a live port map. Ports that
/// are only exposed carry no binding, and Docker repeats a binding for each
/// address family it listens on (`0.0.0.0` and `::`).
fn published_ports_of(container: &str, ports: &PortMap) -> Vec<PublishedPort> {
    let mut published = Vec::new();
    for (key, bindings) in ports {
        // Keys look like `6443/tcp`
        let Some(container_port) = key.split('/').next().and_then(|p| p.parse().ok()) else {
            continue;
        };
        for binding in bindings.iter().flatten() {
            let Some(host_port) = binding.host_port.as_deref().and_then(|p| p.parse().ok()) else {
                continue;
            };
            published.push(PublishedPort {
                host_port,
                container: container.to_string(),
                container_port,
            });
        }
    }
    published.sort();
    published.dedup();
    published
}

/// The cluster index in a k3s command line: its pod network is
/// `10.{42 + 2 * index}.0.0/16`.
fn index_of_cluster_cidr(args: &str) -> Option<u16> {
    let (_, rest) = args.split_once("--cluster-cidr=10.")?;
    let (octet, _) = rest.split_once('.')?;
    let octet: u16 = octet.parse().ok()?;
    let doubled = octet.checked_sub(42)?;
    (doubled % 2 == 0).then_some(doubled / 2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::models::PortSummary;

    #[test]
    fn a_container_listing_is_read_from_a_raw_http_answer() {
        let answer = "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n\
                      [{\"Id\":\"0a1b\",\"Names\":[\"/k8s_POD_api_kube-system_uid_0\"],\
                      \"State\":\"running\"}]\n";
        let containers = parse_container_listing(answer).unwrap();
        assert_eq!(containers.len(), 1);
        assert_eq!(first_name(&containers[0]), "k8s_POD_api_kube-system_uid_0");
        assert_eq!(
            containers[0].state,
            Some(ContainerSummaryStateEnum::RUNNING)
        );

        let refused = "HTTP/1.0 500 Internal Server Error\r\n\r\n{\"message\":\"broken\"}\n";
        let error = parse_container_listing(refused).unwrap_err().to_string();
        assert!(error.contains("500"), "{}", error);
        assert!(error.contains("broken"), "{}", error);
        assert!(parse_container_listing("").is_err());
    }

    #[test]
    fn one_image_is_pulled_whatever_the_reference_leaves_out() {
        for (image, pulled) in [
            ("tools/shoot", "tools/shoot:latest"),
            ("tools/shoot:v1", "tools/shoot:v1"),
            ("localhost:5000/shoot", "localhost:5000/shoot:latest"),
            ("localhost:5000/shoot:v1", "localhost:5000/shoot:v1"),
            ("tools/shoot@sha256:0a1b", "tools/shoot@sha256:0a1b"),
        ] {
            assert_eq!(pull_reference(image), pulled);
        }
    }

    fn summary(name: &str, labels: &[(&str, &str)]) -> ContainerSummary {
        ContainerSummary {
            names: Some(vec![format!("/{}", name)]),
            labels: Some(
                labels
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            ),
            ..Default::default()
        }
    }

    /// Why an engine is refused, going by what decides it in its answers to
    /// `/info` and `/version`; empty when it is not
    fn refusal(cgroup_driver: &str, security: &[&str], components: &[&str]) -> String {
        let info = serde_json::from_value(serde_json::json!({
            "CgroupDriver": cgroup_driver,
            "SecurityOptions": security,
        }))
        .unwrap();
        let components: Vec<_> = components
            .iter()
            .map(|name| serde_json::json!({"Name": name, "Version": "1"}))
            .collect();
        let version =
            serde_json::from_value(serde_json::json!({ "Components": components })).unwrap();
        DockerManager::ensure_supported(&info, &version)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default()
    }

    const DOCKER: &[&str] = &["Engine", "containerd", "runc", "docker-init"];
    const DOCKER_SECURITY: &[&str] = &[
        "name=apparmor,profile=default",
        "name=seccomp,profile=builtin",
        "name=cgroupns",
    ];

    #[test]
    fn a_rootful_docker_is_only_refused_for_the_systemd_driver() {
        let systemd = refusal("systemd", DOCKER_SECURITY, DOCKER);
        assert!(systemd.contains("'systemd' cgroup driver"));
        assert!(systemd.contains("/etc/docker/daemon.json"));
        assert!(systemd.contains("native.cgroupdriver=cgroupfs"));

        assert_eq!(refusal("cgroupfs", DOCKER_SECURITY, DOCKER), "");
        // An engine that told nothing about itself
        assert!(DockerManager::ensure_supported(&Default::default(), &Default::default()).is_ok());
    }

    #[test]
    fn rootless_docker_is_refused_with_any_cgroup_driver() {
        let security = [
            "name=seccomp,profile=builtin",
            "name=rootless",
            "name=cgroupns",
        ];
        let components = [DOCKER, &["rootlesskit", "slirp4netns"]].concat();
        for driver in ["systemd", "none"] {
            let refusal = refusal(driver, &security, &components);
            assert!(refusal.contains("rootless mode"), "{}", refusal);
            assert!(refusal.contains("DOCKER_HOST"));
            assert!(!refusal.contains("daemon.json"));
        }
    }

    #[test]
    fn docker_from_the_snap_is_refused_with_any_cgroup_driver() {
        let refusal = |root: &str, driver: &str| {
            let info = serde_json::from_value(serde_json::json!({
                "DockerRootDir": root,
                "CgroupDriver": driver,
                "SecurityOptions": DOCKER_SECURITY,
            }))
            .unwrap();
            DockerManager::ensure_supported(&info, &Default::default())
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default()
        };
        for driver in ["systemd", "cgroupfs"] {
            let refusal = refusal("/var/snap/docker/common/var-lib-docker", driver);
            assert!(refusal.contains("installed as a snap"), "{}", refusal);
            assert!(refusal.contains("snap disable docker"));
            // Neither the system daemon's file nor its socket, which is the snap's
            assert!(!refusal.contains("daemon.json"));
            assert!(!refusal.contains("DOCKER_HOST"));
        }
        for root in ["/var/lib/docker", "/data/var/snap/docker", "/var/snapshots"] {
            assert_eq!(refusal(root, "cgroupfs"), "");
            assert!(refusal(root, "systemd").contains("/etc/docker/daemon.json"));
        }
    }

    #[test]
    fn podman_is_refused_as_podman_rootless_or_not() {
        let rootful = ["name=apparmor", "name=seccomp,profile=default"];
        let rootless = [&rootful[..], &["name=rootless"]].concat();
        for security in [&rootful[..], &rootless] {
            for driver in ["systemd", "cgroupfs"] {
                let refusal = refusal(
                    driver,
                    security,
                    &["Podman Engine", "Conmon", "OCI Runtime (crun)"],
                );
                assert!(refusal.contains("Podman"), "{}", refusal);
                assert!(refusal.contains("DOCKER_HOST"));
                assert!(!refusal.contains("daemon.json"));
            }
        }
    }

    #[test]
    fn a_port_something_listens_on_is_taken() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_eq!(taken_port(&[PortMapping::loopback(port, 6443)]), Some(port));
        // Port 0 lets the system pick a free one
        assert_eq!(taken_port(&[PortMapping::new(0, 6443)]), None);
    }

    #[test]
    fn server_is_identified_by_role_or_name() {
        let by_role = summary(
            "custom-name",
            &[("k3dev.cluster", "alpha"), ("k3dev.role", "server")],
        );
        assert!(DockerManager::is_cluster_server(&by_role, "alpha"));

        // Containers created before the role label existed only have the name.
        let by_name = summary("alpha-server", &[("k3dev.cluster", "alpha")]);
        assert!(DockerManager::is_cluster_server(&by_name, "alpha"));
    }

    #[test]
    fn pod_containers_are_not_mistaken_for_the_server() {
        // The CRI proxy stamps the cluster label on pod containers too, so the
        // sweep that removes them has to spare the server and nothing else.
        let pause = summary(
            "k8s_POD_nginx-0_default_1234_0",
            &[("k3dev.cluster", "alpha")],
        );
        assert!(!DockerManager::is_cluster_server(&pause, "alpha"));

        // The name fallback is scoped to the cluster being asked about.
        let other = summary("beta-server", &[("k3dev.cluster", "beta")]);
        assert!(!DockerManager::is_cluster_server(&other, "alpha"));
    }

    fn binding(config: &ContainerRunConfig, container_port: u16) -> PortBinding {
        let (exposed, bindings) = DockerManager::port_bindings(config);
        let key = format!("{}/tcp", container_port);
        assert!(exposed.contains(&key));
        bindings[&key].as_ref().unwrap()[0].clone()
    }

    #[test]
    fn ports_publish_on_all_interfaces_by_default() {
        let config = ContainerRunConfig {
            ports: vec![PortMapping::new(6451, 6443)],
            ..Default::default()
        };
        let b = binding(&config, 6443);
        assert_eq!(b.host_ip.as_deref(), Some("0.0.0.0"));
        assert_eq!(b.host_port.as_deref(), Some("6451"));
    }

    #[test]
    fn the_cluster_index_is_read_from_the_k3s_arguments() {
        let args = |cidr: &str| {
            format!(
                "k3s server --docker --cluster-cidr={} --service-cidr=x",
                cidr
            )
        };
        assert_eq!(index_of_cluster_cidr(&args("10.42.0.0/16")), Some(0));
        assert_eq!(index_of_cluster_cidr(&args("10.48.0.0/16")), Some(3));
        // Not one of k3dev's
        assert_eq!(index_of_cluster_cidr(&args("10.43.0.0/16")), None);
        assert_eq!(index_of_cluster_cidr(&args("192.168.0.0/16")), None);
        assert_eq!(index_of_cluster_cidr("k3s server"), None);
    }

    #[test]
    fn host_ports_to_one_container_port_are_all_published() {
        let config = ContainerRunConfig {
            ports: vec![PortMapping::new(8080, 80), PortMapping::new(9090, 80)],
            ..Default::default()
        };
        let (exposed, bindings) = DockerManager::port_bindings(&config);
        assert_eq!(exposed, vec!["80/tcp".to_string()]);
        let hosts: Vec<_> = bindings["80/tcp"]
            .as_ref()
            .unwrap()
            .iter()
            .map(|b| b.host_port.clone().unwrap())
            .collect();
        assert_eq!(hosts, vec!["8080".to_string(), "9090".to_string()]);
    }

    #[test]
    fn loopback_and_docker_assigned_port() {
        let config = ContainerRunConfig {
            ports: vec![PortMapping::loopback(0, 2375)],
            ..Default::default()
        };
        let b = binding(&config, 2375);
        assert_eq!(b.host_ip.as_deref(), Some("127.0.0.1"));
        // No host port: Docker allocates a free one
        assert_eq!(b.host_port, None);
    }

    fn failure(host_port: u16, denied: bool) -> Option<BindFailure> {
        Some(BindFailure {
            host_port: Some(host_port),
            denied,
        })
    }

    #[test]
    fn bind_failures_name_the_host_port() {
        let cases = [
            // Docker Desktop: another container publishes the port
            (
                "Docker responded with status code 500: failed to set up container networking: \
                 driver failed programming external connectivity on endpoint two-server (e001): \
                 Bind for 0.0.0.0:6451 failed: port is already allocated",
                failure(6451, false),
            ),
            // Docker Desktop: a host process holds it
            (
                "ports are not available: exposing port TCP 0.0.0.0:18432 -> 127.0.0.1:0: \
                 listen tcp 0.0.0.0:18432: bind: address already in use",
                failure(18432, false),
            ),
            // Docker Desktop without privileged port mapping
            (
                "ports are not available: exposing port TCP 0.0.0.0:80 -> 0.0.0.0:0: \
                 listen tcp 0.0.0.0:80: bind: permission denied",
                failure(80, true),
            ),
            // Engine 28 prints the whole binding, container side included
            (
                "driver failed programming external connectivity on endpoint web (abc): \
                 failed to bind host port for 0.0.0.0:6451:172.18.0.2:6443/tcp: \
                 address already in use",
                failure(6451, false),
            ),
            (
                "failed to bind host port for [::]:6451:[fd00::2]:6443/tcp: address already in use",
                failure(6451, false),
            ),
            // Engine 29+
            (
                "driver failed programming external connectivity on endpoint web (abc): \
                 failed to bind host port 0.0.0.0:8080/tcp: address already in use",
                failure(8080, false),
            ),
            (
                "failed to bind host port [::]:8443/tcp: address already in use",
                failure(8443, false),
            ),
            // Engine allocator with an IPv6 host address, printed unbracketed
            (
                "Bind for :::8080 failed: port is already allocated",
                failure(8080, false),
            ),
            // Older Engine userland proxy
            (
                "Error starting userland proxy: listen tcp4 0.0.0.0:443: bind: address already in use",
                failure(443, false),
            ),
            // Rootless Docker
            (
                "error while calling RootlessKit PortManager.AddPort(): cannot expose privileged \
                 port 80, you can add 'net.ipv4.ip_unprivileged_port_start=80' to \
                 /etc/sysctl.conf (currently 1024): listen tcp4 0.0.0.0:80: bind: permission denied",
                failure(80, true),
            ),
        ];
        for (message, expected) in cases {
            assert_eq!(parse_bind_failure(message), expected, "{}", message);
        }
    }

    #[test]
    fn bind_failures_without_a_parsable_port_are_still_recognized() {
        assert_eq!(
            parse_bind_failure("ports are not available: something new"),
            Some(BindFailure {
                host_port: None,
                denied: false
            })
        );
    }

    #[test]
    fn mount_errors_are_not_port_errors() {
        // Both used to match the old "bind" / "permission denied" test
        for message in [
            "invalid mount config for type \"bind\": bind source path does not exist: /nope",
            "error mounting \"/data\" to rootfs at \"/data\": permission denied",
        ] {
            assert_eq!(parse_bind_failure(message), None, "{}", message);
        }
    }

    fn published(name: &str, ports: &[u16]) -> ContainerSummary {
        ContainerSummary {
            names: Some(vec![format!("/{}", name)]),
            ports: Some(
                ports
                    .iter()
                    .map(|p| PortSummary {
                        public_port: Some(*p),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        }
    }

    #[test]
    fn the_holder_is_another_container_publishing_the_port() {
        let containers = [
            published("k3dev-router", &[80, 443]),
            published("one-server", &[6451]),
            published("two-server", &[6451]),
        ];
        assert_eq!(
            publisher_of(&containers, 6451, "two-server").as_deref(),
            Some("one-server")
        );
        assert_eq!(
            publisher_of(&containers, 6451, "one-server").as_deref(),
            Some("two-server")
        );
        assert_eq!(publisher_of(&containers, 8080, "two-server"), None);
    }

    fn live(ip: &str, port: &str) -> PortBinding {
        PortBinding {
            host_ip: Some(ip.to_string()),
            host_port: Some(port.to_string()),
        }
    }

    fn port(host_port: u16, container: &str, container_port: u16) -> PublishedPort {
        PublishedPort {
            host_port,
            container: container.to_string(),
            container_port,
        }
    }

    #[test]
    fn published_ports_map_the_host_port_to_the_container_port() {
        let ports = PortMap::from([
            (
                "6443/tcp".to_string(),
                Some(vec![live("127.0.0.1", "6451")]),
            ),
            ("2345/tcp".to_string(), Some(vec![live("0.0.0.0", "2346")])),
        ]);
        assert_eq!(
            published_ports_of("alpha-server", &ports),
            [
                port(2346, "alpha-server", 2345),
                port(6451, "alpha-server", 6443)
            ]
        );
    }

    #[test]
    fn published_ports_list_each_binding_once() {
        // Docker reports a wildcard binding once per address family
        let ports = PortMap::from([
            (
                "443/tcp".to_string(),
                Some(vec![live("0.0.0.0", "443"), live("::", "443")]),
            ),
            (
                "80/tcp".to_string(),
                Some(vec![live("0.0.0.0", "80"), live("::", "80")]),
            ),
        ]);
        assert_eq!(
            published_ports_of("k3dev-router", &ports),
            [port(80, "k3dev-router", 80), port(443, "k3dev-router", 443)]
        );
    }

    #[test]
    fn exposed_ports_without_a_binding_are_not_published() {
        let ports = PortMap::from([
            ("8080/tcp".to_string(), None),
            ("9000/tcp".to_string(), Some(vec![])),
            (
                "9100/tcp".to_string(),
                Some(vec![PortBinding {
                    host_ip: Some("0.0.0.0".to_string()),
                    host_port: None,
                }]),
            ),
        ]);
        assert!(published_ports_of("alpha-server", &ports).is_empty());
    }

    fn bind_error(host_port: Option<u16>, denied: bool) -> PortBindError {
        PortBindError {
            container: "two-server".to_string(),
            host_port,
            denied,
            reused: false,
            holder: None,
            published: Vec::new(),
            settings: Vec::new(),
            macos: true,
            docker_error: "docker said no".to_string(),
        }
    }

    fn api_port() -> Vec<String> {
        vec!["`infrastructure.api_port`".to_string()]
    }

    #[test]
    fn a_taken_port_names_its_holder_and_setting_not_privileged_ports() {
        let err = PortBindError {
            holder: Some("one-server".to_string()),
            settings: api_port(),
            ..bind_error(Some(6451), false)
        };
        let msg = err.to_string();
        assert!(msg.starts_with(
            "Failed to start container 'two-server': \
             host port 6451 is already used by container 'one-server'."
        ));
        // Moving off the port comes before stopping another cluster
        assert!(msg.ends_with(
            "Docker error: docker said no\n\n\
             To fix:\n\
             - Change `infrastructure.api_port` to a free host port\n\
             - Or stop container 'one-server'"
        ));
        assert!(!msg.contains("rivileged"), "{}", msg);
        assert!(!msg.contains("http_port"), "{}", msg);
    }

    #[test]
    fn a_port_held_outside_docker_points_at_lsof() {
        let msg = bind_error(Some(6451), false).to_string();
        assert!(msg.contains("host port 6451 is already in use on this host"));
        assert!(msg.contains("lsof -nP -iTCP:6451 -sTCP:LISTEN"));
        // No setting is known, so none is suggested
        assert!(!msg.contains("infrastructure"), "{}", msg);

        let before_docker = PortBindError {
            docker_error: String::new(),
            ..bind_error(Some(6451), false)
        };
        assert!(!before_docker.to_string().contains("Docker error"));
    }

    #[test]
    fn a_port_published_twice_names_both_settings() {
        let err = PortBindError {
            reused: true,
            settings: vec![
                "`infrastructure.http_port`".to_string(),
                "the `8080:8080` entry in `infrastructure.additional_ports`".to_string(),
            ],
            ..bind_error(Some(8080), false)
        };
        let msg = err.to_string();
        assert!(msg.starts_with(
            "Failed to start container 'two-server': it publishes host port 8080 more than once."
        ));
        assert!(msg.ends_with(
            "To fix:\n\
             - Give `infrastructure.http_port` and the `8080:8080` entry in \
             `infrastructure.additional_ports` different host ports"
        ));
        assert!(!msg.contains("lsof"), "{}", msg);
    }

    #[test]
    fn a_refused_privileged_port_gets_the_platform_fix() {
        let mac = PortBindError {
            settings: vec!["`infrastructure.http_port`".to_string()],
            ..bind_error(Some(80), true)
        };
        let msg = mac.to_string();
        assert!(msg.contains("not allowed to bind host port 80"));
        assert!(msg.contains("- Enable privileged port mapping in Docker Desktop"));
        assert!(msg.ends_with("- Or change `infrastructure.http_port` to a host port above 1023"));

        let linux = PortBindError {
            macos: false,
            ..bind_error(Some(80), true)
        };
        let msg = linux.to_string();
        assert!(msg.contains("ip_unprivileged_port_start"));
        assert!(!msg.contains("Docker Desktop"), "{}", msg);
    }

    #[test]
    fn a_refused_high_port_suggests_only_the_setting() {
        let err = PortBindError {
            settings: api_port(),
            ..bind_error(Some(6451), true)
        };
        let msg = err.to_string();
        assert!(msg.ends_with("To fix:\n- Change `infrastructure.api_port` to a free host port"));
        assert!(!msg.contains("rivileged"), "{}", msg);
    }

    #[test]
    fn an_unknown_port_gets_privileged_advice_only_when_refused() {
        let taken = PortBindError {
            published: vec![80, 443, 6451],
            ..bind_error(None, false)
        };
        let msg = taken.to_string();
        assert!(msg.contains("a host port could not be bound"));
        assert!(msg.contains("Host ports it publishes: 80, 443, 6451"));
        assert!(!msg.contains("rivileged"), "{}", msg);

        let high = PortBindError {
            published: vec![6451],
            ..bind_error(None, true)
        };
        assert!(!high.to_string().contains("rivileged"));

        let low = PortBindError {
            published: vec![80, 443, 6451],
            ..bind_error(None, true)
        };
        assert!(low.to_string().contains("Enable privileged port mapping"));
    }

    #[test]
    fn the_settings_are_named_through_context() {
        let err = anyhow::Error::new(bind_error(Some(6451), false)).context("creating");
        let err = name_port_settings(err, |port| if port == 6451 { api_port() } else { vec![] });
        let bind = err.downcast_ref::<PortBindError>().unwrap();
        assert_eq!(bind.settings, api_port());

        // Other errors pass through untouched
        let other = name_port_settings(anyhow!("boom"), |_| api_port());
        assert_eq!(other.to_string(), "boom");
    }

    /// A request carrying a `/vX.Y` prefix is rejected by any daemon older than
    /// that API version, so a client that has not negotiated must leave it off
    #[tokio::test]
    async fn requests_are_unversioned_before_negotiation() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let socket =
            std::env::temp_dir().join(format!("k3dev-unversioned-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let daemon = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\nOK",
                )
                .await
                .unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });

        let docker = DockerManager::new(socket.clone()).unwrap();
        let _ = docker.client.ping().await;
        let request = daemon.await.unwrap();
        let _ = std::fs::remove_file(&socket);

        assert_eq!(request.split_whitespace().nth(1), Some("/_ping"));
    }
}
