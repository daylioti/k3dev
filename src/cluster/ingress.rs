use anyhow::{anyhow, Result};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;
use tokio::fs;
use tokio::sync::mpsc;

use super::config::ClusterConfig;
use super::docker::DockerManager;
use super::kube_ops::KubeOps;
use super::platform::PlatformInfo;
use crate::ui::components::OutputLine;

/// Names another file to keep the ingress hosts in than the system's hosts
/// file: one that needs no root, for trying k3dev out without touching the
/// system's.
pub const HOSTS_FILE_ENV: &str = "K3DEV_HOSTS_FILE";

/// The hosts file k3dev maintains
pub fn hosts_file_path() -> PathBuf {
    match std::env::var_os(HOSTS_FILE_ENV).filter(|path| !path.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => system_hosts_file_path(),
    }
}

/// Get the platform-appropriate hosts file path
fn system_hosts_file_path() -> PathBuf {
    #[cfg(windows)]
    {
        // Windows: C:\Windows\System32\drivers\etc\hosts
        if let Ok(windir) = std::env::var("SystemRoot") {
            PathBuf::from(windir)
                .join("System32")
                .join("drivers")
                .join("etc")
                .join("hosts")
        } else {
            PathBuf::from(r"C:\Windows\System32\drivers\etc\hosts")
        }
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/etc/hosts")
    }
}

/// Does this line carry the pre-multi-cluster `# k3dev-ingress` marker
/// (i.e. without the `[cluster]` suffix)?
fn is_legacy_marker(line: &str) -> bool {
    match line.find("# k3dev-ingress") {
        Some(idx) => !line[idx + "# k3dev-ingress".len()..].starts_with('['),
        None => false,
    }
}

/// Whether `host` can stand in a line of the hosts file. The host of an
/// IngressRoute is free text out of its match rule, and a space, a `#` or a
/// line break in it would add a name, a comment or a whole line of its own.
fn is_hosts_file_name(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '*'))
}

/// Rewrite `current` so that this cluster owns exactly one line per host in
/// `hosts`, returning the new content plus the entries it added.
///
/// Only this cluster's marked lines are dropped; every other cluster's block
/// survives untouched. Legacy unbracketed `# k3dev-ingress` lines predate
/// multi-cluster support and are cleaned up once, since no cluster claims them.
/// An empty `hosts` therefore strips this cluster's lines instead of leaving
/// them behind, which is what makes a destroyed cluster stop resolving.
fn rewrite_hosts(
    current: &str,
    marker: &str,
    target_ip: &str,
    hosts: &[String],
) -> (String, Vec<String>) {
    let cleaned: Vec<&str> = current
        .lines()
        .filter(|line| !line.contains(marker) && !is_legacy_marker(line))
        .collect();

    let mut new_entries: Vec<String> = hosts
        .iter()
        .map(|host| format!("{} {} {}", target_ip, host, marker))
        .collect();
    new_entries.sort();

    let mut content = cleaned.join("\n");
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    if !new_entries.is_empty() {
        content.push_str(&new_entries.join("\n"));
        content.push('\n');
    }

    (content, new_entries)
}

/// Whether a rewrite is this cluster's to ask for
#[derive(Debug, PartialEq)]
enum HostsChange {
    /// This cluster's lines already match `entries`. Only harmless legacy
    /// lines, or the position of the block among other clusters' blocks,
    /// would change.
    None { legacy_lines: usize },
    /// This cluster's lines have to change, or a legacy line overrides one
    Own,
}

/// Decide from this cluster's own lines, not from the whole file: the rewrite
/// also drops legacy lines and moves this cluster's block to the end, and
/// neither is worth asking for root on every start and destroy.
fn hosts_change(current: &str, marker: &str, entries: &[String]) -> HostsChange {
    let mut own: Vec<&str> = current
        .lines()
        .filter(|line| line.contains(marker))
        .map(str::trim)
        .collect();
    own.sort_unstable();
    if own != entries {
        return HostsChange::Own;
    }

    // The first line naming a host wins, and legacy lines sit above this
    // cluster's block: one that sends this cluster's host elsewhere has to go.
    let legacy: Vec<&str> = current.lines().filter(|l| is_legacy_marker(l)).collect();
    let overridden = entries.iter().any(|entry| {
        let mut words = entry.split_whitespace();
        let (Some(ip), Some(host)) = (words.next(), words.next()) else {
            return false;
        };
        legacy.iter().any(|line| {
            let mut words = line.split_whitespace();
            words.next() != Some(ip) && words.take_while(|w| !w.starts_with('#')).any(|w| w == host)
        })
    });
    if overridden {
        HostsChange::Own
    } else {
        HostsChange::None {
            legacy_lines: legacy.len(),
        }
    }
}

