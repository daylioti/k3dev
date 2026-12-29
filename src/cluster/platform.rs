use anyhow::{anyhow, bail, Context, Result};
use bollard::models::SystemInfo;
use bollard::Docker;
use once_cell::sync::Lazy;
use std::path::{Path, PathBuf};

/// Detected CPU architecture
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Architecture {
    Amd64,
    Arm64,
}

/// Whether Docker is local (unix socket) or remote (TCP/SSH)
#[derive(Debug, Clone, PartialEq)]
pub enum DockerLocation {
    /// Docker daemon is on the local machine (unix socket or default)
    Local,
    /// Docker daemon is on a remote machine at the given hostname/IP
    Remote(String),
}

/// Cached Docker location detection (checked once at startup)
static DOCKER_LOCATION: Lazy<DockerLocation> = Lazy::new(detect_docker_location);

/// Check if a hostname is a loopback address (localhost, 127.x.x.x, ::1)
fn is_loopback(host: &str) -> bool {
    if host == "localhost" {
        return true;
    }
    if host == "::1" || host == "[::1]" {
        return true;
    }
    // Check 127.0.0.0/8 range
    if let Ok(addr) = host.parse::<std::net::Ipv4Addr>() {
        return addr.is_loopback();
    }
    false
}

/// Parse hostname from a remote Docker URL (tcp://, ssh://, http://, https://).
/// Returns None for loopback addresses (localhost, 127.x.x.x, ::1) since those
/// are local-via-TCP (e.g., Colima, OrbStack) rather than truly remote.
fn parse_remote_host(url: &str) -> Option<String> {
    for prefix in &["tcp://", "ssh://", "http://", "https://"] {
        if let Some(rest) = url.strip_prefix(prefix) {
            // Strip user@ for ssh://user@host
            let after_user = rest.split('@').next_back().unwrap_or(rest);
            // Strip :port and /path
            let host = after_user.split(':').next().unwrap_or(after_user);
            let host = host.split('/').next().unwrap_or(host);
            if !host.is_empty() {
                // Loopback addresses are local-via-TCP, not truly remote
                if is_loopback(host) {
                    return None;
                }
                return Some(host.to_string());
            }
        }
    }
    None
}

/// Check if the selected Docker endpoint is a TCP/HTTP URL.
/// Returns the full URL if so, None if it's a unix socket or unset.
pub fn docker_host_tcp_url() -> Option<String> {
    docker_endpoint().ok().flatten().filter(|endpoint| {
        ["tcp://", "http://", "https://"]
            .iter()
            .any(|prefix| endpoint.starts_with(prefix))
    })
}

/// The selected Docker endpoint if it is reached over the network. The client
/// has to connect to this URL even when the machine also has a local socket.
pub fn docker_network_endpoint() -> Option<String> {
    docker_endpoint()
        .ok()
        .flatten()
        .filter(|_| docker_host_tcp_url().is_some() || PlatformInfo::is_docker_remote())
}

/// Detect whether Docker is local or remote based on the selected endpoint
fn detect_docker_location() -> DockerLocation {
    let endpoint = docker_endpoint().ok().flatten();
    match endpoint.and_then(|endpoint| parse_remote_host(&endpoint)) {
        Some(remote_host) => DockerLocation::Remote(remote_host),
        None => DockerLocation::Local,
    }
}

/// The Docker endpoint the user selected, as the docker CLI resolves it.
/// Everything that needs to know the daemon starts from here. None means
/// nothing is selected and the well-known sockets are tried.
///
/// Fails when the selected endpoint cannot be used. Another daemon must not
/// take its place: the clusters found and made there would not be the ones
/// meant, and `docker` would not show them. That includes a selected context
/// whose socket is gone, since a stopped tool looks just like a removed one.
fn docker_endpoint() -> Result<Option<String>> {
    let selected = select_docker_endpoint(
        env_var("DOCKER_HOST"),
        env_var("DOCKER_CONTEXT"),
        docker_config_dir(),
    )?;
    let Some((endpoint, selected_by)) = selected else {
        return Ok(None);
    };
    check_endpoint(&endpoint, &selected_by)?;
    Ok(Some(endpoint))
}

