//! Work that runs on the tokio runtime.
//!
//! The k3dev library is built on tokio (bollard, kube-rs), while GPUI drives
//! its own executor. Everything here is a `Send` future the UI hands to the
//! tokio runtime; the UI awaits the resulting `JoinHandle` (or a tokio channel,
//! for streamed output) from a GPUI task, so neither executor ever blocks the
//! other.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, AttachParams};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::app::commands::{run_docker_command, run_host_command};
use crate::app::AppMessage;
use crate::cluster::diagnostics::{run_all_diagnostics, run_preflight_checks};
use crate::cluster::{
    ClusterConfig, ClusterManager, ClusterStatus, ContainerStats, DockerManager, HostsUpdateResult,
    IngressEntry, IngressHealthChecker, IngressHealthStatus, IngressManager,
};
use crate::commands::check_visible;
use crate::config::{Config, ConfigLoader, ExecConfig, ExecutionTarget, VisibleCheck};
use crate::k8s::{K8sClient, PodExecutor};
use crate::ui::components::{ClusterAction, OutputLine};

/// A loaded k3dev config, resolved the same way the TUI and CLI resolve it.
pub struct LoadedConfig {
    pub config: Config,
    pub cluster: Arc<ClusterConfig>,
    /// The file the loader picked; `None` when running on built-in defaults.
    pub path: Option<PathBuf>,
}

/// Load the config (explicit path, else the loader's search order) and build
/// the runtime cluster settings from it.
pub fn load_config(path: Option<&Path>) -> LoadedConfig {
    let path_str = path.map(|p| p.to_string_lossy().into_owned());
    let loader = ConfigLoader::new(path_str.as_deref());
    let (config, path) = loader
        .load_with_path()
        .map(|(c, p)| (c, Some(p)))
        .unwrap_or_else(|e| {
            tracing::warn!("Falling back to default config: {:#}", e);
            Default::default()
        });

    let kubeconfig = Some(config.cluster.kubeconfig.clone()).filter(|s| !s.is_empty());
    let context = Some(config.cluster.context.clone()).filter(|s| !s.is_empty());
    let cluster = Arc::new(
        ClusterConfig::from(config.infrastructure.clone())
            .with_hooks(config.hooks.clone())
            .with_k8s_config(kubeconfig, context),
    );

    LoadedConfig {
        config,
        cluster,
        path,
    }
}

/// A Docker client for the daemon the cluster runs on, kept for the window's
/// lifetime so a status check or stats sample is a request, not a reconnect.
async fn connect_docker() -> Result<Arc<DockerManager>> {
    let mut docker = DockerManager::from_default_socket()?;
    // Settled once, while the daemon answers: an older daemon refuses the
    // newest API version
    docker.negotiate_api_version().await?;
    Ok(Arc::new(docker))
}

/// The cluster container's state: one inspect while Docker answers, and a
/// ping only to tell a missing container from a daemon that is down. Hands
/// back the Docker client, connecting it first when there is none yet.
pub async fn cluster_status(
    docker: Option<Arc<DockerManager>>,
    config: Arc<ClusterConfig>,
    timeout: Duration,
) -> (Option<Arc<DockerManager>>, ClusterStatus) {
    let check = async {
        let docker = match docker {
            Some(d) => d,
            None => match connect_docker().await {
                Ok(d) => d,
                Err(e) => {
                    tracing::debug!("Docker unavailable: {:#}", e);
                    return (None, ClusterStatus::RuntimeNotRunning);
                }
            },
        };
        let status = match docker.container_status(&config.container_name).await {
            Some(state) => ClusterStatus::from_container_state(&state),
            None if docker.is_accessible().await => ClusterStatus::NotCreated,
            None => ClusterStatus::RuntimeNotRunning,
        };
        (Some(docker), status)
    };
    tokio::time::timeout(timeout, check)
        .await
        .unwrap_or((None, ClusterStatus::Unknown))
}