/// Health status for an ingress endpoint
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IngressHealthStatus {
    /// Healthy - 2xx response
    Healthy,
    /// Warning - 3xx, 4xx response (accessible but issues)
    Warning,
    /// Error - 5xx, timeout, connection refused
    Error,
    /// Unknown - not yet checked
    Unknown,
}

impl IngressHealthStatus {
    /// Get a colored dot character for display
    pub fn dot(&self) -> &'static str {
        match self {
            IngressHealthStatus::Healthy => "●", // Will be styled green
            IngressHealthStatus::Warning => "●", // Will be styled yellow
            IngressHealthStatus::Error => "●",   // Will be styled red
            IngressHealthStatus::Unknown => "○", // Empty circle
        }
    }
}

/// Ingress entry with host and all its paths
#[derive(Debug, Clone, PartialEq)]
pub struct IngressEntry {
    pub host: String,
    pub paths: Vec<String>,
}

/// Health checker for ingress endpoints
pub struct IngressHealthChecker;

impl IngressHealthChecker {
    /// Check health of a single endpoint (host + path)
    async fn check_endpoint(
        client: &reqwest::Client,
        host: &str,
        http_port: u16,
        path: &str,
    ) -> IngressHealthStatus {
        let url = endpoint_url(host, http_port, path);
        match client.get(&url).send().await {
            Ok(resp) => match resp.status().as_u16() {
                200..=299 => IngressHealthStatus::Healthy,
                300..=499 => IngressHealthStatus::Warning,
                _ => IngressHealthStatus::Error,
            },
            Err(_) => IngressHealthStatus::Error,
        }
    }

    /// Check health of multiple endpoints in parallel, on the host port the
    /// cluster's HTTP is served at (`infrastructure.http_port`).
    /// Key format: "host|path" (e.g., "example.com|/api")
    pub async fn check_endpoints(
        entries: &[IngressEntry],
        http_port: u16,
    ) -> HashMap<String, IngressHealthStatus> {
        let mut results = HashMap::new();

        // Build list of all host+path combinations
        let mut endpoints: Vec<(String, String)> = Vec::new();
        for entry in entries {
            for path in &entry.paths {
                endpoints.push((entry.host.clone(), path.clone()));
            }
        }

        // One client for the round: building one loads the TLS roots. A proxy
        // could not reach the cluster.
        let Ok(client) = reqwest::Client::builder()
            .no_proxy()
            .danger_accept_invalid_certs(true)
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build()
        else {
            return endpoints
                .into_iter()
                .map(|(host, path)| (format!("{}|{}", host, path), IngressHealthStatus::Error))
                .collect();
        };

        // Check all endpoints in parallel
        let client = &client;
        let futures: Vec<_> = endpoints
            .into_iter()
            .map(|(host, path)| async move {
                let status = Self::check_endpoint(client, &host, http_port, &path).await;
                let key = format!("{}|{}", host, path);
                (key, status)
            })
            .collect();

        let checked = futures::future::join_all(futures).await;

        for (key, status) in checked {
            results.insert(key, status);
        }

        results
    }
}

/// Where a browser on this machine finds an ingress path. The port is left
/// out when it is HTTP's own, as it is in the address bar.
fn endpoint_url(host: &str, http_port: u16, path: &str) -> String {
    if http_port == 80 {
        format!("http://{}{}", host, path)
    } else {
        format!("http://{}:{}{}", host, http_port, path)
    }
}

/// What a caller about to ask for root to write /etc/hosts says
pub const ASKING_FOR_ROOT: &str = "Requesting elevated privileges to update /etc/hosts...";

/// A cluster's hosts, still to be written to /etc/hosts by someone who may.
///
/// Not the file's new content: asking for the right to write takes as long as
/// a person takes to answer, and another cluster may write its own lines
/// meanwhile. They would be lost to content worked out before the question.
#[derive(Debug, Clone)]
pub struct PendingHosts {
    marker: String,
    target_ip: String,
    hosts: Vec<String>,
}

impl PendingHosts {
    /// What the file has to hold, going by what it holds now
    pub async fn content(&self) -> Result<String> {
        let current = read_hosts_file(&hosts_file_path()).await?;
        Ok(rewrite_hosts(&current, &self.marker, &self.target_ip, &self.hosts).0)
    }
}

/// The hosts file as it is. Only a missing file counts as empty: a rewrite
/// keeps every line it read, so treating an unreadable file as empty would
/// replace it with one cluster's lines alone.
async fn read_hosts_file(path: &std::path::Path) -> Result<String> {
    match fs::read_to_string(path).await {
        Ok(content) => Ok(content),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(anyhow::Error::new(e).context(format!("Failed to read {}", path.display()))),
    }
}

/// Result of an /etc/hosts update attempt. Reporting it is up to the caller.
pub enum HostsUpdateResult {
    /// No update was needed (all `count` hosts already present)
    NoUpdateNeeded { count: usize },
    /// Successfully written directly (had write permission)
    WrittenDirectly { count: usize },
    /// Needs elevated privileges — contains the full file content to write, and
    /// what to do by hand instead, line by line
    NeedsSudo {
        content: PendingHosts,
        count: usize,
        advice: Vec<String>,
    },
    /// Hosts file is read-only (NixOS, MicroOS, etc.) — contains what to do by
    /// hand, line by line
    ReadOnly { advice: Vec<String> },
}

