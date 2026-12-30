//! Command execution logic
//!
//! This module contains command execution functions including cluster actions,
//! pod commands, and palette command handling.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use crate::cluster::config::K3S_API_PORT;
use crate::cluster::diagnostics::{run_all_diagnostics, run_preflight_checks};
use crate::cluster::ClusterStatus;
use crate::cluster::DockerManager;
use crate::cluster::{ClusterManager, HostsUpdateResult, IngressManager, ASKING_FOR_ROOT};
use crate::commands::{CommandContext, PaletteCommandId};
use crate::config::{
    get_exec_placeholders, substitute_exec_inputs, CommandEntry, ExecutionTarget, InputDefinition,
    RefreshTask,
};
use crate::k8s::{K8sClient, PodExecutor};
use crate::ui::components::{ClusterAction, DetailTab, OutputLine, SwitcherEntry};

use super::{App, AppMessage, AppMode, FocusArea};

impl App {
    /// Open a URL in the default browser
    pub(super) fn open_url(&mut self, url: &str) {
        match open::that(url) {
            Ok(_) => {
                self.output.add_info(format!("Opening: {}", url));
            }
            Err(e) => {
                self.output.add_error(format!("Failed to open URL: {}", e));
            }
        }
    }

    pub(super) fn execute_palette_command(&mut self, cmd_id: PaletteCommandId) {
        // Handle custom commands from config
        if let Some(path) = cmd_id.custom_path() {
            self.execute_custom_command(path);
            return;
        }

        // Handle cluster commands via ClusterAction conversion
        if let Some(action) = cmd_id.as_cluster_action() {
            self.execute_cluster_action(action);
            return;
        }

        // Handle other commands
        match cmd_id {
            PaletteCommandId::AppRefresh => {
                self.spawn_status_check();
                self.spawn_ingress_refresh();
                self.spawn_missing_hosts_check();
                self.spawn_port_forwards_check();
                // Reset scheduler timers for tasks we just triggered
                self.scheduler
                    .mark_run_multiple(&[RefreshTask::IngressRefresh, RefreshTask::HostsCheck]);
            }
            PaletteCommandId::AppUpdateHosts => self.trigger_manual_hosts_update(),
            PaletteCommandId::AppSwitchCluster => self.open_cluster_switcher(),
            PaletteCommandId::AppServiceMap => self.open_service_map(),
            PaletteCommandId::AppRecordings => self.open_recordings(),
            PaletteCommandId::AppHelp => self.mode = AppMode::Help,
            PaletteCommandId::AppQuit => self.should_quit = true,
            PaletteCommandId::NavFocusMenu => self.focus = FocusArea::Content,
            PaletteCommandId::NavFocusActions => self.focus = FocusArea::ActionBar,
            _ => {}
        }
    }

    /// Open the cluster switcher, seeded from the recorded cluster→config map.
    ///
    /// Docker is queried in the background for which clusters are actually up;
    /// the overlay renders immediately and fills the status column when the
    /// answer arrives.
    pub(super) fn open_cluster_switcher(&mut self) {
        let current = self.cluster_config.cluster_name.clone();

        let (recorded, unusable) = match crate::cluster::config_registry::all() {
            Ok(recorded) => (recorded, None),
            Err(e) => (Default::default(), Some(format!("{:#}", e))),
        };
        let mut recorded: Vec<_> = recorded.into_iter().collect();
        // Most recently opened first — the cluster you were just on is the one
        // you are most likely to bounce back to.
        recorded.sort_by_key(|a| std::cmp::Reverse(a.1.last_used));

        let entries: Vec<SwitcherEntry> = recorded
            .into_iter()
            .map(|(name, entry)| SwitcherEntry {
                current: name == current,
                name,
                domain: entry.domain,
                api_port: entry.api_port,
                config_path: Some(entry.config_path),
                running: false,
            })
            .collect();

        self.cluster_switcher.set_entries(entries);
        if let Some(message) = unusable {
            self.cluster_switcher.set_message(message);
        }
        self.mode = AppMode::ClusterSwitch;

        if let Some(docker) = self.ensure_docker_manager() {
            let tx = self.message_tx.clone();
            tokio::spawn(async move {
                // A container keeps the API port it was created with, which the
                // recorded config may no longer resolve to
                let mut running = Vec::new();
                for name in docker.list_cluster_servers().await {
                    let api_port = docker
                        .published_host_port(&format!("{}-server", name), K3S_API_PORT)
                        .await;
                    running.push((name, api_port));
                }
                let _ = tx.send(AppMessage::RunningClustersLoaded(running)).await;
            });
        }
    }

    /// Confirm the switcher selection: validate the target config, then ask the
    /// run loop to tear this App down and rebuild from it.
    pub(super) fn confirm_cluster_switch(&mut self) {
        let Some(entry) = self.cluster_switcher.selected() else {
            return;
        };

        if entry.current {
            self.close_cluster_switcher();
            return;
        }

        let Some(path) = entry.config_path.clone() else {
            let name = entry.name.clone();
            self.cluster_switcher.set_message(format!(
                "No config recorded — open '{}' with k3dev -c <file>",
                name
            ));
            return;
        };

        // Parse the target config before tearing anything down, so a typo in a
        // YAML file cannot drop the user out of the TUI.
        let name = entry.name.clone();
        if let Err(e) = crate::config::ConfigLoader::new(Some(&path.to_string_lossy())).load() {
            tracing::warn!(cluster = %name, "cluster switch rejected: {:#}", e);
            self.cluster_switcher
                .set_message(format!("Cannot open '{}': {:#}", name, e));
            return;
        }

        self.close_cluster_switcher();
        if let Some(token) = self.cancel_token.take() {
            token.cancel();
        }
        self.switch_to = Some(path);
        self.should_quit = true;
    }

    pub(super) fn close_cluster_switcher(&mut self) {
        self.cluster_switcher.reset();
        self.mode = AppMode::Normal;
    }

    /// Execute a custom command by path (e.g., "Group Name/Command Name")
    pub(super) fn execute_custom_command(&mut self, path: &str) {
        if let Some(cmd) = self.find_command_by_path(path) {
            self.execute_command(cmd);
        } else {
            self.output
                .add_error(format!("Command not found: {}", path));
        }
    }

