//! Application module
//!
//! This module contains the main App struct and its supporting types,
//! split into focused submodules for maintainability.

pub(crate) mod commands;
mod events;
pub(crate) mod messages;
mod refresh;

use anyhow::Result;
use crossterm::event::{self, Event};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Layout},
    Terminal,
};
use std::io::Stdout;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use bollard::Docker;

use crate::cluster::{ClusterConfig, ClusterStatus, ContainerPullProgress, ContainerStats};
use crate::config::{
    command_name_path, CommandGroup, Config, ConfigLoader, ConfigValidator, InfoBlock,
    InfrastructureConfig, RefreshConfig, RefreshScheduler, RefreshTask, VisibleCheck,
};
use crate::k8s::PendingPodInfo;
use crate::k8s::{K8sClient, ShellSessionHandle};
use crate::keybindings::KeybindingResolver;
use crate::ui::components::{
    ActionBar, ClusterAction, ClusterSwitcher, CommandPalette, ConfirmPopup, DetailTab,
    DiagnosticsOverlay, HelpOverlay, InputForm, Menu, Output, OutputPopup, PodDetailPanel,
    PodStats, RecordingsView, ServiceMapView,
};
use crate::ui::{AppLayout, Styles};
use std::collections::{HashMap, HashSet};

pub use messages::{AppMessage, InfoBlockResult, InfoBlockStatus};

/// Timing breakdown produced by [`App::bench_time_to_pods`] for `k3dev bench`.
#[derive(Debug, Clone, Copy)]
pub struct BenchPodsTiming {
    /// Total wall-clock time from app start until pods are visible (ms).
    pub total_ms: f64,
    /// Time until the first `ClusterStatusUpdate` was handled (ms).
    pub status_ms: f64,
    /// Time from status known until both pod stats + pending pods arrived (ms).
    pub pods_ms: f64,
    pub running: usize,
    pub pending: usize,
    /// Whether both pod lists arrived; the times mean nothing otherwise.
    pub complete: bool,
}

/// Per-block runtime state for scheduling info block refreshes.
pub(super) struct InfoBlockRuntime {
    pub(super) cfg: InfoBlock,
    pub(super) last_run: Instant,
    pub(super) in_flight: bool,
    pub(super) last_output: String,
}

/// Which UI entry a visibility task drives.
#[derive(Debug, Clone)]
pub(super) enum VisibilityTarget {
    /// Path into `config.commands`: `[group_idx, entry_idx, (sub_idx, ...)]`.
    Command { path: Vec<usize> },
    /// Index into `config.info_blocks`.
    InfoBlock { index: usize },
}

/// Runtime state for a single visibility probe.
pub(super) struct VisibilityTask {
    pub(super) check: VisibleCheck,
    pub(super) interval: Duration,
    pub(super) last_run: Instant,
    pub(super) in_flight: bool,
    pub(super) visible: bool,
    pub(super) target: VisibilityTarget,
}

/// Focus area in the UI
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FocusArea {
    ActionBar,
    Content,
    PodStats,
}

/// Application mode
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AppMode {
    Normal,
    Input,
    Help,
    CommandPalette,
    OutputPopup,
    ConfirmDestroy,
    Diagnostics,
    Shell,
    ClusterSwitch,
    ServiceMap,
    Recordings,
}

/// Why [`App::run`] returned.
///
/// Switching clusters swaps the entire config — menu, hooks, info blocks,
/// keybindings, theme — so the App is rebuilt rather than mutated in place.
/// `main` owns the terminal and loops on this.
pub enum RunOutcome {
    Quit,
    Switch(PathBuf),
}

/// Main application
pub struct App {
    // Configuration
    config: Config,
    cluster_config: Arc<ClusterConfig>,
    refresh_config: RefreshConfig,

    // Clients
    k8s_client: Option<K8sClient>,

    // UI Components
    action_bar: ActionBar,
    menu: Menu,
    output: Output,
    output_popup: OutputPopup,
    pod_stats: PodStats,
    input_form: InputForm,
    help_overlay: HelpOverlay,
    command_palette: CommandPalette,
    cluster_switcher: ClusterSwitcher,
    confirm_popup: ConfirmPopup,
    diagnostics_overlay: DiagnosticsOverlay,
    pod_detail_panel: PodDetailPanel,
    service_map: ServiceMapView,
    recordings: RecordingsView,
    styles: Styles,

    // State
    focus: FocusArea,
    mode: AppMode,
    cluster_status: ClusterStatus,
    is_executing: bool,
    should_quit: bool,

    // Vim-style number prefix for navigation (e.g., "3j" moves down 3)
    pending_count: String,

    // Pending command for input
    pending_command: Option<crate::config::CommandEntry>,

    // Pending cluster action (waiting for confirmation)
    pending_cluster_action: Option<ClusterAction>,

    // Pending interactive sudo for hosts update (content, host_count)
    pending_sudo_hosts_content: Option<(String, usize)>,