impl HostsUpdateResult {
    /// The outcome, for an operation's output. `NeedsSudo` is none yet: what
    /// comes of it depends on whether the caller can ask for root.
    pub fn report(&self) -> Vec<OutputLine> {
        match self {
            Self::NoUpdateNeeded { count: 0 } => vec![OutputLine::success(
                "No ingress hosts, and no entries of this cluster in /etc/hosts",
            )],
            Self::NoUpdateNeeded { .. } => vec![OutputLine::success(
                "This cluster's /etc/hosts entries are up to date",
            )],
            Self::WrittenDirectly { count: 0 } => vec![OutputLine::success(
                "Removed this cluster's /etc/hosts entries",
            )],
            Self::WrittenDirectly { count } => vec![OutputLine::success(format!(
                "Updated /etc/hosts with {} entries",
                count
            ))],
            Self::NeedsSudo { .. } => Vec::new(),
            Self::ReadOnly { advice } => {
                std::iter::once(OutputLine::warning("/etc/hosts is read-only"))
                    .chain(advice.iter().map(OutputLine::info))
                    .collect()
            }
        }
    }
}

/// Headings of the lines to remove and to add, where the file can be edited
const EDIT_FILE: [&str; 2] = [
    "Remove these lines from /etc/hosts:",
    "Add these lines at the end of /etc/hosts:",
];
/// The same where the system generates the file
const EDIT_SYSTEM_CONFIG: [&str; 2] = [
    "Remove these entries from your system config:",
    "Add these entries to your system config:",
];

/// What to do by hand to get what `rewrite_hosts` makes of `current`, given the
/// `entries` it returned: the lines to remove, and those to add at the end.
///
/// The rewrite moves this cluster's lines to the end, in order. Only the lines
/// that are there already stay, and are not mentioned; one that has to move is
/// in both lists.
fn manual_advice(
    current: &str,
    marker: &str,
    entries: &[String],
    headings: [&str; 2],
) -> Vec<String> {
    let dropped = |line: &str| line.contains(marker) || is_legacy_marker(line);
    let lines: Vec<&str> = current.lines().collect();
    let end = lines
        .iter()
        .rposition(|line| !dropped(line))
        .map_or(0, |last| last + 1);

    let mut kept = 0;
    let mut remove = Vec::new();
    for (i, line) in lines.iter().enumerate().filter(|(_, l)| dropped(l)) {
        // Of a line that is there twice, "remove it" could not say which one
        let once = lines.iter().filter(|l| *l == line).count() == 1;
        if i >= end && once && entries.get(kept).is_some_and(|entry| entry == line) {
            kept += 1;
        } else {
            remove.push(line.trim().to_string());
        }
    }

    let mut advice = Vec::new();
    for (heading, lines) in headings.into_iter().zip([&remove[..], &entries[kept..]]) {
        if !lines.is_empty() {
            advice.push(heading.to_string());
            advice.extend(lines.iter().map(|line| format!("  {}", line)));
        }
    }
    advice
}

/// The hosts /etc/hosts should list for a cluster, from what asking it gave.
///
/// A lookup that failed says nothing about the cluster's ingresses, so it only
/// counts as "none" for a cluster that is `gone`; otherwise it is an error, and
/// the entries stay as they are.
fn hosts_to_publish(
    lookup: Result<Vec<String>>,
    gone: bool,
    cluster_name: &str,
    under_sudo: bool,
) -> Result<Vec<String>> {
    match lookup {
        Ok(hosts) => Ok(hosts),
        Err(_) if gone => Ok(Vec::new()),
        Err(e) => {
            let hint = if under_sudo {
                ". Under sudo, k3dev uses root's kubeconfig and configuration: run it without \
                 sudo, it asks for root only to write the file"
            } else {
                ""
            };
            Err(anyhow!(
                "/etc/hosts was left as it is, because cluster '{}' could not be asked for its \
                 ingress hosts ({:#}){}",
                cluster_name,
                e,
                hint
            ))
        }
    }
}

/// Ingress manager for /etc/hosts updates
pub struct IngressManager {
    cluster_name: String,
    container_name: String,
    hosts_marker: String,
    domain: Option<String>,
    /// IP address to use in /etc/hosts entries (127.0.0.1 for local, remote host IP for remote Docker)
    target_ip: String,
    kube_ops: KubeOps,
}

