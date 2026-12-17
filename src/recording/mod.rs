//! Recordings: collect data about a cluster over a time window (resource
//! usage today), report it, and compare two windows. See
//! docs/features/recordings.md.
//!
//! Each recording runs in its own background process (`k3dev record daemon`)
//! that writes to the recording's directory, so the CLI, the TUI and the
//! desktop app all see and control the same recordings, and none of them has
//! to stay open.

pub mod cli;
pub mod intervals;
pub mod recorder;
pub mod report;
pub mod sampler;
pub mod store;
pub mod workloads;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::cluster::ClusterConfig;

pub use report::Report;
pub use store::{Collector, Recording, Status};
use store::{Meta, Target, FORMAT_VERSION};

/// Shortest and longest sampling interval
pub const MIN_INTERVAL: Duration = Duration::from_millis(100);
pub const MAX_INTERVAL: Duration = Duration::from_secs(60);

/// How long `start` waits for the recorder's first sample (it may have to
/// install the agent first)
const START_TIMEOUT: Duration = Duration::from_secs(90);

/// How long `stop` waits for the recorder to write its report
const STOP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct StartOptions {
    pub name: Option<String>,
    /// Stop on its own after this long
    pub duration: Option<Duration>,
    pub interval: Duration,
    pub labels: BTreeMap<String, String>,
    pub collectors: Vec<Collector>,
}

impl Default for StartOptions {
    fn default() -> Self {
        Self {
            name: None,
            duration: None,
            interval: Duration::from_secs(1),
            labels: BTreeMap::new(),
            collectors: vec![Collector::Resources],
        }
    }
}

impl StartOptions {
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            (MIN_INTERVAL..=MAX_INTERVAL).contains(&self.interval),
            "The interval must be between {:?} and {:?}",
            MIN_INTERVAL,
            MAX_INTERVAL
        );
        anyhow::ensure!(
            self.duration.is_none_or(|d| d >= self.interval),
            "The duration must be at least one interval"
        );
        anyhow::ensure!(!self.collectors.is_empty(), "Nothing to collect");
        Ok(())
    }
}

/// What a recording of this cluster measures
pub fn target_for(config: &ClusterConfig) -> Target {
    Target {
        container: config.container_name.clone(),
        cgroup_root: config.cgroup_root(),
        kubeconfig: config.kubeconfig.clone(),
        context: config.context.clone(),
        cpu_limit_millicores: config.limits.cpu_millicores,
        memory_limit_bytes: config.limits.memory_bytes,
    }
}

/// A new recording's meta.json, before it has an id
pub fn new_meta(config: &ClusterConfig, opts: &StartOptions) -> Meta {
    Meta {
        version: FORMAT_VERSION,
        id: String::new(),
        name: opts.name.clone().filter(|n| !n.trim().is_empty()),
        cluster: config.cluster_name.clone(),
        labels: opts.labels.clone(),
        collectors: opts.collectors.clone(),
        interval_ms: opts.interval.as_millis() as u64,
        duration_ms: opts.duration.map(|d| d.as_millis() as u64),
        created_at: chrono::Utc::now(),
        started_at: None,
        ended_at: None,
        host_cpus: None,
        target: target_for(config),
        status: Status::Starting,
        pid: None,
        error: None,
        command: None,
        summary: None,
        notes: Vec::new(),
    }
}

/// Start a recording in a background process, and return once its first
/// sample is in
pub async fn start(config: &ClusterConfig, opts: StartOptions) -> Result<Recording> {
    opts.validate()?;
    let mut recording = Recording::create(new_meta(config, &opts))?;
    let recorder = match spawn_recorder(&recording) {
        Ok(recorder) => recorder,
        Err(e) => {
            recording.meta.status = Status::Failed;
            recording.meta.error = Some(format!("{:#}", e));
            recording.save_meta()?;
            return Err(e);
        }
    };
    let answered = wait_until(
        &mut recording,
        START_TIMEOUT,
        || recorder.exited.load(Ordering::SeqCst),
        |status| status != Status::Starting,
    )
    .await;
    if let Err(e) = answered {
        // Nobody would stop it if it got going later
        signal(recorder.pid, nix::sys::signal::Signal::SIGTERM)?;
        return Err(e);
    }
    check_started(&recording)?;
    Ok(recording)
}

/// Whether the recorder got its first sample, or why not
fn check_started(recording: &Recording) -> Result<()> {
    match recording.status() {
        // A short one can be over already
        Status::Recording | Status::Done => Ok(()),
        Status::Failed => anyhow::bail!(
            "{}",
            recording
                .meta
                .error
                .clone()
                .unwrap_or_else(|| "The recorder failed".to_string())
        ),
        _ => anyhow::bail!(
            "The recorder exited before its first sample; see {}",
            recording.log_path().display()
        ),
    }
}

/// A recorder process started here
struct Recorder {
    pid: u32,
    /// Turns true when it ends
    exited: Arc<AtomicBool>,
}

/// The binary at `exe`, or this process's own when an update replaced the
/// file since it started
fn runnable(exe: PathBuf) -> PathBuf {
    let own = Path::new("/proc/self/exe");
    if !exe.exists() && own.exists() {
        return own.to_path_buf();
    }
    exe
}