    // Cached data for pod stats merging
    running_pods_cache: Vec<ContainerStats>,
    pending_pods_cache: Vec<PendingPodInfo>,
    /// Cache of image pull progress (image -> progress)
    pull_progress_cache: HashMap<String, ContainerPullProgress>,
    /// Tracks images with active streaming monitors
    active_pull_monitors: HashSet<String>,
    /// Bollard Docker client for spawning pull monitors
    docker_client: Option<Docker>,

    /// Shared DockerManager for capture sidecars (lazily created on first use).
    docker_manager: Option<Arc<crate::cluster::DockerManager>>,

    /// Cache of volume/PVC entries (all volumes, filtered per pod when needed)
    volume_entries_cache: Vec<crate::k8s::PvcInfo>,
    /// Whether a refresh of them was skipped because nothing showed them
    volume_stats_stale: bool,

    /// Cache of pod image architectures (pod_key → architecture)
    image_arch_cache: HashMap<String, String>,
    /// Whether an image arch check is currently in flight
    image_arch_check_pending: bool,
    /// Not before this is the next one started, when the last left pods open
    image_arch_retry_at: Option<Instant>,

    // Interactive shell session
    shell_session: Option<ShellSessionHandle>,

    // Input side of the pty of the child currently talking to the terminal
    tty_input: Option<mpsc::Sender<Vec<u8>>>,
    shell_area_size: (u16, u16),

    // Pending command to send to shell once session is ready
    pending_shell_command: Option<String>,

    // Async channels
    message_tx: mpsc::Sender<AppMessage>,
    message_rx: mpsc::Receiver<AppMessage>,

    // Config file to reopen the app against, set by the cluster switcher
    switch_to: Option<PathBuf>,

    // Cancellation
    cancel_token: Option<CancellationToken>,
    // The last capture: it has a token of its own because it goes on while
    // other operations come and go
    capture_task: Option<(CancellationToken, tokio::task::JoinHandle<()>)>,

    // Traffic stream feeding the service map, while the map is open
    service_map_cancel: Option<CancellationToken>,
    // Bumped per stream, so updates from a closed one are dropped
    service_map_generation: u64,

    // Unified refresh scheduler
    scheduler: RefreshScheduler,

    // Keybinding resolver
    keybinding_resolver: KeybindingResolver,

    // Current layout for mouse click detection
    current_layout: Option<AppLayout>,

    // Menu width offset from user adjustments (+/- keys)
    menu_width_offset: i16,

    // Latest release version, set only when newer than the running build
    update_available_version: Option<String>,

    // Whether auto-preflight has been triggered for stopped screen
    preflight_auto_triggered: bool,

    // Runtime state for user-configured sidebar info blocks
    pub(super) info_blocks: Vec<InfoBlockRuntime>,

    // Runtime state for `visible` probes attached to commands / info blocks.
    pub(super) visibility_tasks: Vec<VisibilityTask>,
    // Bumped whenever `visibility_tasks` is rebuilt; results of probes started
    // before carry the old value and are dropped, their ids being stale.
    pub(super) visibility_generation: u64,
    // Command paths currently hidden (mirror of `!task.visible`).
    pub(super) hidden_command_paths: HashSet<Vec<usize>>,
    // Info-block indices currently hidden.
    pub(super) hidden_info_blocks: HashSet<usize>,
    // Set when a command-visibility flip needs a (deferred) menu+palette rebuild.
    pub(super) visibility_menu_dirty: bool,

    // The config file's commands; `config.commands` is these merged with the
    // cluster's.
    pub(super) file_commands: Vec<CommandGroup>,
    // Cancels the ConfigMap command watch when dropped; None while not running.
    pub(super) cluster_commands_watch: Option<tokio_util::sync::DropGuard>,
    // Bumped per watch, so updates from a stopped one are dropped.
    pub(super) cluster_commands_session: u64,
    // Whether `config.commands` holds commands from the cluster.
    pub(super) has_cluster_commands: bool,

    // Bumped whenever the pod list is replaced; part of the highlight cache key.
    pub(super) pods_generation: u64,
    // Last inputs the pod-highlight set was computed for, to skip redundant
    // recomputes: (focus is Content, selected menu index, menu revision, pods gen).
    pub(super) highlight_cache_key: Option<(bool, usize, u64, u64)>,
}

impl App {
    /// The app can start the cluster at any time, so opening it reserves the
    /// cluster's index
    pub async fn new(config_path: Option<&str>) -> Result<Self> {
        Self::build(config_path, ClusterConfig::registered).await
    }

    /// An app that only measures, and leaves the cluster registry alone
    pub async fn for_bench(config_path: Option<&str>) -> Result<Self> {
        Self::build(config_path, ClusterConfig::try_from).await
    }

