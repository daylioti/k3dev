//! Window state and the logic behind it.
//!
//! `Workspace` is the single GPUI entity for the main window, and outlives it:
//! closing the window leaves the workspace running in the tray, and the next
//! window shows it again. It owns a handle to the tokio runtime and pushes every piece of cluster work there (see
//! `backend`); results come back through `run_bg`, which applies them on the
//! UI thread and re-renders.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    ClipboardItem, Context, EventEmitter, FocusHandle, KeyDownEvent, Keystroke, PathPromptOptions,
    SharedString, UniformListScrollHandle, Window,
};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::app::AppMessage;
use crate::cluster::diagnostics::DiagnosticsReport;
use crate::cluster::{
    config_registry, ClusterConfig, ClusterStatus, ContainerStats, DockerManager, IngressEntry,
    IngressHealthStatus,
};
use crate::commands::{watch_cluster_commands, ClusterCommands};
use crate::config::{
    command_name_path, get_exec_placeholders, merge_command_groups, substitute_exec_inputs,
    ClusterCommandsConfig, CommandEntry, CommandGroup, InputDefinition, RefreshConfig,
    VisibleCheck,
};
use crate::k8s::K8sClient;
use crate::traffic::{self, SourceStatus};
use crate::ui::components::{ClusterAction, InputForm, OutputLine, OutputType, TtyLine};

use crate::desktop::backend::{
    self, DetailKind, DiagnosticsKind, HostsOutcome, LoadedConfig, OpOutcome, PodRow, PodsUpdate,
};
use crate::desktop::recordings::RecordingsState;
use crate::desktop::service_map::Traffic;
use crate::desktop::tray::TrayState;
use crate::desktop::ui::traffic::SharedPlan;
use crate::desktop::ui::{status_label, theme};
use crate::recording::store;

/// Seconds between refresh ticks; the slower refreshes run every N ticks.
const TICK: Duration = Duration::from_secs(2);
const INGRESS_EVERY_TICKS: u64 = 5;
const NOTICE_TTL: Duration = Duration::from_secs(5);
const MAX_OUTPUT_LINES: usize = 5000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum View {
    Pods,
    Ingress,
    Commands,
    Output,
    Diagnostics,
    Traffic,
    Recordings,
}

pub struct RunningOp {
    pub title: String,
    cancel: CancellationToken,
}

#[derive(Clone)]
pub enum Confirm {
    Destroy,
    DeleteSnapshots,
    DeletePod { namespace: String, name: String },
    DeleteRecording { id: String },
}

#[derive(Clone, PartialEq, Eq)]
pub struct PodKey {
    pub namespace: String,
    pub name: String,
}

/// The pod detail panel's content.
pub struct Detail {
    pub kind: DetailKind,
    pub container: Option<String>,
    pub lines: Vec<SharedString>,
    pub loading: bool,
    pub error: Option<String>,
    request: u64,
    /// `lines` soft-wrapped at a column count, cached per width
    wrapped: Option<(usize, Vec<SharedString>)>,
    pub scroll: UniformListScrollHandle,
    pub scroll_to_end: bool,
}

impl Detail {
    fn new() -> Self {
        Self {
            kind: DetailKind::Logs,
            container: None,
            lines: Vec::new(),
            loading: false,
            error: None,
            request: 0,
            wrapped: None,
            scroll: UniformListScrollHandle::new(),
            scroll_to_end: false,
        }
    }

    fn set_text(&mut self, text: &str) {
        self.lines = to_lines(text);
        self.wrapped = None;
    }

    pub fn wrapped(&mut self, cols: usize) -> &[SharedString] {
        if self.wrapped.as_ref().map(|(c, _)| *c) != Some(cols) {
            self.wrapped = Some((cols, wrap_lines(&self.lines, cols)));
        }
        self.wrapped
            .as_ref()
            .map(|(_, l)| l.as_slice())
            .unwrap_or(&[])
    }
}

/// A custom command waiting for its `@input` values.
pub struct CommandInput {
    pub form: InputForm,
    pub command: CommandEntry,
    pub focus: FocusHandle,
}

/// A command's `visible:` gate, re-checked every `interval`.
struct VisibilityProbe {
    /// Index path into the command tree: `[group, entry, sub-entry…]`
    path: Vec<usize>,
    check: VisibleCheck,
    interval: Duration,
    last_run: Option<Instant>,
    in_flight: bool,
}

/// Output soft-wrapped for display: (columns, source line count, rows)
type WrappedOutput = (usize, usize, Vec<(OutputType, SharedString)>);

pub struct Notice {
    pub text: String,
    pub kind: OutputType,
    id: u64,
}

#[derive(Default)]
struct InFlight {
    status: bool,
    connect: bool,
    stats: bool,
    ingress: bool,
}

/// An operation failed while no window was open to show it
pub struct NeedsWindow;

impl EventEmitter<NeedsWindow> for Workspace {}

pub struct Workspace {
    rt: Handle,
    refresh: RefreshConfig,
    /// Bumped on every cluster switch; results from an older cluster are dropped
    generation: u64,
    ticks: u64,
    in_flight: InFlight,
    pub focus: FocusHandle,
    pub title_dirty: bool,
    /// A window shows this workspace; otherwise it is only in the tray
    on_screen: bool,

    // Cluster
    pub config_path: Option<PathBuf>,
    pub cluster: Arc<ClusterConfig>,
    pub status: Option<ClusterStatus>,
    k8s: Option<K8sClient>,
    docker: Option<Arc<DockerManager>>,

    // Pods
    /// Stops the pod watch; None while it is not running
    pods_watch: Option<CancellationToken>,
    /// Bumped per watch, so updates from a stopped one are dropped
    pods_session: u64,
    pub pods: Vec<PodRow>,
    pub pods_error: Option<String>,
    pub pods_loaded: bool,
    pub stats: HashMap<(String, String), ContainerStats>,
    /// Stops the stats stream; None while it is not running
    stats_watch: Option<CancellationToken>,
    /// Bumped per stream, so samples from a stopped one are dropped
    stats_session: u64,
    /// The cluster's agent can't stream (an older k3dev installed it): stats
    /// are sampled one exec at a time instead
    stats_by_exec: bool,
    /// Indices into `pods` that pass the filter
    pub visible: Vec<usize>,
    pub filter: String,
    pub filter_focus: FocusHandle,
    pub selected: Option<PodKey>,
    pub detail: Detail,
    pub pods_scroll: UniformListScrollHandle,

    // Ingress
    pub ingress: Vec<IngressEntry>,
    pub ingress_health: HashMap<String, IngressHealthStatus>,
    pub missing_hosts: Vec<String>,
    pub ingress_error: Option<String>,

    // Custom commands
    /// The config file's, merged with those the cluster publishes
    pub commands: Vec<CommandGroup>,
    /// Paths (see `VisibilityProbe`) whose `visible:` gate is not passing
    pub hidden_commands: HashSet<Vec<usize>>,
    probes: Vec<VisibilityProbe>,
    /// Bumped whenever `probes` is rebuilt, so results for the old list are
    /// dropped
    probes_generation: u64,
    pub input: Option<CommandInput>,
    /// The config file's commands, and what the cluster's are read with
    file_commands: Vec<CommandGroup>,
    cluster_commands: ClusterCommandsConfig,
    placeholders: HashMap<String, String>,
    /// Stops the command ConfigMap watch; None while it is not running
    commands_watch: Option<CancellationToken>,
    /// Bumped per watch, so updates from a stopped one are dropped
    commands_session: u64,
    /// `commands` holds some of the cluster's
    has_cluster_commands: bool,

    // Operations
    pub view: View,
    pub output_title: String,
    pub output: Vec<OutputLine>,
    output_wrapped: Option<WrappedOutput>,
    pub output_scroll: UniformListScrollHandle,
    /// Scroll the output to its last line on the next render
    pub output_follow: bool,
    pub op: Option<RunningOp>,
    /// Bumped per operation; output from an older one stays out of the view
    op_seq: u64,
    /// Bytes for the terminal of the command running now (a hook, a host
    /// command), while it holds one: typed into the Output view's terminal
    /// row, so it can be answered when it prompts for an OTP or a password
    tty_input: Option<mpsc::Sender<Vec<u8>>>,
    /// What that command wrote to its terminal; its unended line is the prompt
    pub tty_line: TtyLine,
    pub tty_focus: FocusHandle,
    /// Move focus to the terminal row on the next render
    pub focus_tty: bool,
    pub confirm: Option<Confirm>,
    pub diagnostics: Option<DiagnosticsReport>,
    pub diagnostics_kind: DiagnosticsKind,
    pub diagnostics_running: bool,
    pub traffic: Traffic,
    pub traffic_search_focus: FocusHandle,
    /// What the flow dots layer draws, left by the last paint of the map
    pub dot_plan: SharedPlan,
    pub recordings: RecordingsState,
    pub recording_name_focus: FocusHandle,