/// `k3dev record daemon --dir <dir>` in a session of its own, so it outlives
/// the terminal or window that started it
fn spawn_recorder(recording: &Recording) -> Result<Recorder> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let exe = std::env::current_exe().context("Can't find the k3dev binary")?;
    let log = std::fs::File::create(recording.log_path()).context("Failed to create the log")?;
    let mut command = Command::new(runnable(exe));
    command
        .args(["record", "daemon", "--dir"])
        .arg(&recording.dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    // SAFETY: setsid is async-signal-safe and touches no memory of the parent
    unsafe {
        command.pre_exec(|| {
            nix::unistd::setsid()
                .map(|_| ())
                .map_err(std::io::Error::from)
        });
    }
    let mut child = command.spawn().context("Failed to start the recorder")?;
    // Reap it when it ends, so a long-lived TUI or window leaves no zombie
    // (which would still look alive to `status`)
    let pid = child.id();
    let exited = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&exited);
    std::thread::spawn(move || {
        let _ = child.wait();
        flag.store(true, Ordering::SeqCst);
    });
    Ok(Recorder { pid, exited })
}

/// Re-read the recording until `done(status)` or the recorder is gone
async fn wait_until(
    recording: &mut Recording,
    timeout: Duration,
    gone: impl Fn() -> bool,
    done: impl Fn(Status) -> bool,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let gone = gone();
        recording.reload()?;
        let status = recording.status();
        if done(status) || status == Status::Interrupted || gone {
            return Ok(());
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "The recorder did not answer within {}s; see {}",
                timeout.as_secs(),
                recording.log_path().display()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Stop a running recording and return its final report
pub async fn stop(recording: &Recording) -> Result<Report> {
    let mut recording = recording.clone();
    recording.reload()?;
    if recording.status().is_active() {
        let pid = recording
            .meta
            .pid
            .context("The recorder has not started yet")?;
        signal(pid, nix::sys::signal::Signal::SIGTERM)?;
        wait_until(
            &mut recording,
            STOP_TIMEOUT,
            || false,
            |status| !status.is_active(),
        )
        .await?;
    }
    recording.report()
}

fn signal(pid: u32, signal: nix::sys::signal::Signal) -> Result<()> {
    use nix::errno::Errno;
    use nix::unistd::Pid;
    let pid = i32::try_from(pid).context("Bad pid")?;
    match nix::sys::signal::kill(Pid::from_raw(pid), signal) {
        Ok(()) | Err(Errno::ESRCH) => Ok(()),
        Err(e) => Err(e).context("Failed to signal the recorder"),
    }
}

/// Running recordings of a cluster
pub fn active(cluster: &str) -> Vec<Recording> {
    store::list(Some(cluster))
        .into_iter()
        .filter(|r| r.status().is_active())
        .collect()
}

/// The recording a bare `stop` means: the only one running
pub fn pick_running(running: Vec<Recording>) -> Result<Recording> {
    match running.len() {
        0 => anyhow::bail!("No recording is running"),
        1 => Ok(running
            .into_iter()
            .next()
            .context("No recording is running")?),
        _ => {
            let ids: Vec<&str> = running.iter().map(|r| r.meta.id.as_str()).collect();
            anyhow::bail!(
                "Several recordings are running; name one: {}",
                ids.join(", ")
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::store::tests::{meta, temp_root};

    #[test]
    fn stop_target_errors() {
        let err = pick_running(Vec::new()).unwrap_err().to_string();
        assert!(err.contains("No recording is running"), "{err}");

        let root = temp_root("pick");
        let a = Recording::create_in(&root, meta(Some("a"))).unwrap();
        let b = Recording::create_in(&root, meta(Some("b"))).unwrap();
        assert_eq!(pick_running(vec![a.clone()]).unwrap().meta.id, a.meta.id);
        let err = pick_running(vec![a.clone(), b.clone()])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&a.meta.id) && err.contains(&b.meta.id),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_recording_that_already_finished_did_start() {
        let root = temp_root("started");
        let with = |status| {
            let mut m = meta(Some("a"));
            m.status = status;
            m.error = Some("no cluster".to_string());
            Recording::create_in(&root, m).unwrap()
        };
        assert!(check_started(&with(Status::Done)).is_ok());
        let err = check_started(&with(Status::Failed)).unwrap_err();
        assert_eq!(err.to_string(), "no cluster");
        assert!(check_started(&with(Status::Interrupted)).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_replaced_binary_still_starts_recorders() {
        let here = std::env::current_exe().unwrap();
        assert_eq!(runnable(here.clone()), here);
        let replaced = std::path::PathBuf::from("/usr/bin/k3dev (deleted)");
        assert_eq!(
            runnable(replaced),
            std::path::PathBuf::from("/proc/self/exe")
        );
    }

    #[test]
    fn options_are_checked() {
        let mut opts = StartOptions {
            interval: Duration::from_millis(10),
            ..StartOptions::default()
        };
        assert!(opts.validate().is_err());
        opts.interval = Duration::from_secs(1);
        opts.duration = Some(Duration::from_millis(500));
        assert!(opts.validate().is_err());
        opts.duration = Some(Duration::from_secs(30));
        assert!(opts.validate().is_ok());
    }
}