    async fn build(
        config_path: Option<&str>,
        to_cluster: fn(InfrastructureConfig) -> Result<ClusterConfig>,
    ) -> Result<Self> {
        let (config, config_file_path) = ConfigLoader::new(config_path).load_with_path()?;

        let validation_result = ConfigValidator::new(&config).validate();
        let validation_warnings: Vec<String> = validation_result
            .warnings
            .iter()
            .map(|w| format!("Config warning: {}", w))
            .collect();

        let kubeconfig = if config.cluster.kubeconfig.is_empty() {
            None
        } else {
            Some(config.cluster.kubeconfig.clone())
        };
        let context = if config.cluster.context.is_empty() {
            None
        } else {
            Some(config.cluster.context.clone())
        };
        let cluster_config = Arc::new(
            to_cluster(config.infrastructure.clone())?
                .with_hooks(config.hooks.clone())
                .with_k8s_config(kubeconfig.clone(), context.clone()),
        );

        let _ = crate::logging::init_logging(&config.logging, &config.infrastructure.cluster_name);

        // K8s client is created lazily - not at startup.
        let k8s_client: Option<K8sClient> = None;

        let (message_tx, message_rx) = mpsc::channel(100);
        crate::tty::attach(message_tx.clone());
        let theme = config.theme;

        let mut menu = Menu::with_theme(theme);
        menu.build_from_config(&config);

        // Seed info block runtime + placeholder views so headers render before
        // the first refresh completes.
        let now = Instant::now();
        let info_blocks: Vec<InfoBlockRuntime> = config
            .info_blocks
            .iter()
            .map(|cfg| InfoBlockRuntime {
                cfg: cfg.clone(),
                // Make the first tick fire immediately by back-dating `last_run`.
                last_run: now.checked_sub(cfg.interval).unwrap_or(now),
                in_flight: false,
                last_output: String::new(),
            })
            .collect();
        let info_block_views: Vec<crate::ui::components::InfoBlockView> = config
            .info_blocks
            .iter()
            .map(|cfg| crate::ui::components::InfoBlockView {
                name: cfg.name.clone(),
                icon: cfg.icon.clone(),
                output: String::new(),
                status: InfoBlockStatus::Skipped,
                hidden: false,
            })
            .collect();
        menu.set_info_blocks(info_block_views);

        // Walk the config for any `visible` gates — every gated entry starts
        // hidden until its first probe succeeds.
        let mut visibility_tasks: Vec<VisibilityTask> = Vec::new();
        let mut hidden_command_paths: HashSet<Vec<usize>> = HashSet::new();
        let mut hidden_info_blocks: HashSet<usize> = HashSet::new();

        for (group_idx, group) in config.commands.iter().enumerate() {
            for (entry_idx, entry) in group.commands.iter().enumerate() {
                let base_path = vec![group_idx, entry_idx];
                seed_command_visibility(
                    entry,
                    base_path,
                    now,
                    &mut visibility_tasks,
                    &mut hidden_command_paths,
                );
            }
        }
        for (idx, block) in config.info_blocks.iter().enumerate() {
            if let Some(v) = &block.visible {
                visibility_tasks.push(VisibilityTask {
                    check: v.check.clone(),
                    interval: v.interval,
                    last_run: now.checked_sub(v.interval).unwrap_or(now),
                    in_flight: false,
                    visible: false,
                    target: VisibilityTarget::InfoBlock { index: idx },
                });
                hidden_info_blocks.insert(idx);
            }
        }

        // Propagate initial hidden sets to the UI so the first render filters.
        menu.set_hidden_command_paths(hidden_command_paths.clone());
        for idx in &hidden_info_blocks {
            menu.set_info_block_hidden(*idx, true);
        }

        let refresh_config = RefreshConfig::default();
        let scheduler = RefreshScheduler::new(&refresh_config);
        let keybinding_resolver = KeybindingResolver::from_config(config.keybindings.as_ref());

        let mut output = Output::with_theme(theme);
        for warning in validation_warnings {
            output.add_warning(&warning);
        }

        let mut help_overlay = HelpOverlay::with_theme(theme);
        help_overlay.update_from_resolver(&keybinding_resolver);

        let mut command_palette = CommandPalette::with_theme(theme);
        command_palette.load_custom_commands(&config.commands, &hidden_command_paths);

        let mut pod_stats = PodStats::with_theme(theme);
        pod_stats.set_cluster_limits(cluster_config.limits);

        let mut action_bar = ActionBar::with_theme(theme);
        action_bar.set_cluster_name(Some(cluster_config.cluster_name.clone()));
        action_bar.set_config_path(config_file_path.clone());

        // Remember which config file defines this cluster, so the switcher can
        // reopen it later from any working directory. In the background: it waits
        // for the disk, and the first frame must not. On the blocking pool,
        // since the runtime lets a call running there end before it shuts down,
        // so quitting at once doesn't lose the entry.
        if let Some(path) = config_file_path {
            let tx = message_tx.clone();
            let cluster = Arc::clone(&cluster_config);
            tokio::task::spawn_blocking(move || {
                if let Err(e) = crate::cluster::config_registry::record(
                    &cluster.cluster_name,
                    &path,
                    &cluster.domain,
                    cluster.api_port,
                ) {
                    let warning = crate::ui::components::OutputLine::warning(format!("{:#}", e));
                    let _ = tx.blocking_send(AppMessage::OutputLine(warning));
                }
            });
        }

        Ok(Self {
            file_commands: config.commands.clone(),
            config,
            cluster_config,
            refresh_config,
            k8s_client,
            action_bar,
            menu,
            output,
            output_popup: OutputPopup::with_theme(theme),
            pod_stats,
            input_form: InputForm::with_theme(theme),
            help_overlay,
            command_palette,
            cluster_switcher: ClusterSwitcher::with_theme(theme),
            confirm_popup: ConfirmPopup::with_theme(theme),
            diagnostics_overlay: DiagnosticsOverlay::with_theme(theme),
            pod_detail_panel: PodDetailPanel::with_theme(theme),
            service_map: ServiceMapView::with_theme(theme),
            recordings: RecordingsView::with_theme(theme),
            styles: Styles::from_theme(theme),
            focus: FocusArea::Content,
            mode: AppMode::Normal,
            cluster_status: ClusterStatus::Unknown,
            is_executing: false,
            should_quit: false,
            pending_count: String::new(),
            pending_command: None,
            pending_cluster_action: None,
            pending_sudo_hosts_content: None,
            running_pods_cache: Vec::new(),
            pending_pods_cache: Vec::new(),
            pull_progress_cache: HashMap::new(),
            active_pull_monitors: HashSet::new(),
            docker_client: crate::cluster::PlatformInfo::connect_docker().ok(),
            docker_manager: None,
            volume_entries_cache: Vec::new(),
            volume_stats_stale: false,
            image_arch_cache: HashMap::new(),
            image_arch_check_pending: false,
            image_arch_retry_at: None,
            shell_session: None,
            tty_input: None,
            shell_area_size: (0, 0),
            pending_shell_command: None,
            message_tx,
            message_rx,
            switch_to: None,
            cancel_token: None,
            capture_task: None,
            service_map_cancel: None,
            service_map_generation: 0,
            scheduler,
            keybinding_resolver,
            current_layout: None,
            menu_width_offset: 0,
            update_available_version: None,
            preflight_auto_triggered: false,
            info_blocks,
            visibility_tasks,
            visibility_generation: 0,
            hidden_command_paths,
            hidden_info_blocks,
            visibility_menu_dirty: false,
            cluster_commands_watch: None,
            cluster_commands_session: 0,
            has_cluster_commands: false,
            pods_generation: 0,
            highlight_cache_key: None,
        })
    }

