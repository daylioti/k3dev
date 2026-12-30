//! Message types and handling for async communication
//!
//! This module defines the AppMessage enum and the handle_message implementation.

use crate::cluster::diagnostics::DiagnosticsReport;
use crate::cluster::docker::PublishedPort;
use crate::cluster::{
    ClusterStatus, ContainerPullProgress, ContainerStats, IngressEntry, IngressHealthStatus,
};
use crate::config::RefreshTask;
use crate::k8s::{PendingPodInfo, PodTimeline, PvcInfo, ShellSessionHandle};
use crate::ui::components::{
    ActivePortForward, ContainerPullInfo, DetailTab, OutputLine, PodStat, PodState,
};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use super::{App, AppMode};

/// Pause after an image architecture check that did not answer for every pod
const IMAGE_ARCH_RETRY: Duration = Duration::from_secs(10);

/// Async message types for communication between tasks and the app
pub enum AppMessage {
    /// Output line from a command
    OutputLine(OutputLine),

    /// Command completed with exit code
    CommandComplete(i32),

    /// Cluster status update
    ClusterStatusUpdate(ClusterStatus),

    /// Ingress entries loaded
    IngressEntriesLoaded(Vec<IngressEntry>),

    /// Ingress health status updated
    IngressHealthUpdated(HashMap<String, IngressHealthStatus>),

    /// Missing hosts from /etc/hosts
    MissingHostsUpdated(HashSet<String>),

    /// Pod stats updated (per-container stats)
    PodStatsUpdated(Vec<ContainerStats>),

    /// Host ports published by the cluster's containers
    ForwardedPortsUpdated(Vec<PublishedPort>),

    /// Active port forwards detected
    ActivePortForwardsUpdated(Vec<ActivePortForward>),

    /// Pending pods (waiting for image pulls, etc.)
    PendingPodsUpdated(Vec<PendingPodInfo>),

    /// Image pull progress updated (image -> progress)
    PullProgressUpdated(HashMap<String, ContainerPullProgress>),

    /// A pull monitor stream has finished (image pull complete or errored)
    ImagePullMonitorDone(String),

    /// Diagnostics state update (sent incrementally as tests complete)
    DiagnosticsUpdated(DiagnosticsReport),

    /// Pod startup timeline loaded
    PodTimelineLoaded(PodTimeline),

    /// Pod logs loaded for detail panel
    PodLogsLoaded(Vec<String>),

    /// Pod describe loaded for detail panel
    PodDescribeLoaded(Vec<String>),

    /// Raw output bytes from interactive shell
    ShellOutput(Vec<u8>),

    /// Shell session handle delivered to App
    ShellSessionReady(ShellSessionHandle),

    /// Shell session closed (optional error message)
    ShellSessionEnded(Option<String>),

    /// A child opened its pseudo-terminal; bytes sent here reach its tty
    ChildTtyOpened {
        input: tokio::sync::mpsc::Sender<Vec<u8>>,
    },

    /// Text a child wrote to its tty (prompts, echoed input)
    ChildTtyOutput(String),

    /// The child holding the pseudo-terminal has exited
    ChildTtyClosed,

    /// Pod resolved for a shell command — open shell tab and send command
    ShellCommandPodResolved {
        pod_name: String,
        namespace: String,
        container: String,
        workdir: String,
        command: String,
    },

    /// Volume/PVC stats updated
    VolumeStatsUpdated(Vec<PvcInfo>),

    /// K8s client initialized (lazy, triggered when cluster becomes running)
    K8sClientReady(Option<crate::k8s::K8sClient>),

    /// Service map stream update, tagged with the stream's generation
    ServiceMapUpdate(u64, crate::traffic::Update),

    /// The cluster's recordings, oldest first
    RecordingsLoaded(Vec<crate::recording::Recording>),

    /// A recording's report (id, report or why it couldn't be read)
    RecordingReport(String, Result<Box<crate::recording::Report>, String>),

    /// A recording started from the overlay; it gets selected
    RecordingStarted(String),

    /// A recording started, stopped or was deleted: a line to show, or the
    /// error
    RecordingDone(Result<String, String>),

    /// Two recordings compared
    RecordingCompared(Result<crate::recording::report::Comparison, String>),

    /// Image architecture data for pods (pod_key → architecture string)
    ImageArchUpdated(HashMap<String, String>),