    /// Find a command by its path (e.g., "Group Name/Command Name" or "Group/Subgroup/Command")
    fn find_command_by_path(&self, path: &str) -> Option<CommandEntry> {
        let parts: Vec<&str> = path.split('/').collect();
        if parts.is_empty() {
            return None;
        }

        // Find the group
        let group_name = parts[0].trim();
        let group = self
            .config
            .commands
            .iter()
            .find(|g| g.name.eq_ignore_ascii_case(group_name))?;

        // Navigate through the remaining path parts
        let mut commands = &group.commands;
        for (i, part) in parts[1..].iter().enumerate() {
            let part = part.trim();
            let is_last = i == parts.len() - 2;

            let found = commands
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(part))?;

            if is_last {
                return Some(found.clone());
            } else {
                commands = &found.commands;
            }
        }

        None
    }

    pub(super) fn execute_cluster_action(&mut self, action: ClusterAction) {
        // Diagnostics and preflight use the diagnostics overlay, not the output popup
        if action == ClusterAction::Diagnostics {
            self.run_diagnostics();
            return;
        }
        if action == ClusterAction::PreflightCheck {
            self.run_preflight_check();
            return;
        }

        // Show confirmation for destroy action
        if matches!(action, ClusterAction::Destroy { .. }) {
            self.pending_cluster_action = Some(action);
            self.confirm_popup.set_content(
                "Destroy Cluster",
                "This will permanently destroy the cluster: containers and volumes (all PV data). \
                 This cannot be undone. Snapshot images are kept - use Delete Snapshots to remove \
                 them.",
            );
            self.mode = AppMode::ConfirmDestroy;
            return;
        }

        // Show confirmation for delete snapshots action
        if action == ClusterAction::DeleteSnapshots {
            self.pending_cluster_action = Some(action);
            self.confirm_popup.set_content(
                "Delete Snapshots",
                "This will remove all snapshot images. Next cluster start will be slower.",
            );
            self.mode = AppMode::ConfirmDestroy;
            return;
        }

        self.do_execute_cluster_action(action);
    }

    /// Handle confirmation for destroy action
    pub(super) fn confirm_destroy(&mut self) {
        if let Some(action) = self.pending_cluster_action.take() {
            self.mode = AppMode::Normal;
            self.do_execute_cluster_action(action);
        }
    }

    /// Cancel destroy confirmation
    pub(super) fn cancel_destroy(&mut self) {
        self.pending_cluster_action = None;
        self.mode = AppMode::Normal;
        self.output.add_info("Destroy cancelled");
    }

    pub(super) fn do_execute_cluster_action(&mut self, action: ClusterAction) {
        self.output.clear();
        self.output
            .set_title(format!("Cluster {}", action.as_str()));
        self.output_popup.clear();
        self.output_popup
            .set_title(format!("Cluster {}", action.as_str()));
        self.is_executing = true;
        // Show output popup immediately when command starts
        self.mode = super::AppMode::OutputPopup;

        let cancel_token = CancellationToken::new();
        self.cancel_token = Some(cancel_token.clone());

        let timeout_duration = self
            .cluster_config
            .operation_limit(self.refresh_config.cluster_operation_timeout);
        let (ctx, tx) = CommandContext::new(self.message_tx.clone(), timeout_duration);

        let cluster_config = Arc::clone(&self.cluster_config);

        tokio::spawn(async move {
            ctx.execute(move |_output_tx| async move {
                let hosts_config = Arc::clone(&cluster_config);
                let hosts_tx = tx.clone();

                let mut manager = ClusterManager::new(cluster_config)
                    .await
                    .map_err(|e| format!("Manager error: {}", e))?;

                let action_result = match action {
                    ClusterAction::Start => manager.start(tx).await,
                    ClusterAction::Stop => manager.stop(tx).await,
                    ClusterAction::Restart => manager.restart(tx).await,
                    ClusterAction::Destroy { all } => manager.delete(tx, all).await,
                    ClusterAction::Info => manager.info(tx).await,
                    ClusterAction::DeleteSnapshots => manager.delete_snapshots(tx).await,
                    // Diagnostics and PreflightCheck are handled before reaching here
                    ClusterAction::Diagnostics | ClusterAction::PreflightCheck => {
                        unreachable!()
                    }
                };

                // A destroyed cluster resolves nowhere, so its /etc/hosts lines
                // have to go with it. The cluster is already gone at this point:
                // anything blocking the rewrite is news, not a failed destroy.
                if matches!(action, ClusterAction::Destroy { .. }) && action_result.is_ok() {
                    let ingress_manager = IngressManager::for_cluster(&hosts_config);
                    let note = match ingress_manager.remove_hosts(Some(hosts_tx.clone())).await {
                        Ok(HostsUpdateResult::NeedsSudo { .. }) => Some(
                            "/etc/hosts still lists this cluster — run the /etc/hosts update to drop its entries".to_string(),
                        ),
                        Ok(result) => {
                            for line in result.report() {
                                let _ = hosts_tx.send(line).await;
                            }
                            None
                        }
                        Err(e) => Some(format!("Skipped /etc/hosts update: {}", e)),
                    };
                    if let Some(note) = note {
                        let _ = hosts_tx.send(OutputLine::info(note)).await;
                    }
                }

                action_result.map_err(|e| format!("Error: {:#}", e))
            })
            .await;
        });
    }

    pub(super) fn execute_command(&mut self, cmd: crate::config::CommandEntry) {
        let exec = match &cmd.exec {
            Some(e) => e,
            None => return,
        };

        // Check for input placeholders
        let placeholders = get_exec_placeholders(exec);
        if !placeholders.is_empty() {
            let inputs: HashMap<String, InputDefinition> = placeholders
                .iter()
                .map(|p| {
                    let def = exec
                        .input
                        .get(p)
                        .cloned()
                        .unwrap_or_else(|| InputDefinition::Prompt(format!("Enter {}:", p)));
                    (p.clone(), def)
                })
                .collect();

            self.input_form.setup(&cmd.name, &inputs, &placeholders);
            self.pending_command = Some(cmd);
            self.mode = AppMode::Input;
            return;
        }

        self.dispatch_command(&cmd);
    }

    pub(super) fn submit_input(&mut self) {
        let values = self.input_form.get_values();
        let cmd = match self.pending_command.take() {
            Some(c) => c,
            None => return,
        };

        self.mode = AppMode::Normal;
        self.input_form.clear();

        // Substitute placeholders
        let mut cmd = cmd.clone();
        if let Some(exec) = &mut cmd.exec {
            substitute_exec_inputs(exec, &values);
        }

        self.dispatch_command(&cmd);
    }

    /// Dispatch a command to the right executor based on its target.
    fn dispatch_command(&mut self, cmd: &crate::config::CommandEntry) {
        let exec = match &cmd.exec {
            Some(e) => e,
            None => return,
        };

        match &exec.target {
            ExecutionTarget::Kubernetes { .. } => self.execute_pod_command(cmd),
            ExecutionTarget::Host => self.execute_host_command(cmd),
            ExecutionTarget::Docker { .. } => self.execute_docker_command(cmd),
        }
    }

    fn execute_pod_command(&mut self, cmd: &crate::config::CommandEntry) {
        let exec = match &cmd.exec {
            Some(e) => e,
            None => return,
        };

        let k8s_target = match exec.target.as_kubernetes() {
            Some(t) => t,
            None => return,
        };

        let k8s_client = match &self.k8s_client {
            Some(c) => c,
            None => {
                self.output.add_error("Kubernetes client not connected");
                return;
            }
        };

        let namespace = k8s_target.namespace.to_string();
        let selector = k8s_target.selector.to_string();
        let pod_name = k8s_target.pod_name.to_string();
        let container = k8s_target.container.to_string();
        let workdir = exec.workdir.clone();
        let command = exec.cmd.clone();
        let executor = PodExecutor::new(k8s_client);
        let message_tx = self.message_tx.clone();

        // Resolve target pod async, then send ShellCommandPodResolved
        tokio::spawn(async move {
            let pod = match executor
                .find_pod(
                    &namespace,
                    if selector.is_empty() {
                        None
                    } else {
                        Some(selector.as_str())
                    },
                    if pod_name.is_empty() {
                        None
                    } else {
                        Some(pod_name.as_str())
                    },
                )
                .await
            {
                Ok(p) => p,
                Err(e) => {
                    let _ = message_tx
                        .send(AppMessage::Error(format!("Pod not found: {}", e)))
                        .await;
                    return;
                }
            };

            let _ = message_tx
                .send(AppMessage::ShellCommandPodResolved {
                    pod_name: pod.name,
                    namespace,
                    container,
                    workdir,
                    command,
                })
                .await;
        });
    }

    /// Run a command on the user's host shell, streaming output to the popup.
    fn execute_host_command(&mut self, cmd: &crate::config::CommandEntry) {
        let exec = match &cmd.exec {
            Some(e) => e,
            None => return,
        };
        let command = exec.cmd.clone();
        let workdir = exec.workdir.clone();
        let title = format!("Host: {}", cmd.name);
        let cluster_config = Arc::clone(&self.cluster_config);

        self.start_popup_command(title);
        let timeout_duration = self.refresh_config.cluster_operation_timeout;
        let (ctx, output_tx) = CommandContext::new(self.message_tx.clone(), timeout_duration);

        tokio::spawn(async move {
            let env = cluster_config.host_command_env();
            ctx.execute(
                move |tx| async move { run_host_command(&command, &workdir, &env, tx).await },
            )
            .await;
            drop(output_tx);
        });
    }

    /// Run a command in a docker container via `docker exec`, streaming output to the popup.
    fn execute_docker_command(&mut self, cmd: &crate::config::CommandEntry) {
        let exec = match &cmd.exec {
            Some(e) => e,
            None => return,
        };
        let container = match &exec.target {
            ExecutionTarget::Docker { container } => container.clone(),
            _ => return,
        };
        let command = exec.cmd.clone();
        let workdir = exec.workdir.clone();
        let title = format!("Docker [{}]: {}", container, cmd.name);

        self.start_popup_command(title);
        let timeout_duration = self.refresh_config.cluster_operation_timeout;
        let (ctx, output_tx) = CommandContext::new(self.message_tx.clone(), timeout_duration);

        tokio::spawn(async move {
            ctx.execute(move |tx| async move {
                run_docker_command(&container, &command, &workdir, tx).await
            })
            .await;
            drop(output_tx);
        });
    }

    fn start_popup_command(&mut self, title: String) {
        self.output.clear();
        self.output.set_title(title.clone());
        self.output_popup.clear();
        self.output_popup.set_title(title);
        self.is_executing = true;
        self.mode = super::AppMode::OutputPopup;

        let cancel_token = CancellationToken::new();
        self.cancel_token = Some(cancel_token);
    }

    pub(super) fn trigger_manual_hosts_update(&mut self) {
        self.output.clear();
        self.output.set_title("Updating /etc/hosts".to_string());
        self.output_popup.clear();
        self.output_popup
            .set_title("Updating /etc/hosts".to_string());
        self.is_executing = true;
        self.mode = super::AppMode::OutputPopup;

        let timeout = self.refresh_config.manual_hosts_timeout;
        let (ctx, tx) = CommandContext::new(self.message_tx.clone(), timeout);
        let message_tx = self.message_tx.clone();
        let config = std::sync::Arc::clone(&self.cluster_config);

        tokio::spawn(async move {
            ctx.execute(move |_output_tx| async move {
                let mut ingress_manager = IngressManager::for_cluster(&config);
                let result = ingress_manager
                    .update_hosts(Some(tx.clone()))
                    .await
                    .map_err(|e| format!("Failed to update /etc/hosts: {}", e))?;

                for line in result.report() {
                    let _ = tx.send(line).await;
                }
                // If sudo is needed, send message back to main thread for interactive handling
                if let HostsUpdateResult::NeedsSudo { content, count, .. } = result {
                    let _ = tx.send(OutputLine::info(ASKING_FOR_ROOT)).await;
                    let _ = message_tx
                        .send(AppMessage::NeedsSudoHostsWrite { content, count })
                        .await;
                }

                Ok(())
            })
            .await;
        });
    }

    /// Run cluster diagnostics
    pub(super) fn run_diagnostics(&mut self) {
        self.diagnostics_overlay.reset();
        self.mode = AppMode::Diagnostics;

        let message_tx = self.message_tx.clone();
        let cluster_config = Arc::clone(&self.cluster_config);

        tokio::spawn(async move {
            run_all_diagnostics(cluster_config, message_tx).await;
        });
    }

    /// Open the service map and start watching the cluster's traffic
    pub(super) fn open_service_map(&mut self) {
        if self.cluster_status != ClusterStatus::Running {
            self.output
                .add_warning("The service map needs a running cluster");
            return;
        }
        self.close_service_map();
        self.service_map_generation += 1;
        let generation = self.service_map_generation;
        let cancel = CancellationToken::new();
        self.service_map_cancel = Some(cancel.clone());
        self.service_map.reset();
        self.mode = AppMode::ServiceMap;

        let tx = self.message_tx.clone();
        let client = self.k8s_client.clone();
        let kubeconfig = self.cluster_config.kubeconfig.clone();
        let context = self.cluster_config.context.clone();
        let config = Arc::clone(&self.cluster_config);
        tokio::spawn(async move {
            let client = match client {
                Some(c) => c,
                None => match K8sClient::new(kubeconfig.as_deref(), context.as_deref()).await {
                    Ok(c) => c,
                    Err(e) => {
                        let status = crate::traffic::SourceStatus::Error(format!("{:#}", e));
                        let _ = tx
                            .send(AppMessage::ServiceMapUpdate(
                                generation,
                                crate::traffic::Update::Status(status),
                            ))
                            .await;
                        return;
                    }
                },
            };
            // Ends when the stream is cancelled and drops its sender
            let mut updates = crate::traffic::spawn(client.client().clone(), config, cancel);
            while let Some(update) = updates.recv().await {
                if tx
                    .send(AppMessage::ServiceMapUpdate(generation, update))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
    }

    /// Close the service map and stop its traffic stream
    pub(super) fn close_service_map(&mut self) {
        if let Some(cancel) = self.service_map_cancel.take() {
            cancel.cancel();
        }
        if self.mode == AppMode::ServiceMap {
            self.mode = AppMode::Normal;
        }
    }

    /// Open the recordings overlay
    pub(super) fn open_recordings(&mut self) {
        self.mode = AppMode::Recordings;
        self.spawn_recordings_refresh();
    }

    /// Re-read the cluster's recordings (their meta files only)
    pub(super) fn spawn_recordings_refresh(&self) {
        let tx = self.message_tx.clone();
        let cluster = self.cluster_config.cluster_name.clone();
        tokio::spawn(async move {
            let list =
                tokio::task::spawn_blocking(move || crate::recording::store::list(Some(&cluster)))
                    .await;
            if let Ok(list) = list {
                let _ = tx.send(AppMessage::RecordingsLoaded(list)).await;
            }
        });
    }

    /// Read a recording's report: report.json, or rebuilt from its samples
    pub(super) fn load_recording_report(&self, id: String) {
        let tx = self.message_tx.clone();
        let cluster = self.cluster_config.cluster_name.clone();
        tokio::spawn(async move {
            let lookup = id.clone();
            let report = tokio::task::spawn_blocking(move || {
                crate::recording::store::resolve(&cluster, &lookup)?.report()
            })
            .await
            .map_err(anyhow::Error::from)
            .and_then(|r| r)
            .map(Box::new)
            .map_err(|e| format!("{:#}", e));
            let _ = tx.send(AppMessage::RecordingReport(id, report)).await;
        });
    }

    pub(super) fn apply_recordings_action(
        &mut self,
        action: crate::ui::components::RecordingsAction,
    ) {
        use crate::recording::store;
        use crate::ui::components::RecordingsAction;

        let tx = self.message_tx.clone();
        let cluster = self.cluster_config.cluster_name.clone();
        match action {
            RecordingsAction::None => {}
            RecordingsAction::Close => self.mode = AppMode::Normal,
            RecordingsAction::Select(id) => self.load_recording_report(id),
            RecordingsAction::Start(name) => {
                self.recordings.set_busy(true);
                let config = Arc::clone(&self.cluster_config);
                tokio::spawn(async move {
                    let opts = crate::recording::StartOptions {
                        name,
                        ..Default::default()
                    };
                    let result = match crate::recording::start(&config, opts).await {
                        Ok(rec) => {
                            let _ = tx
                                .send(AppMessage::RecordingStarted(rec.meta.id.clone()))
                                .await;
                            Ok(format!("Recording {}", rec.label()))
                        }
                        Err(e) => Err(format!("{:#}", e)),
                    };
                    let _ = tx.send(AppMessage::RecordingDone(result)).await;
                });
            }
            RecordingsAction::Stop(id) => {
                self.recordings.set_busy(true);
                tokio::spawn(async move {
                    let result = async {
                        let lookup = id.clone();
                        let rec =
                            tokio::task::spawn_blocking(move || store::resolve(&cluster, &lookup))
                                .await??;
                        crate::recording::stop(&rec).await
                    }
                    .await;
                    let message = match result {
                        Ok(report) => {
                            let message = format!("Stopped {}", report.label());
                            let _ = tx
                                .send(AppMessage::RecordingReport(id, Ok(Box::new(report))))
                                .await;
                            Ok(message)
                        }
                        Err(e) => Err(format!("{:#}", e)),
                    };
                    let _ = tx.send(AppMessage::RecordingDone(message)).await;
                });
            }
            RecordingsAction::Delete(id) => {
                tokio::spawn(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        store::delete(&store::resolve(&cluster, &id)?)?;
                        Ok::<_, anyhow::Error>(format!("Deleted {}", id))
                    })
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|r| r)
                    .map_err(|e| format!("{:#}", e));
                    let _ = tx.send(AppMessage::RecordingDone(result)).await;
                });
            }
            RecordingsAction::Compare { base, other } => {
                tokio::spawn(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        let base = store::resolve(&cluster, &base)?.report()?;
                        let other = store::resolve(&cluster, &other)?.report()?;
                        Ok::<_, anyhow::Error>(crate::recording::report::compare(&base, &other))
                    })
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|r| r)
                    .map_err(|e| format!("{:#}", e));
                    let _ = tx.send(AppMessage::RecordingCompared(result)).await;
                });
            }
        }
    }

    /// Run preflight checks (can run without a started cluster)
    pub(super) fn run_preflight_check(&mut self) {
        self.mode = AppMode::Diagnostics;
        self.spawn_preflight_check();
    }

    /// Run the preflight checks for the stopped screen. Whatever is open over
    /// it stays open: it may be the output of the command that stopped the
    /// cluster.
    pub(super) fn spawn_preflight_check(&mut self) {
        self.diagnostics_overlay.reset();

        let message_tx = self.message_tx.clone();
        let cluster_config = Arc::clone(&self.cluster_config);

        tokio::spawn(async move {
            run_preflight_checks(cluster_config, message_tx).await;
        });
    }

    /// Auto-open detail panel when a pod is selected, close when no pods
    pub(super) fn ensure_detail_panel_synced(&mut self) {
        if let Some(pod) = self.pod_stats.selected_pod() {
            let name = pod.name.clone();
            let ns = pod.namespace.clone();
            if !self.pod_detail_panel.is_open() {
                // First open — default to Logs tab
                self.pod_detail_panel.open(name, ns, DetailTab::Logs);
                self.pod_detail_panel
                    .set_volume_entries(self.volume_entries_cache.clone());
                self.load_active_tab();
            } else if !self.pod_detail_panel.shows(&name, &ns) {
                // Pod changed (e.g. pod list shifted) — refresh
                let tab = self.pod_detail_panel.active_tab();
                self.pod_detail_panel.open(name, ns, tab);
                self.pod_detail_panel
                    .set_volume_entries(self.volume_entries_cache.clone());
                self.load_active_tab();
            }
        } else if self.pod_detail_panel.is_open() {
            // No pods left — close panel and shell session
            self.pod_detail_panel.close();
            if let Some(session) = self.shell_session.take() {
                session.close();
            }
            if self.mode == AppMode::Shell {
                self.mode = AppMode::Normal;
            }
        }
    }

    /// Open detail panel on a tab (or switch tab if already open)
    pub(super) fn open_or_switch_detail_tab(&mut self, tab: DetailTab) {
        if let Some(pod) = self.pod_stats.selected_pod() {
            let name = pod.name.clone();
            let ns = pod.namespace.clone();
            if !self.pod_detail_panel.shows(&name, &ns) {
                self.pod_detail_panel.open(name, ns, tab);
            } else {
                self.pod_detail_panel.set_tab(tab);
            }
            self.load_active_tab();
        }
    }

    /// Load data for the currently active tab
    pub(super) fn load_active_tab(&mut self) {
        let tab = self.pod_detail_panel.active_tab();
        let pod_name = self.pod_detail_panel.pod_name().to_string();
        let namespace = self.pod_detail_panel.namespace().to_string();

        match tab {
            DetailTab::Logs => self.load_detail_logs(&pod_name, &namespace),
            DetailTab::Describe => self.load_detail_describe(&pod_name, &namespace),
            DetailTab::Timeline => self.load_detail_timeline(&pod_name, &namespace),
            DetailTab::Volumes => {
                self.update_detail_panel_volumes();
                if self.volume_stats_stale {
                    self.spawn_volume_stats_check();
                }
            }
            DetailTab::Shell => self.activate_shell_tab(),
            // Capture tab is non-loading: it shows live state owned by
            // pod_detail_panel.capture_state(). User explicitly starts a
            // capture with 's' from inside the tab.
            DetailTab::Capture => {}
        }
    }

    /// Lazily build a shared DockerManager for capture sidecars.
    fn capture_docker(&mut self) -> Option<Arc<crate::cluster::DockerManager>> {
        match self.ensure_docker_manager() {
            Some(d) => Some(d),
            None => {
                self.output
                    .add_error("Capture: Docker connect failed (see logs for details)");
                None
            }
        }
    }

    /// Start a tcpdump capture for the pod currently displayed in the
    /// detail panel. Output goes to the configured capture directory.
    pub(super) fn start_pod_capture(&mut self) {
        if !self.pod_detail_panel.is_open() {
            return;
        }
        if self.capture_running() {
            return;
        }
        let pod = self.pod_detail_panel.pod_name().to_string();
        let namespace = self.pod_detail_panel.namespace().to_string();
        if pod.is_empty() {
            return;
        }

        let docker = match self.capture_docker() {
            Some(d) => d,
            None => return,
        };

        let target = crate::capture::CaptureTarget::Pod {
            pod: pod.clone(),
            namespace: namespace.clone(),
        };
        let output_path =
            crate::capture::default_output_path(&self.config.capture.output_dir, &target);
        let spec = crate::capture::CaptureSpec {
            target,
            k3s_container: self.cluster_config.container_name.clone(),
            cgroup_root: self.cluster_config.cgroup_root(),
            output_path: output_path.clone(),
            image: self.config.capture.image.clone(),
            iface: self.config.capture.iface.clone(),
            filter: None,
            duration: None,
            max_bytes: None,
        };

        self.pod_detail_panel.capture_started(output_path.clone());
        let cancel = CancellationToken::new();
        let msg_tx = self.message_tx.clone();

        let token = cancel.clone();
        let task = tokio::spawn(async move {
            match crate::capture::start_capture(spec, docker, msg_tx.clone(), token).await {
                Ok(capture) => {
                    let _ = capture.await;
                }
                Err(e) => {
                    let _ = msg_tx
                        .send(AppMessage::CaptureFailed(format!(
                            "Failed to start capture: {}",
                            e
                        )))
                        .await;
                }
            }
        });
        self.capture_task = Some((cancel, task));

        self.output
            .add_info(format!("Capture started → {}", output_path.display()));
    }

    /// Stop the in-progress capture for the displayed pod.
    pub(super) fn stop_pod_capture(&mut self) {
        if self.cancel_capture() {
            self.output.add_info("Stopping capture…");
        }
    }

    /// Whether a capture has not cleaned up after itself yet
    fn capture_running(&self) -> bool {
        self.capture_task
            .as_ref()
            .is_some_and(|(_, task)| !task.is_finished())
    }

    /// Tell a running capture to end. False when there is none, or it was
    /// told already.
    pub(super) fn cancel_capture(&self) -> bool {
        match &self.capture_task {
            Some((cancel, _)) if self.capture_running() && !cancel.is_cancelled() => {
                cancel.cancel();
                true
            }
            _ => false,
        }
    }

    /// End a running capture and wait for its container to be gone, which
    /// takes this process. For when the app is about to go away.
    pub async fn finish_capture(&mut self) {
        let Some((cancel, mut task)) = self.capture_task.take() else {
            return;
        };
        cancel.cancel();
        let ended = async {
            loop {
                tokio::select! {
                    _ = &mut task => break,
                    // Nobody else reads these any more, and the capture
                    // must not block on a full channel
                    _ = self.message_rx.recv() => {}
                }
            }
        };
        if tokio::time::timeout(std::time::Duration::from_secs(15), ended)
            .await
            .is_err()
        {
            tracing::error!(target: "capture", "Gave up waiting for the capture to end");
        }
    }

    /// Open the most recent capture file in Wireshark via xdg-open / open.
    pub(super) fn open_capture_in_wireshark(&mut self) {
        let path = match self.pod_detail_panel.capture_state().output_path.clone() {
            Some(p) => p,
            None => return,
        };

        // Prefer wireshark if installed; fall back to xdg-open / open.
        let tool = if which_in_path("wireshark") {
            "wireshark"
        } else if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };

        match std::process::Command::new(tool).arg(&path).spawn() {
            Ok(_) => self
                .output
                .add_info(format!("Opening {} in {}", path.display(), tool)),
            Err(e) => self
                .output
                .add_error(format!("Failed to launch {}: {}", tool, e)),
        }
    }

    pub(super) fn load_detail_logs(&mut self, pod_name: &str, namespace: &str) {
        let k8s_client = match &self.k8s_client {
            Some(c) => c.clone(),
            None => return,
        };
        self.pod_detail_panel.set_loading(DetailTab::Logs, true);

        let message_tx = self.message_tx.clone();
        let namespace = namespace.to_string();
        let pod_name = pod_name.to_string();

        tokio::spawn(async move {
            match k8s_client
                .get_pod_logs(&namespace, &pod_name, None, Some(100))
                .await
            {
                Ok(logs) => {
                    let lines: Vec<String> = logs.lines().map(|l| l.to_string()).collect();
                    let _ = message_tx.send(AppMessage::PodLogsLoaded(lines)).await;
                }
                Err(e) => {
                    let _ = message_tx
                        .send(AppMessage::Error(format!("Failed to get logs: {}", e)))
                        .await;
                }
            }
        });
    }

    fn load_detail_describe(&mut self, pod_name: &str, namespace: &str) {
        let k8s_client = match &self.k8s_client {
            Some(c) => c.clone(),
            None => return,
        };
        self.pod_detail_panel.set_loading(DetailTab::Describe, true);

        let message_tx = self.message_tx.clone();
        let namespace = namespace.to_string();
        let pod_name = pod_name.to_string();

        tokio::spawn(async move {
            match k8s_client.describe_pod(&namespace, &pod_name).await {
                Ok(description) => {
                    let lines: Vec<String> = description.lines().map(|l| l.to_string()).collect();
                    let _ = message_tx.send(AppMessage::PodDescribeLoaded(lines)).await;
                }
                Err(e) => {
                    let _ = message_tx
                        .send(AppMessage::Error(format!("Failed to describe pod: {}", e)))
                        .await;
                }
            }
        });
    }

    fn load_detail_timeline(&mut self, pod_name: &str, namespace: &str) {
        let k8s_client = match &self.k8s_client {
            Some(c) => c.clone(),
            None => return,
        };
        self.pod_detail_panel.set_loading(DetailTab::Timeline, true);

        let client = k8s_client.client().clone();
        let message_tx = self.message_tx.clone();
        let namespace = namespace.to_string();
        let pod_name = pod_name.to_string();

        tokio::spawn(async move {
            match crate::k8s::get_pod_timeline(&client, &namespace, &pod_name).await {
                Ok(timeline) => {
                    let _ = message_tx
                        .send(AppMessage::PodTimelineLoaded(timeline))
                        .await;
                }
                Err(e) => {
                    let _ = message_tx
                        .send(AppMessage::Error(format!("Failed to load timeline: {}", e)))
                        .await;
                }
            }
        });
    }

    /// Activate the shell tab — reuse existing session or start a new one
    fn activate_shell_tab(&mut self) {
        let pod_name = self.pod_detail_panel.pod_name().to_string();
        let namespace = self.pod_detail_panel.namespace().to_string();

        // Reuse existing session if it's for the same pod
        if let Some(session) = &self.shell_session {
            if session.pod_name() == pod_name && session.namespace() == namespace {
                // Ensure shell_view exists (might have been cleared by open())
                if !self.pod_detail_panel.has_shell_view() {
                    let (rows, cols) = self.calculate_shell_dimensions();
                    self.pod_detail_panel.init_shell_view(rows, cols);
                    self.pod_detail_panel.set_shell_connected();
                }
                return;
            }
            // Different pod — close old session
            session.close();
            self.shell_session = None;
        }

        // Start new session
        self.spawn_shell_session(&pod_name, &namespace, None);
    }

    /// Spawn a new shell session for the given pod
    pub(super) fn spawn_shell_session(
        &mut self,
        pod_name: &str,
        namespace: &str,
        container: Option<&str>,
    ) {
        let k8s_client = match &self.k8s_client {
            Some(c) => c.clone(),
            None => {
                self.pod_detail_panel
                    .set_shell_error("Kubernetes client not connected".into());
                return;
            }
        };

        let (rows, cols) = self.calculate_shell_dimensions();
        self.pod_detail_panel.init_shell_view(rows, cols);
        self.shell_area_size = (rows, cols);

        let client = k8s_client.client().clone();
        let message_tx = self.message_tx.clone();
        let pod_name = pod_name.to_string();
        let namespace = namespace.to_string();
        let container = container.map(|s| s.to_string());

        tokio::spawn(async move {
            crate::k8s::shell_session::start_shell_session(
                client, pod_name, namespace, container, message_tx,
            )
            .await;
        });
    }

    /// Calculate shell content area dimensions from current layout
    pub(super) fn calculate_shell_dimensions(&self) -> (u16, u16) {
        let layout = match &self.current_layout {
            Some(l) => l,
            None => return (24, 80),
        };
        let area = layout.pod_stats;
        // Outer block: -2 rows (borders), -2 cols (borders)
        // 50% split for pod list, 1 row separator, rest for detail
        // Detail: -1 row for tab bar
        let inner_height = area.height.saturating_sub(2);
        let pod_list_height = inner_height / 2;
        let detail_height = inner_height.saturating_sub(pod_list_height + 1);
        let content_height = detail_height.saturating_sub(1);
        let content_width = area.width.saturating_sub(2);
        (content_height, content_width)
    }

    /// Compute which pod names should be highlighted based on the selected menu item
    pub(super) fn compute_highlighted_pods(&self) -> HashSet<String> {
        let mut result = HashSet::new();

        let items = self.menu.flat_items();
        let selected = match self.menu.selected_item() {
            Some(s) => s,
            None => return result,
        };

        // Collect owned K8s targets to match against pods (other targets don't highlight)
        let mut targets: Vec<KubernetesTargetOwned> = Vec::new();

        // For leaf commands, use the target directly
        if let Some(cmd) = self.menu.command_at_path(&selected.item_path) {
            if let Some(exec) = &cmd.exec {
                if let Some(t) = kubernetes_target_owned(&exec.target) {
                    targets.push(t);
                }
            }
        }

        // For groups/parents, collect child targets
        if selected.has_children || selected.is_group {
            if selected.is_group {
                // Top-level group — use original command data (works even if collapsed)
                let group_cmds = self.menu.group_commands(selected.group_index);
                collect_targets_recursive(group_cmds, &mut targets);
            } else {
                // Nested parent with children — walk flat_items forward
                let selected_level = selected.level;
                let selected_idx = self.menu.selected_index();

                for item in items.iter().skip(selected_idx + 1) {
                    if item.level <= selected_level {
                        break;
                    }
                    if let Some(cmd) = self.menu.command_at_path(&item.item_path) {
                        if let Some(exec) = &cmd.exec {
                            if let Some(t) = kubernetes_target_owned(&exec.target) {
                                targets.push(t);
                            }
                        }
                    }
                }
            }
        }

        // Match targets against pods
        let pods = self.pod_stats.pods();
        for target in &targets {
            for pod in pods {
                if matches_target(target, pod) {
                    result.insert(pod.name.clone());
                }
            }
        }

        result
    }

    /// Update pod highlights based on currently selected menu item
    pub(super) fn update_pod_highlights(&mut self) {
        let focus_content = self.focus == FocusArea::Content;
        // Skip the recompute when nothing affecting the highlight set changed:
        // focus, the selected menu item, the menu structure, or the pod list.
        let key = (
            focus_content,
            self.menu.selected_index(),
            self.menu.revision(),
            self.pods_generation,
        );
        if self.highlight_cache_key == Some(key) {
            return;
        }
        self.highlight_cache_key = Some(key);

        if focus_content {
            let highlighted = self.compute_highlighted_pods();
            if !highlighted.is_empty() {
                tracing::debug!(count = highlighted.len(), pods = ?highlighted, "Highlighting pods");
            }
            self.pod_stats.set_highlighted_pods(highlighted);
        } else {
            self.pod_stats.set_highlighted_pods(HashSet::new());
        }
    }
}