    /// Merge a fresh probe result into the task list and, if the flag changed,
    /// reflect it in the UI.
    pub(super) fn apply_visibility_update(&mut self, id: usize, visible: bool) {
        let Some(task) = self.visibility_tasks.get_mut(id) else {
            return;
        };
        task.in_flight = false;
        if task.visible == visible {
            return;
        }
        task.visible = visible;

        match task.target.clone() {
            VisibilityTarget::Command { path } => {
                if visible {
                    self.hidden_command_paths.remove(&path);
                } else {
                    self.hidden_command_paths.insert(path);
                }
                // Defer the (expensive) menu + palette rebuild — both deep-clone
                // the command tree — so a startup burst of probes flipping at
                // once rebuilds a single time instead of once per probe.
                self.visibility_menu_dirty = true;
            }
            VisibilityTarget::InfoBlock { index } => {
                if visible {
                    self.hidden_info_blocks.remove(&index);
                } else {
                    self.hidden_info_blocks.insert(index);
                }
                self.menu.set_info_block_hidden(index, !visible);
            }
        }
    }

    /// Apply any pending command-visibility changes to the menu + palette in a
    /// single rebuild. Called once per event-loop pass after messages drain so
    /// multiple probe results in the same pass collapse into one rebuild.
    pub(super) fn flush_visibility_changes(&mut self) {
        if !self.visibility_menu_dirty {
            return;
        }
        self.visibility_menu_dirty = false;
        self.menu
            .set_hidden_command_paths(self.hidden_command_paths.clone());
        self.command_palette
            .load_custom_commands(&self.config.commands, &self.hidden_command_paths);
    }

    /// Swap in a new command tree (the config file's, merged with the
    /// cluster's) and rebuild the menu, palette and command visibility probes.
    /// A gated entry still there by name keeps its last result, so an edit to
    /// one ConfigMap doesn't blink every gated entry out until its next probe.
    pub(super) fn set_commands(&mut self, groups: Vec<CommandGroup>) {
        let previous: HashMap<Vec<String>, bool> = self
            .visibility_tasks
            .iter()
            .filter_map(|task| match &task.target {
                VisibilityTarget::Command { path } => Some((
                    command_name_path(&self.config.commands, path)?,
                    task.visible,
                )),
                VisibilityTarget::InfoBlock { .. } => None,
            })
            .collect();

        self.visibility_generation += 1;
        self.visibility_tasks
            .retain(|task| matches!(task.target, VisibilityTarget::InfoBlock { .. }));
        for task in &mut self.visibility_tasks {
            task.in_flight = false;
        }

        let now = Instant::now();
        let first_command_task = self.visibility_tasks.len();
        let mut hidden: HashSet<Vec<usize>> = HashSet::new();
        for (group_idx, group) in groups.iter().enumerate() {
            for (entry_idx, entry) in group.commands.iter().enumerate() {
                seed_command_visibility(
                    entry,
                    vec![group_idx, entry_idx],
                    now,
                    &mut self.visibility_tasks,
                    &mut hidden,
                );
            }
        }
        for task in &mut self.visibility_tasks[first_command_task..] {
            let VisibilityTarget::Command { path } = &task.target else {
                continue;
            };
            let was_visible = command_name_path(&groups, path)
                .and_then(|names| previous.get(&names).copied())
                .unwrap_or(false);
            if was_visible {
                task.visible = true;
                hidden.remove(path);
            }
        }

        self.config.commands = groups;
        self.hidden_command_paths = hidden;
        self.menu.set_commands(self.config.commands.clone());
        self.menu
            .set_hidden_command_paths(self.hidden_command_paths.clone());
        self.command_palette
            .load_custom_commands(&self.config.commands, &self.hidden_command_paths);
        self.visibility_menu_dirty = false;
        // Pod gates are answered from the pod list at once
        self.recompute_pod_visibility();
    }