    // Chrome
    pub switcher: Option<Vec<(String, config_registry::ConfigEntry)>>,
    pub notice: Option<Notice>,
    notice_seq: u64,
}

impl Workspace {
    pub fn new(rt: Handle, loaded: LoadedConfig, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            rt,
            refresh: RefreshConfig::default(),
            generation: 0,
            ticks: 0,
            in_flight: InFlight::default(),
            focus: cx.focus_handle(),
            title_dirty: true,
            on_screen: false,
            config_path: None,
            cluster: Arc::clone(&loaded.cluster),
            status: None,
            k8s: None,
            docker: None,
            pods_watch: None,
            pods_session: 0,
            pods: Vec::new(),
            pods_error: None,
            pods_loaded: false,
            stats: HashMap::new(),
            stats_watch: None,
            stats_session: 0,
            stats_by_exec: false,
            visible: Vec::new(),
            filter: String::new(),
            filter_focus: cx.focus_handle(),
            selected: None,
            detail: Detail::new(),
            pods_scroll: UniformListScrollHandle::new(),
            ingress: Vec::new(),
            ingress_health: HashMap::new(),
            missing_hosts: Vec::new(),
            ingress_error: None,
            commands: Vec::new(),
            hidden_commands: HashSet::new(),
            probes: Vec::new(),
            probes_generation: 0,
            input: None,
            file_commands: Vec::new(),
            cluster_commands: ClusterCommandsConfig::default(),
            placeholders: HashMap::new(),
            commands_watch: None,
            commands_session: 0,
            has_cluster_commands: false,
            view: View::Pods,
            output_title: String::new(),
            output: Vec::new(),
            output_wrapped: None,
            output_scroll: UniformListScrollHandle::new(),
            output_follow: false,
            op: None,
            op_seq: 0,
            tty_input: None,
            tty_line: TtyLine::default(),
            tty_focus: cx.focus_handle(),
            focus_tty: false,
            confirm: None,
            diagnostics: None,
            diagnostics_kind: DiagnosticsKind::Full,
            diagnostics_running: false,
            traffic: Traffic::new(),
            traffic_search_focus: cx.focus_handle(),
            dot_plan: SharedPlan::default(),
            recordings: RecordingsState::default(),
            recording_name_focus: cx.focus_handle(),
            switcher: None,
            notice: None,
            notice_seq: 0,
        };
        this.apply_config(loaded);
        Self::start_ticker(cx);
        Self::route_child_terminals(cx);
        this
    }

    /// `window` is about to show this workspace.
    pub fn attach(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus);
        // Shown again for a command that is waiting on its terminal
        self.focus_tty = self.tty_open();
        self.title_dirty = true;
        self.on_screen = true;
        // Software rendering repaints the whole window on the CPU, so the
        // flow animation alone would keep several cores busy: it starts
        // paused there
        if window.gpu_specs().is_some_and(|g| g.is_software_emulated) {
            self.traffic.animate = false;
        }
        self.refresh_all(cx);
        self.sync_traffic(cx);
    }

    /// The window was closed, and the workspace stays in the tray: what only
    /// a window shows stops being sampled, and half-answered dialogs go.
    pub fn detach(&mut self, cx: &mut Context<Self>) {
        self.on_screen = false;
        self.switcher = None;
        self.confirm = None;
        self.input = None;
        self.sync_stats(cx);
        self.sync_traffic(cx);
    }

    pub fn tray_state(&self) -> TrayState {
        let (label, color) = match &self.op {
            Some(op) => (format!("{}…", op.title), theme::yellow()),
            None => {
                let (label, color) = status_label(self.status);
                (label.to_string(), color)
            }
        };
        TrayState {
            cluster: self.cluster_name().to_string(),
            status: label,
            color: u32::from(color) >> 8,
            running: self.is_running(),
            can_start: self.allows(ClusterAction::Start),
            can_stop: self.allows(ClusterAction::Stop),
            can_restart: self.allows(ClusterAction::Restart),
        }
    }

    pub fn cluster_name(&self) -> &str {
        &self.cluster.cluster_name
    }

    pub fn is_running(&self) -> bool {
        self.status == Some(ClusterStatus::Running)
    }

    /// Run `fut` on tokio and apply its result on the UI thread, unless the
    /// user switched cluster in the meantime. `done` asks for a repaint
    /// (`cx.notify()`) only when the result changes what is shown.
    fn run_bg<T, F>(
        &self,
        cx: &mut Context<Self>,
        fut: F,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let generation = self.generation;
        let handle = self.rt.spawn(fut);
        cx.spawn(async move |this, cx| match handle.await {
            Ok(value) => {
                let _ = this.update(cx, |this, cx| {
                    if this.generation == generation {
                        done(this, value, cx);
                    }
                });
            }
            Err(e) => tracing::warn!("Background task failed: {}", e),
        })
        .detach();
    }

    fn start_ticker(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(TICK).await;
            if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                break;
            }
        })
        .detach();
    }

    /// Only what is on screen is sampled: pod stats for the pods table,
    /// endpoint health for the ingress list. Pods arrive by watch.
    fn tick(&mut self, cx: &mut Context<Self>) {
        self.ticks += 1;
        self.refresh_status(cx);
        // The tray shows the status alone
        if !self.on_screen {
            return;
        }
        if self.is_running() {
            self.watch_pods(cx);
            self.watch_commands(cx);
            if self.ticks.is_multiple_of(INGRESS_EVERY_TICKS) {
                self.refresh_ingress(cx);
            }
        }
        self.sync_stats(cx);
        self.sync_traffic(cx);
        self.probe_commands(cx);
        // The header's REC badge shows recordings any frontend started
        self.refresh_recordings(cx);
    }

    pub fn refresh_all(&mut self, cx: &mut Context<Self>) {
        self.refresh_status(cx);
        if self.is_running() {
            self.watch_pods(cx);
            self.refresh_ingress(cx);
        }
        self.sync_stats(cx);
        self.probe_commands(cx);
    }

    // ── Cluster config ────────────────────────────────────────────────────

    fn apply_config(&mut self, loaded: LoadedConfig) {
        let _ = crate::logging::init_logging(
            &loaded.config.logging,
            &loaded.config.infrastructure.cluster_name,
        );
        // Remember the config like the TUI does, so either frontend's cluster
        // switcher can reopen this cluster later. Off the UI thread: it waits
        // for the disk.
        if let Some(path) = loaded.path.clone() {
            let cluster = Arc::clone(&loaded.cluster);
            self.rt.spawn_blocking(move || {
                if let Err(e) = config_registry::record(
                    &cluster.cluster_name,
                    &path,
                    &cluster.domain,
                    cluster.api_port,
                ) {
                    tracing::warn!("{:#}", e);
                }
            });
        }
        self.config_path = loaded.path;
        self.cluster = loaded.cluster;
        self.title_dirty = true;

        // Nothing of the previous cluster's commands carries over
        self.probes.clear();
        self.commands.clear();
        self.file_commands = loaded.config.commands.clone();
        self.cluster_commands = loaded.config.cluster_commands;
        self.placeholders = loaded.config.placeholders;
        self.has_cluster_commands = false;
        self.set_commands(loaded.config.commands);
    }

    /// Swap in a new command tree and re-seed its `visible:` probes. Gated
    /// commands stay hidden until their first check passes, as in the TUI,
    /// unless the same entry (by name) was shown before the swap.
    fn set_commands(&mut self, commands: Vec<CommandGroup>) {
        let shown: HashSet<Vec<String>> = self
            .probes
            .iter()
            .filter(|probe| !self.hidden_commands.contains(&probe.path))
            .filter_map(|probe| command_name_path(&self.commands, &probe.path))
            .collect();

        self.probes_generation += 1;
        self.probes.clear();
        self.hidden_commands.clear();
        for (group_ix, group) in commands.iter().enumerate() {
            for (entry_ix, entry) in group.commands.iter().enumerate() {
                self.seed_probes(entry, vec![group_ix, entry_ix]);
            }
        }
        self.hidden_commands.retain(|path| {
            command_name_path(&commands, path).is_none_or(|names| !shown.contains(&names))
        });
        self.commands = commands;
    }

    fn seed_probes(&mut self, entry: &CommandEntry, path: Vec<usize>) {
        if let Some(visible) = &entry.visible {
            self.probes.push(VisibilityProbe {
                path: path.clone(),
                check: visible.check.clone(),
                interval: visible.interval,
                last_run: None,
                in_flight: false,
            });
            self.hidden_commands.insert(path.clone());
        }
        for (ix, child) in entry.commands.iter().enumerate() {
            let mut child_path = path.clone();
            child_path.push(ix);
            self.seed_probes(child, child_path);
        }
    }

    /// Switch the window to another cluster's config file. One that cannot be
    /// loaded leaves the window on the cluster it shows.
    pub fn switch_config(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.switcher = None;
        if self.op.is_some() {
            self.notify_user(
                "Wait for the running operation to finish first",
                OutputType::Warning,
                cx,
            );
            return;
        }
        self.run_bg(
            cx,
            async move { backend::load_config(Some(&path)) },
            |this, loaded, cx| {
                let loaded = match loaded {
                    Ok(loaded) => loaded,
                    Err(e) => {
                        tracing::warn!("Cluster switch rejected: {:#}", e);
                        this.notify_user(
                            format!("Cannot switch cluster: {:#}", e),
                            OutputType::Error,
                            cx,
                        );
                        return;
                    }
                };
                this.generation += 1;
                this.reset_cluster_state();
                let name = loaded.cluster.cluster_name.clone();
                this.apply_config(loaded);
                this.notify_user(
                    format!("Switched to cluster {}", name),
                    OutputType::Info,
                    cx,
                );
                this.refresh_all(cx);
                cx.notify();
            },
        );
    }

    fn reset_cluster_state(&mut self) {
        self.in_flight = InFlight::default();
        self.status = None;
        self.k8s = None;
        self.docker = None;
        self.clear_cluster_data();
        self.output.clear();
        self.output_title.clear();
        self.output_wrapped = None;
        self.diagnostics = None;
        self.diagnostics_running = false;
        self.confirm = None;
        self.input = None;
        let name = std::mem::take(&mut self.recordings.name);
        self.recordings = RecordingsState {
            name,
            ..RecordingsState::default()
        };
    }

    fn clear_cluster_data(&mut self) {
        self.stop_pods_watch();
        self.stop_stats_watch();
        self.stop_commands_watch();
        // The next cluster (or this one, restarted) may have a newer agent
        self.stats_by_exec = false;
        self.pods.clear();
        self.pods_loaded = false;
        self.pods_error = None;
        self.stats.clear();
        self.visible.clear();
        self.selected = None;
        self.detail = Detail::new();
        self.ingress.clear();
        self.ingress_health.clear();
        self.missing_hosts.clear();
        self.ingress_error = None;
        self.traffic.reset();
    }

    pub fn toggle_switcher(&mut self, cx: &mut Context<Self>) {
        if self.switcher.take().is_some() {
            cx.notify();
            return;
        }
        self.run_bg(cx, async { config_registry::all() }, |this, all, cx| {
            let all = all.unwrap_or_else(|e| {
                this.notify_user(format!("{:#}", e), OutputType::Error, cx);
                Default::default()
            });
            let mut entries: Vec<_> = all.into_iter().collect();
            entries.sort_by_key(|a| std::cmp::Reverse(a.1.last_used));
            this.switcher = Some(entries);
            cx.notify();
        });
    }

    pub fn open_config_dialog(&mut self, cx: &mut Context<Self>) {
        self.switcher = None;
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Open k3dev config".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(mut paths))) = paths.await {
                if let Some(path) = paths.pop() {
                    let _ = this.update(cx, |this, cx| this.switch_config(path, cx));
                }
            }
        })
        .detach();
    }

    // ── Refreshes ─────────────────────────────────────────────────────────

    fn refresh_status(&mut self, cx: &mut Context<Self>) {
        if self.in_flight.status {
            return;
        }
        self.in_flight.status = true;
        let docker = self.docker.clone();
        let config = Arc::clone(&self.cluster);
        let timeout = self.refresh.status_check_timeout;
        self.run_bg(
            cx,
            backend::cluster_status(docker, config, timeout),
            |this, (docker, status), cx| {
                this.in_flight.status = false;
                if this.docker.is_none() {
                    this.docker = docker;
                }
                let was_running = this.is_running();
                let changed = this.status != Some(status);
                this.status = Some(status);
                if status != ClusterStatus::Running {
                    if was_running {
                        this.k8s = None;
                        this.clear_cluster_data();
                    }
                } else if !was_running {
                    this.watch_pods(cx);
                    this.sync_stats(cx);
                    this.refresh_ingress(cx);
                    this.sync_traffic(cx);
                }
                if changed {
                    cx.notify();
                }
            },
        );
    }

    /// Connect to the cluster API; the pod watch, ingress listing and pod
    /// details share the client.
    fn connect_api(&mut self, cx: &mut Context<Self>) {
        if self.in_flight.connect {
            return;
        }
        self.in_flight.connect = true;
        let config = Arc::clone(&self.cluster);
        self.run_bg(
            cx,
            async move { backend::connect_k8s(&config).await },
            |this, result, cx| {
                this.in_flight.connect = false;
                match result {
                    Ok(client) => {
                        this.k8s = Some(client);
                        if this.is_running() {
                            this.watch_pods(cx);
                            this.watch_commands(cx);
                            this.refresh_ingress(cx);
                        }
                    }
                    Err(e) => {
                        this.pods_error = Some(format!("{:#}", e));
                        cx.notify();
                    }
                }
            },
        );
    }

    /// Follow the cluster's pods, unless already doing so. An unchanged
    /// cluster then costs no requests and no repaints.
    fn watch_pods(&mut self, cx: &mut Context<Self>) {
        if self.pods_watch.is_some() {
            return;
        }
        let Some(client) = self.k8s.clone() else {
            self.connect_api(cx);
            return;
        };
        let cancel = CancellationToken::new();
        self.pods_watch = Some(cancel.clone());
        self.pods_session += 1;
        let session = self.pods_session;
        let (tx, mut rx) = mpsc::channel(4);
        self.rt.spawn(backend::watch_pods(client, tx, cancel));
        cx.spawn(async move |this, cx| {
            while let Some(update) = rx.recv().await {
                let alive = this.update(cx, |this, cx| {
                    if this.pods_session != session {
                        return;
                    }
                    match update {
                        PodsUpdate::Rows(rows) => {
                            let unchanged =
                                this.pods_loaded && this.pods_error.is_none() && this.pods == rows;
                            if unchanged {
                                return;
                            }
                            this.pods = rows;
                            this.pods_loaded = true;
                            this.pods_error = None;
                            this.recompute_visible();
                        }
                        PodsUpdate::Failed(e) => {
                            // Reconnect on the next tick: the API may have
                            // moved (a restart)
                            this.k8s = None;
                            this.pods_error = Some(e);
                        }
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
            let _ = this.update(cx, |this, _| {
                if this.pods_session == session {
                    this.pods_watch = None;
                }
            });
        })
        .detach();
    }

    fn stop_pods_watch(&mut self) {
        if let Some(cancel) = self.pods_watch.take() {
            cancel.cancel();
        }
        self.pods_session += 1;
    }

    /// Follow the ConfigMaps the cluster publishes commands in, while it is up.
    fn watch_commands(&mut self, cx: &mut Context<Self>) {
        if self.commands_watch.is_some() || !self.cluster_commands.enabled {
            return;
        }
        // The pod watch connects the client
        let Some(client) = self.k8s.clone() else {
            return;
        };
        let cancel = CancellationToken::new();
        self.commands_watch = Some(cancel.clone());
        self.commands_session += 1;
        let session = self.commands_session;
        let (tx, mut rx) = mpsc::channel(4);
        self.rt.spawn(watch_cluster_commands(
            client.client().clone(),
            self.cluster_commands.clone(),
            self.placeholders.clone(),
            tx,
            cancel,
        ));
        cx.spawn(async move |this, cx| {
            while let Some(commands) = rx.recv().await {
                let alive = this.update(cx, |this, cx| {
                    if this.commands_session == session {
                        this.apply_cluster_commands(commands, cx);
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    /// Stop following the cluster's ConfigMaps and drop their commands: they
    /// come back with the cluster.
    fn stop_commands_watch(&mut self) {
        if let Some(cancel) = self.commands_watch.take() {
            cancel.cancel();
        }
        self.commands_session += 1;
        if self.has_cluster_commands {
            self.has_cluster_commands = false;
            self.set_commands(self.file_commands.clone());
        }
    }

    /// Merge a fresh set of cluster commands into the config file's.
    fn apply_cluster_commands(&mut self, commands: ClusterCommands, cx: &mut Context<Self>) {
        if !commands.errors.is_empty() {
            for error in &commands.errors {
                tracing::warn!("Cluster commands: {}", error);
            }
            self.notify_user(
                format!("Cluster commands: {}", commands.errors.join("; ")),
                OutputType::Warning,
                cx,
            );
        }
        if commands.groups.is_empty() && !self.has_cluster_commands {
            return;
        }
        self.has_cluster_commands = !commands.groups.is_empty();
        let mut groups = self.file_commands.clone();
        merge_command_groups(&mut groups, commands.groups);
        self.set_commands(groups);
        self.probe_commands(cx);
        cx.notify();
    }

    /// Stream pod stats exactly while the pods table is on screen and the
    /// cluster is up.
    fn sync_stats(&mut self, cx: &mut Context<Self>) {
        if !self.on_screen || self.view != View::Pods || !self.is_running() {
            self.stop_stats_watch();
        } else if self.stats_by_exec {
            self.refresh_stats(cx);
        } else {
            self.watch_stats(cx);
        }
    }

    /// One sample a tick from an agent left running in the cluster container,
    /// unless already streaming: an exec per sample costs the Docker daemon
    /// more than this whole window does.
    fn watch_stats(&mut self, cx: &mut Context<Self>) {
        if self.stats_watch.is_some() {
            return;
        }
        // The status check connects to Docker first
        let Some(docker) = self.docker.clone() else {
            return;
        };
        let cancel = CancellationToken::new();
        self.stats_watch = Some(cancel.clone());
        self.stats_session += 1;
        let session = self.stats_session;
        let config = Arc::clone(&self.cluster);
        let (tx, mut rx) = mpsc::channel(2);
        let stream = self.rt.spawn(async move {
            docker
                .watch_pod_stats_via_agent(
                    &config.container_name,
                    &config.cgroup_root(),
                    TICK,
                    tx,
                    cancel,
                )
                .await
        });
        cx.spawn(async move |this, cx| {
            let mut sampled = false;
            while let Some(stats) = rx.recv().await {
                sampled = true;
                let alive = this.update(cx, |this, cx| {
                    if this.stats_session != session {
                        return;
                    }
                    this.stats = backend::by_pod(stats);
                    if this.view == View::Pods {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
            let failed = !matches!(stream.await, Ok(Ok(())));
            let _ = this.update(cx, |this, cx| {
                if this.stats_session != session {
                    return;
                }
                // Restarted on the next tick, unless it never got going
                this.stats_watch = None;
                if failed && !sampled {
                    this.stats_by_exec = true;
                    this.sync_stats(cx);
                }
            });
        })
        .detach();
    }

    fn stop_stats_watch(&mut self) {
        if let Some(cancel) = self.stats_watch.take() {
            cancel.cancel();
        }
        self.stats_session += 1;
    }

    fn refresh_stats(&mut self, cx: &mut Context<Self>) {
        if self.in_flight.stats {
            return;
        }
        // The status check connects to Docker first
        let Some(docker) = self.docker.clone() else {
            return;
        };
        self.in_flight.stats = true;
        let config = Arc::clone(&self.cluster);
        let timeout = self.refresh.docker_stats_timeout;
        self.run_bg(
            cx,
            backend::pod_stats(docker, config, timeout),
            |this, stats, cx| {
                this.in_flight.stats = false;
                this.stats = stats;
                if this.view == View::Pods {
                    cx.notify();
                }
            },
        );
    }

    pub fn refresh_ingress(&mut self, cx: &mut Context<Self>) {
        if self.in_flight.ingress {
            return;
        }
        // Connecting to the API runs this once it has a client
        let Some(client) = self.k8s.clone() else {
            return;
        };
        self.in_flight.ingress = true;
        let config = Arc::clone(&self.cluster);
        let timeout = self.refresh.ingress_timeout;
        let check_health = self.view == View::Ingress;
        self.run_bg(
            cx,
            backend::ingress(config, client, check_health, timeout),
            |this, result, cx| {
                this.in_flight.ingress = false;
                let changed = match result {
                    Ok(snapshot) => {
                        let changed = this.ingress != snapshot.entries
                            || this.missing_hosts != snapshot.missing_hosts
                            || this.ingress_error.is_some()
                            || snapshot
                                .health
                                .as_ref()
                                .is_some_and(|h| *h != this.ingress_health);
                        this.ingress = snapshot.entries;
                        if let Some(health) = snapshot.health {
                            this.ingress_health = health;
                        }
                        this.missing_hosts = snapshot.missing_hosts;
                        this.ingress_error = None;
                        changed
                    }
                    Err(e) => {
                        let error = Some(format!("{:#}", e));
                        let changed = this.ingress_error != error;
                        this.ingress_error = error;
                        changed
                    }
                };
                if changed {
                    cx.notify();
                }
            },
        );
    }

    // ── Pods ──────────────────────────────────────────────────────────────

    pub fn recompute_visible(&mut self) {
        let needle = self.filter.to_lowercase();
        self.visible = self
            .pods
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                needle.is_empty()
                    || p.name.to_lowercase().contains(&needle)
                    || p.namespace.to_lowercase().contains(&needle)
                    || p.status.to_lowercase().contains(&needle)
            })
            .map(|(i, _)| i)
            .collect();
    }

    pub fn selected_pod(&self) -> Option<&PodRow> {
        let key = self.selected.as_ref()?;
        self.pods
            .iter()
            .find(|p| p.namespace == key.namespace && p.name == key.name)
    }

    pub fn select_pod(&mut self, key: PodKey, cx: &mut Context<Self>) {
        if self.selected.as_ref() == Some(&key) {
            return;
        }
        let kind = self.detail.kind;
        self.selected = Some(key);
        self.detail = Detail::new();
        self.detail.kind = kind;
        self.detail.container = self
            .selected_pod()
            .and_then(|p| p.containers.first().cloned());
        self.load_detail(cx);
        cx.notify();
    }

    pub fn close_detail(&mut self, cx: &mut Context<Self>) {
        self.selected = None;
        self.detail = Detail::new();
        cx.notify();
    }

    /// Move the selection by `delta` rows within the filtered list.
    pub fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if let Some(input) = &mut self.input {
            // In the input dialog: through a select's options, else between fields
            let form = &mut input.form;
            match (form.focused_field_uses_vertical_keys(), delta > 0) {
                (true, true) => form.move_option_down(),
                (true, false) => form.move_option_up(),
                (false, true) => form.focus_next(),
                (false, false) => form.focus_prev(),
            }
            cx.notify();
            return;
        }
        if self.view == View::Traffic {
            self.traffic.step(delta);
            cx.notify();
            return;
        }
        if self.view == View::Recordings {
            if let Some(id) = self.recordings.step(delta) {
                self.select_recording(id, cx);
            }
            return;
        }
        if self.visible.is_empty() {
            return;
        }
        let current = self.selected.as_ref().and_then(|key| {
            self.visible.iter().position(|&i| {
                self.pods[i].namespace == key.namespace && self.pods[i].name == key.name
            })
        });
        let next = match current {
            Some(pos) => (pos as isize + delta).clamp(0, self.visible.len() as isize - 1) as usize,
            None => 0,
        };
        let pod = &self.pods[self.visible[next]];
        let key = PodKey {
            namespace: pod.namespace.clone(),
            name: pod.name.clone(),
        };
        self.pods_scroll
            .scroll_to_item(next, gpui::ScrollStrategy::Center);
        self.select_pod(key, cx);
    }

    pub fn set_detail_kind(&mut self, kind: DetailKind, cx: &mut Context<Self>) {
        if self.detail.kind != kind {
            self.detail.kind = kind;
            self.load_detail(cx);
        }
    }

    pub fn set_detail_container(&mut self, container: String, cx: &mut Context<Self>) {
        if self.detail.container.as_deref() != Some(container.as_str()) {
            self.detail.container = Some(container);
            self.load_detail(cx);
        }
    }

    pub fn load_detail(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.selected.clone() else {
            return;
        };
        let Some(client) = self.k8s.clone() else {
            self.detail.error = Some("Not connected to the cluster API".into());
            return;
        };
        self.detail.request += 1;
        self.detail.loading = true;
        self.detail.error = None;
        let request = self.detail.request;
        let kind = self.detail.kind;
        let container = self.detail.container.clone();
        self.run_bg(
            cx,
            backend::pod_detail(client, kind, key.namespace, key.name, container),
            move |this, result, cx| {
                if this.detail.request != request {
                    return;
                }
                cx.notify();
                this.detail.loading = false;
                match result {
                    Ok(text) => {
                        this.detail.set_text(&text);
                        // Logs read bottom-up; the view scrolls once it knows
                        // how many wrapped rows there are
                        this.detail.scroll_to_end = kind == DetailKind::Logs;
                    }
                    Err(e) => this.detail.error = Some(format!("{:#}", e)),
                }
            },
        );
        cx.notify();
    }

    pub fn copy_detail(&mut self, cx: &mut Context<Self>) {
        let text = self
            .detail
            .lines
            .iter()
            .map(|l| l.as_ref())
            .collect::<Vec<&str>>()
            .join("\n");
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.notify_user("Copied to clipboard", OutputType::Info, cx);
    }

    pub fn copy_exec_command(&mut self, cx: &mut Context<Self>) {
        let Some(pod) = self.selected_pod() else {
            return;
        };
        let mut cmd = format!("k3dev exec {} -n {}", pod.name, pod.namespace);
        if let Some(path) = &self.config_path {
            cmd.push_str(&format!(" -c {}", shell_quote(&path.to_string_lossy())));
        }
        if let Some(c) = self
            .detail
            .container
            .as_ref()
            .filter(|_| pod.containers.len() > 1)
        {
            cmd.push_str(&format!(" --container {}", c));
        }
        cx.write_to_clipboard(ClipboardItem::new_string(cmd));
        self.notify_user(
            "Shell command copied — paste it in a terminal",
            OutputType::Info,
            cx,
        );
    }

    pub fn delete_pod(&mut self, namespace: String, name: String, cx: &mut Context<Self>) {
        let Some(client) = self.k8s.clone() else {
            return;
        };
        let label = format!("{}/{}", namespace, name);
        self.run_bg(
            cx,
            backend::delete_pod(client, namespace, name),
            move |this, result, cx| {
                match result {
                    Ok(()) => {
                        this.notify_user(format!("Deleted pod {}", label), OutputType::Success, cx)
                    }
                    // The pod watch shows it going
                    Err(e) => this.notify_user(
                        format!("Failed to delete {}: {:#}", label, e),
                        OutputType::Error,
                        cx,
                    ),
                }
            },
        );
    }

    pub fn on_filter_key(&mut self, ev: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        if ks.modifiers.control || ks.modifiers.platform || ks.modifiers.alt {
            return;
        }
        match ks.key.as_str() {
            "backspace" => {
                self.filter.pop();
            }
            "escape" if !self.filter.is_empty() => self.filter.clear(),
            "up" | "down" | "enter" | "tab" | "escape" => return,
            _ => match ks.key_char.as_deref() {
                Some(ch) if !ch.chars().any(char::is_control) => self.filter.push_str(ch),
                _ => return,
            },
        }
        self.recompute_visible();
        cx.stop_propagation();
        cx.notify();
    }

    // ── Cluster operations ────────────────────────────────────────────────

    /// Whether `action` applies to the cluster as it is now; the header's
    /// buttons and the tray menu offer it only then.
    pub fn allows(&self, action: ClusterAction) -> bool {
        use ClusterStatus::*;
        let Some(status) = self.status.filter(|_| self.op.is_none()) else {
            return false;
        };
        match action {
            ClusterAction::Start => matches!(status, Stopped | NotCreated | Paused | Unknown),
            ClusterAction::Stop => matches!(status, Running | Starting | Paused),
            ClusterAction::Restart => status == Running,
            ClusterAction::Destroy { .. } => {
                matches!(status, Running | Stopped | Paused | Starting | Unknown)
            }
            _ => true,
        }
    }

    /// Entry point for lifecycle buttons; destructive actions confirm first.
    pub fn request_action(&mut self, action: ClusterAction, cx: &mut Context<Self>) {
        match action {
            ClusterAction::Destroy { .. } => self.confirm = Some(Confirm::Destroy),
            ClusterAction::DeleteSnapshots => self.confirm = Some(Confirm::DeleteSnapshots),
            ClusterAction::Diagnostics => self.run_diagnostics(DiagnosticsKind::Full, cx),
            ClusterAction::PreflightCheck => self.run_diagnostics(DiagnosticsKind::Preflight, cx),
            _ => self.run_cluster_action(action, cx),
        }
        cx.notify();
    }

    pub fn confirm_accept(&mut self, cx: &mut Context<Self>) {
        match self.confirm.take() {
            Some(Confirm::Destroy) => {
                self.run_cluster_action(ClusterAction::Destroy { all: false }, cx)
            }
            Some(Confirm::DeleteSnapshots) => {
                self.run_cluster_action(ClusterAction::DeleteSnapshots, cx)
            }
            Some(Confirm::DeletePod { namespace, name }) => self.delete_pod(namespace, name, cx),
            Some(Confirm::DeleteRecording { id }) => self.delete_recording(id, cx),
            None => {}
        }
        cx.notify();
    }

    fn run_cluster_action(&mut self, action: ClusterAction, cx: &mut Context<Self>) {
        let config = Arc::clone(&self.cluster);
        let timeout = config.operation_limit(self.refresh.cluster_operation_timeout);
        let title = format!("Cluster {}", action.as_str());
        self.start_op(title, cx, move |tx, cancel| {
            backend::cluster_action(config, action, tx, cancel, timeout)
        });
    }

    pub fn update_hosts(&mut self, cx: &mut Context<Self>) {
        let config = Arc::clone(&self.cluster);
        let timeout = self.refresh.manual_hosts_timeout;
        self.start_op(
            "Update /etc/hosts".into(),
            cx,
            move |tx, _cancel| async move {
                let result =
                    tokio::time::timeout(timeout, backend::update_hosts(config, tx.clone())).await;
                let line = match result {
                    Err(_) => return OpOutcome::TimedOut,
                    Ok(Err(e)) => return OpOutcome::Failed(format!("{:#}", e)),
                    Ok(Ok(HostsOutcome::UpToDate)) => {
                        OutputLine::success("/etc/hosts already lists every ingress host")
                    }
                    Ok(Ok(HostsOutcome::Written(n) | HostsOutcome::WrittenPrivileged(n))) => {
                        OutputLine::success(format!("Updated /etc/hosts ({} entries)", n))
                    }
                    Ok(Ok(HostsOutcome::ReadOnly(advice))) => {
                        let _ = tx
                            .send(OutputLine::warning("/etc/hosts is read-only"))
                            .await;
                        for line in advice {
                            let _ = tx.send(OutputLine::info(line)).await;
                        }
                        return OpOutcome::Done;
                    }
                };
                let _ = tx.send(line).await;
                OpOutcome::Done
            },
        );
    }

    /// Run a long operation whose output streams into the Output view.
    fn start_op<F, Fut>(&mut self, title: String, cx: &mut Context<Self>, make: F)
    where
        F: FnOnce(mpsc::Sender<OutputLine>, CancellationToken) -> Fut,
        Fut: Future<Output = OpOutcome> + Send + 'static,
    {
        if self.op.is_some() {
            self.notify_user(
                "Another operation is still running",
                OutputType::Warning,
                cx,
            );
            return;
        }
        let cancel = CancellationToken::new();
        let (tx, mut rx) = mpsc::channel::<OutputLine>(256);
        let mut handle = self.rt.spawn(make(tx, cancel.clone()));

        self.output.clear();
        self.output_wrapped = None;
        self.output_title = title.clone();
        self.op = Some(RunningOp { title, cancel });
        self.op_seq += 1;
        self.view = View::Output;
        cx.notify();

        let generation = self.generation;
        let seq = self.op_seq;
        cx.spawn(async move |this, cx| {
            let outcome = loop {
                tokio::select! {
                    biased;
                    Some(line) = rx.recv() => {
                        let mut batch = vec![line];
                        while let Ok(more) = rx.try_recv() {
                            batch.push(more);
                        }
                        if this.update(cx, |this, cx| {
                            if this.generation == generation {
                                this.push_output(batch);
                                cx.notify();
                            }
                        }).is_err() {
                            return;
                        }
                    }
                    result = &mut handle => {
                        break result.unwrap_or_else(|e| OpOutcome::Failed(format!("Task failed: {}", e)));
                    }
                }
            };
            let mut rest = Vec::new();
            while let Ok(line) = rx.try_recv() {
                rest.push(line);
            }
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.push_output(rest);
                    this.finish_op(outcome, cx);
                }
            });
            // What the operation left running reports on, as in the TUI: a
            // start's deploy hooks run on after the cluster is up, and may
            // prompt for input. A newer operation's output is not mixed in.
            while let Some(line) = rx.recv().await {
                let mut batch = vec![line];
                while let Ok(more) = rx.try_recv() {
                    batch.push(more);
                }
                let shown = this.update(cx, |this, cx| {
                    if this.generation == generation && this.op_seq == seq {
                        this.push_output(batch);
                        cx.notify();
                    }
                });
                if shown.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    fn push_output(&mut self, lines: Vec<OutputLine>) {
        if lines.is_empty() {
            return;
        }
        self.output.extend(lines);
        if self.output.len() > MAX_OUTPUT_LINES {
            let excess = self.output.len() - MAX_OUTPUT_LINES;
            self.output.drain(..excess);
            self.output_wrapped = None;
        }
        self.output_follow = true;
    }

    fn finish_op(&mut self, outcome: OpOutcome, cx: &mut Context<Self>) {
        let title = self.op.take().map(|op| op.title).unwrap_or_default();
        let (line, kind) = match &outcome {
            OpOutcome::Done => (format!("{} finished", title), OutputType::Success),
            OpOutcome::Failed(e) => (format!("{} failed: {}", title, e), OutputType::Error),
            OpOutcome::Cancelled => (format!("{} cancelled", title), OutputType::Warning),
            OpOutcome::TimedOut => (format!("{} timed out", title), OutputType::Error),
        };
        if kind == OutputType::Error {
            tracing::error!("{}", line);
        }
        self.push_output(vec![OutputLine {
            content: line.clone(),
            output_type: kind,
            timestamp: chrono::Local::now(),
        }]);
        self.notify_user(line, kind, cx);
        self.refresh_status(cx);
        self.refresh_ingress(cx);
        if kind == OutputType::Error && !self.on_screen {
            cx.emit(NeedsWindow);
        }
        cx.notify();
    }

    pub fn cancel_op(&mut self, cx: &mut Context<Self>) {
        if let Some(op) = &self.op {
            op.cancel.cancel();
            self.push_output(vec![OutputLine::warning("Cancelling…")]);
            cx.notify();
        }
    }

    /// Output lines soft-wrapped at `cols`, cached while nothing changes.
    pub fn output_wrapped(&mut self, cols: usize) -> &[(OutputType, SharedString)] {
        let len = self.output.len();
        let stale = !matches!(&self.output_wrapped, Some((c, l, _)) if *c == cols && *l == len);
        if stale {
            let mut out = Vec::with_capacity(len);
            for line in &self.output {
                let stamp = line.timestamp.format("%H:%M:%S").to_string();
                let content = crate::commands::strip_ansi(&line.content).replace('\t', "    ");
                // One output line can carry several (a table, a heading with a
                // blank line before it); each needs its own fixed-height row.
                for (i, part) in content.split('\n').enumerate() {
                    let prefix = if i == 0 {
                        stamp.clone()
                    } else {
                        " ".repeat(stamp.len())
                    };
                    let text = format!("{}  {}", prefix, part.trim_end_matches('\r'));
                    for piece in wrap_line(&text, cols) {
                        out.push((line.output_type, piece));
                    }
                }
            }
            self.output_wrapped = Some((cols, len, out));
        }
        self.output_wrapped
            .as_ref()
            .map(|(_, _, l)| l.as_slice())
            .unwrap_or(&[])
    }

    // ── Command terminal ──────────────────────────────────────────────────

    /// Give the commands this app runs (hooks, host commands) a terminal that
    /// shows in the Output view. Started from a launcher, the app has no
    /// terminal of its own: a prompt on `/dev/tty` — an MFA code, a sudo
    /// password — would fail, or wait unseen in whatever terminal started it.
    fn route_child_terminals(cx: &mut Context<Self>) {
        let (tx, mut rx) = mpsc::channel::<AppMessage>(64);
        crate::tty::attach(tx);
        cx.spawn(async move |this, cx| {
            while let Some(msg) = rx.recv().await {
                if this
                    .update(cx, |this, cx| this.on_child_tty(msg, cx))
                    .is_err()
                {
                    return;
                }
            }
        })
        .detach();
    }

    fn on_child_tty(&mut self, msg: AppMessage, cx: &mut Context<Self>) {
        match msg {
            AppMessage::ChildTtyOpened { input } => {
                self.tty_input = Some(input);
                // Typing goes to the command whose output is on screen
                self.focus_tty = self.view == View::Output;
            }
            AppMessage::ChildTtyOutput(text) => {
                let ended = self.tty_line.push(&text);
                self.push_output(ended.into_iter().map(OutputLine::info).collect());
                // Text left without a newline is a prompt: it wants the user
                if !self.tty_line.pending().is_empty() {
                    self.view = View::Output;
                    self.focus_tty = true;
                    if !self.on_screen {
                        cx.emit(NeedsWindow);
                    }
                }
            }
            AppMessage::ChildTtyClosed => self.close_tty(),
            _ => return,
        }
        cx.notify();
    }

    /// The command's terminal is gone: what it left unended becomes output.
    fn close_tty(&mut self) {
        self.tty_input = None;
        self.focus_tty = false;
        let rest = self.tty_line.take();
        if !rest.is_empty() {
            self.push_output(vec![OutputLine::info(rest)]);
        }
    }

    /// A command holds a terminal, so the terminal row takes input
    pub fn tty_open(&self) -> bool {
        self.tty_input.is_some()
    }

    /// A key typed into the terminal row: sent to the command as a terminal
    /// would send it. Paste goes in whole; Up/Down and Escape arrive as
    /// actions instead.
    pub fn on_tty_key(&mut self, ev: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = &self.tty_input else {
            return;
        };
        let ks = &ev.keystroke;
        let bytes = if is_paste(ks) {
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .map(String::into_bytes)
        } else {
            terminal_bytes(ks)
        };
        let Some(bytes) = bytes.filter(|b| !b.is_empty()) else {
            return;
        };
        // Only fails once the command has exited
        let _ = input.try_send(bytes);
        cx.stop_propagation();
    }

    // ── Custom commands ───────────────────────────────────────────────────

    /// Re-run every `visible:` gate whose interval has passed.
    fn probe_commands(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        for id in 0..self.probes.len() {
            let probe = &mut self.probes[id];
            let due = probe
                .last_run
                .is_none_or(|t| now.duration_since(t) >= probe.interval);
            if probe.in_flight || !due {
                continue;
            }
            probe.in_flight = true;
            probe.last_run = Some(now);
            // Bounded well inside the interval, as in the TUI
            let timeout = probe
                .interval
                .saturating_sub(Duration::from_millis(250))
                .clamp(Duration::from_secs(1), Duration::from_secs(30));
            let check = backend::command_visible(
                probe.check.clone(),
                self.k8s.clone(),
                self.docker.clone(),
                Arc::clone(&self.cluster),
                timeout,
            );
            let generation = self.probes_generation;
            self.run_bg(cx, check, move |this, visible, cx| {
                if this.probes_generation != generation {
                    return;
                }
                let Some(probe) = this.probes.get_mut(id) else {
                    return;
                };
                probe.in_flight = false;
                let changed = if visible {
                    this.hidden_commands.remove(&probe.path)
                } else {
                    this.hidden_commands.insert(probe.path.clone())
                };
                if changed {
                    cx.notify();
                }
            });
        }
    }

    pub fn command_at(&self, path: &[usize]) -> Option<&CommandEntry> {
        let (group, rest) = path.split_first()?;
        let (first, rest) = rest.split_first()?;
        let mut entry = self.commands.get(*group)?.commands.get(*first)?;
        for ix in rest {
            entry = entry.commands.get(*ix)?;
        }
        Some(entry)
    }

    /// Run a custom command, asking for its `@input` values first if it has any.
    pub fn run_command(&mut self, path: &[usize], window: &mut Window, cx: &mut Context<Self>) {
        let Some(cmd) = self.command_at(path).cloned() else {
            return;
        };
        let Some(exec) = &cmd.exec else {
            return;
        };
        let placeholders = get_exec_placeholders(exec);
        if placeholders.is_empty() {
            self.dispatch_command(cmd, cx);
            return;
        }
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
        let mut form = InputForm::new();
        form.setup(&cmd.name, &inputs, &placeholders);
        let focus = cx.focus_handle();
        window.focus(&focus);
        self.input = Some(CommandInput {
            form,
            command: cmd,
            focus,
        });
        cx.notify();
    }

    /// Run the command in the input dialog once its required fields are filled.
    pub fn submit_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.input.as_mut() else {
            return;
        };
        if !input.form.validate() {
            cx.notify();
            return;
        }
        let values = input.form.get_values();
        let Some(input) = self.input.take() else {
            return;
        };
        let mut cmd = input.command;
        if let Some(exec) = &mut cmd.exec {
            substitute_exec_inputs(exec, &values);
        }
        window.focus(&self.focus);
        self.dispatch_command(cmd, cx);
    }

    pub fn close_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.input.take().is_some() {
            window.focus(&self.focus);
            cx.notify();
        }
    }

    fn dispatch_command(&mut self, cmd: CommandEntry, cx: &mut Context<Self>) {
        let Some(exec) = cmd.exec else {
            return;
        };
        let config = Arc::clone(&self.cluster);
        let client = self.k8s.clone();
        let timeout = self.refresh.cluster_operation_timeout;
        self.start_op(cmd.name, cx, move |tx, cancel| {
            backend::custom_command(config, client, exec, tx, cancel, timeout)
        });
    }

    /// Typing in the input dialog. Up/Down and Escape arrive as actions
    /// (`move_selection`, `dismiss`).
    pub fn on_input_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        if ks.modifiers.control || ks.modifiers.platform || ks.modifiers.alt {
            return;
        }
        if ks.key == "enter" {
            self.submit_input(window, cx);
            cx.stop_propagation();
            return;
        }
        let Some(input) = self.input.as_mut() else {
            return;
        };
        let form = &mut input.form;
        match ks.key.as_str() {
            "tab" if ks.modifiers.shift => form.focus_prev(),
            "tab" => form.focus_next(),
            "backspace" => form.handle_backspace(),
            "left" => form.move_cursor_left(),
            "right" => form.move_cursor_right(),
            "space" if form.focused_field_is_multi_select() => form.toggle_multi_select(),
            _ => match ks.key_char.as_deref() {
                Some(text) if !text.chars().any(char::is_control) => {
                    text.chars().for_each(|c| form.handle_char(c))
                }
                _ => return,
            },
        }
        cx.stop_propagation();
        cx.notify();
    }

    // ── Diagnostics ───────────────────────────────────────────────────────

    pub fn run_diagnostics(&mut self, kind: DiagnosticsKind, cx: &mut Context<Self>) {
        self.view = View::Diagnostics;
        if self.diagnostics_running {
            return;
        }
        self.diagnostics = None;
        self.diagnostics_kind = kind;
        self.diagnostics_running = true;

        let (tx, mut rx) = mpsc::channel::<AppMessage>(64);
        self.rt
            .spawn(backend::diagnostics(Arc::clone(&self.cluster), kind, tx));
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            while let Some(msg) = rx.recv().await {
                let AppMessage::DiagnosticsUpdated(report) = msg else {
                    continue;
                };
                let alive = this.update(cx, |this, cx| {
                    if this.generation == generation {
                        this.diagnostics_running = !report.finished;
                        this.diagnostics = Some(report);
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.diagnostics_running = false;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    // ── Service map ───────────────────────────────────────────────────────

    pub fn show_view(&mut self, view: View, cx: &mut Context<Self>) {
        let entered = self.view != view;
        self.view = view;
        // What only this view shows is sampled only while it is open
        if entered && view == View::Ingress && self.is_running() {
            self.refresh_ingress(cx);
        }
        if entered && view == View::Recordings {
            self.refresh_recordings(cx);
        }
        self.sync_stats(cx);
        self.sync_traffic(cx);
        cx.notify();
    }

    /// Run the traffic stream exactly while the service map is on screen and
    /// the cluster is up.
    fn sync_traffic(&mut self, cx: &mut Context<Self>) {
        let wanted = self.on_screen && self.view == View::Traffic && self.is_running();
        match (wanted, self.traffic.cancel.is_some()) {
            (true, false) => self.start_traffic(cx),
            (false, true) => self.traffic.stop(),
            _ => {}
        }
    }

    fn start_traffic(&mut self, cx: &mut Context<Self>) {
        let cancel = CancellationToken::new();
        self.traffic.stop();
        self.traffic.cancel = Some(cancel.clone());
        self.traffic.status = SourceStatus::Connecting;
        let session = self.traffic.session;
        let generation = self.generation;

        let client = self.k8s.clone();
        let config = Arc::clone(&self.cluster);
        let (tx, mut rx) = mpsc::channel::<traffic::Update>(8);
        self.rt.spawn(async move {
            let client = match client {
                Some(c) => c,
                None => match backend::connect_k8s(&config).await {
                    Ok(c) => c,
                    Err(e) => {
                        let status = SourceStatus::Error(format!("{:#}", e));
                        let _ = tx.send(traffic::Update::Status(status)).await;
                        return;
                    }
                },
            };
            let mut updates = traffic::spawn(client.client().clone(), config, cancel);
            while let Some(update) = updates.recv().await {
                if tx.send(update).await.is_err() {
                    break;
                }
            }
        });
        cx.spawn(async move |this, cx| {
            while let Some(update) = rx.recv().await {
                let alive = this.update(cx, |this, cx| {
                    if this.generation == generation && this.traffic.session == session {
                        this.traffic.apply(update);
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
            // The stream gave up (no API connection): let the next tick retry
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation && this.traffic.session == session {
                    this.traffic.cancel = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub fn toggle_host_traffic(&mut self, cx: &mut Context<Self>) {
        self.traffic.show_host = !self.traffic.show_host;
        self.traffic.rebuild();
        cx.notify();
    }

    pub fn select_traffic_edge(&mut self, edge: usize, cx: &mut Context<Self>) {
        self.traffic.select_edge(edge);
        self.traffic.reveal_selection();
        cx.notify();
    }

    pub fn select_traffic_node(&mut self, node: usize, cx: &mut Context<Self>) {
        self.traffic.select_node(node);
        self.traffic.reveal_selection();
        cx.notify();
    }

    // ── Misc ──────────────────────────────────────────────────────────────

    // ── Recordings ────────────────────────────────────────────────────────

    /// Re-read the cluster's recordings (their meta files)
    pub fn refresh_recordings(&mut self, cx: &mut Context<Self>) {
        if self.recordings.listing {
            return;
        }
        self.recordings.listing = true;
        let cluster = self.cluster_name().to_string();
        self.run_bg(
            cx,
            async move {
                tokio::task::spawn_blocking(move || store::list(Some(&cluster)))
                    .await
                    .unwrap_or_default()
            },
            |this, list, cx| {
                this.recordings.listing = false;
                let before = this.recordings.fingerprint();
                if let Some(id) = this.recordings.set_items(list) {
                    if this.view == View::Recordings {
                        this.load_recording_report(id, cx);
                    }
                }
                // Repaint only for a change, or for a running recording's clock
                if this.recordings.fingerprint() != before || this.recordings.active().is_some() {
                    cx.notify();
                }
            },
        );
    }

    pub fn select_recording(&mut self, id: String, cx: &mut Context<Self>) {
        if self.recordings.picking_base {
            self.recordings.picking_base = false;
            if let Some(other) = self.recordings.selected.clone() {
                if other != id {
                    self.compare_recordings(id, other, cx);
                }
            }
            cx.notify();
            return;
        }
        if self.recordings.select(&id) {
            self.load_recording_report(id, cx);
        }
        cx.notify();
    }

    fn load_recording_report(&mut self, id: String, cx: &mut Context<Self>) {
        let cluster = self.cluster_name().to_string();
        let lookup = id.clone();
        self.run_bg(
            cx,
            async move {
                tokio::task::spawn_blocking(move || store::resolve(&cluster, &lookup)?.report())
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|r| r)
            },
            move |this, report, cx| match report {
                Ok(report) => {
                    this.recordings.report = Some((id, report));
                    cx.notify();
                }
                Err(e) => this.notify_user(format!("{:#}", e), OutputType::Error, cx),
            },
        );
    }

    pub fn start_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.recordings.busy {
            return;
        }
        self.recordings.busy = true;
        self.focus.focus(window);
        let config = Arc::clone(&self.cluster);
        let name = self.recordings.name.trim().to_string();
        let opts = crate::recording::StartOptions {
            name: (!name.is_empty()).then_some(name),
            ..Default::default()
        };
        self.run_bg(
            cx,
            async move { crate::recording::start(&config, opts).await },
            |this, result, cx| {
                this.recordings.busy = false;
                match result {
                    Ok(rec) => {
                        let id = rec.meta.id.clone();
                        this.notify_user(
                            format!("Recording {}", rec.label()),
                            OutputType::Success,
                            cx,
                        );
                        this.recordings.select(&id);
                        this.recordings.name.clear();
                    }
                    Err(e) => this.notify_user(format!("{:#}", e), OutputType::Error, cx),
                }
                this.refresh_recordings(cx);
            },
        );
        cx.notify();
    }

    pub fn stop_recording(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(rec) = self
            .recordings
            .items
            .iter()
            .find(|r| r.meta.id == id)
            .cloned()
        else {
            return;
        };
        self.recordings.busy = true;
        self.run_bg(
            cx,
            async move { crate::recording::stop(&rec).await },
            move |this, result, cx| {
                this.recordings.busy = false;
                match result {
                    Ok(report) => {
                        this.notify_user(
                            format!("Stopped {}", report.label()),
                            OutputType::Success,
                            cx,
                        );
                        this.recordings.select(&id);
                        this.recordings.report = Some((id, report));
                    }
                    Err(e) => this.notify_user(format!("{:#}", e), OutputType::Error, cx),
                }
                this.refresh_recordings(cx);
            },
        );
        cx.notify();
    }

    fn delete_recording(&mut self, id: String, cx: &mut Context<Self>) {
        let cluster = self.cluster_name().to_string();
        self.run_bg(
            cx,
            async move {
                tokio::task::spawn_blocking(move || store::delete(&store::resolve(&cluster, &id)?))
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|r| r)
            },
            |this, result, cx| {
                if let Err(e) = result {
                    this.notify_user(format!("{:#}", e), OutputType::Error, cx);
                }
                this.refresh_recordings(cx);
            },
        );
    }

    /// *Compare with…*: the next recording clicked becomes the base
    pub fn pick_compare_base(&mut self, cx: &mut Context<Self>) {
        self.recordings.picking_base = !self.recordings.picking_base;
        cx.notify();
    }

    fn compare_recordings(&mut self, base: String, other: String, cx: &mut Context<Self>) {
        let cluster = self.cluster_name().to_string();
        self.run_bg(
            cx,
            async move {
                tokio::task::spawn_blocking(move || {
                    let base = store::resolve(&cluster, &base)?.report()?;
                    let other = store::resolve(&cluster, &other)?.report()?;
                    Ok::<_, anyhow::Error>(crate::recording::report::compare(&base, &other))
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r)
            },
            |this, result, cx| match result {
                Ok(comparison) => {
                    this.recordings.comparison = Some(comparison);
                    cx.notify();
                }
                Err(e) => this.notify_user(format!("{:#}", e), OutputType::Error, cx),
            },
        );
    }

    pub fn on_recording_name_key(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &ev.keystroke;
        if ks.modifiers.control || ks.modifiers.platform || ks.modifiers.alt {
            return;
        }
        match ks.key.as_str() {
            "backspace" => {
                self.recordings.name.pop();
            }
            "enter" => {
                if self.is_running() && self.recordings.active().is_none() {
                    self.start_recording(window, cx);
                }
            }
            "up" | "down" | "tab" | "escape" => return,
            _ => match ks.key_char.as_deref() {
                Some(ch) if !ch.chars().any(char::is_control) => self.recordings.name.push_str(ch),
                _ => return,
            },
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub fn open_url(&mut self, url: String, cx: &mut Context<Self>) {
        cx.open_url(&url);
    }

    pub fn copy_text(&mut self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.notify_user("Copied to clipboard", OutputType::Info, cx);
    }

    pub fn notify_user(
        &mut self,
        text: impl Into<String>,
        kind: OutputType,
        cx: &mut Context<Self>,
    ) {
        self.notice_seq += 1;
        let id = self.notice_seq;
        self.notice = Some(Notice {
            text: text.into(),
            kind,
            id,
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(NOTICE_TTL).await;
            let _ = this.update(cx, |this, cx| {
                if this.notice.as_ref().map(|n| n.id) == Some(id) {
                    this.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Escape: close the topmost overlay, else clear the filter.
    pub fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.input.is_some() {
            self.close_input(window, cx);
            return;
        }
        let closed_overlay = self.confirm.take().is_some() || self.switcher.take().is_some();
        if closed_overlay {
            // Escape only closes the topmost thing
        } else if self.view == View::Traffic && self.traffic_search_focus.is_focused(window) {
            // Escape is bound, so the search box never sees it: first clear, then leave
            if self.traffic.search.is_empty() {
                self.focus.focus(window);
            } else {
                self.traffic.search.clear();
            }
        } else if self.view == View::Output && self.tty_focus.is_focused(window) {
            // Escape is bound, so it never reaches the command: it leaves the row
            self.focus.focus(window);
        } else if self.view == View::Recordings && self.recordings.picking_base {
            self.recordings.picking_base = false;
        } else if self.view == View::Recordings && self.recordings.comparison.is_some() {
            self.recordings.comparison = None;
        } else if self.view == View::Recordings && self.recording_name_focus.is_focused(window) {
            self.focus.focus(window);
        } else if self.view == View::Traffic && self.traffic.has_selection() {
            self.traffic.clear_selection();
        } else if self.view == View::Traffic && !self.traffic.search.is_empty() {
            self.traffic.search.clear();
        } else if !self.filter.is_empty() {
            self.filter.clear();
            self.recompute_visible();
        } else if self.selected.is_some() {
            self.selected = None;
            self.detail = Detail::new();
        }
        cx.notify();
    }
}

/// Ctrl/Cmd+V, and Shift+Insert: paste, as in a terminal app
fn is_paste(ks: &Keystroke) -> bool {
    let m = &ks.modifiers;
    (ks.key == "v" && (m.control || m.platform)) || (ks.key == "insert" && m.shift)
}

/// The bytes a terminal sends for a key press. None for keys a terminal
/// would not pass on, such as Cmd shortcuts.
fn terminal_bytes(ks: &Keystroke) -> Option<Vec<u8>> {
    let m = &ks.modifiers;
    if m.platform {
        return None;
    }
    if m.control {
        // Ctrl+letter is its control code: Ctrl+C interrupts, Ctrl+D ends
        // the input, Ctrl+U clears the line
        let mut chars = ks.key.chars();
        return match (chars.next(), chars.next()) {
            (Some(c), None) if c.is_ascii_alphabetic() => {
                Some(vec![c.to_ascii_lowercase() as u8 & 0x1f])
            }
            _ => None,
        };
    }
    let named: &[u8] = match ks.key.as_str() {
        "enter" => b"\r",
        "backspace" => b"\x7f",
        "tab" if m.shift => b"\x1b[Z",
        "tab" => b"\t",
        "escape" => b"\x1b",
        "up" => b"\x1b[A",
        "down" => b"\x1b[B",
        "right" => b"\x1b[C",
        "left" => b"\x1b[D",
        "home" => b"\x1b[H",
        "end" => b"\x1b[F",
        "delete" => b"\x1b[3~",
        "pageup" => b"\x1b[5~",
        "pagedown" => b"\x1b[6~",
        _ => {
            return ks
                .key_char
                .as_deref()
                .filter(|text| !text.chars().any(char::is_control))
                .map(|text| text.as_bytes().to_vec());
        }
    };
    Some(named.to_vec())
}

fn to_lines(text: &str) -> Vec<SharedString> {
    let clean = crate::commands::strip_ansi(text);
    clean
        .lines()
        .map(|l| SharedString::from(l.replace('\t', "    ")))
        .collect()
}

fn wrap_lines(lines: &[SharedString], cols: usize) -> Vec<SharedString> {
    lines.iter().flat_map(|l| wrap_line(l, cols)).collect()
}

/// Hard-wrap one line at `cols` characters (the panels use a monospace font,
/// so a character count is a width).
fn wrap_line(line: &str, cols: usize) -> Vec<SharedString> {
    let cols = cols.max(20);
    if line.chars().count() <= cols {
        return vec![SharedString::from(line.to_string())];
    }
    let chars: Vec<char> = line.chars().collect();
    chars
        .chunks(cols)
        .map(|c| SharedString::from(c.iter().collect::<String>()))
        .collect()
}

pub(super) fn shell_quote(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-~".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::{is_paste, shell_quote, terminal_bytes, wrap_line};
    use gpui::{Keystroke, Modifiers};

    fn key(key: &str, key_char: Option<&str>, modifiers: Modifiers) -> Keystroke {
        Keystroke {
            modifiers,
            key: key.to_string(),
            key_char: key_char.map(str::to_string),
        }
    }

    fn plain(k: &str, c: Option<&str>) -> Option<Vec<u8>> {
        terminal_bytes(&key(k, c, Modifiers::none()))
    }

    #[test]
    fn typed_text_and_editing_keys_reach_the_terminal_as_a_terminal_sends_them() {
        assert_eq!(plain("1", Some("1")), Some(b"1".to_vec()));
        assert_eq!(plain("space", Some(" ")), Some(b" ".to_vec()));
        assert_eq!(plain("a", Some("ä")), Some("ä".as_bytes().to_vec()));
        assert_eq!(plain("enter", None), Some(b"\r".to_vec()));
        assert_eq!(plain("backspace", None), Some(b"\x7f".to_vec()));
        assert_eq!(plain("left", None), Some(b"\x1b[D".to_vec()));
        // Shift reaches the terminal through the character it types
        assert_eq!(
            terminal_bytes(&key("a", Some("A"), Modifiers::shift())),
            Some(b"A".to_vec())
        );
    }

    #[test]
    fn ctrl_letters_become_control_codes_and_app_shortcuts_are_not_sent() {
        assert_eq!(
            terminal_bytes(&key("c", None, Modifiers::control())),
            Some(vec![0x03])
        );
        assert_eq!(
            terminal_bytes(&key("u", None, Modifiers::control())),
            Some(vec![0x15])
        );
        assert_eq!(terminal_bytes(&key("1", None, Modifiers::control())), None);
        assert_eq!(terminal_bytes(&key("q", None, Modifiers::command())), None);
        // A key that types nothing sends nothing
        assert_eq!(plain("f5", None), None);
    }

    #[test]
    fn paste_is_ctrl_v_cmd_v_or_shift_insert() {
        assert!(is_paste(&key("v", None, Modifiers::control())));
        assert!(is_paste(&key("v", None, Modifiers::command())));
        assert!(is_paste(&key("insert", None, Modifiers::shift())));
        assert!(!is_paste(&key("v", Some("v"), Modifiers::none())));
    }

    #[test]
    fn wraps_long_lines_at_the_column_count() {
        let line = "a".repeat(50);
        let wrapped = wrap_line(&line, 20);
        assert_eq!(wrapped.len(), 3);
        assert_eq!(wrapped[0].len(), 20);
        assert_eq!(wrapped[2].len(), 10);
        assert_eq!(wrap_line("short", 20).len(), 1);
    }

    #[test]
    fn quotes_paths_only_when_needed() {
        assert_eq!(shell_quote("/home/u/k3dev.yml"), "/home/u/k3dev.yml");
        assert_eq!(shell_quote("/a b/c"), "'/a b/c'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }
}
