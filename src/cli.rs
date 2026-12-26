//! CLI command execution (headless, no TUI)
//!
//! Runs cluster actions and pod operations directly in the terminal,
//! printing colored output instead of rendering the TUI.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use tokio::sync::mpsc;

use crate::cluster::{ClusterConfig, ClusterManager, IngressManager};
use crate::config::global::{self, CopyState, GlobalConfig};
use crate::config::{expand_home, local_config_file, ConfigLoader, RefreshConfig};
use crate::k8s::K8sClient;
use crate::ui::components::{ClusterAction, OutputLine, OutputType};

/// Load config and build a ClusterConfig arc
pub(crate) fn load_cluster_config(
    config_path: Option<&str>,
) -> (crate::config::Config, Arc<ClusterConfig>) {
    let (config, cluster_config, _) = load_cluster_config_with_path(config_path);
    (config, cluster_config)
}

/// Like `load_cluster_config`, plus the config file the loader resolved —
/// `None` when no file was found and the defaults are in use.
fn load_cluster_config_with_path(
    config_path: Option<&str>,
) -> (crate::config::Config, Arc<ClusterConfig>, Option<PathBuf>) {
    let loader = ConfigLoader::new(config_path);
    let (config, config_file_path) = loader
        .load_with_path()
        .map(|(c, p)| (c, Some(p)))
        .unwrap_or_default();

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
        ClusterConfig::from(config.infrastructure.clone())
            .with_hooks(config.hooks.clone())
            .with_k8s_config(kubeconfig, context),
    );

    (config, cluster_config, config_file_path)
}

/// Create a K8sClient bound to the configured cluster's kubeconfig context.
///
/// Goes through `ClusterConfig` rather than reading `cluster.context` directly,
/// so the per-cluster context derived from `cluster_name` applies when the user
/// has not pinned one.
async fn create_k8s_client(config_path: Option<&str>) -> Result<K8sClient> {
    let (_, cluster_config) = load_cluster_config(config_path);

    K8sClient::new(
        cluster_config.kubeconfig.as_deref(),
        cluster_config.context.as_deref(),
    )
    .await
}

/// Settle which config `k3dev start` runs against, before anything starts: the
/// cluster named on the command line, else the project's config, else one
/// picked from the global configs. A project's config then gets its global
/// copy added or, once the user agrees, updated; a start from a copy runs from
/// the directory it was copied from.
///
/// Returns the config file to start, absolute; `None` leaves the lookup to the
/// loader, as before global copies existed.
pub fn prepare_start(config_path: Option<&str>, cluster: Option<&str>) -> Result<Option<String>> {
    let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();

    let path = match (config_path, cluster) {
        (Some(_), Some(_)) => bail!("Give either --config or a cluster name, not both"),
        (Some(path), None) => expand_home(Path::new(path))?,
        (None, Some(name)) => named_global_config(name)?,
        (None, None) => match local_config_file() {
            Some(path) => path,
            None => match pick_global_config(interactive)? {
                Some(path) => path,
                None => return Ok(None),
            },
        },
    };
    // Absolute, so the path still holds once the start moves to another
    // directory
    let path = std::fs::canonicalize(&path)
        .with_context(|| format!("Config file not found: {}", path.display()))?;
    let path_str = path.to_string_lossy().into_owned();
    let config = ConfigLoader::new(Some(&path_str)).load()?;
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read config file: {}", path.display()))?;

    if let Some(source) = global::source_of(&content) {
        run_from(&source);
    } else if !global::is_global(&path) {
        sync_global_copy(
            &path,
            &config.infrastructure.cluster_name,
            &content,
            interactive,
        );
    }

    Ok(Some(path_str))
}

/// The global config defining the cluster `name`
fn named_global_config(name: &str) -> Result<PathBuf> {
    let configs = global::all();
    if let Some(config) = configs.iter().find(|c| c.cluster_name == name) {
        return Ok(config.path.clone());
    }
    if configs.is_empty() {
        bail!(
            "No global config for cluster '{}'. Start it once from its project's k3dev.yml to add one.",
            name
        );
    }
    bail!(
        "No global config for cluster '{}'. Known clusters: {}",
        name,
        cluster_names(&configs)
    )
}