/// One row of the pods table.
#[derive(Debug, Clone, PartialEq)]
pub struct PodRow {
    pub namespace: String,
    pub name: String,
    /// kubectl-style status: the phase, or the reason a container is stuck
    pub status: String,
    pub ready: String,
    pub all_ready: bool,
    pub restarts: i32,
    /// Unix seconds
    pub created: Option<i64>,
    pub ip: String,
    pub node: String,
    pub containers: Vec<String>,
}

impl PodRow {
    pub fn health(&self) -> PodHealth {
        match self.status.as_str() {
            "Running" if self.all_ready => PodHealth::Good,
            "Succeeded" | "Completed" => PodHealth::Done,
            "Running" | "Pending" | "ContainerCreating" | "PodInitializing" | "Terminating" => {
                PodHealth::Progressing
            }
            s if s.starts_with("Init:") && !s.contains("Error") && !s.contains("BackOff") => {
                PodHealth::Progressing
            }
            _ => PodHealth::Bad,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PodHealth {
    Good,
    Progressing,
    Done,
    Bad,
}

/// Connect a Kubernetes client to this cluster's context.
pub async fn connect_k8s(config: &ClusterConfig) -> Result<K8sClient> {
    K8sClient::new(config.kubeconfig.as_deref(), config.context.as_deref())
        .await
        .context("Failed to connect to the cluster API")
}

pub enum PodsUpdate {
    /// Every pod, sorted by namespace and name
    Rows(Vec<PodRow>),
    /// The watch failed and has ended
    Failed(String),
}

/// Coalesce a burst of pod changes (a rollout, a namespace deleted) into one
/// update
const PODS_SETTLE: Duration = Duration::from_millis(150);

/// Follow the cluster's pods: one list, then only the changes the API server
/// pushes, so an unchanged cluster costs nothing. Ends at the first error
/// (the caller reconnects) or when `cancel` fires.
pub async fn watch_pods(
    client: K8sClient,
    tx: mpsc::Sender<PodsUpdate>,
    cancel: CancellationToken,
) {
    use futures::StreamExt;
    use kube::runtime::watcher::{self, Event};
    use std::collections::BTreeMap;

    type Key = (String, String);
    let key = |pod: &Pod| {
        (
            pod.metadata.namespace.clone().unwrap_or_default(),
            pod.metadata.name.clone().unwrap_or_default(),
        )
    };

    let api: Api<Pod> = Api::all(client.client().clone());
    // Served from the API server's cache rather than a fresh read of storage
    let stream = watcher::watcher(api, watcher::Config::default().any_semantic());
    futures::pin_mut!(stream);

    // Sorted by key, which is the table's order
    let mut rows: BTreeMap<Key, PodRow> = BTreeMap::new();
    let mut listing: Option<BTreeMap<Key, PodRow>> = None;
    let mut flush_at: Option<tokio::time::Instant> = None;
    loop {
        let flush = async {
            match flush_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = flush => {
                flush_at = None;
                if tx.send(PodsUpdate::Rows(rows.values().cloned().collect())).await.is_err() {
                    return;
                }
            }
            event = stream.next() => {
                match event {
                    Some(Ok(Event::Init)) => listing = Some(BTreeMap::new()),
                    Some(Ok(Event::InitApply(pod))) => {
                        if let Some(list) = listing.as_mut() {
                            list.insert(key(&pod), pod_row(&pod));
                        }
                    }
                    Some(Ok(Event::InitDone)) => {
                        rows = listing.take().unwrap_or_default();
                        // The first listing shows straight away
                        flush_at = Some(tokio::time::Instant::now());
                    }
                    Some(Ok(Event::Apply(pod))) => {
                        rows.insert(key(&pod), pod_row(&pod));
                        flush_at.get_or_insert_with(|| tokio::time::Instant::now() + PODS_SETTLE);
                    }
                    Some(Ok(Event::Delete(pod))) => {
                        rows.remove(&key(&pod));
                        flush_at.get_or_insert_with(|| tokio::time::Instant::now() + PODS_SETTLE);
                    }
                    Some(Err(e)) => {
                        let error = anyhow::Error::new(e).context("Failed to watch pods");
                        let _ = tx.send(PodsUpdate::Failed(format!("{:#}", error))).await;
                        return;
                    }
                    None => return,
                }
            }
        }
    }
}

fn pod_row(pod: &Pod) -> PodRow {
    let status = pod.status.as_ref();
    let statuses = status
        .and_then(|s| s.container_statuses.as_deref())
        .unwrap_or_default();
    let containers: Vec<String> = pod
        .spec
        .as_ref()
        .map(|s| s.containers.iter().map(|c| c.name.clone()).collect())
        .unwrap_or_default();

    let ready_count = statuses.iter().filter(|c| c.ready).count();
    let all_ready = !containers.is_empty() && ready_count == containers.len();

    PodRow {
        namespace: pod.metadata.namespace.clone().unwrap_or_default(),
        name: pod.metadata.name.clone().unwrap_or_default(),
        status: pod_status(pod),
        ready: format!("{}/{}", ready_count, containers.len()),
        all_ready,
        restarts: statuses.iter().map(|c| c.restart_count).sum(),
        created: pod
            .metadata
            .creation_timestamp
            .as_ref()
            .map(|t| t.0.as_second()),
        ip: status.and_then(|s| s.pod_ip.clone()).unwrap_or_default(),
        node: pod
            .spec
            .as_ref()
            .and_then(|s| s.node_name.clone())
            .unwrap_or_default(),
        containers,
    }
}

/// The status kubectl prints: a stuck container's reason wins over the phase,
/// since "Running" says nothing about a container in CrashLoopBackOff.
fn pod_status(pod: &Pod) -> String {
    if pod.metadata.deletion_timestamp.is_some() {
        return "Terminating".to_string();
    }
    let Some(status) = pod.status.as_ref() else {
        return "Unknown".to_string();
    };

    let init_total = pod
        .spec
        .as_ref()
        .and_then(|s| s.init_containers.as_ref())
        .map(Vec::len)
        .unwrap_or(0);
    for (i, cs) in status
        .init_container_statuses
        .as_deref()
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        let state = cs.state.as_ref();
        if let Some(t) = state.and_then(|s| s.terminated.as_ref()) {
            if t.exit_code == 0 {
                continue;
            }
            return format!(
                "Init:{}",
                t.reason.clone().unwrap_or_else(|| "Error".into())
            );
        }
        if let Some(w) = state.and_then(|s| s.waiting.as_ref()) {
            if let Some(reason) = w.reason.as_ref().filter(|r| *r != "PodInitializing") {
                return format!("Init:{}", reason);
            }
        }
        return format!("Init:{}/{}", i, init_total);
    }

    let mut reason = status
        .reason
        .clone()
        .or_else(|| status.phase.clone())
        .unwrap_or_else(|| "Unknown".to_string());
    for cs in status.container_statuses.as_deref().unwrap_or_default() {
        let state = cs.state.as_ref();
        if let Some(r) = state
            .and_then(|s| s.waiting.as_ref())
            .and_then(|w| w.reason.clone())
        {
            reason = r;
        } else if let Some(t) = state.and_then(|s| s.terminated.as_ref()) {
            reason = t
                .reason
                .clone()
                .unwrap_or_else(|| format!("ExitCode:{}", t.exit_code));
        }
    }
    reason
}

/// Per-pod CPU/memory, keyed by (namespace, pod name).
pub async fn pod_stats(
    docker: Arc<DockerManager>,
    config: Arc<ClusterConfig>,
    timeout: Duration,
) -> HashMap<(String, String), ContainerStats> {
    let cgroup_root = config.cgroup_root();
    let result = tokio::time::timeout(timeout, async {
        // Same order as the TUI: the in-cluster agent first, then cgroup files
        match docker
            .get_pod_stats_via_agent(&config.container_name, &cgroup_root)
            .await
        {
            Ok(stats) => Ok(stats),
            Err(_) => {
                docker
                    .get_pod_stats(&config.container_name, &cgroup_root)
                    .await
            }
        }
    })
    .await;

    match result {
        Ok(Ok(stats)) => by_pod(stats),
        _ => HashMap::new(),
    }
}

/// Stats keyed by (namespace, pod name)
pub fn by_pod(stats: Vec<ContainerStats>) -> HashMap<(String, String), ContainerStats> {
    stats
        .into_iter()
        .map(|s| ((s.namespace.clone(), s.name.clone()), s))
        .collect()
}

pub struct IngressSnapshot {
    pub entries: Vec<IngressEntry>,
    /// Keyed "host|path", as `IngressHealthChecker` reports it; None when
    /// not checked this time
    pub health: Option<HashMap<String, IngressHealthStatus>>,
    pub missing_hosts: Vec<String>,
}

/// The cluster's ingress hosts and which of them /etc/hosts lacks; with
/// `check_health`, also whether each one answers (an HTTP request per path,
/// so only done while the hosts are on screen).
pub async fn ingress(
    config: Arc<ClusterConfig>,
    client: K8sClient,
    check_health: bool,
    timeout: Duration,
) -> Result<IngressSnapshot> {
    let mut manager = IngressManager::for_cluster(&config).with_client(client.client().clone());
    let entries = tokio::time::timeout(timeout, manager.get_ingress_entries())
        .await
        .context("Timed out listing ingresses")??;
    let health = if check_health {
        let checks = IngressHealthChecker::check_endpoints(&entries);
        Some(
            tokio::time::timeout(timeout, checks)
                .await
                .unwrap_or_default(),
        )
    } else {
        None
    };
    let listed = manager.get_all_hosts_from_etc_hosts().await;
    let mut missing_hosts: Vec<String> = entries
        .iter()
        .map(|e| e.host.clone())
        .filter(|host| !listed.contains(host))
        .collect();
    missing_hosts.sort();
    missing_hosts.dedup();

    Ok(IngressSnapshot {
        entries,
        health,
        missing_hosts,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailKind {
    Logs,
    Describe,
    Events,
}

/// Text for one tab of the pod detail panel.
pub async fn pod_detail(
    client: K8sClient,
    kind: DetailKind,
    namespace: String,
    name: String,
    container: Option<String>,
) -> Result<String> {
    match kind {
        DetailKind::Logs => {
            let logs = client
                .get_pod_logs(&namespace, &name, container.as_deref(), Some(1000))
                .await
                .context("Failed to fetch logs")?;
            Ok(if logs.is_empty() {
                "(no log output)".to_string()
            } else {
                logs
            })
        }
        DetailKind::Describe => client.describe_pod(&namespace, &name).await,
        DetailKind::Events => {
            let timeline = crate::k8s::get_pod_timeline(client.client(), &namespace, &name).await?;
            Ok(format_timeline(&timeline))
        }
    }
}

fn format_timeline(t: &crate::k8s::PodTimeline) -> String {
    let mut out = String::new();
    let total = t
        .total_duration
        .map(format_chrono_duration)
        .unwrap_or_else(|| "—".to_string());
    out.push_str(&format!(
        "Startup: {}{}\n",
        total,
        if t.is_ready {
            "  (ready)"
        } else {
            "  (not ready)"
        }
    ));
    if let Some(note) = &t.note {
        out.push_str(&format!("Note: {}\n", note));
    }
    if !t.phases.is_empty() {
        out.push_str("\nPhases\n");
        for p in &t.phases {
            out.push_str(&format!(
                "  {:<28} {}\n",
                p.name,
                format_chrono_duration(p.duration)
            ));
        }
    }
    out.push_str("\nEvents\n");
    if t.events.is_empty() {
        out.push_str("  (none)\n");
    }
    for e in &t.events {
        out.push_str(&format!(
            "  {}  {:<20} {}\n",
            e.timestamp.with_timezone(&chrono::Local).format("%H:%M:%S"),
            e.reason,
            e.message
        ));
    }
    out
}

fn format_chrono_duration(d: chrono::Duration) -> String {
    let ms = d.num_milliseconds();
    if ms < 1000 {
        format!("{}ms", ms)
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m{}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

pub async fn delete_pod(client: K8sClient, namespace: String, name: String) -> Result<()> {
    client.delete_pod(&namespace, &name).await
}

/// How a cluster operation ended.
#[derive(Debug, Clone)]
pub enum OpOutcome {
    Done,
    Failed(String),
    Cancelled,
    TimedOut,
}

/// Run a cluster lifecycle action, streaming its progress into `tx`.
///
/// Mirrors the TUI: a destroyed cluster also has its /etc/hosts lines dropped,
/// and anything blocking that rewrite is reported, not treated as a failure.
pub async fn cluster_action(
    config: Arc<ClusterConfig>,
    action: ClusterAction,
    tx: mpsc::Sender<OutputLine>,
    cancel: CancellationToken,
    timeout: Duration,
) -> OpOutcome {
    let work = async {
        let mut manager = ClusterManager::new(Arc::clone(&config))
            .await
            .context("Failed to connect to Docker")?;
        match action {
            ClusterAction::Start => manager.start(tx.clone()).await,
            ClusterAction::Stop => manager.stop(tx.clone()).await,
            ClusterAction::Restart => manager.restart(tx.clone()).await,
            ClusterAction::Destroy { all } => manager.delete(tx.clone(), all).await,
            ClusterAction::Info => manager.info(tx.clone()).await,
            ClusterAction::DeleteSnapshots => manager.delete_snapshots(tx.clone()).await,
            ClusterAction::Diagnostics | ClusterAction::PreflightCheck => {
                anyhow::bail!("{} is not a lifecycle action", action.as_str())
            }
        }?;

        if matches!(action, ClusterAction::Destroy { .. }) {
            let mut ingress = IngressManager::for_cluster(&config);
            let note = match ingress.update_hosts(Some(tx.clone())).await {
                Ok(HostsUpdateResult::NeedsSudo { .. }) => Some(
                    "/etc/hosts still lists this cluster — use “Update /etc/hosts” to drop its entries",
                ),
                Ok(HostsUpdateResult::ReadOnly { .. }) => Some(
                    "/etc/hosts is read-only — drop this cluster's entries in your system config",
                ),
                Ok(_) => None,
                Err(e) => {
                    let _ = tx
                        .send(OutputLine::info(format!("Skipped /etc/hosts update: {}", e)))
                        .await;
                    None
                }
            };
            if let Some(note) = note {
                let _ = tx.send(OutputLine::info(note)).await;
            }
        }
        anyhow::Ok(())
    };

    tokio::select! {
        _ = cancel.cancelled() => OpOutcome::Cancelled,
        result = tokio::time::timeout(timeout, work) => match result {
            Ok(Ok(())) => OpOutcome::Done,
            Ok(Err(e)) => OpOutcome::Failed(format!("{:#}", e)),
            Err(_) => OpOutcome::TimedOut,
        },
    }
}

/// Run one of the config's custom commands, streaming its output into `tx`.
///
/// Host and docker targets run as they do in the TUI. A kubernetes target
/// runs non-interactively in the pod, with no terminal attached — the TUI
/// types it into a shell tab instead, which the window does not have.
pub async fn custom_command(
    config: Arc<ClusterConfig>,
    client: Option<K8sClient>,
    exec: ExecConfig,
    tx: mpsc::Sender<OutputLine>,
    cancel: CancellationToken,
    timeout: Duration,
) -> OpOutcome {
    let work = async {
        match &exec.target {
            ExecutionTarget::Host => {
                let env = config.host_command_env();
                run_host_command(&exec.cmd, &exec.workdir, &env, tx.clone()).await
            }
            ExecutionTarget::Docker { container } => {
                run_docker_command(container, &exec.cmd, &exec.workdir, tx.clone()).await
            }
            ExecutionTarget::Kubernetes {
                namespace,
                selector,
                pod_name,
                container,
            } => {
                let pod = PodTarget {
                    namespace,
                    selector,
                    pod_name,
                    container,
                };
                async {
                    let client = match client {
                        Some(c) => c,
                        None => connect_k8s(&config).await?,
                    };
                    run_pod_command(&client, pod, &exec.workdir, &exec.cmd, &tx).await
                }
                .await
                .map_err(|e| format!("{:#}", e))
            }
        }
    };

    tokio::select! {
        _ = cancel.cancelled() => OpOutcome::Cancelled,
        result = tokio::time::timeout(timeout, work) => match result {
            Ok(Ok(())) => OpOutcome::Done,
            Ok(Err(e)) => OpOutcome::Failed(e),
            Err(_) => OpOutcome::TimedOut,
        },
    }
}

/// Runs `$1` as a background job and kills it once stdin reaches EOF. A
/// process started by an exec keeps running after the client goes away (as
/// with `kubectl exec`), but the client closing stdin reaches it — so a
/// cancelled `tail -f` stops instead of lingering in the pod. The command's
/// exit status is passed through.
const STOP_ON_STDIN_EOF: &str = "exec 3<&0; sh -c \"$1\" 3<&- & p=$!; \
    { while read -r _; do :; done <&3; kill $p; } >/dev/null 2>&1 & w=$!; \
    wait $p; s=$?; kill $w 2>/dev/null; exit $s";

struct PodTarget<'a> {
    namespace: &'a str,
    selector: &'a str,
    pod_name: &'a str,
    container: &'a str,
}

/// Exec `cmd` in the pod the target resolves to, forwarding stdout and stderr
/// line by line while it runs.
async fn run_pod_command(
    client: &K8sClient,
    target: PodTarget<'_>,
    workdir: &str,
    cmd: &str,
    tx: &mpsc::Sender<OutputLine>,
) -> Result<()> {
    let pod = PodExecutor::new(client)
        .find_pod(
            target.namespace,
            Some(target.selector),
            Some(target.pod_name),
        )
        .await
        .context("Pod not found")?;
    let _ = tx
        .send(OutputLine::info(format!(
            "Running in pod {}/{}",
            pod.namespace, pod.name
        )))
        .await;

    let shell_cmd = if workdir.is_empty() {
        cmd.to_string()
    } else {
        format!("cd {} && {}", workdir, cmd)
    };
    // stdin stays open, unused, until `attached` is dropped — on completion
    // or cancel — and its EOF is what tells the wrapper to stop the command.
    let params = AttachParams {
        container: Some(target.container.to_string()).filter(|c| !c.is_empty()),
        stdin: true,
        stdout: true,
        stderr: true,
        tty: false,
        ..Default::default()
    };
    let api: Api<Pod> = Api::namespaced(client.client().clone(), &pod.namespace);
    let mut attached = api
        .exec(
            &pod.name,
            ["sh", "-c", STOP_ON_STDIN_EOF, "sh", shell_cmd.as_str()],
            &params,
        )
        .await
        .context("Failed to exec in the pod")?;

    let stdout = attached.stdout();
    let stderr = attached.stderr();
    let status = attached.take_status();
    tokio::join!(
        forward_lines(stdout, tx, false),
        forward_lines(stderr, tx, true)
    );
    let status = match status {
        Some(status) => status.await,
        None => None,
    };
    match status {
        Some(s) if s.status.as_deref() != Some("Success") => {
            // A non-zero exit carries its code as an `ExitCode` cause
            let exit_code = s
                .details
                .and_then(|d| d.causes)
                .unwrap_or_default()
                .into_iter()
                .find(|c| c.reason.as_deref() == Some("ExitCode"))
                .and_then(|c| c.message);
            Err(match exit_code {
                Some(code) => anyhow::anyhow!("Pod command exited with code {}", code),
                None => anyhow::anyhow!(
                    "{}",
                    s.message.unwrap_or_else(|| "Command failed".to_string())
                ),
            })
        }
        _ => Ok(()),
    }
}

async fn forward_lines(
    reader: Option<impl tokio::io::AsyncRead + Unpin>,
    tx: &mpsc::Sender<OutputLine>,
    is_stderr: bool,
) {
    use tokio::io::AsyncBufReadExt;

    let Some(reader) = reader else {
        return;
    };
    let mut lines = tokio::io::BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = if is_stderr {
            OutputLine::error(line)
        } else {
            OutputLine::info(line)
        };
        let _ = tx.send(line).await;
    }
}

/// Evaluate a command's `visible:` gate, as the TUI does. A check that cannot
/// run (no cluster API yet, no Docker) counts as not visible.
pub async fn command_visible(
    check: VisibleCheck,
    client: Option<K8sClient>,
    docker: Option<Arc<DockerManager>>,
    config: Arc<ClusterConfig>,
    timeout: Duration,
) -> bool {
    let docker = docker.or_else(|| DockerManager::from_default_socket().ok().map(Arc::new));
    let env = config.host_command_env();
    check_visible(&check, client.as_ref(), docker.as_deref(), timeout, &env)
        .await
        .unwrap_or(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticsKind {
    Full,
    Preflight,
}

/// Run diagnostics; reports stream as `AppMessage::DiagnosticsUpdated`.
pub async fn diagnostics(
    config: Arc<ClusterConfig>,
    kind: DiagnosticsKind,
    tx: mpsc::Sender<AppMessage>,
) {
    match kind {
        DiagnosticsKind::Full => run_all_diagnostics(config, tx).await,
        DiagnosticsKind::Preflight => run_preflight_checks(config, tx).await,
    }
}

/// What an /etc/hosts update came to.
pub enum HostsOutcome {
    UpToDate,
    Written(usize),
    /// Written through the platform's elevation prompt
    WrittenPrivileged(usize),
    ReadOnly(Vec<String>),
}

/// Bring /etc/hosts in line with the cluster's ingress hosts, asking for
/// elevation through the desktop (polkit / macOS authorization) when the file
/// is not writable — there is no terminal for sudo to prompt on.
pub async fn update_hosts(
    config: Arc<ClusterConfig>,
    tx: mpsc::Sender<OutputLine>,
) -> Result<HostsOutcome> {
    let mut manager = IngressManager::for_cluster(&config);
    match manager.update_hosts(Some(tx)).await? {
        HostsUpdateResult::NoUpdateNeeded => Ok(HostsOutcome::UpToDate),
        HostsUpdateResult::WrittenDirectly { count } => Ok(HostsOutcome::Written(count)),
        HostsUpdateResult::ReadOnly { entries } => Ok(HostsOutcome::ReadOnly(entries)),
        HostsUpdateResult::NeedsSudo { content, count } => {
            write_hosts_privileged(&content).await?;
            Ok(HostsOutcome::WrittenPrivileged(count))
        }
    }
}

const HOSTS_PATH: &str = "/etc/hosts";

/// Write /etc/hosts as root. Whatever root reads must not pass through a
/// path another local user could create or swap beforehand.
#[cfg(not(target_os = "macos"))]
async fn write_hosts_privileged(content: &str) -> Result<()> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    // No intermediate file: the content goes to a root `tee` over a pipe.
    let mut child = tokio::process::Command::new("pkexec")
        .args(["tee", HOSTS_PATH])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .context("Failed to run pkexec (is polkit installed?)")?;
    if let Some(mut stdin) = child.stdin.take() {
        // A cancelled prompt closes the pipe; the exit status reports that
        let _ = stdin.write_all(content.as_bytes()).await;
    }
    let status = child.wait().await.context("Failed to wait for pkexec")?;
    anyhow::ensure!(status.success(), "Authorization was cancelled or failed");
    Ok(())
}

/// Write /etc/hosts as root. `do shell script` gets no stdin, so the content
/// goes through a file — inside a directory created fresh (failing if the
/// name already exists) and readable only by this user, so nobody else can
/// plant or swap what root then copies.
#[cfg(target_os = "macos")]
async fn write_hosts_privileged(content: &str) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("k3dev-hosts-{}-{}", std::process::id(), nanos));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .context("Failed to create a private temporary directory")?;
    let file = dir.join("hosts");

    let result = async {
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&file)
                .context("Failed to create the temporary hosts file")?;
            f.write_all(content.as_bytes())
                .context("Failed to write the temporary hosts file")?;
        }

        // AppleScript string literal: escape backslashes and quotes
        let quoted = file
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let script = format!(
            "do shell script \"cp \" & quoted form of \"{}\" & \" {}\" with administrator privileges",
            quoted, HOSTS_PATH
        );
        let status = tokio::process::Command::new("osascript")
            .args(["-e", &script])
            .status()
            .await
            .context("Failed to run osascript")?;
        anyhow::ensure!(status.success(), "Authorization was cancelled or failed");
        Ok(())
    }
    .await;

    let _ = std::fs::remove_dir_all(&dir);
    result
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::cluster::config::ClusterConfig;

    fn host(cmd: &str) -> ExecConfig {
        ExecConfig {
            target: ExecutionTarget::Host,
            workdir: String::new(),
            cmd: cmd.to_string(),
            input: Default::default(),
        }
    }

    async fn run(cmd: &str, cancel: CancellationToken) -> (OpOutcome, Vec<OutputLine>) {
        let (tx, mut rx) = mpsc::channel(64);
        let config = Arc::new(ClusterConfig::default());
        let outcome =
            custom_command(config, None, host(cmd), tx, cancel, Duration::from_secs(10)).await;
        let mut lines = Vec::new();
        while let Ok(line) = rx.try_recv() {
            lines.push(line);
        }
        (outcome, lines)
    }

    #[tokio::test]
    async fn a_host_command_streams_its_output_and_finishes() {
        let (outcome, lines) = run("echo one; echo two >&2", CancellationToken::new()).await;

        assert!(matches!(outcome, OpOutcome::Done), "{:?}", outcome);
        let text: Vec<&str> = lines.iter().map(|l| l.content.as_str()).collect();
        assert!(text.contains(&"one") && text.contains(&"two"), "{:?}", text);
    }

    #[tokio::test]
    async fn a_failing_host_command_reports_its_exit_code() {
        let (outcome, _) = run("exit 3", CancellationToken::new()).await;

        match outcome {
            OpOutcome::Failed(e) => assert!(e.contains('3'), "{}", e),
            other => panic!("expected a failure, got {:?}", other),
        }
    }

    /// The pod wrapper, run by the local `sh`: the command's exit status
    /// comes through, and stdin reaching EOF stops the command.
    #[tokio::test]
    async fn the_pod_wrapper_keeps_the_exit_status_and_stops_on_stdin_eof() {
        use std::process::Stdio;
        let spawn = |cmd: &str| {
            tokio::process::Command::new("sh")
                .args(["-c", STOP_ON_STDIN_EOF, "sh", cmd])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let limit = Duration::from_secs(4);

        // stdin held open, as the exec holds it while the command runs
        let mut child = spawn("echo hi; exit 5");
        let _stdin = child.stdin.take();
        let out = tokio::time::timeout(limit, child.wait_with_output())
            .await
            .expect("the wrapper waited on its open stdin")
            .unwrap();
        assert_eq!(out.status.code(), Some(5));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "hi\n");

        // A command it stops never gets to its next step. (Its running child,
        // here `sleep`, is left to finish, still holding stdout, so the exit
        // status is awaited rather than the output.)
        let marker = std::env::temp_dir().join(format!("k3dev-eof-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let mut child = spawn(&format!("sleep 1; touch {}", marker.display()));
        let stdin = child.stdin.take();
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(stdin);
        let status = tokio::time::timeout(limit, child.wait())
            .await
            .expect("closing stdin did not stop the command")
            .unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let survived = marker.exists();
        let _ = std::fs::remove_file(&marker);
        assert!(!status.success());
        assert!(!survived, "the command ran on after stdin closed");
    }

    #[tokio::test]
    async fn cancelling_a_host_command_stops_it() {
        let marker = std::env::temp_dir().join(format!("k3dev-cancel-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            trigger.cancel();
        });

        let (outcome, _) = run(&format!("sleep 1; touch {}", marker.display()), cancel).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let survived = marker.exists();
        let _ = std::fs::remove_file(&marker);

        assert!(matches!(outcome, OpOutcome::Cancelled), "{:?}", outcome);
        assert!(!survived, "the cancelled command kept running");
    }
}