impl IngressManager {
    /// Build a manager bound to one cluster: its own hosts marker, its own
    /// domain and its own kubeconfig context. Two clusters would otherwise
    /// rewrite each other's /etc/hosts block every `HostsRefresh` tick.
    pub fn for_cluster(config: &ClusterConfig) -> Self {
        let target_ip = PlatformInfo::docker_remote_host()
            .unwrap_or("127.0.0.1")
            .to_string();
        Self {
            cluster_name: config.cluster_name.clone(),
            container_name: config.container_name.clone(),
            hosts_marker: config.hosts_marker(),
            domain: Some(config.domain.clone()),
            target_ip,
            kube_ops: KubeOps::for_cluster(config),
        }
    }

    /// Use an already connected client for the cluster API. Only the desktop
    /// app, linked from the library, calls it: the binary's own build of this
    /// module sees no caller.
    #[allow(dead_code)]
    pub fn with_client(mut self, client: kube::Client) -> Self {
        self.kube_ops = self.kube_ops.with_client(client);
        self
    }

    /// Get the Traefik dashboard domain based on configured domain
    pub fn traefik_dashboard_domain(&self) -> Option<String> {
        self.domain.as_ref().map(|d| format!("traefik.{}", d))
    }

    /// Get all ingress hosts from the cluster. Fails when any part of the
    /// answer is missing, so that an empty list means there are none.
    pub async fn get_ingress_hosts(&mut self) -> Result<Vec<String>> {
        let mut hosts = HashSet::new();

        // Add Traefik dashboard host if domain is configured and Traefik is deployed
        if let Some(traefik_domain) = self.traefik_dashboard_domain() {
            if self.is_traefik_deployed().await? {
                hosts.insert(traefik_domain);
            }
        }

        // Get standard Ingress resources
        for ingress in self.kube_ops.list_ingresses().await? {
            if !ingress.host.is_empty() {
                hosts.insert(ingress.host);
            }
        }

        // Get Traefik IngressRoute resources
        for ir in self.kube_ops.list_ingressroutes().await? {
            if !ir.host.is_empty() {
                hosts.insert(ir.host);
            }
        }

        let (hosts, skipped): (Vec<String>, Vec<String>) =
            hosts.into_iter().partition(|host| is_hosts_file_name(host));
        for host in skipped {
            tracing::warn!(
                host = %host.escape_debug(),
                "Skipping an ingress host that is not a host name"
            );
        }
        Ok(hosts)
    }

    /// Check if Traefik is deployed in the cluster
    async fn is_traefik_deployed(&mut self) -> Result<bool> {
        self.kube_ops.service_exists("traefik", "kube-system").await
    }

    /// Get all ingress entries with their paths from the cluster
    pub async fn get_ingress_entries(&mut self) -> Result<Vec<IngressEntry>> {
        let mut host_paths: HashMap<String, HashSet<String>> = HashMap::new();

        // Add Traefik dashboard if domain is configured and Traefik is deployed
        if let Some(traefik_domain) = self.traefik_dashboard_domain() {
            if self.is_traefik_deployed().await.unwrap_or(false) {
                let entry = host_paths.entry(traefik_domain).or_default();
                entry.insert("/dashboard/".to_string());
            }
        }

        // Get standard Ingress resources with paths
        if let Ok(ingresses) = self.kube_ops.list_ingresses().await {
            for ingress in ingresses {
                if !ingress.host.is_empty() {
                    let entry = host_paths.entry(ingress.host).or_default();
                    for path in ingress.paths {
                        entry.insert(path);
                    }
                }
            }
        }

        // Get Traefik IngressRoute resources with paths
        if let Ok(ingressroutes) = self.kube_ops.list_ingressroutes().await {
            for ir in ingressroutes {
                if !ir.host.is_empty() {
                    let entry = host_paths.entry(ir.host).or_default();
                    entry.insert(ir.path);
                }
            }
        }

        // Convert to IngressEntry list
        let mut entries: Vec<IngressEntry> = host_paths
            .into_iter()
            .map(|(host, paths)| {
                let mut paths: Vec<String> = paths.into_iter().collect();
                paths.sort();
                IngressEntry { host, paths }
            })
            .collect();

        entries.sort_by(|a, b| a.host.cmp(&b.host));
        Ok(entries)
    }

    /// Read ALL hosts from /etc/hosts that point to our target IP (for checking if domain is resolvable)
    pub async fn get_all_hosts_from_etc_hosts(&self) -> HashSet<String> {
        let hosts_path = hosts_file_path();
        let content = fs::read_to_string(&hosts_path).await.unwrap_or_default();

        let mut hosts = HashSet::new();
        for line in content.lines() {
            let line = line.trim();
            // Skip comments and empty lines
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            // Line format: "<ip> hostname [hostname2 ...]"
            let parts: Vec<&str> = line.split_whitespace().collect();
            // Match 127.0.0.1 (always) and the configured target IP (may be remote host)
            if parts.len() >= 2 && (parts[0] == "127.0.0.1" || parts[0] == self.target_ip) {
                // Add all hostnames on this line (there can be multiple)
                for hostname in &parts[1..] {
                    // Stop at comment
                    if hostname.starts_with('#') {
                        break;
                    }
                    hosts.insert(hostname.to_string());
                }
            }
        }
        hosts
    }