/// Pick the config for a start outside a project. With one global config
/// there is nothing to pick; with none the loader's lookup stands.
fn pick_global_config(interactive: bool) -> Result<Option<PathBuf>> {
    let configs = global::all();
    match configs.as_slice() {
        [] => return Ok(None),
        [only] => return Ok(Some(only.path.clone())),
        _ => {}
    }
    if !interactive {
        bail!(
            "No k3dev.yml here, and several clusters have a global config: {}. Name one: k3dev start <cluster>",
            cluster_names(&configs)
        );
    }

    let name_width = configs.iter().map(|c| c.cluster_name.len()).max();
    let domain_width = configs.iter().map(|c| c.domain.len()).max();
    eprintln!("No k3dev.yml here. Clusters with a global config:");
    for (i, config) in configs.iter().enumerate() {
        let origin = match &config.source {
            Some(source) => format!("from {}", tilde(source)),
            None => tilde(&config.path),
        };
        eprintln!(
            "  {:>2}) {:name_width$}  {:domain_width$}  \x1b[90m{}\x1b[0m",
            i + 1,
            config.cluster_name,
            config.domain,
            origin,
            name_width = name_width.unwrap_or(0),
            domain_width = domain_width.unwrap_or(0),
        );
    }

    loop {
        let question = format!("Start which cluster? [1-{}]: ", configs.len());
        let Some(answer) = prompt(&question) else {
            bail!("No cluster picked");
        };
        let picked = answer
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| configs.get(i))
            .or_else(|| configs.iter().find(|c| c.cluster_name == answer));
        match picked {
            Some(config) => return Ok(Some(config.path.clone())),
            None if answer.is_empty() => {}
            None => eprintln!("Pick a number from the list, or a cluster name."),
        }
    }
}

/// Keep the global copy of a project's config current: add it when the
/// cluster has none, and replace one that differs once the user agrees.
/// Never fails the start: the copy is a convenience for later starts.
fn sync_global_copy(path: &Path, cluster_name: &str, content: &str, interactive: bool) {
    let Some(dir) = global::store_dir() else {
        return;
    };
    let Some(copy) = global::copy_path(&dir, cluster_name) else {
        print_output_line(&OutputLine::warning(format!(
            "Cluster name '{}' cannot name a file, so this config gets no global copy",
            cluster_name
        )));
        return;
    };

    let (other_source, changes) = match global::compare(&copy, path, content) {
        CopyState::Current => return,
        CopyState::Missing => {
            save_global_copy(
                &copy,
                path,
                content,
                &format!(
                    "Saved a global copy of this config: `k3dev start {}` now starts it from any directory",
                    cluster_name
                ),
            );
            return;
        }
        CopyState::Differs {
            other_source,
            changes,
        } => (other_source, changes),
    };

    let mut difference = match &other_source {
        Some(source) => format!(
            "The global config for '{}' was copied from {}",
            cluster_name,
            tilde(source)
        ),
        None => format!(
            "The global config for '{}' differs from this one",
            cluster_name
        ),
    };
    match changes {
        Some(sections) if sections.is_empty() => {
            difference.push_str(" (only comments or formatting differ)")
        }
        Some(sections) => difference.push_str(&format!(" (changed: {})", sections.join(", "))),
        None if other_source.is_none() => {
            difference.push_str(" (same content, but not copied by k3dev)")
        }
        None => difference.push_str(" (same content)"),
    }

    if !interactive {
        print_output_line(&OutputLine::warning(format!(
            "{}. Not updated: there is no terminal to confirm it on.",
            difference
        )));
        return;
    }

    eprintln!("{}.", difference);
    let question = format!("Update {} with this config? [Y/n]: ", tilde(&copy));
    let agreed = prompt(&question)
        .is_some_and(|answer| matches!(answer.to_lowercase().as_str(), "" | "y" | "yes"));
    if agreed {
        save_global_copy(&copy, path, content, "Updated the global config");
    } else {
        print_output_line(&OutputLine::info("Kept the global config as it was"));
    }
}

fn save_global_copy(copy: &Path, source: &Path, content: &str, done: &str) {
    match global::save(copy, source, content) {
        Ok(()) => print_output_line(&OutputLine::info(format!("{} ({})", done, tilde(copy)))),
        Err(e) => print_output_line(&OutputLine::warning(format!(
            "Failed to save the global config: {:#}",
            e
        ))),
    }
}

/// Move to the directory of the file a global copy came from, where its hooks
/// and host commands resolve relative paths, as in a start from the project
fn run_from(source: &Path) {
    let Some(dir) = source.parent() else {
        return;
    };
    match std::env::set_current_dir(dir) {
        Ok(()) => print_output_line(&OutputLine::info(format!(
            "Running from {}, where this config was copied from",
            tilde(dir)
        ))),
        Err(e) => print_output_line(&OutputLine::warning(format!(
            "Cannot run from {} ({}), where this config was copied from; hooks run from the current directory",
            tilde(dir),
            e
        ))),
    }
}

/// Ask on the terminal; `None` once stdin is closed
fn prompt(question: &str) -> Option<String> {
    eprint!("{}", question);
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    match std::io::stdin().read_line(&mut answer) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(answer.trim().to_string()),
    }
}

