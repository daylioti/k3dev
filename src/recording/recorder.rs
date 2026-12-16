//! The recorder: samples the cluster through the agent until stopped,
//! appends each interval to samples.jsonl and keeps report.json current.
//! Runs in `k3dev record daemon` and in-process under `k3dev record run`.

use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::intervals::{interval, Interval};
use super::report::{self, Report};
use super::sampler::{AgentStream, Sample};
use super::store::{Recording, Status};
use super::workloads::Owners;
use crate::cluster::DockerManager;
use crate::k8s::K8sClient;

/// How often report.json is rewritten while recording
const REPORT_EVERY: Duration = Duration::from_secs(2);

/// Time between two reports when building one takes this long: a long
/// recording's reports slow down rather than take over its recorder
fn report_every(build: Duration) -> Duration {
    REPORT_EVERY.max(build * 20)
}

/// Least time between two lookups for pods the last pod list didn't have
const OWNERS_EVERY: Duration = Duration::from_secs(3);

/// Longest wait for a pod list; sampling waits meanwhile
const OWNERS_TIMEOUT: Duration = Duration::from_secs(5);

/// Longest wait for Docker to name the containers before the window opens
const NAMES_TIMEOUT: Duration = Duration::from_secs(30);

/// When to list pods again for owners: at once for a pod not asked about
/// yet (its cgroup only exists once the API has it), and for pods the last
/// list still didn't have, at most every OWNERS_EVERY
#[derive(Default)]
struct Lookups {
    asked: std::collections::HashSet<(String, String)>,
    at: Option<Instant>,
}

impl Lookups {
    /// Whether to list pods now, given the pods whose owner isn't known
    fn due(&mut self, unknown: &[(String, String)], now: Instant) -> bool {
        if unknown.is_empty() {
            return false;
        }
        let fresh = unknown.iter().any(|pod| !self.asked.contains(pod));
        let retry = self
            .at
            .is_none_or(|at| now.duration_since(at) >= OWNERS_EVERY);
        if fresh || retry {
            self.asked.extend(unknown.iter().cloned());
            self.at = Some(now);
        }
        fresh || retry
    }
}

/// Record until `cancel` fires, the recording's duration is up or the
/// cluster goes away; return the final report. `ready` hears once the first
/// sample is in, or why there won't be one.
///
/// The recording's meta.json follows along: `recording` from the first
/// sample, then `done` or `failed` with the reason.
pub async fn record(
    rec: &mut Recording,
    cancel: CancellationToken,
    ready: Option<oneshot::Sender<Result<(), String>>>,
) -> Result<Report> {
    // Held until this returns: readers tell a live recorder by it
    let _lock = rec.hold_lock()?;
    rec.meta.pid = Some(std::process::id());
    rec.save_meta()?;

    let opened = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(anyhow::anyhow!("Stopped before its first sample")),
        opened = open(rec) => opened,
    };
    let opened = match opened {
        Ok(opened) => opened,
        Err(e) => {
            let msg = format!("{:#}", e);
            rec.meta.status = Status::Failed;
            rec.meta.error = Some(msg.clone());
            rec.meta.pid = None;
            rec.save_meta()?;
            let report = report::build(&rec.meta, &[]);
            rec.save_report(&report)?;
            if let Some(ready) = ready {
                let _ = ready.send(Err(msg));
            }
            return Err(e);
        }
    };
    let (mut stream, client, mut owners, first) = opened;

    rec.meta.status = Status::Recording;
    rec.meta.started_at = timestamp(first.ts);
    rec.save_meta()?;
    if let Some(ready) = ready {
        let _ = ready.send(Ok(()));
    }

    let mut samples = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(rec.samples_path())
        .context("Failed to open samples.jsonl")?;
    let mut intervals: Vec<Interval> = Vec::new();
    let mut prev = first;
    let start_ts = prev.ts;
    let mut lookups = Lookups::default();
    let mut next_report = Instant::now() + REPORT_EVERY;
    let deadline = rec
        .meta
        .duration_ms
        .map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));

    let outcome: Result<()> = async {
        let mut closing = false;
        loop {
            let mut sample = tokio::select! {
                _ = cancel.cancelled(), if !closing => {
                    closing = true;
                    stream.request().await?;
                    continue;
                }
                _ = sleep_until(deadline), if !closing => {
                    closing = true;
                    stream.request().await?;
                    continue;
                }
                sample = stream.next() => sample?,
            };

            sample.keep_network_of(&prev);

            // New pods: find out what owns them before their first interval
            let unknown: Vec<(String, String)> = sample
                .pods
                .iter()
                .filter(|p| !owners.knows(&p.ns, &p.pod))
                .map(|p| (p.ns.clone(), p.pod.clone()))
                .collect();
            if let Some(client) = &client {
                if lookups.due(&unknown, Instant::now()) {
                    if let Some(newer) = list_owners(client).await {
                        owners.add(newer);
                    }
                }
            }

            // Samples from before the stop may still be on their way
            let last = closing && sample.rq;
            if let Some(iv) = interval(&prev, &sample, start_ts, &owners) {
                let mut line = serde_json::to_string(&iv)?;
                line.push('\n');
                samples
                    .write_all(line.as_bytes())
                    .context("Failed to write samples.jsonl")?;
                intervals.push(iv);
                prev = sample;
            }
            if last {
                return Ok(());
            }
            let started = Instant::now();
            if !closing && started >= next_report {
                rec.meta.ended_at = timestamp(prev.ts);
                let report = report::build(&rec.meta, &intervals);
                rec.meta.summary = report.headline();
                rec.save_report(&report)?;
                rec.save_meta()?;
                next_report = Instant::now() + report_every(started.elapsed());
            }
        }
    }
    .await;

    rec.meta.ended_at = timestamp(prev.ts);
    rec.meta.pid = None;
    match &outcome {
        Ok(()) => rec.meta.status = Status::Done,
        Err(e) => {
            rec.meta.status = Status::Failed;
            rec.meta.error = Some(format!("{:#}", e));
        }
    }
    let report = report::build(&rec.meta, &intervals);
    rec.meta.summary = report.headline();
    rec.save_report(&report)?;
    rec.save_meta()?;
    outcome.map(|()| report)
}

