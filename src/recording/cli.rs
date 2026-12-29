//! `k3dev record …`: recordings for scripts and agents. Every command takes
//! `--json`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use super::report::{self, Report};
use super::store::{self, CommandInfo, Recording};
use super::{Collector, StartOptions};
use crate::cluster::ClusterConfig;

#[derive(Debug, Subcommand)]
pub enum RecordCommand {
    /// Start a recording in the background; prints its id once the first
    /// sample is in
    Start(StartArgs),
    /// Stop a recording (the running one when only one runs) and print its
    /// report
    Stop {
        /// Id, or name of the latest recording with it
        rec: Option<String>,
    },
    /// Record exactly while a command runs; exits with its exit code
    Run {
        #[command(flatten)]
        opts: StartArgs,
        /// The command, after `--`
        #[arg(last = true, required = true, value_name = "CMD")]
        command: Vec<String>,
    },
    /// The report so far of a running recording
    Status {
        /// Id, or name of the latest recording with it
        rec: Option<String>,
    },
    /// Recordings of this cluster
    List {
        /// Every cluster's
        #[arg(long)]
        all: bool,
    },
    /// A recording's report
    Show {
        /// Id, or name of the latest recording with it
        rec: String,
    },
    /// Two recordings side by side, with the change
    Compare {
        /// The recording to compare against (before)
        base: String,
        /// The recording to compare (after)
        other: String,
    },
    /// Delete recordings
    Delete {
        #[arg(required = true)]
        recs: Vec<String>,
    },
    /// The background recorder `start` runs
    #[command(hide = true)]
    Daemon {
        #[arg(long)]
        dir: PathBuf,
    },
}

#[derive(Debug, Args)]
pub struct StartArgs {
    /// Label, e.g. `before`, `after`, `cache-on`
    #[arg(long)]
    name: Option<String>,
    /// Stop on its own after this long (`30s`, `5m`)
    #[arg(long)]
    duration: Option<String>,
    /// Sampling interval for the time series; totals don't depend on it
    #[arg(long, default_value = "1s")]
    interval: String,
    /// Free-form metadata (commit, branch, load profile…)
    #[arg(long = "label", value_name = "KEY=VALUE")]
    labels: Vec<String>,
    /// What to collect, comma-separated
    #[arg(long, value_delimiter = ',', default_value = "resources")]
    collect: Vec<String>,
}