/// Owned snapshot of a Kubernetes target — used for pod-highlight matching.
struct KubernetesTargetOwned {
    namespace: String,
    selector: String,
    pod_name: String,
}

fn kubernetes_target_owned(target: &ExecutionTarget) -> Option<KubernetesTargetOwned> {
    target.as_kubernetes().map(|k| KubernetesTargetOwned {
        namespace: k.namespace.to_string(),
        selector: k.selector.to_string(),
        pod_name: k.pod_name.to_string(),
    })
}

/// Recursively collect all Kubernetes targets from a list of command entries
fn collect_targets_recursive(
    entries: &[crate::config::CommandEntry],
    targets: &mut Vec<KubernetesTargetOwned>,
) {
    for entry in entries {
        if let Some(exec) = &entry.exec {
            if let Some(t) = kubernetes_target_owned(&exec.target) {
                targets.push(t);
            }
        }
        if !entry.commands.is_empty() {
            collect_targets_recursive(&entry.commands, targets);
        }
    }
}

/// Check if a Kubernetes target matches a pod
/// Return true if `bin` is found in any directory listed in $PATH.
fn which_in_path(bin: &str) -> bool {
    let path = match std::env::var_os("PATH") {
        Some(p) => p,
        None => return false,
    };
    for dir in std::env::split_paths(&path) {
        let candidate: PathBuf = dir.join(bin);
        if candidate.is_file() {
            return true;
        }
    }
    false
}