    /// Re-evaluate every `type: pod` visibility gate against the in-memory pod
    /// list (running + pending) instead of issuing a per-probe K8s query. The
    /// pod list is already fetched eagerly when the cluster comes up (~200ms),
    /// so gated commands/info-blocks appear as soon as it lands rather than
    /// waiting out the 5s probe interval. Called whenever the pod list changes.
    pub(super) fn recompute_pod_visibility(&mut self) {
        let updates: Vec<(usize, bool)> = self
            .visibility_tasks
            .iter()
            .enumerate()
            .filter_map(|(id, task)| match &task.check {
                VisibleCheck::Pod {
                    namespace,
                    selector,
                } => Some((
                    id,
                    pod_gate_matches(namespace, selector, self.pod_stats.pods()),
                )),
                _ => None,
            })
            .collect();
        for (id, visible) in updates {
            self.apply_visibility_update(id, visible);
        }
    }

    /// Run the application event loop
    pub async fn run(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    ) -> Result<RunOutcome> {
        // Initial data load
        self.spawn_status_check();
        self.spawn_version_check();

        // Redraw only when something changed this pass. The first frame always
        // draws; idle passes skip the render (the 100ms event poll still wakes
        // us, and the 500ms blink tick guarantees a periodic redraw).
        let mut needs_redraw = true;

        loop {
            if needs_redraw {
                // Render and capture layout
                terminal.draw(|frame| {
                    let longest_menu_item = self.menu.longest_item_width();
                    self.current_layout = Some(AppLayout::calculate_with_config(
                        frame.area(),
                        &self.config.ui,
                        longest_menu_item,
                        self.menu_width_offset,
                    ));
                    self.render(frame);
                })?;
                needs_redraw = false;
            }

            // Whether anything changed this pass; if so, redraw on the next one.
            let mut activity = false;

            // Handle events with timeout for async messages
            if event::poll(Duration::from_millis(100))? {
                activity = true;
                match event::read()? {
                    Event::Key(key) => self.handle_key(key.code, key.modifiers),
                    Event::Mouse(mouse) => self.handle_mouse(mouse),
                    Event::Paste(text) => self.handle_paste(text),
                    _ => {}
                }
            }

            // Process async messages
            while let Ok(msg) = self.message_rx.try_recv() {
                self.handle_message(msg);
                activity = true;
            }

            // Collapse any command-visibility flips from this pass into one rebuild.
            self.flush_visibility_changes();

            // Handle pending interactive sudo (needs terminal access)
            if let Some((content, count)) = self.pending_sudo_hosts_content.take() {
                self.run_interactive_sudo_hosts_update(terminal, &content, count)
                    .await;
                activity = true;
            }

            // Process scheduled refresh tasks
            for task in self.scheduler.tick() {
                activity = true;
                match task {
                    RefreshTask::BlinkToggle => {
                        self.menu.toggle_blink();
                    }
                    RefreshTask::IngressRefresh => {
                        self.spawn_ingress_health_check();
                        self.spawn_ingress_refresh();
                        self.spawn_port_forwards_check();
                    }
                    RefreshTask::HostsCheck => {
                        self.spawn_missing_hosts_check();
                    }
                    RefreshTask::StatsRefresh => {
                        self.spawn_recordings_refresh();
                        self.spawn_pod_stats_check();
                        self.spawn_pending_pods_check();
                        self.spawn_pull_progress_check();
                        // Auto-refresh logs when the Logs tab is visible
                        if self.pod_detail_panel.is_open()
                            && self.pod_detail_panel.active_tab() == DetailTab::Logs
                        {
                            let pod_name = self.pod_detail_panel.pod_name().to_string();
                            let namespace = self.pod_detail_panel.namespace().to_string();
                            self.load_detail_logs(&pod_name, &namespace);
                        }
                    }
                    RefreshTask::VolumeRefresh => {
                        // Takes execs in the k3s container, and only the
                        // Volumes tab shows the result
                        self.volume_stats_stale = true;
                        if self.pod_detail_panel.is_open()
                            && self.pod_detail_panel.active_tab() == DetailTab::Volumes
                        {
                            self.spawn_volume_stats_check();
                        }
                    }
                }
            }

            // Process per-block info block schedules
            self.info_block_tick();

            // Re-evaluate `visible` probes on their own cadence.
            self.visibility_tick();

            // Handle shell area resize
            if self.pod_detail_panel.is_open()
                && self.pod_detail_panel.active_tab() == DetailTab::Shell
                && self.pod_detail_panel.has_shell_view()
            {
                let (rows, cols) = self.calculate_shell_dimensions();
                if rows > 0 && cols > 0 && (rows, cols) != self.shell_area_size {
                    self.shell_area_size = (rows, cols);
                    self.pod_detail_panel.resize_shell(rows, cols);
                    if let Some(session) = &self.shell_session {
                        session.resize(rows, cols);
                    }
                    activity = true;
                }
            }

            if activity {
                needs_redraw = true;
            }

            if self.should_quit {
                break;
            }
        }

        Ok(match self.switch_to.take() {
            Some(path) => RunOutcome::Switch(path),
            None => RunOutcome::Quit,
        })
    }