fn cluster_names(configs: &[GlobalConfig]) -> String {
    configs
        .iter()
        .map(|c| c.cluster_name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// A path with the home directory shortened to `~`
fn tilde(path: &Path) -> String {
    dirs::home_dir()
        .and_then(|home| path.strip_prefix(home).ok())
        .map(|rest| format!("~/{}", rest.display()))
        .unwrap_or_else(|| path.display().to_string())
}

/// Run a cluster action headlessly, printing output to stdout.
/// Returns the process exit code (0 = success, 1 = failure).
pub async fn run_cli_action(action: ClusterAction, config_path: Option<&str>) -> Result<i32> {
    let (config, cluster_config, config_file_path) = load_cluster_config_with_path(config_path);

    let _ = crate::logging::init_logging(&config.logging, &config.infrastructure.cluster_name);

    // Actions that bring the cluster up remember its config, as opening the TUI
    // does, so the TUI switcher can open a cluster that was started from here.
    // Recorded before the action runs: the name → file link holds either way,
    // and a start that times out can still leave the container running.
    if matches!(action, ClusterAction::Start | ClusterAction::Restart) {
        if let Some(path) = &config_file_path {
            crate::cluster::config_registry::record(
                &cluster_config.cluster_name,
                path,
                &cluster_config.domain,
                cluster_config.api_port,
            );
        }
    }

    let refresh_config = RefreshConfig::default();
    let timeout = refresh_config.cluster_operation_timeout;

    let (output_tx, mut output_rx) = mpsc::channel::<OutputLine>(100);

    // The action takes ownership of the config; /etc/hosts needs it afterwards
    let hosts_config = Arc::clone(&cluster_config);

    // Spawn the cluster action
    let action_handle = tokio::spawn(async move {
        let mut manager = ClusterManager::new(cluster_config).await?;

        match action {
            ClusterAction::Start => manager.start(output_tx).await,
            ClusterAction::Stop => manager.stop(output_tx).await,
            ClusterAction::Restart => manager.restart(output_tx).await,
            ClusterAction::Destroy { all } => manager.delete(output_tx, all).await,
            ClusterAction::Info => manager.info(output_tx).await,
            ClusterAction::DeleteSnapshots => manager.delete_snapshots(output_tx).await,
            ClusterAction::Diagnostics | ClusterAction::PreflightCheck => unreachable!(),
        }
    });

    // Print output lines as they arrive
    let printer = tokio::spawn(async move {
        while let Some(line) = output_rx.recv().await {
            print_output_line(&line);
        }
    });

    // Wait for action with timeout
    let result = tokio::time::timeout(timeout, action_handle).await;

    // Wait for remaining output to flush
    let _ = printer.await;

    match result {
        Ok(Ok(Ok(()))) => {
            // /etc/hosts follows the cluster: a start publishes this cluster's
            // ingress hosts, a destroy drops them. Needing root for that is
            // information — the action itself already succeeded, so it never
            // changes the exit code.
            if matches!(action, ClusterAction::Start | ClusterAction::Destroy { .. }) {
                if let Err(e) = update_hosts_reporting(hosts_config).await {
                    print_output_line(&OutputLine::info(format!(
                        "Skipped /etc/hosts update: {}",
                        e
                    )));
                }
            }
            print_output_line(&OutputLine::success("Done."));
            Ok(0)
        }
        Ok(Ok(Err(e))) => {
            print_output_line(&OutputLine::error(format!("Error: {}", e)));
            Ok(1)
        }
        Ok(Err(e)) => {
            print_output_line(&OutputLine::error(format!("Task panicked: {}", e)));
            Ok(1)
        }
        Err(_) => {
            print_output_line(&OutputLine::error("Operation timed out"));
            Ok(1)
        }
    }
}

/// Run cluster diagnostics headlessly
pub async fn run_cli_diagnostics(config_path: Option<&str>) -> Result<i32> {
    use crate::app::AppMessage;
    use crate::cluster::diagnostics::{run_all_diagnostics, DiagnosticStatus};

    let (config, cluster_config) = load_cluster_config(config_path);
    let _ = crate::logging::init_logging(&config.logging, &config.infrastructure.cluster_name);

    let (tx, mut rx) = mpsc::channel::<AppMessage>(100);

    let diag_handle = tokio::spawn(async move {
        run_all_diagnostics(cluster_config, tx).await;
    });

    // Track latest report to print final summary
    let mut last_category = String::new();
    let mut final_report = None;
    // Track how many results have been fully printed (completed/skipped)
    let mut printed_count: usize = 0;
    // Track whether we have a running spinner line that needs overwriting
    let mut has_running_line = false;

    println!("\x1b[1mRunning cluster diagnostics...\x1b[0m\n");

    while let Some(msg) = rx.recv().await {
        if let AppMessage::DiagnosticsUpdated(report) = msg {
            // Only process results from where we left off
            for (i, result) in report.results.iter().enumerate() {
                if i < printed_count {
                    continue; // Already printed this result's final state
                }
                match &result.status {
                    DiagnosticStatus::Running => {
                        if result.category != last_category {
                            last_category = result.category.to_string();
                            println!("\x1b[1;36m── {} ──\x1b[0m", last_category);
                        }
                        print!("  \x1b[33m⟳\x1b[0m {}...", result.name);
                        let _ = std::io::Write::flush(&mut std::io::stdout());
                        has_running_line = true;
                    }
                    DiagnosticStatus::Passed => {
                        let duration = result
                            .duration
                            .map(|d| format!(" \x1b[90m({:.1}s)\x1b[0m", d.as_secs_f64()))
                            .unwrap_or_default();
                        if has_running_line {
                            print!("\r");
                            has_running_line = false;
                        }
                        println!("  \x1b[32m✓\x1b[0m {}{}", result.name, duration);
                        printed_count = i + 1;
                    }
                    DiagnosticStatus::Failed(reason) => {
                        let duration = result
                            .duration
                            .map(|d| format!(" \x1b[90m({:.1}s)\x1b[0m", d.as_secs_f64()))
                            .unwrap_or_default();
                        if has_running_line {
                            print!("\r");
                            has_running_line = false;
                        }
                        println!(
                            "  \x1b[31m✗\x1b[0m {}{}\n    \x1b[31m{}\x1b[0m",
                            result.name, duration, reason
                        );
                        printed_count = i + 1;
                    }
                    DiagnosticStatus::Skipped(reason) => {
                        if result.category != last_category {
                            last_category = result.category.to_string();
                            println!("\x1b[1;36m── {} ──\x1b[0m", last_category);
                        }
                        println!("  \x1b[90m⊘ {} (skipped: {})\x1b[0m", result.name, reason);
                        printed_count = i + 1;
                    }
                    DiagnosticStatus::Pending => {}
                }
            }

            if report.finished {
                final_report = Some(report);
            }
        }
    }

    let _ = diag_handle.await;

    // Print summary
    if let Some(report) = final_report {
        let passed = report
            .results
            .iter()
            .filter(|r| matches!(r.status, DiagnosticStatus::Passed))
            .count();
        let failed = report
            .results
            .iter()
            .filter(|r| matches!(r.status, DiagnosticStatus::Failed(_)))
            .count();
        let skipped = report
            .results
            .iter()
            .filter(|r| matches!(r.status, DiagnosticStatus::Skipped(_)))
            .count();
        let total = report.results.len();

        println!();
        if failed == 0 {
            println!(
                "\x1b[32m✓ All tests passed ({}/{}, {} skipped)\x1b[0m",
                passed, total, skipped
            );
            Ok(0)
        } else {
            println!(
                "\x1b[31m✗ {}/{} passed, {} failed, {} skipped\x1b[0m",
                passed, total, failed, skipped
            );
            Ok(1)
        }
    } else {
        eprintln!("Diagnostics did not complete");
        Ok(1)
    }
}

/// Run preflight checks headlessly
pub async fn run_cli_preflight(config_path: Option<&str>) -> Result<i32> {
    use crate::app::AppMessage;
    use crate::cluster::diagnostics::{run_preflight_checks, DiagnosticStatus};

    let (config, cluster_config) = load_cluster_config(config_path);
    let _ = crate::logging::init_logging(&config.logging, &config.infrastructure.cluster_name);

    let (tx, mut rx) = mpsc::channel::<AppMessage>(100);

    let handle = tokio::spawn(async move {
        run_preflight_checks(cluster_config, tx).await;
    });

    let mut last_category = String::new();
    let mut final_report = None;
    let mut printed_count: usize = 0;
    let mut has_running_line = false;

    println!("\x1b[1mRunning preflight checks...\x1b[0m\n");

    while let Some(msg) = rx.recv().await {
        if let AppMessage::DiagnosticsUpdated(report) = msg {
            for (i, result) in report.results.iter().enumerate() {
                if i < printed_count {
                    continue;
                }
                match &result.status {
                    DiagnosticStatus::Running => {
                        if result.category != last_category {
                            last_category = result.category.to_string();
                            println!("\x1b[1;36m── {} ──\x1b[0m", last_category);
                        }
                        print!("  \x1b[33m⟳\x1b[0m {}...", result.name);
                        let _ = std::io::Write::flush(&mut std::io::stdout());
                        has_running_line = true;
                    }
                    DiagnosticStatus::Passed => {
                        let duration = result
                            .duration
                            .map(|d| format!(" \x1b[90m({:.1}s)\x1b[0m", d.as_secs_f64()))
                            .unwrap_or_default();
                        if has_running_line {
                            print!("\r");
                            has_running_line = false;
                        }
                        println!("  \x1b[32m✓\x1b[0m {}{}", result.name, duration);
                        printed_count = i + 1;
                    }
                    DiagnosticStatus::Failed(reason) => {
                        let duration = result
                            .duration
                            .map(|d| format!(" \x1b[90m({:.1}s)\x1b[0m", d.as_secs_f64()))
                            .unwrap_or_default();
                        if has_running_line {
                            print!("\r");
                            has_running_line = false;
                        }
                        println!(
                            "  \x1b[31m✗\x1b[0m {}{}\n    \x1b[31m{}\x1b[0m",
                            result.name, duration, reason
                        );
                        printed_count = i + 1;
                    }
                    DiagnosticStatus::Skipped(reason) => {
                        if result.category != last_category {
                            last_category = result.category.to_string();
                            println!("\x1b[1;36m── {} ──\x1b[0m", last_category);
                        }
                        println!("  \x1b[90m⊘ {} (skipped: {})\x1b[0m", result.name, reason);
                        printed_count = i + 1;
                    }
                    DiagnosticStatus::Pending => {}
                }
            }

            if report.finished {
                final_report = Some(report);
            }
        }
    }

    let _ = handle.await;

    if let Some(report) = final_report {
        let passed = report
            .results
            .iter()
            .filter(|r| matches!(r.status, DiagnosticStatus::Passed))
            .count();
        let failed = report
            .results
            .iter()
            .filter(|r| matches!(r.status, DiagnosticStatus::Failed(_)))
            .count();
        let skipped = report
            .results
            .iter()
            .filter(|r| matches!(r.status, DiagnosticStatus::Skipped(_)))
            .count();
        let total = report.results.len();

        println!();
        if failed == 0 {
            println!(
                "\x1b[32m✓ Ready to start ({}/{} passed, {} skipped)\x1b[0m",
                passed, total, skipped
            );
            Ok(0)
        } else {
            println!(
                "\x1b[31m✗ {}/{} passed, {} failed, {} skipped\x1b[0m",
                passed, total, failed, skipped
            );
            Ok(1)
        }
    } else {
        eprintln!("Preflight checks did not complete");
        Ok(1)
    }
}

/// Benchmark application startup performance + data-path functionality.
///
/// Measures the real code paths the TUI uses on launch and attributes
/// wall-clock time per phase. Exit code is 0 when every measured phase is
/// within budget, 1 otherwise. With no running cluster it reports the
/// cluster-independent phases and exits 0 (nothing to fail).
pub async fn run_cli_bench(config_path: Option<&str>, json: bool) -> Result<i32> {
    let (config, _cluster_config) = load_cluster_config(config_path);
    let _ = crate::logging::init_logging(&config.logging, &config.infrastructure.cluster_name);

    let report = crate::bench::run_bench(config_path).await;

    if json {
        println!("{}", report.to_json());
    } else {
        report.print();
    }

    Ok(if report.passed { 0 } else { 1 })
}

/// Update /etc/hosts with ingress entries
pub async fn run_cli_update_hosts(config_path: Option<&str>) -> Result<i32> {
    let (config, cluster_config) = load_cluster_config(config_path);
    let _ = crate::logging::init_logging(&config.logging, &config.infrastructure.cluster_name);

    update_hosts_reporting(cluster_config).await
}

/// Bring /etc/hosts in line with one cluster's ingresses and print the outcome.
///
/// Returns the exit code the standalone `update-hosts` command reports: 1 when
/// the write could not happen unattended. Callers that only piggyback on a
/// cluster action ignore it, since the action itself succeeded.
async fn update_hosts_reporting(cluster_config: Arc<ClusterConfig>) -> Result<i32> {
    use crate::cluster::HostsUpdateResult;

    // Only this cluster's lines are ours to suggest; the file also carries the
    // other clusters' blocks, which are already in place.
    let hosts_marker = cluster_config.hosts_marker();

    let (output_tx, mut output_rx) = mpsc::channel::<OutputLine>(100);

    let update_handle = tokio::spawn(async move {
        let mut ingress_manager = IngressManager::for_cluster(&cluster_config);
        ingress_manager.update_hosts(Some(output_tx)).await
    });

    // Print output as it arrives
    let printer = tokio::spawn(async move {
        while let Some(line) = output_rx.recv().await {
            print_output_line(&line);
        }
    });

    let result = update_handle.await??;
    let _ = printer.await;

    match result {
        HostsUpdateResult::NoUpdateNeeded => {
            println!("\x1b[32m✓ This cluster's /etc/hosts entries are up to date\x1b[0m");
            Ok(0)
        }
        HostsUpdateResult::WrittenDirectly { count } => {
            if count == 0 {
                println!("\x1b[32m✓ Removed this cluster's /etc/hosts entries\x1b[0m");
            } else {
                println!("\x1b[32m✓ Updated /etc/hosts with {} entries\x1b[0m", count);
            }
            Ok(0)
        }
        HostsUpdateResult::NeedsSudo { content, count } => {
            if count == 0 {
                // The cluster is gone but its lines are still there
                println!(
                    "\x1b[33m⚠ Need elevated privileges to drop this cluster's /etc/hosts entries\x1b[0m"
                );
                println!(
                    "Run `update-hosts` as root, or remove the lines marked {} yourself",
                    hosts_marker
                );
                return Ok(1);
            }
            println!(
                "\x1b[33m⚠ Need elevated privileges to write {} entries to /etc/hosts\x1b[0m",
                count
            );
            println!("Run with sudo or manually add the following:");
            println!();
            // Extract just the k3dev entries from content
            for line in content.lines() {
                if line.contains(&hosts_marker) {
                    println!("  {}", line);
                }
            }
            Ok(1)
        }
        HostsUpdateResult::ReadOnly { entries } => {
            println!("\x1b[33m⚠ /etc/hosts is read-only. Add these entries manually:\x1b[0m");
            println!();
            for entry in &entries {
                println!("  {}", entry);
            }
            Ok(1)
        }
    }
}

/// List pods with status
pub async fn run_cli_pods(config_path: Option<&str>, namespace: Option<&str>) -> Result<i32> {
    let k8s_client = match create_k8s_client(config_path).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("\x1b[31mFailed to connect to cluster: {}\x1b[0m", e);
            return Ok(1);
        }
    };

    let namespaces = if let Some(ns) = namespace {
        vec![ns.to_string()]
    } else {
        match k8s_client.list_namespaces().await {
            Ok(ns) => ns,
            Err(e) => {
                eprintln!("\x1b[31mFailed to list namespaces: {}\x1b[0m", e);
                return Ok(1);
            }
        }
    };

    // Print header
    println!(
        "\x1b[1m{:<40} {:<16} {:<10} {:<8} {:<16}\x1b[0m",
        "NAME", "NAMESPACE", "STATUS", "READY", "IP"
    );
    println!("{}", "-".repeat(90));

    let mut total = 0;
    for ns in &namespaces {
        match k8s_client.list_pods(ns, None).await {
            Ok(pods) => {
                for pod in &pods {
                    total += 1;
                    let status_color = match pod.status.as_str() {
                        "Running" => "\x1b[32m",
                        "Succeeded" => "\x1b[36m",
                        "Pending" | "ContainerCreating" => "\x1b[33m",
                        _ => "\x1b[31m",
                    };
                    let ready_str = if pod.ready { "Yes" } else { "No" };
                    let ready_color = if pod.ready { "\x1b[32m" } else { "\x1b[33m" };

                    println!(
                        "{:<40} {:<16} {}{:<10}\x1b[0m {}{:<8}\x1b[0m {:<16}",
                        pod.name,
                        pod.namespace,
                        status_color,
                        pod.status,
                        ready_color,
                        ready_str,
                        pod.ip.as_deref().unwrap_or("-"),
                    );
                }
            }
            Err(e) => {
                eprintln!(
                    "\x1b[33mWarning: could not list pods in {}: {}\x1b[0m",
                    ns, e
                );
            }
        }
    }

    println!("\n\x1b[90m{} pods total\x1b[0m", total);
    Ok(0)
}