    /// Get hosts that are NOT in /etc/hosts (for UI indication)
    pub async fn get_missing_hosts(&mut self) -> Result<HashSet<String>> {
        let ingress_hosts: HashSet<String> = self.get_ingress_hosts().await?.into_iter().collect();

        if ingress_hosts.is_empty() {
            return Ok(HashSet::new());
        }

        // Check ALL hosts in /etc/hosts (not just k3dev marked ones)
        let etc_hosts = self.get_all_hosts_from_etc_hosts().await;

        // Return hosts that are in ingress but not in /etc/hosts
        Ok(ingress_hosts.difference(&etc_hosts).cloned().collect())
    }

    /// Whether Docker confirms that this cluster no longer exists. Root's
    /// Docker endpoint may be another daemon than the user's, so under sudo a
    /// missing container proves nothing.
    async fn cluster_is_gone(&self) -> bool {
        if PlatformInfo::sudo_caller().is_some() {
            return false;
        }
        match DockerManager::from_default_socket() {
            Ok(docker) => docker.container_missing(&self.container_name).await,
            Err(_) => false,
        }
    }

    /// Update /etc/hosts with ingress entries.
    /// Returns a result indicating what happened or what action is needed.
    /// Fails, without touching the file, when the cluster exists but cannot be
    /// asked.
    pub async fn update_hosts(
        &mut self,
        output_tx: Option<mpsc::Sender<OutputLine>>,
    ) -> Result<HostsUpdateResult> {
        let lookup = self.get_ingress_hosts().await;
        let gone = lookup.is_err() && self.cluster_is_gone().await;
        let under_sudo = PlatformInfo::sudo_caller().is_some();
        let hosts = hosts_to_publish(lookup, gone, &self.cluster_name, under_sudo)?;
        self.publish_hosts(hosts, output_tx).await
    }

    /// Drop this cluster's /etc/hosts entries, for a caller that has just
    /// destroyed it.
    pub async fn remove_hosts(
        &self,
        output_tx: Option<mpsc::Sender<OutputLine>>,
    ) -> Result<HostsUpdateResult> {
        self.publish_hosts(Vec::new(), output_tx).await
    }

    /// Make `hosts` this cluster's /etc/hosts entries
    async fn publish_hosts(
        &self,
        hosts: Vec<String>,
        output_tx: Option<mpsc::Sender<OutputLine>>,
    ) -> Result<HostsUpdateResult> {
        let hosts_path = hosts_file_path();
        let current_content = read_hosts_file(&hosts_path).await?;

        let (final_content, new_entries) = rewrite_hosts(
            &current_content,
            &self.hosts_marker,
            &self.target_ip,
            &hosts,
        );

        if let HostsChange::None { legacy_lines } =
            hosts_change(&current_content, &self.hosts_marker, &new_entries)
        {
            // Lines from the single-cluster k3dev belong to no cluster, so none
            // asks for root over them: drop them only if the file is writable
            // anyway.
            if legacy_lines > 0 {
                let note = if fs::write(&hosts_path, &final_content).await.is_ok() {
                    format!(
                        "Removed {} /etc/hosts lines left by an older k3dev",
                        legacy_lines
                    )
                } else {
                    format!(
                        "/etc/hosts has {} lines from an older k3dev, ending in \
                         `# k3dev-ingress`. They stay because the file isn't writable; \
                         delete them by hand to drop them",
                        legacy_lines
                    )
                };
                if let Some(tx) = &output_tx {
                    let _ = tx.send(OutputLine::info(note)).await;
                }
            }
            return Ok(HostsUpdateResult::NoUpdateNeeded { count: hosts.len() });
        }

        if hosts.is_empty() {
            // Nothing to publish, but the file still carries this cluster's
            // lines from an earlier run: rewriting strips them, which is how a
            // destroyed cluster stops resolving.
            if let Some(tx) = &output_tx {
                let _ = tx
                    .send(OutputLine::info(
                        "No ingress hosts left, so this cluster's /etc/hosts entries have to go",
                    ))
                    .await;
            }
        }

        // Check if hosts file is on a read-only filesystem (NixOS, MicroOS, etc.)
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if let Ok(meta) = std::fs::metadata(&hosts_path) {
                let mode = meta.mode();
                let uid = meta.uid();
                let is_root = std::fs::metadata("/proc/self")
                    .map(|m| m.uid() == 0)
                    .unwrap_or(false);
                if !is_root && uid == 0 && (mode & 0o200) == 0 {
                    return Ok(HostsUpdateResult::ReadOnly {
                        advice: manual_advice(
                            &current_content,
                            &self.hosts_marker,
                            &new_entries,
                            EDIT_SYSTEM_CONFIG,
                        ),
                    });
                }
            }
        }