    /// Headless reproduction of the TUI's startup → "pods visible" sequence,
    /// used by `k3dev bench`. Drives the *real* status check, message handling
    /// and `RefreshScheduler` exactly like [`Self::run`] (minus rendering and
    /// input), so the measured `time_to_pods_e2e` reflects the actual code
    /// path instead of a hand-coded model that could silently drift from it.
    pub async fn bench_time_to_pods(&mut self) -> BenchPodsTiming {
        let clock = Instant::now();
        let safety_deadline = clock + Duration::from_secs(15);

        // Initial data load — identical to `run()`.
        self.spawn_status_check();

        let mut status_ms: Option<f64> = None;
        let mut running = 0usize;
        let mut pending = 0usize;
        let mut got_pod_stats = false;
        let mut got_pending = false;

        loop {
            // Process async messages — same drain as the `run()` loop.
            while let Ok(msg) = self.message_rx.try_recv() {
                match &msg {
                    AppMessage::ClusterStatusUpdate(s) => {
                        if status_ms.is_none() {
                            status_ms = Some(clock.elapsed().as_secs_f64() * 1000.0);
                        }
                        if !matches!(s, ClusterStatus::Running) {
                            self.handle_message(msg);
                            return BenchPodsTiming {
                                total_ms: clock.elapsed().as_secs_f64() * 1000.0,
                                status_ms: status_ms.unwrap_or(0.0),
                                pods_ms: 0.0,
                                running: 0,
                                pending: 0,
                                complete: false,
                            };
                        }
                    }
                    AppMessage::PodStatsUpdated(s) => {
                        got_pod_stats = true;
                        running = s.len();
                    }
                    AppMessage::PendingPodsUpdated(p) => {
                        got_pending = true;
                        pending = p.len();
                    }
                    _ => {}
                }
                self.handle_message(msg);
            }

            if got_pod_stats && got_pending {
                break;
            }
            if Instant::now() >= safety_deadline {
                break;
            }

            // Scheduled refresh tasks — same dispatch as `run()` (only the
            // pod-relevant task matters for this measurement).
            for task in self.scheduler.tick() {
                if task == RefreshTask::StatsRefresh {
                    self.spawn_pod_stats_check();
                    self.spawn_pending_pods_check();
                }
            }

            // Mirror `run()`'s ~100ms poll cadence.
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let total_ms = clock.elapsed().as_secs_f64() * 1000.0;
        let status_ms = status_ms.unwrap_or(0.0);
        BenchPodsTiming {
            total_ms,
            status_ms,
            pods_ms: (total_ms - status_ms).max(0.0),
            running,
            pending,
            complete: got_pod_stats && got_pending,
        }
    }

    /// Run sudo interactively by temporarily exiting TUI raw mode.
    /// This allows native sudo auth (password prompt, TouchID on macOS, etc.)
    async fn run_interactive_sudo_hosts_update(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<Stdout>>,
        content: &str,
        count: usize,
    ) {
        use std::io::Write;

        let hosts_path = if cfg!(windows) {
            if let Ok(windir) = std::env::var("SystemRoot") {
                std::path::PathBuf::from(windir)
                    .join("System32")
                    .join("drivers")
                    .join("etc")
                    .join("hosts")
            } else {
                std::path::PathBuf::from(r"C:\Windows\System32\drivers\etc\hosts")
            }
        } else {
            std::path::PathBuf::from("/etc/hosts")
        };

        // Exit raw mode so sudo can interact with the terminal
        let _ = crossterm::terminal::disable_raw_mode();
        let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::LeaveAlternateScreen);

        // Print a message so the user knows what's happening
        let mut stdout = std::io::stdout();
        let _ = writeln!(stdout, "\nUpdating /etc/hosts ({} entries)...\n", count);
        let _ = stdout.flush();

        let success = if cfg!(windows) {
            // There is no sudo on Windows, try it directly
            std::fs::write(&hosts_path, content).is_ok()
        } else {
            let written = match crate::cli::write_hosts_with_sudo(content).await {
                Ok(()) => true,
                Err(e) => {
                    let _ = writeln!(stdout, "{:#}", e);
                    false
                }
            };

            // On Linux, restore the SELinux label if the write succeeded and the
            // label is wrong. A dry run needs no root and names what it would
            // relabel; it is silent without SELinux, and there is nothing to
            // run where its tools aren't installed.
            #[cfg(target_os = "linux")]
            if written
                && std::process::Command::new("restorecon")
                    .arg("-nv")
                    .arg(&hosts_path)
                    .output()
                    .is_ok_and(|dry_run| !dry_run.stdout.is_empty())
            {
                let _ = std::process::Command::new("sudo")
                    .arg("restorecon")
                    .arg(&hosts_path)
                    .status();
            }

            written
        };

        if success {
            let _ = writeln!(stdout, "\nUpdated /etc/hosts with {} entries.", count);
        } else {
            let _ = writeln!(stdout, "\nFailed to update /etc/hosts.");
        }
        let _ = writeln!(stdout, "Press Enter to return to k3dev...");
        let _ = stdout.flush();

        // Wait for user to press Enter before returning to TUI
        let mut buf = String::new();
        let _ = std::io::stdin().read_line(&mut buf);

        // Re-enter raw mode and alternate screen
        let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::EnterAlternateScreen);
        let _ = crossterm::terminal::enable_raw_mode();