/// `kubectl` pointed at the configured cluster, the same one
/// `create_k8s_client` connects to. A bare `kubectl` would follow the user's
/// current-context, which may be another cluster.
fn kubectl_command(cluster_config: &ClusterConfig) -> Result<std::process::Command> {
    let kubeconfig = cluster_config.kubeconfig.as_deref();
    let context = cluster_config.context.as_deref().filter(|c| !c.is_empty());

    let mut cmd = std::process::Command::new("kubectl");
    if context.is_some() || kubeconfig.is_some_and(|k| !k.is_empty()) {
        cmd.arg("--kubeconfig")
            .arg(crate::k8s::kubeconfig_path(kubeconfig)?);
    }
    if let Some(context) = context {
        cmd.args(["--context", context]);
    }
    Ok(cmd)
}

/// View pod logs
pub async fn run_cli_logs(
    config_path: Option<&str>,
    pod: &str,
    namespace: &str,
    container: Option<&str>,
    tail: i64,
    follow: bool,
) -> Result<i32> {
    let k8s_client = match create_k8s_client(config_path).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("\x1b[31mFailed to connect to cluster: {}\x1b[0m", e);
            return Ok(1);
        }
    };

    if follow {
        // For follow mode, use kubectl directly since it handles streaming well
        let mut cmd = kubectl_command(&load_cluster_config(config_path).1)?;
        cmd.args(["logs", "-f", pod, "-n", namespace]);
        if let Some(c) = container {
            cmd.args(["-c", c]);
        }
        cmd.arg(format!("--tail={}", tail));

        let status = cmd
            .status()
            .map_err(|e| anyhow::anyhow!("Failed to run kubectl: {}", e))?;

        Ok(status.code().unwrap_or(1))
    } else {
        match k8s_client
            .get_pod_logs(namespace, pod, container, Some(tail))
            .await
        {
            Ok(logs) => {
                print!("{}", logs);
                Ok(0)
            }
            Err(e) => {
                eprintln!("\x1b[31mFailed to get logs: {}\x1b[0m", e);
                Ok(1)
            }
        }
    }
}