fn matches_target(target: &KubernetesTargetOwned, pod: &crate::ui::components::PodStat) -> bool {
    // Check namespace if specified
    if !target.namespace.is_empty() && target.namespace != pod.namespace {
        return false;
    }

    // Match by pod_name
    if !target.pod_name.is_empty() {
        return pod.name.contains(&target.pod_name);
    }

    // Match by selector (extract values from key=value pairs)
    if !target.selector.is_empty() {
        for part in target.selector.split(',') {
            let part: &str = part.trim();
            if let Some((_key, value)) = part.split_once('=') {
                if pod.name.contains(value) {
                    return true;
                }
            }
        }
        return false;
    }

    // If only namespace specified, match all pods in that namespace
    !target.namespace.is_empty()
}

/// Run a host-side shell command, streaming combined stdout+stderr to the popup.
/// `env` is added to the command's environment.
pub(crate) async fn run_host_command(
    command: &str,
    workdir: &str,
    env: &[(String, String)],
    output_tx: tokio::sync::mpsc::Sender<crate::ui::components::OutputLine>,
) -> Result<(), String> {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::Command;

    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(command).envs(env.iter().cloned());
    if !workdir.is_empty() {
        cmd.current_dir(workdir);
    }
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    // Stopping the command (a cancel, a timeout) stops the shell too, instead
    // of leaving it running unseen. What it started in the background stays.
    cmd.kill_on_drop(true);

    // Under the TUI, give the command a pty. Tools such as the AWS CLI prompt
    // for MFA on /dev/tty, which would otherwise be the terminal the TUI is
    // drawing on, painting the prompt over the interface.
    let pty = crate::tty::attach_pty(&mut cmd).map_err(|e| e.to_string())?;

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn host command: {}", e))?;

    let pty_io = match pty {
        Some(pty) => Some(pty.start_io().await),
        None => None,
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let stdout_tx = output_tx.clone();
    let stdout_handle = tokio::spawn(async move {
        if let Some(out) = stdout {
            let mut reader = BufReader::new(out).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let _ = stdout_tx
                    .send(crate::ui::components::OutputLine::info(line))
                    .await;
            }
        }
    });

    let stderr_tx = output_tx.clone();
    let stderr_handle = tokio::spawn(async move {
        if let Some(err) = stderr {
            let mut reader = BufReader::new(err).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let _ = stderr_tx
                    .send(crate::ui::components::OutputLine::error(line))
                    .await;
            }
        }
    });

    let status = child
        .wait()
        .await
        .map_err(|e| format!("Failed to wait on host command: {}", e))?;

    let _ = stdout_handle.await;
    let _ = stderr_handle.await;
    if let Some(pty_io) = pty_io {
        pty_io.finish().await;
    }

    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "Host command exited with code {}",
            status.code().unwrap_or(-1)
        ))
    }
}