/// Everything a recording needs before its window opens: the agent stream,
/// the Kubernetes client, the pods' owners and the opening sample
async fn open(rec: &mut Recording) -> Result<(AgentStream, Option<K8sClient>, Owners, Sample)> {
    let target = rec.meta.target.clone();
    let docker = DockerManager::from_default_socket()?;
    anyhow::ensure!(
        docker.container_running(&target.container).await,
        "Cluster {} is not running",
        rec.meta.cluster
    );
    crate::cluster::ensure_agent(&docker, &target.container).await?;
    rec.meta.host_cpus = Some(docker.daemon_cpus().await);
    if !docker
        .container_in_cgroup_root(&target.container, &target.cgroup_root)
        .await
    {
        rec.meta.notes.push(
            "The cluster's container was created by an older k3dev, outside the cluster's cgroup: \
             the Cluster and System numbers leave out k3s itself. `k3dev destroy`, then \
             `k3dev start`, recreates it."
                .to_string(),
        );
    }

    // Without the API, pods still report, each as its own workload
    let client = match K8sClient::new(target.kubeconfig.as_deref(), target.context.as_deref()).await
    {
        Ok(client) => Some(client),
        Err(e) => {
            eprintln!("No Kubernetes API, pods won't group by workload: {:#}", e);
            None
        }
    };
    let owners = match &client {
        Some(client) => list_owners(client).await.unwrap_or_default(),
        None => Owners::default(),
    };

    let interval = Duration::from_millis(rec.meta.interval_ms);
    let mut stream =
        AgentStream::start(&docker, &target.container, &target.cgroup_root, interval).await?;
    let opened_at = Instant::now();
    let first = loop {
        let sample = stream.next().await?;
        // Containers without names here would look new in the next sample
        if !sample.nl {
            break sample;
        }
        anyhow::ensure!(
            opened_at.elapsed() < NAMES_TIMEOUT,
            "Docker isn't answering the agent, so there are no container names"
        );
    };
    anyhow::ensure!(
        first.root.cpu > 0 || first.root.mem > 0,
        "The cluster's cgroup ({}) was not found; restart the cluster with this version of k3dev",
        target.cgroup_root
    );
    Ok((stream, client, owners, first))
}

/// Every pod's owner; None, with the reason in the log, when the API
/// doesn't answer in time
async fn list_owners(client: &K8sClient) -> Option<Owners> {
    match tokio::time::timeout(OWNERS_TIMEOUT, Owners::load(client)).await {
        Ok(Ok(owners)) => Some(owners),
        Ok(Err(e)) => {
            eprintln!("Failed to list pods for their owners: {:#}", e);
            None
        }
        Err(_) => {
            eprintln!("Listing pods for their owners timed out");
            None
        }
    }
}

async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

fn timestamp(ts_us: u64) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp_micros(i64::try_from(ts_us).ok()?)
}

/// `k3dev record daemon`: record the recording in `dir` until SIGTERM or
/// SIGINT. The exit code is 0 when it ends `done`.
pub async fn run_daemon(dir: &Path) -> Result<i32> {
    use tokio::signal::unix::{signal, SignalKind};

    let mut rec = Recording::load(dir)?;
    let cancel = CancellationToken::new();
    let mut term = signal(SignalKind::terminate()).context("Failed to listen for SIGTERM")?;
    let mut int = signal(SignalKind::interrupt()).context("Failed to listen for SIGINT")?;
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
        stop.cancel();
    });

    match record(&mut rec, cancel, None).await {
        Ok(_) => Ok(0),
        Err(e) => {
            eprintln!("Recording {} failed: {:#}", rec.meta.id, e);
            Ok(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::store::tests::{meta, temp_root};

    #[tokio::test]
    async fn a_recording_stopped_while_it_opens_fails() {
        let root = temp_root("stop-early");
        let mut rec = Recording::create_in(&root, meta(Some("a"))).unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(record(&mut rec, cancel, None).await.is_err());
        rec.reload().unwrap();
        assert_eq!(rec.status(), Status::Failed);
        assert!(rec.meta.started_at.is_none());
        let error = rec.meta.error.clone().unwrap();
        assert!(error.contains("before its first sample"), "{error}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reports_take_a_small_share_of_the_recorders_time() {
        let ms = Duration::from_millis;
        assert_eq!(report_every(ms(1)), REPORT_EVERY);
        assert_eq!(report_every(ms(500)), ms(10_000));
    }

    #[test]
    fn owners_are_looked_up_at_once_for_each_new_pod() {
        let t0 = Instant::now();
        let secs = |n| t0 + Duration::from_secs(n);
        let pod = |name: &str| vec![("shop".to_string(), name.to_string())];
        let mut l = Lookups::default();
        assert!(!l.due(&[], t0));
        // A pod right after the window opens
        assert!(l.due(&pod("api-1"), t0));
        // The list didn't have it: not again right away
        assert!(!l.due(&pod("api-1"), secs(1)));
        // Another new pod of a rollout: at once
        assert!(l.due(&pod("api-2"), secs(1)));
        assert!(!l.due(&pod("api-2"), secs(2)));
        // Still unknown a while later: try again
        assert!(l.due(&pod("api-2"), secs(1) + OWNERS_EVERY));
    }
}