impl StartArgs {
    fn options(&self) -> Result<StartOptions> {
        let duration = |s: &str| {
            crate::capture::parse_duration(s)
                .with_context(|| format!("Bad duration '{}' (use 500ms, 30s, 5m, 1h)", s))
        };
        let mut labels = BTreeMap::new();
        for label in &self.labels {
            let (key, value) = label
                .split_once('=')
                .with_context(|| format!("Bad label '{}' (use KEY=VALUE)", label))?;
            labels.insert(key.trim().to_string(), value.trim().to_string());
        }
        let collectors = self
            .collect
            .iter()
            .map(|name| {
                Collector::parse(name).with_context(|| {
                    let known: Vec<&str> = Collector::ALL.iter().map(|c| c.name()).collect();
                    format!("Unknown collector '{}' (known: {})", name, known.join(", "))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let opts = StartOptions {
            name: self.name.clone(),
            duration: self.duration.as_deref().map(duration).transpose()?,
            interval: duration(&self.interval)?,
            labels,
            collectors,
        };
        opts.validate()?;
        Ok(opts)
    }
}

/// Run a `record` command; the process's exit code
pub async fn run(cmd: &RecordCommand, json: bool, config_path: Option<&str>) -> Result<i32> {
    if let RecordCommand::Daemon { dir } = cmd {
        return super::recorder::run_daemon(dir).await;
    }
    match execute(cmd, json, config_path).await {
        Ok(code) => Ok(code),
        Err(e) => {
            eprintln!("\x1b[31m{:#}\x1b[0m", e);
            Ok(1)
        }
    }
}

async fn execute(cmd: &RecordCommand, json: bool, config_path: Option<&str>) -> Result<i32> {
    let (_, config) = crate::cli::load_cluster_config(config_path)?;
    let cluster = config.cluster_name.as_str();
    match cmd {
        RecordCommand::Start(args) => {
            let rec = super::start(&config, args.options()?).await?;
            if json {
                print_json(&listed(&rec))?;
            } else {
                println!("{}", rec.meta.id);
                eprintln!("Recording {} (`k3dev record stop` ends it)", rec.label());
            }
        }
        RecordCommand::Stop { rec } => {
            let rec = match rec {
                Some(reference) => store::resolve(cluster, reference)?,
                None => super::pick_running(super::active(cluster))?,
            };
            anyhow::ensure!(
                rec.status().is_active(),
                "Recording {} is not running ({})",
                rec.meta.id,
                rec.status().as_str()
            );
            print_report(&super::stop(&rec).await?, json)?;
        }
        RecordCommand::Run { opts, command } => {
            return record_command(&config, opts.options()?, command, json).await;
        }
        RecordCommand::Status { rec } => {
            let rec = match rec {
                Some(reference) => store::resolve(cluster, reference)?,
                None => super::pick_running(super::active(cluster))?,
            };
            print_report(&rec.report()?, json)?;
        }
        RecordCommand::List { all } => {
            let recs = store::list((!all).then_some(cluster));
            if json {
                print_json(&recs.iter().map(listed).collect::<Vec<_>>())?;
            } else {
                print_list(&recs, *all);
            }
        }
        RecordCommand::Show { rec } => {
            print_report(&store::resolve(cluster, rec)?.report()?, json)?;
        }
        RecordCommand::Compare { base, other } => {
            let base = store::resolve(cluster, base)?.report()?;
            let other = store::resolve(cluster, other)?.report()?;
            let comparison = report::compare(&base, &other);
            if json {
                print_json(&comparison)?;
            } else {
                println!("{}", report::render_comparison(&comparison).join("\n"));
            }
        }
        RecordCommand::Delete { recs } => {
            // Resolve all first, so a typo deletes nothing
            let recs = recs
                .iter()
                .map(|r| store::resolve(cluster, r))
                .collect::<Result<Vec<_>>>()?;
            let mut deleted = Vec::new();
            for rec in &recs {
                store::delete(rec)?;
                deleted.push(rec.meta.id.clone());
            }
            if json {
                print_json(&serde_json::json!({ "deleted": deleted }))?;
            } else {
                for id in deleted {
                    println!("Deleted {}", id);
                }
            }
        }
        RecordCommand::Daemon { .. } => unreachable!("handled by run"),
    }
    Ok(0)
}

/// `record run`: open the window, run the command, close the window the
/// moment it exits
async fn record_command(
    config: &ClusterConfig,
    opts: StartOptions,
    command: &[String],
    json: bool,
) -> Result<i32> {
    let mut meta = super::new_meta(config, &opts);
    meta.command = Some(CommandInfo {
        argv: command.to_vec(),
        exit_code: None,
    });
    let mut rec = Recording::create(meta)?;

    let cancel = CancellationToken::new();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let stop = cancel.clone();
    let recorder = tokio::spawn(async move {
        let result = super::recorder::record(&mut rec, stop, Some(ready_tx)).await;
        (rec, result)
    });
    match ready_rx.await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => anyhow::bail!("{}", e),
        Err(_) => anyhow::bail!("The recorder stopped before its first sample"),
    }

    // Ctrl-C reaches the command too; this process stays to close the window
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .context("Failed to listen for SIGINT")?;
    // `record stop` on this recording ends the window; the command goes on
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("Failed to listen for SIGTERM")?;
    let spawned = tokio::process::Command::new(&command[0])
        .args(&command[1..])
        .spawn()
        .with_context(|| format!("Failed to run {}", command[0]));
    let exit_code = match spawned {
        Ok(mut child) => loop {
            tokio::select! {
                status = child.wait() => {
                    let status = status.context("Failed to wait for the command")?;
                    break exit_code_of(status);
                }
                _ = interrupt.recv() => {}
                _ = terminate.recv() => cancel.cancel(),
            }
        },
        Err(e) => {
            cancel.cancel();
            // Nothing was measured, and the name may have a good run already
            if let Ok((rec, _)) = recorder.await {
                store::delete(&rec)?;
            }
            return Err(e);
        }
    };
    cancel.cancel();

    let (mut rec, result) = recorder.await.context("The recorder crashed")?;
    let report = close_command(&mut rec, result, exit_code)?;
    if json {
        // One line, after whatever the command printed
        println!("{}", serde_json::to_string(&report)?);
    } else {
        eprintln!();
        println!("{}", report::render_report(&report).join("\n"));
    }
    Ok(exit_code)
}

/// Save the command's exit code with the recording and return its report:
/// what it got until then when the recorder failed under the command
fn close_command(rec: &mut Recording, result: Result<Report>, exit_code: i32) -> Result<Report> {
    let mut report = match result {
        Ok(report) => report,
        Err(e) => {
            eprintln!("The recording ended early: {:#}", e);
            // The last report it wrote can be one from while it ran
            let mut report = rec.report()?;
            report.status = rec.meta.status;
            report.error = rec.meta.error.clone();
            report
        }
    };
    if let Some(command) = &mut rec.meta.command {
        command.exit_code = Some(exit_code);
    }
    report.command = rec.meta.command.clone();
    if let Err(e) = rec.save_meta().and_then(|()| rec.save_report(&report)) {
        eprintln!("Failed to save the recording: {:#}", e);
    }
    Ok(report)
}

/// The shell's convention: the code, or 128 + the signal that ended it
fn exit_code_of(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .or_else(|| status.signal().map(|s| 128 + s))
        .unwrap_or(1)
}

/// A recording as `list --json` and `start --json` show it
#[derive(Serialize)]
struct Listed<'a> {
    id: &'a str,
    name: Option<&'a str>,
    cluster: &'a str,
    status: store::Status,
    labels: &'a BTreeMap<String, String>,
    collectors: &'a [Collector],
    created_at: chrono::DateTime<chrono::Utc>,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    ended_at: Option<chrono::DateTime<chrono::Utc>>,
    summary: Option<&'a store::Headline>,
    error: Option<&'a str>,
    dir: String,
}

fn listed(rec: &Recording) -> Listed<'_> {
    Listed {
        id: &rec.meta.id,
        name: rec.meta.name.as_deref(),
        cluster: &rec.meta.cluster,
        status: rec.status(),
        labels: &rec.meta.labels,
        collectors: &rec.meta.collectors,
        created_at: rec.meta.created_at,
        started_at: rec.meta.started_at,
        ended_at: rec.meta.ended_at,
        summary: rec.meta.summary.as_ref(),
        error: rec.meta.error.as_deref(),
        dir: rec.dir.display().to_string(),
    }
}

fn print_list(recs: &[Recording], all: bool) {
    if recs.is_empty() {
        println!("No recordings yet (`k3dev record start --name NAME` makes one)");
        return;
    }
    let cluster = |r: &Recording| {
        if all {
            format!("{:<14} ", r.meta.cluster)
        } else {
            String::new()
        }
    };
    println!(
        "{}{:<32} {:<12} {:<19} {:>9} {:>8} {:>9}",
        if all {
            format!("{:<14} ", "CLUSTER")
        } else {
            String::new()
        },
        "ID",
        "STATUS",
        "STARTED",
        "DURATION",
        "CPU AVG",
        "MEM MAX"
    );
    for r in recs {
        let started = r
            .meta
            .started_at
            .unwrap_or(r.meta.created_at)
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M:%S");
        let (duration, cpu, mem) = match &r.meta.summary {
            Some(h) => (
                report::fmt_duration(h.duration_secs),
                report::fmt_cores(h.cpu_avg),
                report::fmt_bytes(h.mem_max as f64),
            ),
            None => ("—".into(), "—".into(), "—".into()),
        };
        println!(
            "{}{:<32} {:<12} {:<19} {:>9} {:>8} {:>9}",
            cluster(r),
            r.meta.id,
            r.status().as_str(),
            started,
            duration,
            cpu,
            mem
        );
    }
}

fn print_report(report: &Report, json: bool) -> Result<()> {
    if json {
        print_json(report)
    } else {
        println!("{}", report::render_report(report).join("\n"));
        Ok(())
    }
}

fn print_json(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::store::tests::{meta, temp_root};
    use crate::recording::Status;

    #[test]
    fn the_commands_exit_code_survives_a_failed_recording() {
        let root = temp_root("exit-code");
        let mut m = meta(Some("after"));
        m.status = Status::Failed;
        m.error = Some("The agent exited".to_string());
        m.command = Some(CommandInfo {
            argv: vec!["load".to_string()],
            exit_code: None,
        });
        let mut rec = Recording::create_in(&root, m).unwrap();
        let report = close_command(&mut rec, Err(anyhow::anyhow!("The agent exited")), 7).unwrap();
        assert_eq!(report.status, Status::Failed);
        assert_eq!(report.command.and_then(|c| c.exit_code), Some(7));
        rec.reload().unwrap();
        assert_eq!(rec.meta.command.clone().and_then(|c| c.exit_code), Some(7));

        // The recorder couldn't write its last report, and still can't
        let mut live = rec.meta.clone();
        live.status = Status::Recording;
        rec.save_report(&report::build(&live, &[])).unwrap();
        let failed = || Err(anyhow::anyhow!("No space left"));
        let report = close_command(&mut rec, failed(), 7).unwrap();
        assert_eq!(report.status, Status::Failed);
        assert_eq!(report.error.as_deref(), Some("The agent exited"));
        std::fs::remove_dir_all(&root).unwrap();
        let report = close_command(&mut rec, failed(), 7).unwrap();
        assert_eq!(report.command.and_then(|c| c.exit_code), Some(7));
    }
}