/// Describe a pod
pub async fn run_cli_describe(
    config_path: Option<&str>,
    pod: &str,
    namespace: &str,
) -> Result<i32> {
    let k8s_client = match create_k8s_client(config_path).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("\x1b[31mFailed to connect to cluster: {}\x1b[0m", e);
            return Ok(1);
        }
    };

    match k8s_client.describe_pod(namespace, pod).await {
        Ok(description) => {
            print!("{}", description);
            Ok(0)
        }
        Err(e) => {
            eprintln!("\x1b[31mFailed to describe pod: {}\x1b[0m", e);
            Ok(1)
        }
    }
}

/// Delete a pod
pub async fn run_cli_delete_pod(
    config_path: Option<&str>,
    pod: &str,
    namespace: &str,
) -> Result<i32> {
    let k8s_client = match create_k8s_client(config_path).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("\x1b[31mFailed to connect to cluster: {}\x1b[0m", e);
            return Ok(1);
        }
    };

    println!(
        "Deleting pod \x1b[1m{}\x1b[0m in namespace \x1b[1m{}\x1b[0m...",
        pod, namespace
    );

    match k8s_client.delete_pod(namespace, pod).await {
        Ok(_) => {
            println!("\x1b[32m✓ Pod {} deleted\x1b[0m", pod);
            Ok(0)
        }
        Err(e) => {
            eprintln!("\x1b[31m✗ Failed to delete pod: {}\x1b[0m", e);
            Ok(1)
        }
    }
}