/// An environment variable, unset if empty
fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Where the docker CLI keeps its configuration: contexts and registry logins
pub(crate) fn docker_config_dir() -> Option<PathBuf> {
    env_var("DOCKER_CONFIG")
        .map(PathBuf::from)
        .or_else(|| Some(dirs::home_dir()?.join(".docker")))
}

/// Fail with the reason if k3dev cannot connect to the selected `endpoint`
fn check_endpoint(endpoint: &str, selected_by: &str) -> Result<()> {
    match endpoint.split_once("://") {
        Some(("tcp" | "http", _)) => return Ok(()),
        Some(("unix", _)) => {}
        None if endpoint.starts_with('/') => {}
        Some((scheme, _)) => bail!(
            "{selected_by} is {endpoint}, but k3dev does not support Docker over {scheme}://. \
             Use a unix:// socket or a tcp:// address"
        ),
        None => bail!(
            "{selected_by} is {endpoint}, which is neither a unix:// socket nor a tcp:// address"
        ),
    }
    let socket = endpoint_socket(endpoint);
    match socket.try_exists() {
        Ok(true) => Ok(()),
        Ok(false) => bail!(
            "{selected_by} is {endpoint}, but that Docker socket does not exist. \
             Start the Docker it belongs to, or select another one"
        ),
        Err(e) => {
            bail!("{selected_by} is {endpoint}, but that Docker socket is not accessible: {e}")
        }
    }
}

/// The docker CLI's order: DOCKER_HOST, the context named by DOCKER_CONTEXT,
/// the context selected in the CLI's config file.
/// Returns the raw Host string (e.g., "unix:///var/run/docker.sock" or "tcp://remote:2375")
/// and what selected it, for messages
fn select_docker_endpoint(
    host: Option<String>,
    context: Option<String>,
    docker_dir: Option<PathBuf>,
) -> Result<Option<(String, String)>> {
    if let Some(host) = host {
        return Ok(Some((host, "DOCKER_HOST".to_string())));
    }
    let Some(docker_dir) = docker_dir else {
        return Ok(None);
    };
    let from_variable = context.is_some();
    let context_name = context.or_else(|| {
        let config = std::fs::read_to_string(docker_dir.join("config.json")).ok()?;
        let config: serde_json::Value = serde_json::from_str(&config).ok()?;
        Some(config.get("currentContext")?.as_str()?.to_string())
    });

    // "default" context means use default socket — skip context lookup
    let Some(context_name) = context_name.filter(|name| name != "default" && !name.is_empty())
    else {
        return Ok(None);
    };
    let selected_by = if from_variable {
        format!("The Docker context \"{context_name}\" named by DOCKER_CONTEXT")
    } else {
        format!("The Docker context \"{context_name}\" selected with `docker context use`")
    };

    match context_endpoint(&docker_dir, &context_name) {
        Some(endpoint) => Ok(Some((endpoint, selected_by))),
        None => bail!(
            "{selected_by} has no Docker endpoint in {}. `docker context ls` lists the contexts there are",
            docker_dir.display()
        ),
    }
}

/// The Docker endpoint of a context of the docker CLI
fn context_endpoint(docker_dir: &Path, context_name: &str) -> Option<String> {
    let contexts_dir = docker_dir.join("contexts").join("meta");
    let entries = std::fs::read_dir(contexts_dir).ok()?;
    for entry in entries.flatten() {
        let meta_path = entry.path().join("meta.json");
        if let Ok(meta_content) = std::fs::read_to_string(&meta_path) {
            if let Ok(meta) = serde_json::from_str::<serde_json::Value>(&meta_content) {
                let name = meta.get("Name").and_then(|n| n.as_str()).unwrap_or("");
                if name == context_name {
                    return meta
                        .get("Endpoints")
                        .and_then(|e| e.get("docker"))
                        .and_then(|d| d.get("Host"))
                        .and_then(|h| h.as_str())
                        .map(|s| s.to_string());
                }
            }
        }
    }

    None
}