/// Run a one-shot command inside a docker container, sending output to the popup.
pub(crate) async fn run_docker_command(
    container: &str,
    command: &str,
    workdir: &str,
    output_tx: tokio::sync::mpsc::Sender<crate::ui::components::OutputLine>,
) -> Result<(), String> {
    let docker = DockerManager::from_default_socket()
        .map_err(|e| format!("Failed to connect to docker: {}", e))?;

    // Compose `cd <workdir> && <cmd>` so the user's workdir is honored.
    let full_cmd = if workdir.is_empty() {
        command.to_string()
    } else {
        format!("cd {} && {}", workdir, command)
    };

    match docker
        .exec_in_container(container, &["sh", "-c", &full_cmd])
        .await
    {
        Ok(out) => {
            for line in out.lines() {
                let _ = output_tx
                    .send(crate::ui::components::OutputLine::info(line.to_string()))
                    .await;
            }
            Ok(())
        }
        Err(e) => Err(format!("docker exec failed: {}", e)),
    }
}

#[cfg(all(test, unix))]
mod host_tty_tests {
    use super::*;
    use tokio::time::{timeout, Duration};

    /// A host command that prompts on /dev/tty must reach the popup, not the
    /// terminal the TUI is drawing on.
    #[tokio::test]
    async fn a_host_command_prompting_on_the_tty_is_routed_to_the_app() {
        let _guard = crate::tty::test_guard().await;
        let (app_tx, mut app_rx) = tokio::sync::mpsc::channel::<AppMessage>(32);
        crate::tty::attach(app_tx);

        let (out_tx, _out_rx) = tokio::sync::mpsc::channel(32);
        let run = tokio::spawn(async move {
            run_host_command(
                "printf 'Enter MFA code: ' > /dev/tty; read -r code < /dev/tty; echo \"got $code\"",
                "",
                &[],
                out_tx,
            )
            .await
        });

        let opened = timeout(Duration::from_secs(5), app_rx.recv())
            .await
            .expect("the command never opened a terminal");
        let input = match opened {
            Some(AppMessage::ChildTtyOpened { input }) => input,
            _ => panic!("expected the child terminal to open first"),
        };

        let mut prompt = String::new();
        while !prompt.contains("Enter MFA code:") {
            match timeout(Duration::from_secs(5), app_rx.recv()).await {
                Ok(Some(AppMessage::ChildTtyOutput(text))) => prompt.push_str(&text),
                _ => panic!("the tty prompt never arrived, saw: {prompt:?}"),
            }
        }

        input.send(b"123456\r".to_vec()).await.unwrap();
        timeout(Duration::from_secs(5), run)
            .await
            .expect("the command never finished")
            .unwrap()
            .unwrap();

        crate::tty::detach();
    }