/// Restart a pod (delete and let deployment recreate)
pub async fn run_cli_restart_pod(
    config_path: Option<&str>,
    pod: &str,
    namespace: &str,
) -> Result<i32> {
    let k8s_client = match create_k8s_client(config_path).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("\x1b[31mFailed to connect to cluster: {}\x1b[0m", e);
            return Ok(1);
        }
    };

    println!(
        "Restarting pod \x1b[1m{}\x1b[0m in namespace \x1b[1m{}\x1b[0m (delete and let deployment recreate)...",
        pod, namespace
    );

    match k8s_client.delete_pod(namespace, pod).await {
        Ok(_) => {
            println!(
                "\x1b[32m✓ Pod {} deleted — deployment will recreate it\x1b[0m",
                pod
            );
            Ok(0)
        }
        Err(e) => {
            eprintln!("\x1b[31m✗ Failed to restart pod: {}\x1b[0m", e);
            Ok(1)
        }
    }
}

/// Execute a shell in a pod (interactive, uses kubectl exec)
pub async fn run_cli_exec(
    config_path: Option<&str>,
    pod: &str,
    namespace: &str,
    container: Option<&str>,
    cmd: &str,
) -> Result<i32> {
    // Verify the pod exists first via k8s client
    let k8s_client = match create_k8s_client(config_path).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("\x1b[31mFailed to connect to cluster: {}\x1b[0m", e);
            return Ok(1);
        }
    };

    match k8s_client.get_pod(namespace, pod).await {
        Ok(pod_info) => {
            if pod_info.status != "Running" {
                eprintln!(
                    "\x1b[33m⚠ Pod {} is in {} state\x1b[0m",
                    pod, pod_info.status
                );
            }
        }
        Err(e) => {
            eprintln!("\x1b[31mPod not found: {}\x1b[0m", e);
            return Ok(1);
        }
    }

    // Use kubectl exec for interactive TTY support
    let mut kubectl = kubectl_command(&load_cluster_config(config_path).1)?;
    kubectl.args(["exec", "-it", pod, "-n", namespace]);
    if let Some(c) = container {
        kubectl.args(["-c", c]);
    }
    kubectl.args(["--", cmd]);

    let status = kubectl
        .status()
        .map_err(|e| anyhow::anyhow!("Failed to run kubectl: {}", e))?;

    Ok(status.code().unwrap_or(1))
}