/// Socket path of a `unix://` endpoint; a bare path is taken as it is
fn endpoint_socket(endpoint: &str) -> PathBuf {
    PathBuf::from(endpoint.strip_prefix("unix://").unwrap_or(endpoint))
}

/// Total memory in bytes from the contents of `/proc/meminfo`
fn parse_mem_total(meminfo: &str) -> Option<i64> {
    let kib: i64 = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?
        .trim()
        .strip_suffix(" kB")?
        .parse()
        .ok()?;
    Some(kib * 1024)
}

/// Platform detection and runtime management
pub struct PlatformInfo {
    pub arch: Architecture,
}

impl PlatformInfo {
    /// Detect the current platform
    pub fn detect() -> Result<Self> {
        // Linux and macOS are supported
        if !cfg!(target_os = "linux") && !cfg!(target_os = "macos") {
            return Err(anyhow!(
                "Unsupported platform. k3dev requires Linux or macOS."
            ));
        }

        // Detect WSL1 (syscall translation layer, no real kernel — Docker won't work)
        #[cfg(target_os = "linux")]
        if Self::is_wsl1() {
            return Err(anyhow!(
                "WSL1 detected (no real Linux kernel). k3dev requires WSL2 or native Linux. \
                 Convert with: wsl --set-version <distro> 2"
            ));
        }

        let arch = if cfg!(target_arch = "x86_64") {
            Architecture::Amd64
        } else if cfg!(target_arch = "aarch64") {
            Architecture::Arm64
        } else {
            return Err(anyhow!("Unsupported architecture"));
        };

        Ok(Self { arch })
    }