    /// Hosts update requires sudo — contains the file content to write
    NeedsSudoHostsWrite {
        content: crate::cluster::PendingHosts,
        count: usize,
    },

    /// Capture status line (tcpdump stderr or orchestrator-emitted info).
    CaptureStatus(String),

    /// Capture progress update (throttled).
    CaptureProgress { bytes: u64, packets: Option<u64> },

    /// Capture finished cleanly.
    CaptureComplete {
        path: std::path::PathBuf,
        bytes: u64,
        packets: Option<u64>,
    },

    /// Capture failed (orchestrator/Docker error).
    CaptureFailed(String),

    /// Clusters currently running in Docker, each with the API host port its
    /// server container publishes (for the cluster switcher)
    RunningClustersLoaded(Vec<(String, Option<u16>)>),

    /// A newer release than the running build was found (version string)
    UpdateAvailable(String),

    /// Error message
    Error(String),

    /// Info block output refreshed
    InfoBlockUpdated {
        index: usize,
        result: InfoBlockResult,
    },

    /// A visibility probe finished — the target entry's shown-state may have flipped.
    VisibilityUpdated {
        /// `visibility_generation` when the probe started
        generation: u64,
        id: usize,
        visible: bool,
        error: Option<String>,
    },

    /// Commands from the cluster's ConfigMaps, tagged with the watch's session
    ClusterCommandsLoaded {
        session: u64,
        commands: crate::commands::ClusterCommands,
    },
}

/// Status of an info block after a refresh attempt.
#[derive(Debug, Clone)]
pub enum InfoBlockStatus {
    Ok,
    Error(String),
    Skipped,
}

/// Result of executing an info block's script.
#[derive(Debug, Clone)]
pub struct InfoBlockResult {
    pub output: String,
    pub status: InfoBlockStatus,
}