/// Run a tcpdump capture headlessly and write a .pcap file.
///
/// Returns the process exit code. Streams tcpdump status to stderr; the
/// final output path is printed on stdout so it can be piped.
#[allow(clippy::too_many_arguments)]
pub async fn run_cli_capture(
    config_path: Option<&str>,
    pod: Option<&str>,
    namespace: &str,
    container: Option<&str>,
    iface: String,
    filter: Option<&str>,
    duration: Option<&str>,
    max_bytes: Option<&str>,
    out: Option<&str>,
    out_dir: Option<&str>,
    image: Option<&str>,
    open: bool,
) -> Result<i32> {
    use crate::app::AppMessage;
    use crate::capture;

    let (config, cluster_config) = load_cluster_config(config_path);
    let _ = crate::logging::init_logging(&config.logging, &config.infrastructure.cluster_name);

    // Resolve target.
    let target = if let Some(p) = pod {
        capture::CaptureTarget::Pod {
            pod: p.to_string(),
            namespace: namespace.to_string(),
        }
    } else if let Some(c) = container {
        capture::CaptureTarget::Container(c.to_string())
    } else {
        // clap's ArgGroup should prevent this, but guard for misuse.
        eprintln!("\x1b[31mEither --pod or --container is required\x1b[0m");
        return Ok(2);
    };

    // Resolve output path.
    let dir: std::path::PathBuf = out_dir
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| config.capture.output_dir.clone());
    let output_path: std::path::PathBuf = if let Some(o) = out {
        std::path::PathBuf::from(o)
    } else {
        capture::default_output_path(&dir, &target)
    };

    // Optional duration/max_bytes parsing.
    let duration_parsed = match duration.and_then(capture::parse_duration) {
        Some(d) => Some(d),
        None if duration.is_some() => {
            eprintln!("\x1b[31mInvalid --duration value (try '30s', '5m', '1h')\x1b[0m");
            return Ok(2);
        }
        None => None,
    };
    let max_bytes_parsed = match max_bytes.and_then(capture::parse_bytes) {
        Some(b) => Some(b),
        None if max_bytes.is_some() => {
            eprintln!("\x1b[31mInvalid --max-bytes value (try '100M', '1G')\x1b[0m");
            return Ok(2);
        }
        None => None,
    };

    let spec = capture::CaptureSpec {
        target,
        cgroup_root: cluster_config.cgroup_root(),
        output_path: output_path.clone(),
        image: image
            .map(String::from)
            .unwrap_or_else(|| config.capture.image.clone()),
        iface,
        filter: filter.map(String::from),
        duration: duration_parsed,
        max_bytes: max_bytes_parsed,
    };

    // Connect to Docker.
    let docker = match crate::cluster::DockerManager::from_default_socket() {
        Ok(d) => Arc::new(d),
        Err(e) => {
            eprintln!("\x1b[31mFailed to connect to Docker: {}\x1b[0m", e);
            return Ok(1);
        }
    };

    // Drive the capture, listening for events on a local channel.
    let (msg_tx, mut msg_rx) = mpsc::channel::<AppMessage>(100);
    let cancel = tokio_util::sync::CancellationToken::new();

    if let Err(e) = capture::start_capture(spec, docker, msg_tx, cancel.clone()).await {
        eprintln!("\x1b[31mFailed to start capture: {}\x1b[0m", e);
        return Ok(1);
    }

    eprintln!(
        "\x1b[1mCapturing → {}\x1b[0m  (Ctrl-C to stop)",
        output_path.display()
    );

    let cancel_for_signal = cancel.clone();
    let signal_task = tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        cancel_for_signal.cancel();
    });

    let mut final_path: Option<std::path::PathBuf> = None;
    let mut final_bytes: u64 = 0;
    let mut final_packets: Option<u64> = None;
    let mut failure: Option<String> = None;

    while let Some(msg) = msg_rx.recv().await {
        match msg {
            AppMessage::CaptureStatus(line) => {
                eprintln!("\x1b[90m{}\x1b[0m", line);
            }
            AppMessage::CaptureProgress { bytes, packets } => {
                let pkt = packets
                    .map(|p| format!("{} packets", p))
                    .unwrap_or_else(|| "packets: --".to_string());
                eprintln!("  \x1b[36m{} bytes  {}\x1b[0m", bytes, pkt);
            }
            AppMessage::CaptureComplete {
                path,
                bytes,
                packets,
            } => {
                final_path = Some(path);
                final_bytes = bytes;
                final_packets = packets;
                break;
            }
            AppMessage::CaptureFailed(err) => {
                failure = Some(err);
                break;
            }
            _ => {}
        }
    }

    // Cancel the signal listener so it doesn't keep the runtime alive.
    signal_task.abort();

    if let Some(err) = failure {
        eprintln!("\x1b[31mCapture failed: {}\x1b[0m", err);
        return Ok(1);
    }

    let path = final_path.unwrap_or(output_path);
    eprintln!(
        "\x1b[32m✓ Capture saved\x1b[0m  {} ({} bytes{})",
        path.display(),
        final_bytes,
        final_packets
            .map(|p| format!(", {} packets", p))
            .unwrap_or_default()
    );
    println!("{}", path.display());

    if open {
        let tool = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        if let Err(e) = std::process::Command::new(tool).arg(&path).spawn() {
            eprintln!("\x1b[33mWarning: failed to launch {}: {}\x1b[0m", tool, e);
        }
    }

    Ok(0)
}