    /// Name of the operating system k3dev runs on
    pub fn os_name() -> &'static str {
        if cfg!(target_os = "macos") {
            "macOS"
        } else {
            "Linux"
        }
    }

    /// Detect if running under WSL1 (no real Linux kernel)
    /// WSL1 has "Microsoft" in /proc/version but no /proc/sys/fs/binfmt_misc/WSLInterop
    /// WSL2 has a real kernel and WSLInterop exists
    #[cfg(target_os = "linux")]
    fn is_wsl1() -> bool {
        let proc_version = std::fs::read_to_string("/proc/version").unwrap_or_default();
        if !proc_version.contains("microsoft") && !proc_version.contains("Microsoft") {
            return false; // Not WSL at all
        }
        // WSL2 has a real kernel — check for WSLInterop or kernel version >= 4.19
        // WSL1 uses syscall translation and typically reports kernel 4.4.x
        !std::path::Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists()
    }

    /// Detect whether Docker is local or remote.
    /// Result is cached — safe to call frequently.
    pub fn docker_location() -> &'static DockerLocation {
        &DOCKER_LOCATION
    }

    /// Returns true if Docker is running on a remote host (TCP/SSH)
    pub fn is_docker_remote() -> bool {
        matches!(*Self::docker_location(), DockerLocation::Remote(_))
    }

    /// Get the remote Docker host address, if Docker is remote
    pub fn docker_remote_host() -> Option<&'static str> {
        match Self::docker_location() {
            DockerLocation::Remote(host) => Some(host.as_str()),
            DockerLocation::Local => None,
        }
    }

    /// Get the Docker socket path for mounting into the k3s container.
    ///
    /// For local Docker: finds the actual socket file on the filesystem.
    /// For remote Docker: returns `/var/run/docker.sock` (the path on the remote host
    /// where Docker's socket exists — Docker resolves bind mounts on its own host).
    /// For TCP Docker (local-via-TCP): returns `/var/run/docker.sock` as a fallback
    /// path — callers should check `docker_host_tcp_url()` to decide whether to
    /// mount the socket or pass DOCKER_HOST as an env var instead.
    pub async fn docker_socket_path(&self) -> Result<PathBuf> {
        // Remote Docker: the k3s container needs the socket from the remote host.
        // Volume mounts are resolved on the Docker host, so /var/run/docker.sock
        // refers to the remote host's socket, which is correct.
        if Self::is_docker_remote() {
            return Ok(PathBuf::from("/var/run/docker.sock"));
        }

        // TCP Docker (local-via-TCP, e.g., Colima/OrbStack with tcp://127.0.0.1:2375):
        // There's no local socket file to mount. Return the default path; the caller
        // (create_cluster/start_from_snapshot) will skip the socket mount and pass
        // DOCKER_HOST as an env var instead.
        if docker_host_tcp_url().is_some() {
            return Ok(PathBuf::from("/var/run/docker.sock"));
        }

        // Local Docker: find the actual socket file
        if let Some(sock) = Self::local_docker_socket()? {
            return Ok(sock);
        }

        // Provide helpful error with permission diagnostics
        let candidates = Self::docker_socket_candidates();
        let mut error_msg =
            "Docker socket not found. Set DOCKER_HOST or ensure Docker is running.".to_string();

        // Check if a socket exists but might have permission issues
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            for candidate in &candidates {
                let sock = PathBuf::from(candidate);
                if let Ok(meta) = std::fs::metadata(&sock) {
                    let mode = meta.mode();
                    let uid = Self::current_uid().unwrap_or(u32::MAX);
                    if uid != 0 && (mode & 0o006) == 0 {
                        error_msg = format!(
                            "Docker socket found at {} but permission denied. \
                             Add your user to the 'docker' group: sudo usermod -aG docker $USER",
                            candidate
                        );
                        break;
                    }
                }
            }
        }

        let checked = candidates.join(", ");
        Err(anyhow!("{}\nChecked: {}", error_msg, checked))
    }

    /// Get the Docker socket path to use as a bind mount source when creating
    /// the k3s container.
    ///
    /// The daemon resolves the source on its own machine. When that is a VM
    /// (see `DockerManager::runs_in_vm`), the client's socket is only the near
    /// end of a forward: its path does not exist there, and Docker would mount
    /// an empty directory. `/var/run/docker.sock` is where the VM's daemon
    /// listens, and the path Docker Desktop maps to a working socket.
    pub fn docker_socket_mount_source(
        &self,
        socket_path: &std::path::Path,
        daemon_in_vm: bool,
    ) -> String {
        if daemon_in_vm {
            return "/var/run/docker.sock".to_string();
        }
        socket_path.to_string_lossy().to_string()
    }

    /// Whether `info` describes a daemon on another machine than this one, given
    /// this machine's kernel release and total memory in bytes.
    ///
    /// A daemon on this machine reports both exactly as we read them. The kernel
    /// alone would not do, since a VM can run the same distribution as its host,
    /// and neither would the host name, which differs when k3dev itself runs in
    /// a container. What the daemon or this machine leaves out decides nothing.
    pub fn is_other_machine(info: &SystemInfo, kernel: Option<&str>, memory: Option<i64>) -> bool {
        matches!((info.kernel_version.as_deref(), kernel), (Some(d), Some(l)) if d != l)
            || matches!((info.mem_total, memory), (Some(d), Some(l)) if d != l)
    }

    /// This machine's kernel release and total memory, as Docker reports them
    pub fn local_machine() -> (Option<String>, Option<i64>) {
        let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .ok()
            .map(|release| release.trim().to_string());
        let memory = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|meminfo| parse_mem_total(&meminfo));
        (kernel, memory)
    }

    /// Common Docker socket paths to check, in priority order
    fn docker_socket_candidates() -> Vec<String> {
        let mut candidates = vec![
            "/var/run/docker.sock".to_string(),
            "/run/docker.sock".to_string(),
        ];

        #[cfg(unix)]
        if let Some(uid) = Self::current_uid() {
            // Rootless Docker
            candidates.push(format!("/run/user/{}/docker.sock", uid));
            // Podman (rootless) — API-compatible for basic operations
            candidates.push(format!("/run/user/{}/podman/podman.sock", uid));
        }

        // Docker Desktop: ~/.docker/run/docker.sock (macOS) or ~/.docker/desktop/docker.sock (Linux)
        if let Some(home) = dirs::home_dir() {
            candidates.push(
                home.join(".docker")
                    .join("run")
                    .join("docker.sock")
                    .to_string_lossy()
                    .to_string(),
            );
            candidates.push(
                home.join(".docker")
                    .join("desktop")
                    .join("docker.sock")
                    .to_string_lossy()
                    .to_string(),
            );
        }

        // Snap-installed Docker
        candidates.push("/var/snap/docker/current/run/docker.sock".to_string());
        // Podman (rootful)
        candidates.push("/run/podman/podman.sock".to_string());

        candidates
    }

    /// The local daemon's socket: the selected endpoint's, or the first
    /// well-known one that exists if nothing is selected.
    fn local_docker_socket() -> Result<Option<PathBuf>> {
        if let Some(endpoint) = docker_endpoint()? {
            return Ok(Some(endpoint_socket(&endpoint)));
        }
        Ok(Self::docker_socket_candidates()
            .into_iter()
            .map(PathBuf::from)
            .find(|sock| sock.exists()))
    }

    /// The `DOCKER_HOST` a docker CLI needs to reach the daemon k3dev uses.
    /// None if it finds that daemon by itself: the CLI knows the selected
    /// endpoint and the default socket, but not the other well-known ones.
    pub fn docker_cli_host() -> Result<Option<String>> {
        if docker_endpoint()?.is_some() {
            return Ok(None);
        }
        Ok(Self::local_docker_socket()?
            .filter(|used| used != Path::new("/var/run/docker.sock"))
            .map(|used| format!("unix://{}", used.display())))
    }

    /// The user (uid, gid) who ran k3dev through sudo, if one did.
    ///
    /// sudo replaces HOME and most of the environment, so such a process finds
    /// root's configuration, kubeconfig and Docker endpoint, not that user's.
    pub fn sudo_caller() -> Option<(u32, u32)> {
        #[cfg(unix)]
        {
            let id = |name: &str| std::env::var(name).ok()?.parse::<u32>().ok();
            let (uid, gid) = (id("SUDO_UID")?, id("SUDO_GID")?);
            (nix::unistd::geteuid().is_root() && uid != 0).then_some((uid, gid))
        }
        #[cfg(not(unix))]
        None
    }

    /// Get current user's UID (Unix only)
    #[cfg(unix)]
    fn current_uid() -> Option<u32> {
        use std::os::unix::fs::MetadataExt;
        // /proc/self on Linux, current dir metadata as fallback (macOS)
        std::fs::metadata("/proc/self")
            .or_else(|_| std::fs::metadata("."))
            .map(|m| m.uid())
            .ok()
    }

    /// Warning when the host's per-user inotify instance limit has no room for
    /// `clusters` running clusters, with the command that raises it.
    ///
    /// Every pod container's shim, each kubelet and k3s itself hold inotify
    /// instances, all as root on the Docker host.
    /// When they run out kubelet fails to start ("too many open files") and
    /// the cluster never answers. Many distributions default to 128, which
    /// is about three clusters. `None` when it fits, or when the limit that
    /// applies is not this machine's (Docker in a VM or on another host).
    pub fn inotify_shortfall(clusters: usize, daemon_in_vm: bool) -> Option<String> {
        // Measured on an idle single-node cluster: ~20 for k3s, the rest one
        // per pod container shim, plus what the host itself holds.
        const PER_CLUSTER: u64 = 35;
        const BASELINE: u64 = 20;

        if daemon_in_vm || Self::is_docker_remote() {
            return None;
        }
        let limit: u64 = std::fs::read_to_string("/proc/sys/fs/inotify/max_user_instances")
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let need = BASELINE + PER_CLUSTER * clusters as u64;
        (limit < need).then(|| {
            format!(
                "fs.inotify.max_user_instances is {limit}, but {clusters} running cluster(s) need about {need}; \
                 kubelet fails with \"too many open files\" when it runs out. Raise it with \
                 `sudo sysctl fs.inotify.max_user_instances=512` (persist it in /etc/sysctl.d/)"
            )
        })
    }

    /// Detect the host's iptables backend mode ("nft" or "legacy").
    /// K3s should use the same mode to avoid invisible rules.
    ///
    /// Empty when the daemon runs on another machine (in a VM or remote), whose
    /// iptables is not ours. K3s then goes by the rules it finds in its
    /// container's network namespace, which that daemon put there. No mode is a
    /// safe guess: a kernel can lack the tables of either.
    pub fn detect_iptables_mode(daemon_in_vm: bool) -> &'static str {
        if daemon_in_vm || Self::is_docker_remote() {
            return "";
        }
        #[cfg(target_os = "linux")]
        {
            // Check what /usr/sbin/iptables or /sbin/iptables resolves to
            let check_paths = [
                "/usr/sbin/iptables",
                "/sbin/iptables",
                "/usr/bin/iptables",
                "/etc/alternatives/iptables",
            ];
            for path in &check_paths {
                // Follow the full symlink chain to the final binary
                if let Ok(resolved) = std::fs::canonicalize(path) {
                    let resolved_str = resolved.to_string_lossy();
                    if resolved_str.contains("nft") {
                        return "nft";
                    }
                    if resolved_str.contains("legacy") {
                        return "legacy";
                    }
                }
            }
            "legacy"
        }
        #[cfg(not(target_os = "linux"))]
        {
            ""
        }
    }

    /// Connect to Docker using the same socket detection logic as DockerManager.
    /// Checks Docker context and common socket locations.
    pub fn connect_docker() -> Result<Docker> {
        let url = match docker_network_endpoint() {
            Some(url) => url,
            // Unversioned requests, as in DockerManager::connect
            None => format!("unix://{}", Self::find_docker_socket_sync()?.display()),
        };
        Docker::connect_with_host(&url)
            .with_context(|| format!("Failed to connect to Docker at {}", url))
    }

    /// Check if Docker is available and running.
    /// Retries briefly to handle systemd socket activation, where the socket file
    /// exists but the daemon takes a few seconds to start on first connection.
    pub async fn is_docker_available(&self) -> bool {
        let client = match Self::connect_docker() {
            Ok(c) => c,
            Err(_) => return false,
        };

        // First attempt
        if client.ping().await.is_ok() {
            return true;
        }

        // Socket activation: socket exists but daemon may be starting up.
        // Retry a few times with short delays.
        for _ in 0..3 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            if client.ping().await.is_ok() {
                return true;
            }
        }

        false
    }

    /// Find a binary by name, checking PATH first, then Homebrew fallback on macOS.
    /// On ARM64 macOS, Homebrew installs to `/opt/homebrew/bin` which may not be
    /// in PATH for non-interactive shells.
    pub fn find_binary(name: &str) -> Option<PathBuf> {
        if let Ok(path) = which::which(name) {
            return Some(path);
        }

        // On macOS, check Homebrew paths as fallback
        #[cfg(target_os = "macos")]
        {
            let homebrew_paths = ["/opt/homebrew/bin", "/usr/local/bin"];
            for dir in &homebrew_paths {
                let candidate = std::path::Path::new(dir).join(name);
                if candidate.exists() {
                    return Some(candidate);
                }
            }
        }

        None
    }

    /// Check if kubectl is installed
    pub fn is_kubectl_installed(&self) -> bool {
        Self::find_binary("kubectl").is_some()
    }

    /// Check if helm is installed
    pub fn is_helm_installed(&self) -> bool {
        Self::find_binary("helm").is_some()
    }

    /// Find Docker socket path synchronously (for use in spawned tasks).
    /// For remote Docker, returns `/var/run/docker.sock` (the remote host's socket path).
    /// For TCP Docker (local-via-TCP), returns `/var/run/docker.sock` as fallback.
    /// Fails if the selected endpoint cannot be used.
    pub fn find_docker_socket_sync() -> Result<PathBuf> {
        // Remote Docker: return the standard remote socket path
        if Self::is_docker_remote() {
            return Ok(PathBuf::from("/var/run/docker.sock"));
        }

        // TCP Docker (local-via-TCP): no local socket file exists
        if docker_host_tcp_url().is_some() {
            return Ok(PathBuf::from("/var/run/docker.sock"));
        }

        // Fallback to default (DockerManager::new will handle the error)
        Ok(Self::local_docker_socket()?.unwrap_or_else(|| PathBuf::from("/var/run/docker.sock")))
    }

    /// Get all missing prerequisites
    pub async fn get_missing_prerequisites(&self) -> Vec<String> {
        let mut missing = Vec::new();

        if !self.is_docker_available().await {
            missing.push("docker".to_string());
        }

        if !self.is_kubectl_installed() {
            missing.push("kubectl".to_string());
        }

        if !self.is_helm_installed() {
            missing.push("helm".to_string());
        }

        missing
    }
}