impl App {
    pub(super) fn handle_message(&mut self, msg: AppMessage) {
        match msg {
            AppMessage::OutputLine(line) => {
                // Log the output line based on its type
                use crate::ui::components::OutputType;
                match line.output_type {
                    OutputType::Info => tracing::info!("{}", line.content),
                    OutputType::Warning => tracing::warn!("{}", line.content),
                    OutputType::Error => tracing::error!("{}", line.content),
                    OutputType::Success => tracing::info!(event = "success", "{}", line.content),
                }

                // Forward to both output (internal buffer) and output_popup
                self.output.add_line(line.clone());
                self.output_popup.add_line(line);
            }
            AppMessage::CommandComplete(exit_code) => {
                tracing::info!(exit_code = %exit_code, "Command completed");

                self.is_executing = false;
                self.cancel_token = None;

                if exit_code == 0 {
                    self.output.add_success("Command completed successfully");
                    self.output_popup
                        .add_line(crate::ui::components::OutputLine::success(
                            "Command completed successfully",
                        ));
                } else {
                    self.output
                        .add_error(format!("Command exited with code {}", exit_code));
                    self.output_popup
                        .add_line(crate::ui::components::OutputLine::error(format!(
                            "Command exited with code {}",
                            exit_code
                        )));
                }

                // Scroll to bottom to show completion message
                self.output_popup.scroll_to_bottom();

                // Refresh status check
                self.spawn_status_check();
            }
            AppMessage::ClusterStatusUpdate(status) => {
                let was_running = matches!(self.cluster_status, ClusterStatus::Running);
                let is_running = matches!(status, ClusterStatus::Running);

                // Log cluster status changes
                if self.cluster_status != status {
                    tracing::info!(
                        old_status = ?self.cluster_status,
                        new_status = ?status,
                        "Cluster status changed"
                    );
                }

                self.cluster_status = status;

                // Toggle action bar: diagnostics only when running, preflight when not
                self.action_bar
                    .set_action_enabled("diagnostics", is_running);
                self.action_bar.set_action_enabled("preflight", !is_running);

                // Auto-trigger preflight checks on stopped screen
                if !is_running && !self.preflight_auto_triggered {
                    self.preflight_auto_triggered = true;
                    self.spawn_preflight_check();
                    // The stopped screen has no panel for a shell to type into
                    if self.mode == AppMode::Shell {
                        self.mode = AppMode::Normal;
                    }
                }
                // Reset auto-trigger when cluster starts (so it re-triggers next time it stops)
                if is_running {
                    self.preflight_auto_triggered = false;
                }

                // Re-read published ports on every running update, refreshes
                // included: the shared router can come up after the server
                // container, so one read at the transition may miss it.
                if is_running {
                    self.spawn_forwarded_ports_check();
                }

                // If cluster just became running, trigger refresh
                if is_running && !was_running {
                    self.spawn_ingress_refresh();
                    self.spawn_missing_hosts_check();
                    self.spawn_port_forwards_check();
                    self.spawn_volume_stats_check();
                    // Fetch pods eagerly instead of waiting for the first
                    // StatsRefresh tick (~2s of dead time on startup).
                    self.spawn_pod_stats_check();
                    self.spawn_pending_pods_check();
                    self.ensure_cluster_commands_watch();
                    // Lazily init K8s client now that cluster is running
                    if self.k8s_client.is_none() {
                        let tx = self.message_tx.clone();
                        let kubeconfig = self.cluster_config.kubeconfig.clone();
                        let context = self.cluster_config.context.clone();
                        tokio::spawn(async move {
                            let kc = kubeconfig.as_deref();
                            let ctx = context.as_deref();
                            let client = crate::k8s::K8sClient::new(kc, ctx).await.ok();
                            let _ = tx.send(AppMessage::K8sClientReady(client)).await;
                        });
                    }
                    // Reset scheduler timers for tasks we just triggered
                    self.scheduler.mark_run_multiple(&[
                        RefreshTask::IngressRefresh,
                        RefreshTask::HostsCheck,
                        RefreshTask::VolumeRefresh,
                        RefreshTask::StatsRefresh,
                    ]);
                }

                // If cluster stopped running, clear cluster-specific data
                if !is_running && was_running {
                    self.menu.set_forwarded_ports(Vec::new());
                    self.menu.set_active_port_forwards(Vec::new());
                    self.menu.set_ingress_entries(Vec::new());
                    self.menu
                        .set_ingress_health(std::collections::HashMap::new());
                    self.menu
                        .set_missing_hosts(std::collections::HashSet::new());
                    self.pod_stats.set_pods(Vec::new());
                    // Hide `type: pod` gated entries now that no pods exist.
                    self.recompute_pod_visibility();
                    self.volume_entries_cache.clear();
                    self.close_service_map();
                    self.stop_cluster_commands_watch();
                }
            }
            AppMessage::IngressEntriesLoaded(entries) => {
                self.menu.set_ingress_entries(entries);
                self.spawn_ingress_health_check();
                self.spawn_missing_hosts_check();
            }
            AppMessage::IngressHealthUpdated(health) => {
                self.menu.set_ingress_health(health);
            }
            AppMessage::MissingHostsUpdated(missing) => {
                self.menu.set_missing_hosts(missing);
            }
            AppMessage::PodStatsUpdated(stats) => {
                // Cache the running pods and merge with pending
                self.running_pods_cache = stats;
                self.merge_and_update_pod_stats();
            }
            AppMessage::PendingPodsUpdated(pending) => {
                // Cache the pending pods and merge with running
                self.pending_pods_cache = pending;

                // Clean up stale pull progress for images no longer pulling
                let still_pulling: HashSet<String> = self
                    .pending_pods_cache
                    .iter()
                    .flat_map(|p| {
                        p.containers
                            .iter()
                            .filter(|c| {
                                c.reason == "ContainerCreating" || c.reason == "PodInitializing"
                            })
                            .map(|c| c.image.clone())
                    })
                    .collect();
                self.pull_progress_cache
                    .retain(|img, _| still_pulling.contains(img));

                self.merge_and_update_pod_stats();
            }
            AppMessage::PullProgressUpdated(progress) => {
                // Merge monotonically: never let downloaded/total bytes decrease
                for (image, new_progress) in progress {
                    let entry = self.pull_progress_cache.entry(image).or_insert_with(|| {
                        ContainerPullProgress::new(
                            &new_progress.container_name,
                            &new_progress.image,
                        )
                    });
                    if new_progress.downloaded_bytes >= entry.downloaded_bytes {
                        entry.downloaded_bytes = new_progress.downloaded_bytes;
                    }
                    if new_progress.total_bytes >= entry.total_bytes {
                        entry.total_bytes = new_progress.total_bytes;
                    }
                    // Recompute percent from monotonic values
                    if entry.total_bytes > 0 {
                        entry.progress_percent =
                            (entry.downloaded_bytes as f64 / entry.total_bytes as f64 * 100.0)
                                .min(100.0);
                        entry.tracking_available = true;
                    }
                    // Pass through phase and layer counts
                    entry.phase = new_progress.phase;
                    entry.layers_done = new_progress.layers_done;
                    entry.layers_total = new_progress.layers_total;
                }
                self.merge_and_update_pod_stats();
            }
            AppMessage::ImagePullMonitorDone(image) => {
                // Pull finished or errored — remove from caches
                self.pull_progress_cache.remove(&image);
                self.active_pull_monitors.remove(&image);
                self.merge_and_update_pod_stats();
            }
            AppMessage::DiagnosticsUpdated(report) => {
                self.diagnostics_overlay.update(report);
            }
            AppMessage::PodTimelineLoaded(timeline) => {
                // Only apply if the detail panel is open for this pod
                if self.pod_detail_panel.is_open()
                    && self.pod_detail_panel.pod_name() == timeline.pod_name
                {
                    self.pod_detail_panel.set_timeline(timeline);
                }
            }
            AppMessage::PodLogsLoaded(lines) => {
                if self.pod_detail_panel.is_open() {
                    self.pod_detail_panel.set_logs(lines);
                }
            }
            AppMessage::PodDescribeLoaded(lines) => {
                if self.pod_detail_panel.is_open() {
                    self.pod_detail_panel.set_describe(lines);
                }
            }
            AppMessage::ForwardedPortsUpdated(ports) => {
                // A read that finishes after the cluster stopped is stale
                if matches!(self.cluster_status, ClusterStatus::Running) {
                    self.menu.set_forwarded_ports(ports);
                }
            }
            AppMessage::ActivePortForwardsUpdated(forwards) => {
                self.menu.set_active_port_forwards(forwards);
            }
            AppMessage::VolumeStatsUpdated(entries) => {
                self.volume_entries_cache = entries;
                self.update_detail_panel_volumes();
            }
            AppMessage::ShellOutput(bytes) => {
                if self.pod_detail_panel.is_open() && self.pod_detail_panel.has_shell_view() {
                    self.pod_detail_panel.feed_shell_output(&bytes);
                }
            }
            AppMessage::ShellSessionReady(handle) => {
                // Only accept if shell tab is still active for this pod
                if self.pod_detail_panel.is_open()
                    && self.pod_detail_panel.active_tab() == DetailTab::Shell
                    && self.pod_detail_panel.pod_name() == handle.pod_name()
                {
                    self.pod_detail_panel.set_shell_connected();
                    self.shell_session = Some(handle);

                    // If a command is pending, send it now and enter shell mode
                    if let Some(cmd) = self.pending_shell_command.take() {
                        if let Some(session) = &self.shell_session {
                            session.write(cmd.as_bytes());
                        }
                        self.mode = AppMode::Shell;
                        self.pod_detail_panel.set_shell_interactive(true);
                    }
                } else {
                    // Shell tab was closed/changed while connecting
                    handle.close();
                }
            }
            AppMessage::ChildTtyOpened { input } => {
                self.tty_input = Some(input);
                self.output_popup.set_interactive(true);
            }
            AppMessage::ChildTtyOutput(text) => {
                tracing::info!(event = "child_tty", "{}", text.trim_end());
                self.output_popup.push_tty(&text);
                // A command talking to the terminal wants the user's attention
                if self.mode == AppMode::Normal {
                    self.mode = AppMode::OutputPopup;
                }
            }
            AppMessage::ChildTtyClosed => {
                self.tty_input = None;
                self.output_popup.set_interactive(false);
            }
            AppMessage::ShellSessionEnded(error) => {
                self.shell_session = None;
                self.pending_shell_command = None;
                self.pod_detail_panel.set_shell_interactive(false);
                if let Some(err) = error {
                    self.pod_detail_panel.set_shell_error(err);
                } else {
                    self.pod_detail_panel.set_shell_disconnected();
                }
                if self.mode == AppMode::Shell {
                    self.mode = AppMode::Normal;
                }
            }
            AppMessage::ShellCommandPodResolved {
                pod_name,
                namespace,
                container,
                workdir,
                command,
            } => {
                // Build the shell command string
                let shell_cmd = if workdir.is_empty() {
                    format!("{}\n", command)
                } else {
                    format!("cd {} && {}\n", workdir, command)
                };

                // Find and select the pod in the pod list
                let pod_index = self
                    .pod_stats
                    .pods()
                    .iter()
                    .position(|p| p.name == pod_name);

                if let Some(idx) = pod_index {
                    self.pod_stats.select_index(idx);
                }

                // Focus on PodStats and open Shell tab
                self.focus = super::FocusArea::PodStats;
                self.pod_detail_panel
                    .open(pod_name.clone(), namespace.clone(), DetailTab::Shell);

                // Check if we already have a connected shell session for this pod
                let same_pod_session = self
                    .shell_session
                    .as_ref()
                    .map(|s| s.pod_name() == pod_name && s.namespace() == namespace)
                    .unwrap_or(false);

                if same_pod_session {
                    // Session already connected — send command immediately
                    if let Some(session) = &self.shell_session {
                        // Ensure shell_view exists
                        if !self.pod_detail_panel.has_shell_view() {
                            let (rows, cols) = self.calculate_shell_dimensions();
                            self.pod_detail_panel.init_shell_view(rows, cols);
                            self.pod_detail_panel.set_shell_connected();
                        }
                        session.write(shell_cmd.as_bytes());
                    }
                    self.mode = AppMode::Shell;
                    self.pod_detail_panel.set_shell_interactive(true);
                } else {
                    // Close old session if any
                    if let Some(old_session) = self.shell_session.take() {
                        old_session.close();
                    }
                    // Store pending command and start new shell session
                    self.pending_shell_command = Some(shell_cmd);
                    let container_opt = if container.is_empty() {
                        None
                    } else {
                        Some(container.as_str())
                    };
                    self.spawn_shell_session(&pod_name, &namespace, container_opt);
                }
            }
            AppMessage::ImageArchUpdated(arch_data) => {
                self.image_arch_checked(arch_data);
                self.merge_and_update_pod_stats();
            }
            AppMessage::NeedsSudoHostsWrite { content, count } => {
                // Store for the main event loop to handle (needs terminal access)
                self.pending_sudo_hosts_content = Some((content, count));
            }
            AppMessage::K8sClientReady(client) => {
                self.k8s_client = client;
            }
            AppMessage::ServiceMapUpdate(generation, update) => {
                if generation == self.service_map_generation && self.service_map_cancel.is_some() {
                    self.service_map.apply(update);
                }
            }
            AppMessage::RecordingsLoaded(list) => {
                if let Some(id) = self.recordings.set_recordings(list) {
                    if self.mode == AppMode::Recordings {
                        self.load_recording_report(id);
                    }
                }
            }
            AppMessage::RecordingReport(id, report) => match report {
                Ok(report) => self.recordings.set_report(&id, *report),
                Err(e) => self.recordings.set_message(e, true),
            },
            AppMessage::RecordingStarted(id) => {
                self.recordings.select(&id);
                self.load_recording_report(id);
            }
            AppMessage::RecordingDone(result) => {
                self.recordings.set_busy(false);
                match result {
                    Ok(line) => self.recordings.set_message(line, false),
                    Err(e) => self.recordings.set_message(e, true),
                }
                self.spawn_recordings_refresh();
            }
            AppMessage::RecordingCompared(result) => match result {
                Ok(comparison) => self.recordings.set_comparison(comparison),
                Err(e) => self.recordings.set_message(e, true),
            },
            AppMessage::RunningClustersLoaded(running) => {
                self.cluster_switcher.apply_running(&running);
            }
            AppMessage::UpdateAvailable(version) => {
                tracing::info!(latest = %version, "Newer k3dev release available");
                self.update_available_version = Some(version);
            }
            AppMessage::Error(msg) => {
                tracing::error!("{}", msg);
                self.output.add_error(&msg);
            }
            AppMessage::InfoBlockUpdated { index, result } => {
                if let Some(rt) = self.info_blocks.get_mut(index) {
                    rt.in_flight = false;
                    rt.last_output = result.output.clone();
                }
                self.menu.update_info_block(index, result);
            }
            AppMessage::VisibilityUpdated {
                generation,
                id,
                visible,
                error,
            } => {
                if let Some(err) = error {
                    tracing::debug!(id = id, "visibility probe error: {}", err);
                }
                if generation == self.visibility_generation {
                    self.apply_visibility_update(id, visible);
                }
            }
            AppMessage::ClusterCommandsLoaded { session, commands } => {
                if session == self.cluster_commands_session {
                    self.apply_cluster_commands(commands);
                }
            }
            AppMessage::CaptureStatus(line) => {
                tracing::info!(target: "capture", "{}", line);
                self.pod_detail_panel.push_capture_status(line);
            }
            AppMessage::CaptureProgress { bytes, packets } => {
                self.pod_detail_panel.set_capture_progress(bytes, packets);
            }
            AppMessage::CaptureComplete {
                path,
                bytes,
                packets,
            } => {
                tracing::info!(
                    target: "capture",
                    "Capture complete: {} ({} bytes, {:?} packets)",
                    path.display(),
                    bytes,
                    packets
                );
                self.pod_detail_panel
                    .set_capture_complete(path, bytes, packets);
            }
            AppMessage::CaptureFailed(err) => {
                tracing::error!(target: "capture", "Capture failed: {}", err);
                self.pod_detail_panel.set_capture_failed(err);
            }
        }
    }