    /// As when a script runs in a real terminal, a process it leaves running
    /// in the background (`xdg-open … &`) must outlive it — the pty hanging up
    /// when the command exits must not take the process down with it.
    #[tokio::test]
    async fn a_background_process_outlives_the_host_command() {
        let _guard = crate::tty::test_guard().await;
        let (app_tx, _app_rx) = tokio::sync::mpsc::channel::<AppMessage>(32);
        crate::tty::attach(app_tx);

        let marker = std::env::temp_dir().join(format!("k3dev-bg-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let (out_tx, _out_rx) = tokio::sync::mpsc::channel(32);
        run_host_command(
            &format!(
                "(sh -c 'sleep 0.3; touch {}' >/dev/null 2>&1 &)",
                marker.display()
            ),
            "",
            &[],
            out_tx,
        )
        .await
        .unwrap();

        let mut survived = false;
        for _ in 0..40 {
            if marker.exists() {
                survived = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        crate::tty::detach();
        let _ = std::fs::remove_file(&marker);
        assert!(survived, "the background process died with the command");
    }
}

#[cfg(all(test, unix))]
mod host_env_tests {
    use super::*;

    #[tokio::test]
    async fn a_host_command_runs_with_the_cluster_env() {
        // Hold the terminal so a concurrently attached tty test can't claim
        // this command's output.
        let _guard = crate::tty::test_guard().await;
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(32);
        let env = vec![("KUBECONFIG".to_string(), "/state/k3dev.yaml".to_string())];

        run_host_command(r#"echo "$KUBECONFIG""#, "", &env, out_tx)
            .await
            .unwrap();

        let line = out_rx.recv().await.expect("the command printed nothing");
        assert_eq!(line.content, "/state/k3dev.yaml");
    }
}