/// Tests of what the process environment does. The tests of one binary share
/// that environment, so such a test runs in a process of its own.
#[cfg(test)]
pub(crate) mod test_env {
    const CHILD: &str = "K3DEV_TEST_CHILD";

    /// Run `test`, the calling one, again with `vars` set, and fail if it
    /// fails there. True in that second run, whose turn it is to test.
    pub(crate) fn with_vars(test: &str, vars: &[(&str, &str)]) -> bool {
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([test, "--exact"])
            .env(CHILD, "1")
            .envs(vars.iter().copied())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}"
        );
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A docker CLI config directory with two contexts, `current` selected
    fn docker_dir(test: &str, current: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("k3dev-{}-{}", test, std::process::id()));
        for (name, host) in [("vm", "unix:///vm/docker.sock"), ("far", "tcp://far:2375")] {
            let meta = dir.join("contexts").join("meta").join(name);
            std::fs::create_dir_all(&meta).unwrap();
            std::fs::write(
                meta.join("meta.json"),
                format!(r#"{{"Name":"{name}","Endpoints":{{"docker":{{"Host":"{host}"}}}}}}"#),
            )
            .unwrap();
        }
        std::fs::write(
            dir.join("config.json"),
            format!(r#"{{"currentContext":"{current}"}}"#),
        )
        .unwrap();
        dir
    }

    #[test]
    fn the_docker_endpoint_is_selected_in_the_order_of_the_docker_cli() {
        let dir = docker_dir("endpoint-order", "far");
        let select = |host: Option<&str>, context: Option<&str>| {
            select_docker_endpoint(
                host.map(str::to_string),
                context.map(str::to_string),
                Some(dir.clone()),
            )
        };

        let selected = |host, context| select(host, context).unwrap().map(|(url, _)| url);

        assert_eq!(
            selected(Some("unix:///host.sock"), Some("vm")).as_deref(),
            Some("unix:///host.sock")
        );
        assert_eq!(
            selected(None, Some("vm")).as_deref(),
            Some("unix:///vm/docker.sock")
        );
        assert_eq!(selected(None, None).as_deref(), Some("tcp://far:2375"));
        // Naming the default context overrides the selected one
        assert_eq!(selected(None, Some("default")), None);
        // A context that does not exist is not the same as none
        let error = select(None, Some("unknown")).unwrap_err().to_string();
        assert!(error.contains("\"unknown\" named by DOCKER_CONTEXT"));

        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(selected(None, None), None);
    }

    #[test]
    fn a_selected_context_that_does_not_exist_is_an_error() {
        let dir = docker_dir("endpoint-gone", "removed");
        let error = select_docker_endpoint(None, None, Some(dir.clone())).unwrap_err();
        assert!(error.to_string().contains("\"removed\" selected with"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_endpoint_k3dev_cannot_use_is_named_with_the_reason() {
        for (endpoint, reason) in [
            ("unix:///nonexistent/docker.sock", "does not exist"),
            ("/nonexistent/docker.sock", "does not exist"),
            ("ssh://user@far", "does not support Docker over ssh://"),
            ("https://far:2376", "does not support Docker over https://"),
            ("far:2375", "neither"),
        ] {
            let error = check_endpoint(endpoint, "DOCKER_HOST").unwrap_err();
            let error = error.to_string();
            assert!(
                error.contains(&format!("DOCKER_HOST is {endpoint}")) && error.contains(reason),
                "{error}"
            );
        }
        assert!(check_endpoint("tcp://far:2375", "DOCKER_HOST").is_ok());
        let existing = format!("unix://{}", std::env::temp_dir().display());
        assert!(check_endpoint(&existing, "DOCKER_HOST").is_ok());
    }

    /// Whatever sockets this machine has, none of them is used instead
    #[test]
    fn no_other_daemon_replaces_the_selected_one() {
        let host = "unix:///nonexistent/docker.sock";
        if !test_env::with_vars(
            "cluster::platform::tests::no_other_daemon_replaces_the_selected_one",
            &[("DOCKER_HOST", host)],
        ) {
            return;
        }
        for error in [
            PlatformInfo::find_docker_socket_sync().unwrap_err(),
            PlatformInfo::connect_docker().unwrap_err(),
            PlatformInfo::docker_cli_host().unwrap_err(),
        ] {
            assert!(error.to_string().contains(host), "{error}");
        }
    }

    #[test]
    fn os_name_is_the_one_built_for() {
        assert_eq!(PlatformInfo::os_name().to_lowercase(), std::env::consts::OS);
    }

    const KERNEL: &str = "6.8.0-100-generic";
    const MEMORY: i64 = 16 << 30;

    fn other_machine(kernel: Option<&str>, memory: Option<i64>) -> bool {
        let info = SystemInfo {
            kernel_version: kernel.map(str::to_string),
            mem_total: memory,
            ..Default::default()
        };
        PlatformInfo::is_other_machine(&info, Some(KERNEL), Some(MEMORY))
    }

    #[test]
    fn a_daemon_is_told_apart_by_kernel_or_memory() {
        // Native daemon
        assert!(!other_machine(Some(KERNEL), Some(MEMORY)));
        // Docker Desktop and Rancher Desktop bring a kernel of their own
        assert!(other_machine(Some("6.12.5-linuxkit"), Some(4 << 30)));
        assert!(other_machine(Some("6.6.80-0-virt"), Some(MEMORY)));
        // Colima's VM can run the very kernel its host does
        assert!(other_machine(Some(KERNEL), Some(4 << 30)));
        // Nothing to go by
        assert!(!other_machine(None, None));
    }

    #[test]
    fn mem_total_is_read_in_bytes() {
        let meminfo = "MemTotal:        6067484 kB\nMemFree:          123456 kB\n";
        assert_eq!(parse_mem_total(meminfo), Some(6067484 * 1024));
        assert_eq!(parse_mem_total("MemFree: 1 kB\n"), None);
    }

    #[test]
    fn the_mounted_socket_is_one_the_daemon_can_find() {
        let platform = PlatformInfo {
            arch: Architecture::Amd64,
        };
        let source = |path: &str, in_vm| platform.docker_socket_mount_source(path.as_ref(), in_vm);

        // Native daemon, also one that listens elsewhere
        assert_eq!(
            source("/var/run/docker.sock", false),
            "/var/run/docker.sock"
        );
        assert_eq!(
            source("/var/snap/docker/current/run/docker.sock", false),
            "/var/snap/docker/current/run/docker.sock"
        );
        // A socket forwarded out of a VM: Docker Desktop on Linux and macOS,
        // Colima, Rancher Desktop
        for path in [
            "/home/u/.docker/desktop/docker.sock",
            "/Users/u/.docker/run/docker.sock",
            "/home/u/.config/colima/default/docker.sock",
            "/home/u/.rd/docker.sock",
            "/var/run/docker.sock",
        ] {
            assert_eq!(source(path, true), "/var/run/docker.sock");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn settings_of_this_machine_are_not_taken_for_those_of_a_vm() {
        // More clusters than any limit has room for
        assert_eq!(PlatformInfo::inotify_shortfall(usize::MAX >> 8, true), None);
        assert_eq!(PlatformInfo::detect_iptables_mode(true), "");
    }
}