    /// The host's expected image architecture
    fn host_image_arch() -> &'static str {
        if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "amd64"
        }
    }

    /// Check if a pod's image has a mismatched architecture
    fn is_arch_mismatch(&self, namespace: &str, pod_name: &str) -> bool {
        let key = format!("{}/{}", namespace, pod_name);
        self.image_arch_cache
            .get(&key)
            .map(|arch| arch != Self::host_image_arch())
            .unwrap_or(false)
    }

    /// Whether the image architecture of some running pod is not known
    fn image_arch_missing(&self) -> bool {
        self.running_pods_cache.iter().any(|s| {
            let key = format!("{}/{}", s.namespace, s.name);
            !self.image_arch_cache.contains_key(&key)
        })
    }

    fn image_arch_check_due(&self) -> bool {
        !self.image_arch_check_pending
            && self
                .image_arch_retry_at
                .is_none_or(|at| Instant::now() >= at)
            && self.image_arch_missing()
    }

    /// Take the outcome of an image architecture check, empty when it failed
    fn image_arch_checked(&mut self, arch_data: HashMap<String, String>) {
        self.image_arch_cache.extend(arch_data);
        self.image_arch_check_pending = false;
        // What this check left open, the next one may too: without a pause
        // each would start another.
        self.image_arch_retry_at = self
            .image_arch_missing()
            .then(|| Instant::now() + IMAGE_ARCH_RETRY);
    }

    /// Merge running pods (from cgroups) with pending pods (from K8s API)
    /// and update the pod_stats component
    fn merge_and_update_pod_stats(&mut self) {
        let mut pod_stats: Vec<PodStat> = Vec::new();

        // Running pods by (namespace, name): pod names are only unique
        // within a namespace
        let running_pods: HashSet<(&str, &str)> = self
            .running_pods_cache
            .iter()
            .map(|s| (s.namespace.as_str(), s.name.as_str()))
            .collect();

        // Add running pods with Running state
        for s in &self.running_pods_cache {
            pod_stats.push(PodStat {
                name: s.name.clone(),
                namespace: s.namespace.clone(),
                state: PodState::Running,
                cpu_percent: s.cpu_percent,
                cpu_limit_millicores: s.cpu_limit_millicores,
                memory_used_mb: s.memory_used_mb,
                memory_limit_mb: s.memory_limit_mb,
                arch_mismatch: self.is_arch_mismatch(&s.namespace, &s.name),
            });
        }

        // Add pending pods (only if not already in running list)
        for pending in &self.pending_pods_cache {
            // Skip if this pod is already running (cgroups data is more accurate)
            if running_pods.contains(&(pending.namespace.as_str(), pending.name.as_str())) {
                continue;
            }

            // Check if any container is in a pulling state
            let pulling_containers: Vec<_> = pending
                .containers
                .iter()
                .filter(|c| c.reason == "ContainerCreating" || c.reason == "PodInitializing")
                .collect();

            let failed_container = pending.containers.iter().find(|c| {
                matches!(
                    c.reason.as_str(),
                    "ImagePullBackOff"
                        | "ErrImagePull"
                        | "InvalidImageName"
                        | "CrashLoopBackOff"
                        | "Error"
                        | "Failed"
                )
            });

            // Determine state based on container waiting reasons
            let state = if let Some(failed) = failed_container {
                // If any container failed, show failure state
                // Use short image name to avoid truncation in the UI
                let short_image = failed.image.rsplit('/').next().unwrap_or(&failed.image);
                PodState::Failed {
                    reason: format!("{}: {}", failed.reason, short_image),
                }
            } else if !pulling_containers.is_empty() {
                // Build container pull info for all pulling containers
                let containers: Vec<ContainerPullInfo> = pulling_containers
                    .iter()
                    .map(|c| {
                        // Look up progress from cache
                        let progress = self.pull_progress_cache.get(&c.image);
                        let mut info = ContainerPullInfo::new();
                        if let Some(p) = progress {
                            if p.tracking_available {
                                info = info.with_progress(p.downloaded_bytes, p.total_bytes);
                            }
                            info.layers_done = p.layers_done;
                            info.layers_total = p.layers_total;
                            info.phase = p.phase.clone();
                        }
                        info
                    })
                    .collect();

                PodState::Pulling {
                    containers,
                    started_at: pending.started_at,
                }
            } else if let Some(container) = pending.containers.first() {
                PodState::Waiting {
                    reason: container.reason.clone(),
                }
            } else {
                PodState::Waiting {
                    reason: "Pending".to_string(),
                }
            };

            pod_stats.push(PodStat {
                name: pending.name.clone(),
                namespace: pending.namespace.clone(),
                state,
                cpu_percent: 0.0,
                cpu_limit_millicores: 0.0,
                memory_used_mb: 0.0,
                memory_limit_mb: 0.0,
                arch_mismatch: false, // Pending pods don't have image arch info yet
            });
        }

        // Sort by namespace first, then by pod name within each namespace
        pod_stats.sort_by(|a, b| {
            a.namespace
                .cmp(&b.namespace)
                .then_with(|| a.name.cmp(&b.name))
        });

        // Check if any running pods need architecture info (avoid duplicate checks)
        if self.image_arch_check_due() {
            self.spawn_image_arch_check();
        }

        self.pod_stats.set_pods(pod_stats);
        // Re-evaluate `type: pod` visibility gates against the fresh list so
        // gated commands/info-blocks appear as soon as pods are known (~200ms)
        // instead of waiting for the next 5s visibility probe.
        self.recompute_pod_visibility();
        // Invalidate the pod-highlight cache so the next navigation recomputes
        // against the refreshed pod list.
        self.pods_generation = self.pods_generation.wrapping_add(1);
        // Recompute now so highlights track the refreshed pod list immediately
        // instead of staying stale until the next navigation/focus event.
        self.update_pod_highlights();

        // Auto-open detail panel when a pod is selected
        self.ensure_detail_panel_synced();
    }

    /// Forward current volume entries to the detail panel
    pub(super) fn update_detail_panel_volumes(&mut self) {
        if self.pod_detail_panel.is_open() {
            self.pod_detail_panel
                .set_volume_entries(self.volume_entries_cache.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(namespace: &str, name: &str) -> PendingPodInfo {
        PendingPodInfo {
            name: name.into(),
            namespace: namespace.into(),
            containers: Vec::new(),
            started_at: None,
        }
    }

    /// An app of a cluster of its own, once it has recorded its config: that
    /// must not go on while another test works on the list
    async fn open_app(cluster: &str) -> App {
        let state = crate::cluster::ClusterConfig::state_dir();
        std::fs::create_dir_all(&state).unwrap();
        let config = state.join(format!("{cluster}.yml"));
        std::fs::write(
            &config,
            format!("infrastructure:\n  cluster_name: {cluster}\nlogging:\n  enabled: false\n"),
        )
        .unwrap();
        let app = App::new(config.to_str()).await.unwrap();
        while !crate::cluster::config_registry::all()
            .unwrap()
            .contains_key(cluster)
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        app
    }

    /// Nothing is awaited after the message, so the checks it starts never run
    /// on this single-threaded runtime
    #[tokio::test]
    async fn the_output_of_a_command_that_stopped_the_cluster_stays_open() {
        let _guard = crate::tty::test_guard().await;
        let mut app = open_app("popup-test").await;
        crate::tty::detach();

        app.cluster_status = ClusterStatus::Running;
        app.mode = AppMode::OutputPopup;
        app.handle_message(AppMessage::ClusterStatusUpdate(ClusterStatus::NotCreated));
        assert!(app.preflight_auto_triggered);
        assert_eq!(app.mode, AppMode::OutputPopup);
    }

    #[test]
    fn opening_records_the_config_even_if_the_app_quits_at_once() {
        let state = crate::cluster::ClusterConfig::state_dir();
        std::fs::create_dir_all(&state).unwrap();
        let config = state.join("record-test.yml");
        std::fs::write(
            &config,
            "infrastructure:\n  cluster_name: record-test\nlogging:\n  enabled: false\n",
        )
        .unwrap();
        let list = state.join("configs.json");
        let runtime = || tokio::runtime::Runtime::new().unwrap();
        let guard = runtime().block_on(crate::tty::test_guard());

        // A list that cannot be used is reported, and left as it is
        std::fs::write(&list, "not json").unwrap();
        let warning = runtime().block_on(async {
            let mut app = App::new(config.to_str()).await.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(10), app.message_rx.recv())
                .await
                .expect("no warning")
        });
        let Some(AppMessage::OutputLine(line)) = warning else {
            panic!("not an output line");
        };
        assert!(line.content.contains(&list.display().to_string()));
        assert_eq!(std::fs::read_to_string(&list).unwrap(), "not json");

        // The runtime ends right after the app is made, as when the user quits
        std::fs::remove_file(&list).unwrap();
        runtime().block_on(async { drop(App::new(config.to_str()).await.unwrap()) });
        crate::tty::detach();
        drop(guard);
        let recorded = crate::cluster::config_registry::all().unwrap();
        assert!(recorded.contains_key("record-test"));
    }

    #[tokio::test]
    async fn an_image_arch_check_without_an_answer_is_repeated_after_a_pause() {
        let _guard = crate::tty::test_guard().await;
        let config =
            std::env::temp_dir().join(format!("k3dev-arch-test-{}.yml", std::process::id()));
        std::fs::write(&config, "infrastructure:\n  cluster_name: arch-test\n").unwrap();
        let mut app = App::new(config.to_str()).await.unwrap();
        let _ = std::fs::remove_file(&config);
        crate::tty::detach();

        app.running_pods_cache = vec![ContainerStats {
            name: "api".into(),
            namespace: "staging".into(),
            ..Default::default()
        }];
        assert!(app.image_arch_check_due());

        app.image_arch_check_pending = true;
        assert!(!app.image_arch_check_due(), "one check at a time");
        app.handle_message(AppMessage::ImageArchUpdated(HashMap::new()));
        assert!(!app.image_arch_check_pending);
        assert!(!app.image_arch_check_due(), "not at once");
        app.image_arch_retry_at = Some(Instant::now());
        assert!(app.image_arch_check_due());

        app.handle_message(AppMessage::ImageArchUpdated(HashMap::from([(
            "staging/api".to_string(),
            "arm64".to_string(),
        )])));
        assert!(!app.image_arch_check_due(), "every pod is known");
        // A new pod does not wait
        app.running_pods_cache[0].name = "web".into();
        assert!(app.image_arch_check_due());
    }

    #[tokio::test]
    async fn pending_pod_is_kept_when_a_running_pod_in_another_namespace_shares_its_name() {
        // `App::new` takes over the process-wide terminal, which would pull it
        // from under a tty test running at the same time.
        let _guard = crate::tty::test_guard().await;
        let mut app = open_app("merge-test").await;
        // Keep the merge from asking Docker for image architectures
        app.image_arch_check_pending = true;

        app.running_pods_cache = vec![ContainerStats {
            name: "api".into(),
            namespace: "staging".into(),
            ..Default::default()
        }];
        app.pending_pods_cache = vec![pending("prod", "api"), pending("staging", "api")];
        app.merge_and_update_pod_stats();
        crate::tty::detach();

        let shown: Vec<(&str, &str, bool)> = app
            .pod_stats
            .pods()
            .iter()
            .map(|p| {
                (
                    p.namespace.as_str(),
                    p.name.as_str(),
                    matches!(p.state, PodState::Running),
                )
            })
            .collect();
        assert_eq!(
            shown,
            vec![("prod", "api", false), ("staging", "api", true)]
        );
    }
}