        // Force terminal to clear and redraw
        let _ = terminal.clear();

        // Update status message
        if success {
            self.output
                .add_success(format!("Updated /etc/hosts with {} entries", count));
        } else {
            self.output
                .add_error("Failed to update /etc/hosts (sudo cancelled or failed)");
        }
    }

    fn render(&mut self, frame: &mut ratatui::Frame) {
        // Reuse the layout the draw closure already computed and stored this
        // frame; only recompute as a fallback (avoids a second full menu scan
        // + layout calc every frame).
        let layout = self.current_layout.clone().unwrap_or_else(|| {
            AppLayout::calculate_with_config(
                frame.area(),
                &self.config.ui,
                self.menu.longest_item_width(),
                self.menu_width_offset,
            )
        });

        let is_cluster_stopped = !matches!(
            self.cluster_status,
            ClusterStatus::Running | ClusterStatus::Starting
        );

        // Render action bar (always visible)
        self.action_bar
            .render(frame, layout.action_bar, self.focus == FocusArea::ActionBar);

        if is_cluster_stopped {
            self.render_stopped_screen(frame, &layout);
        } else {
            self.render_running_screen(frame, &layout);
        }

        // Version line at the very bottom, outside all panel borders
        self.render_footer(frame, layout.footer);

        // Render modal overlays
        if self.mode == AppMode::Help {
            self.help_overlay.render(frame, frame.area());
        }
        if self.mode == AppMode::CommandPalette {
            self.command_palette.render(frame, frame.area());
        }
        if self.mode == AppMode::Input {
            self.input_form.render(frame, frame.area());
        }
        if self.mode == AppMode::OutputPopup {
            self.output_popup.render(frame, frame.area());
        }
        if self.mode == AppMode::ConfirmDestroy {
            self.confirm_popup.render(frame, frame.area());
        }
        if self.mode == AppMode::Diagnostics {
            self.diagnostics_overlay.render(frame, frame.area());
        }
        if self.mode == AppMode::ClusterSwitch {
            self.cluster_switcher.render(frame, frame.area());
        }
        if self.mode == AppMode::ServiceMap {
            self.service_map.render(frame, frame.area());
        }
        if self.mode == AppMode::Recordings {
            self.recordings.render(frame, frame.area());
        }
    }

    /// Render the bottom version line, outside all panel borders. Shows the
    /// running build's version and, when the startup check found a newer
    /// release, an "update available" notice.
    fn render_footer(&self, frame: &mut ratatui::Frame, area: ratatui::layout::Rect) {
        let mut spans = vec![ratatui::text::Span::styled(
            format!(" {} v{}", env!("CARGO_PKG_NAME"), env!("K3DEV_VERSION")),
            self.styles.muted_text,
        )];

        if let Some(badge) = self.recordings.badge(chrono::Utc::now()) {
            spans.push(ratatui::text::Span::styled(
                format!("  {}", badge),
                self.styles.error_text,
            ));
        }

        if let Some(latest) = &self.update_available_version {
            spans.push(ratatui::text::Span::styled(
                format!("  \u{2191} v{latest} available"),
                self.styles.warning_text,
            ));
        }

        let paragraph = ratatui::widgets::Paragraph::new(ratatui::text::Line::from(spans));
        frame.render_widget(paragraph, area);
    }

    /// Render the stopped screen: action list (left) + preflight results (right)
    fn render_stopped_screen(&mut self, frame: &mut ratatui::Frame, layout: &AppLayout) {
        // Use the full content area (menu + pod_stats combined)
        let content_area = ratatui::layout::Rect::new(
            layout.menu.x,
            layout.menu.y,
            layout.menu.width + layout.pod_stats.width,
            layout.menu.height,
        );

        // Split into two columns
        let columns = Layout::horizontal([Constraint::Percentage(35), Constraint::Percentage(65)])
            .split(content_area);

        // Left: vertical action list
        let focused = self.focus == FocusArea::Content || self.focus == FocusArea::ActionBar;
        self.action_bar.render_vertical(frame, columns[0], focused);

        // Right: inline preflight results
        self.diagnostics_overlay.render_inline(frame, columns[1]);
    }

    /// Render the normal running screen: menu (left) + pods (right)
    fn render_running_screen(&mut self, frame: &mut ratatui::Frame, layout: &AppLayout) {
        // Render menu
        self.menu
            .render(frame, layout.menu, self.focus == FocusArea::Content);

        // Render pod stats panel
        let focused = self.focus == FocusArea::PodStats;
        if self.pod_detail_panel.is_open() {
            let border_style = if focused {
                self.styles.border_focused
            } else {
                self.styles.border_unfocused
            };
            let border_type = if focused {
                ratatui::widgets::BorderType::Thick
            } else {
                ratatui::widgets::BorderType::Rounded
            };
            let block = ratatui::widgets::Block::default()
                .borders(ratatui::widgets::Borders::ALL)
                .border_type(border_type)
                .border_style(border_style)
                .title(self.pod_stats.title_line(focused));

            let inner = block.inner(layout.pod_stats);
            frame.render_widget(block, layout.pod_stats);

            let split = Layout::vertical([
                Constraint::Percentage(50),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .split(inner);

            self.pod_stats.render_inner(frame, split[0], focused);

            let sep_line = ratatui::text::Line::from("\u{2500}".repeat(split[1].width as usize));
            frame.render_widget(
                ratatui::widgets::Paragraph::new(sep_line).style(self.styles.border_unfocused),
                split[1],
            );

            self.pod_detail_panel.render(frame, split[2]);
        } else {
            self.pod_stats.render(frame, layout.pod_stats, focused);
        }
    }
}

/// Recursively walk a `CommandEntry`, pushing a `VisibilityTask` for any
/// `visible` gate found (on the entry itself and on nested children).
fn seed_command_visibility(
    entry: &crate::config::CommandEntry,
    path: Vec<usize>,
    now: Instant,
    tasks: &mut Vec<VisibilityTask>,
    hidden: &mut HashSet<Vec<usize>>,
) {
    if let Some(v) = &entry.visible {
        tasks.push(VisibilityTask {
            check: v.check.clone(),
            interval: v.interval,
            last_run: now.checked_sub(v.interval).unwrap_or(now),
            in_flight: false,
            visible: false,
            target: VisibilityTarget::Command { path: path.clone() },
        });
        hidden.insert(path.clone());
    }

    for (child_idx, child) in entry.commands.iter().enumerate() {
        let mut child_path = path.clone();
        child_path.push(child_idx);
        seed_command_visibility(child, child_path, now, tasks, hidden);
    }
}

/// True if any pod in `pods` satisfies a `type: pod` visibility gate, matched
/// in-memory against the pod list. Mirrors the selector-by-name convention used
/// for pod highlighting (`matches_target` in `commands.rs`): a `key=value`
/// selector matches when `value` is a substring of the pod name (e.g.
/// `app.kubernetes.io/name=drupal` matches pod `drupal-6dd5cc4b66-…`). A
/// namespace-only gate matches any pod in that namespace.
fn pod_gate_matches(
    namespace: &str,
    selector: &str,
    pods: &[crate::ui::components::PodStat],
) -> bool {
    pods.iter().any(|pod| {
        if !namespace.is_empty() && namespace != pod.namespace {
            return false;
        }
        if selector.is_empty() {
            return !namespace.is_empty();
        }
        selector.split(',').any(|part| {
            matches!(part.trim().split_once('='), Some((_key, value)) if pod.name.contains(value))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::pod_gate_matches;
    use crate::ui::components::{PodStat, PodState};

    fn pod(name: &str, namespace: &str) -> PodStat {
        PodStat {
            name: name.to_string(),
            namespace: namespace.to_string(),
            state: PodState::Running,
            cpu_percent: 0.0,
            cpu_limit_millicores: 0.0,
            memory_used_mb: 0.0,
            memory_limit_mb: 0.0,
            arch_mismatch: false,
        }
    }

    #[test]
    fn selector_value_matches_pod_name_substring() {
        let pods = [pod("drupal-6dd5cc4b66-6lzqh", "default")];
        // `app.kubernetes.io/name=drupal` → value "drupal" is a substring of the pod name.
        assert!(pod_gate_matches(
            "default",
            "app.kubernetes.io/name=drupal",
            &pods
        ));
        // A non-matching selector value stays hidden.
        assert!(!pod_gate_matches(
            "default",
            "app.kubernetes.io/name=varnish",
            &pods
        ));
    }

    #[test]
    fn namespace_must_match() {
        let pods = [pod("drupal-6dd5cc4b66-6lzqh", "default")];
        assert!(!pod_gate_matches(
            "other-ns",
            "app.kubernetes.io/name=drupal",
            &pods
        ));
    }

    #[test]
    fn empty_selector_matches_any_pod_in_namespace() {
        let pods = [pod("drupal-abc", "default")];
        assert!(pod_gate_matches("default", "", &pods));
        assert!(!pod_gate_matches("kube-system", "", &pods));
    }

    #[test]
    fn no_pods_means_hidden() {
        assert!(!pod_gate_matches(
            "default",
            "app.kubernetes.io/name=drupal",
            &[]
        ));
    }
}