/// Print an OutputLine to stdout with ANSI colors
fn print_output_line(line: &OutputLine) {
    let timestamp = line.timestamp.format("[%H:%M:%S]");
    let (color_code, reset) = match line.output_type {
        OutputType::Info => ("\x1b[0m", "\x1b[0m"),     // default
        OutputType::Success => ("\x1b[32m", "\x1b[0m"), // green
        OutputType::Error => ("\x1b[31m", "\x1b[0m"),   // red
        OutputType::Warning => ("\x1b[33m", "\x1b[0m"), // yellow
    };
    println!(
        "\x1b[90m{}\x1b[0m {}{}{}",
        timestamp, color_code, line.content, reset
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kubectl_args(kubeconfig: Option<&str>, context: Option<&str>) -> Vec<String> {
        let config = ClusterConfig {
            kubeconfig: kubeconfig.map(String::from),
            context: context.map(String::from),
            ..Default::default()
        };
        kubectl_command(&config)
            .unwrap()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn kubectl_targets_the_configured_cluster() {
        assert_eq!(
            kubectl_args(Some("/tmp/kube.yaml"), Some("alpha")),
            ["--kubeconfig", "/tmp/kube.yaml", "--context", "alpha"]
        );
        // The default file is named too, so $KUBECONFIG cannot redirect it
        let args = kubectl_args(None, Some("alpha"));
        assert!(args[1].ends_with(".kube/config"), "{args:?}");
        assert_eq!(args[2..], ["--context", "alpha"]);
    }

    #[test]
    fn kubectl_picks_its_own_cluster_when_none_is_configured() {
        assert!(kubectl_args(None, None).is_empty());
        assert!(kubectl_args(Some(""), Some("")).is_empty());
    }
}