        // Try to write directly first (works if run as root or have write permissions)
        if fs::write(&hosts_path, &final_content).await.is_ok() {
            return Ok(HostsUpdateResult::WrittenDirectly { count: hosts.len() });
        }

        // Needs elevated privileges — caller must handle this
        Ok(HostsUpdateResult::NeedsSudo {
            content: PendingHosts {
                marker: self.hosts_marker.clone(),
                target_ip: self.target_ip.clone(),
                hosts: hosts.clone(),
            },
            count: hosts.len(),
            advice: manual_advice(
                &current_content,
                &self.hosts_marker,
                &new_entries,
                EDIT_FILE,
            ),
        })
    }

    /// Show current ingress hosts
    pub async fn show_hosts(&mut self, output_tx: mpsc::Sender<OutputLine>) -> Result<()> {
        let hosts = match self.get_ingress_hosts().await {
            Ok(hosts) => hosts,
            Err(e) => {
                let _ = output_tx
                    .send(OutputLine::info(format!(
                        "Ingress hosts unknown, the cluster could not be asked: {:#}",
                        e
                    )))
                    .await;
                return Ok(());
            }
        };

        if hosts.is_empty() {
            let _ = output_tx
                .send(OutputLine::info("No ingress hosts found"))
                .await;
            return Ok(());
        }

        let _ = output_tx
            .send(OutputLine::info("=== Ingress Hosts ==="))
            .await;
        for host in hosts {
            let _ = output_tx
                .send(OutputLine::info(format!("  {}", host)))
                .await;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn health_is_asked_on_the_port_the_cluster_is_served_at() {
        assert_eq!(super::endpoint_url("app.test", 80, "/"), "http://app.test/");
        assert_eq!(
            super::endpoint_url("app.test", 8080, "/api"),
            "http://app.test:8080/api"
        );
    }

    use super::{
        hosts_change, hosts_to_publish, is_hosts_file_name, manual_advice, rewrite_hosts,
        HostsChange, HostsUpdateResult, EDIT_FILE, EDIT_SYSTEM_CONFIG,
    };

    const MINE: &str = "# k3dev-ingress[alpha]";
    const THEIRS: &str = "# k3dev-ingress[beta]";

    fn hosts(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn only_a_host_name_gets_into_the_hosts_file() {
        for name in [
            "app.alpha.dev",
            "my-app_1.alpha.dev",
            "*.alpha.dev",
            "localhost",
        ] {
            assert!(is_hosts_file_name(name), "{name}");
        }
        let too_long = "a".repeat(254);
        for name in [
            "",
            "app.alpha.dev other.name",
            "app.alpha.dev\n10.0.0.1 registry.example",
            "app.alpha.dev\r",
            "app.alpha.dev\tother.name",
            "app.alpha.dev#",
            "app.alpha.dev/path",
            "äpp.alpha.dev",
            too_long.as_str(),
        ] {
            assert!(!is_hosts_file_name(name), "{name:?}");
        }
    }

    #[test]
    fn an_outcome_is_reported_once_and_a_pending_one_not_at_all() {
        let report = |result: HostsUpdateResult| -> Vec<String> {
            result.report().into_iter().map(|l| l.content).collect()
        };
        for count in [0, 2] {
            assert_eq!(report(HostsUpdateResult::NoUpdateNeeded { count }).len(), 1);
            assert_eq!(
                report(HostsUpdateResult::WrittenDirectly { count }).len(),
                1
            );
        }
        let advice = vec!["Remove these:".to_string(), "  line".to_string()];
        assert!(report(HostsUpdateResult::NeedsSudo {
            content: super::PendingHosts {
                marker: "# k3dev-ingress[alpha]".to_string(),
                target_ip: "127.0.0.1".to_string(),
                hosts: Vec::new(),
            },
            count: 1,
            advice: advice.clone(),
        })
        .is_empty());
        assert_eq!(
            report(HostsUpdateResult::ReadOnly { advice }),
            ["/etc/hosts is read-only", "Remove these:", "  line"]
        );
    }

    #[test]
    fn advice_covers_every_changed_line() {
        let line = |host: &str, marker: &str| format!("127.0.0.1 {} {}", host, marker);
        let current = [
            "127.0.0.1 localhost".to_string(),
            line("old.dev", "# k3dev-ingress"),
            line("other.dev", THEIRS),
            line("gone.dev", MINE),
            line("kept.dev", MINE),
        ]
        .join("\n");
        let indented = |host: &str, marker: &str| format!("  {}", line(host, marker));
        let remove = "Remove these entries from your system config:".to_string();
        let add = "Add these entries to your system config:".to_string();

        let entries = [line("kept.dev", MINE), line("new.dev", MINE)];
        assert_eq!(
            manual_advice(&current, MINE, &entries, EDIT_SYSTEM_CONFIG),
            [
                remove.clone(),
                indented("old.dev", "# k3dev-ingress"),
                indented("gone.dev", MINE),
                add.clone(),
                indented("new.dev", MINE),
            ]
        );
        // A destroyed cluster has nothing to add
        assert_eq!(
            manual_advice(&line("gone.dev", MINE), MINE, &[], EDIT_SYSTEM_CONFIG),
            [remove, indented("gone.dev", MINE)]
        );
        assert_eq!(
            manual_advice(
                "127.0.0.1 localhost",
                MINE,
                &entries[..1],
                EDIT_SYSTEM_CONFIG
            ),
            [add, indented("kept.dev", MINE)]
        );
    }

    /// Do to `current` what `advice` says, as a user would
    fn follow(advice: &[String], current: &str) -> String {
        let add_at = advice.iter().position(|line| line == EDIT_FILE[1]);
        let (remove, add) = advice.split_at(add_at.unwrap_or(advice.len()));
        let listed = |line: &&str| remove.iter().any(|r| r.trim() == line.trim());
        current
            .lines()
            .filter(|line| !listed(line))
            .chain(add.iter().skip(1).map(|line| line.trim()))
            .map(|line| format!("{line}\n"))
            .collect()
    }

    #[test]
    fn following_the_advice_gives_the_file_k3dev_would_write() {
        let mine = |host: &str| format!("127.0.0.1 {host} {MINE}\n");
        let (a, b, c) = (mine("a.dev"), mine("b.dev"), mine("c.dev"));
        let theirs = format!("127.0.0.1 a.dev {THEIRS}\n");
        let legacy = "10.0.0.5 b.dev # k3dev-ingress\n";
        let moved = format!("10.0.0.5 b.dev {MINE}\n");
        for current in [
            String::new(),
            "127.0.0.1 localhost".to_string(),
            format!("127.0.0.1 localhost\n{theirs}{a}{c}"),
            format!("127.0.0.1 localhost\n{a}{c}{theirs}"),
            format!("{a}{theirs}{b}{c}"),
            format!("{theirs}{c}{b}{a}"),
            format!("{theirs}{a}{a}{b}"),
            format!("{a}{theirs}{a}{b}"),
            format!("{legacy}{theirs}{a}{legacy}{b}"),
            format!("{theirs}{a}{moved}{c}\n# the end\n"),
            format!("{theirs}  {a}{b}"),
        ] {
            for wanted in [
                &[][..],
                &["b.dev"],
                &["b.dev", "a.dev"],
                &["c.dev", "a.dev"],
            ] {
                let (content, entries) = rewrite_hosts(&current, MINE, "127.0.0.1", &hosts(wanted));
                let advice = manual_advice(&current, MINE, &entries, EDIT_FILE);
                assert_eq!(
                    follow(&advice, &current),
                    content,
                    "{wanted:?} in\n{current}\nby\n{advice:#?}"
                );
            }
        }
    }

    #[test]
    fn a_failed_lookup_is_not_an_empty_answer() {
        let failed = || Err(anyhow::anyhow!("connection refused"));

        // The cluster answered: that is what the file should say, even if it
        // is nothing
        assert!(hosts_to_publish(Ok(Vec::new()), false, "alpha", false)
            .unwrap()
            .is_empty());
        assert_eq!(
            hosts_to_publish(Ok(hosts(&["app.alpha.dev"])), false, "alpha", false).unwrap(),
            hosts(&["app.alpha.dev"])
        );
        // It is gone, so nothing answers and its entries can go
        assert!(hosts_to_publish(failed(), true, "alpha", false)
            .unwrap()
            .is_empty());

        // It exists and did not answer
        let error = hosts_to_publish(failed(), false, "alpha", false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("alpha") && error.contains("connection refused"));
        assert!(!error.contains("sudo"));
        let error = hosts_to_publish(failed(), false, "alpha", true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("without sudo"), "{error}");
    }

    #[test]
    fn empty_host_list_strips_this_clusters_lines_and_keeps_the_rest() {
        let current = format!(
            "127.0.0.1 localhost\n127.0.0.1 app.alpha.dev {MINE}\n127.0.0.1 api.alpha.dev {MINE}\n127.0.0.1 app.beta.dev {THEIRS}\n"
        );

        let (content, entries) = rewrite_hosts(&current, MINE, "127.0.0.1", &[]);

        assert!(entries.is_empty());
        assert_eq!(
            content,
            format!("127.0.0.1 localhost\n127.0.0.1 app.beta.dev {THEIRS}\n")
        );
    }

    #[test]
    fn empty_host_list_changes_nothing_when_the_cluster_owns_no_lines() {
        let current = format!("127.0.0.1 localhost\n127.0.0.1 app.beta.dev {THEIRS}\n");

        let (content, entries) = rewrite_hosts(&current, MINE, "127.0.0.1", &[]);

        assert!(entries.is_empty());
        assert_eq!(content, current, "a no-op rewrite must not touch the file");
    }

    #[test]
    fn hosts_replace_this_clusters_previous_lines() {
        let current = format!("127.0.0.1 localhost\n127.0.0.1 old.alpha.dev {MINE}\n127.0.0.1 app.beta.dev {THEIRS}\n");

        let (content, entries) =
            rewrite_hosts(&current, MINE, "127.0.0.1", &hosts(&["new.alpha.dev"]));

        assert_eq!(entries, vec![format!("127.0.0.1 new.alpha.dev {MINE}")]);
        assert!(!content.contains("old.alpha.dev"));
        assert!(content.contains(&format!("127.0.0.1 app.beta.dev {THEIRS}")));
        assert!(content.contains(&format!("127.0.0.1 new.alpha.dev {MINE}")));
    }

    #[test]
    fn legacy_unbracketed_lines_are_dropped_too() {
        let current = format!("127.0.0.1 localhost\n127.0.0.1 old.dev # k3dev-ingress\n127.0.0.1 app.beta.dev {THEIRS}\n");

        let (content, _) = rewrite_hosts(&current, MINE, "127.0.0.1", &[]);

        assert!(!content.contains("old.dev"));
        assert!(content.contains(&format!("127.0.0.1 app.beta.dev {THEIRS}")));
    }

    #[test]
    fn rewriting_twice_is_stable() {
        let current = "127.0.0.1 localhost\n".to_string();
        let wanted = hosts(&["b.alpha.dev", "a.alpha.dev"]);

        let (once, _) = rewrite_hosts(&current, MINE, "127.0.0.1", &wanted);
        let (twice, _) = rewrite_hosts(&once, MINE, "127.0.0.1", &wanted);

        assert_eq!(once, twice);
        // Entries are sorted, so the file order never flaps between runs
        assert!(once.find("a.alpha.dev") < once.find("b.alpha.dev"));
    }

    const LEGACY: &str = "127.0.0.1 localhost\n\
                          127.0.0.1 app.local.dev # k3dev-ingress\n\
                          127.0.0.1 traefik.local.dev # k3dev-ingress\n";

    #[test]
    fn legacy_lines_alone_are_not_this_clusters_change() {
        // A cluster that never had lines, destroyed or started on a host that
        // still has the single-cluster k3dev's lines
        assert_eq!(
            hosts_change(LEGACY, MINE, &[]),
            HostsChange::None { legacy_lines: 2 }
        );

        let (_, entries) = rewrite_hosts(LEGACY, MINE, "127.0.0.1", &hosts(&["app.alpha.dev"]));
        let current = format!("{LEGACY}127.0.0.1 app.alpha.dev {MINE}\n");
        assert_eq!(
            hosts_change(&current, MINE, &entries),
            HostsChange::None { legacy_lines: 2 }
        );
    }

    #[test]
    fn this_clusters_own_lines_decide() {
        let current = format!("{LEGACY}127.0.0.1 app.alpha.dev {MINE}\n");
        // Destroyed: its line has to go
        assert_eq!(hosts_change(&current, MINE, &[]), HostsChange::Own);

        // A new host: its line has to be added
        let (_, entries) = rewrite_hosts(
            &current,
            MINE,
            "127.0.0.1",
            &hosts(&["app.alpha.dev", "api.alpha.dev"]),
        );
        assert_eq!(hosts_change(&current, MINE, &entries), HostsChange::Own);
    }

    #[test]
    fn a_legacy_line_overriding_this_clusters_host_must_go() {
        // The legacy line comes first, so app.alpha.dev resolves to 10.0.0.5
        let (_, entries) = rewrite_hosts("", MINE, "127.0.0.1", &hosts(&["app.alpha.dev"]));
        let current =
            format!("10.0.0.5 app.alpha.dev # k3dev-ingress\n127.0.0.1 app.alpha.dev {MINE}\n");
        assert_eq!(hosts_change(&current, MINE, &entries), HostsChange::Own);

        // Pointing at the same address it is only redundant
        let current =
            format!("127.0.0.1 app.alpha.dev # k3dev-ingress\n127.0.0.1 app.alpha.dev {MINE}\n");
        assert_eq!(
            hosts_change(&current, MINE, &entries),
            HostsChange::None { legacy_lines: 1 }
        );
    }

    #[test]
    fn another_clusters_block_after_this_one_is_no_change() {
        // Each rewrite moves the cluster's block to the end, so whole-file
        // equality would rewrite on every start once two clusters have blocks
        let current = format!(
            "127.0.0.1 localhost\n127.0.0.1 app.alpha.dev {MINE}\n127.0.0.1 app.beta.dev {THEIRS}\n"
        );
        let (rewritten, entries) =
            rewrite_hosts(&current, MINE, "127.0.0.1", &hosts(&["app.alpha.dev"]));
        assert_ne!(rewritten, current);
        assert_eq!(
            hosts_change(&current, MINE, &entries),
            HostsChange::None { legacy_lines: 0 }
        );
    }
}
