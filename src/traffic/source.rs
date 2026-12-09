//! Feeding the service map from a running cluster.
//!
//! Two long-lived execs into the Cilium agent pod: `hubble observe --follow`
//! for flow events, and a loop listing the conntrack table for byte counts.
//! Both stop when the map's consumer goes away.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use k8s_openapi::api::apps::v1::DaemonSet;
use k8s_openapi::api::core::v1::{Pod, Service};
use kube::api::{Api, AttachParams, AttachedProcess, ListParams};
use kube::Client;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader, Lines};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::conntrack::{self, CtEntry, END_MARKER};
use super::graph::{ServiceMap, TrafficGraph};
use super::hubble::{self, Addr, FIELD_MASK};

const NAMESPACE: &str = "kube-system";
const AGENT_SELECTOR: &str = "k8s-app=cilium";
const AGENT_CONTAINER: &str = "cilium-agent";
/// Flows replayed from the agent's ring buffer on connect, so the map has
/// recent history straight away (the buffer holds 1023)
const BACKLOG: &str = "1023";
/// How often the consumer gets a fresh map
const TICK: Duration = Duration::from_secs(1);
const SERVICES_REFRESH: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(5);

/// Lists conntrack (TCP/UDP entries, trimmed to the fields the map reads:
/// protocol, direction, addresses, `Bytes=` and `RevNAT=`)
/// until the exec ends. `cilium-dbg` reads maps from the default bpffs path
/// only, so the cluster's own bpffs is bind-mounted there in a private mount
/// namespace. A full table is tens of thousands of entries, so the pause
/// between listings grows with the table. Errors go to stdout, where the
/// reader logs them.
const CT_SCRIPT: &str = "exec 2>&1
mount --bind \"$1\" /sys/fs/bpf || exit 1
while out=$(cilium-dbg bpf ct list global); do
  printf '%s\\n' \"$out\" | awk '/^(TCP|UDP) /{b=r=0;for(i=6;i<=NF;i++){if($i~/^Bytes=/)b=$i;else if($i~/^RevNAT=/)r=$i};print $1,$2,$3,$4,$5,b,r}'
  echo __k3dev_ct_end__
  n=$(printf '%s\\n' \"$out\" | wc -l)
  sleep $((5 + n / 5000))
done";

/// Runs `"$@"` until it exits or stdin closes. Docker keeps an exec'd
/// process running after its session ends (it holds the output pipe, so
/// writes never fail); stdin is the one thing that closes with the session.
const WATCHED: &str =
    "exec 3<&0; \"$@\" & p=$!; { cat <&3 >/dev/null; kill $p; } >/dev/null 2>&1 & wait $p";

/// An exec session, ended when dropped (cancellation included)
struct Session(AttachedProcess);

impl Drop for Session {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn exec_params(stderr: bool) -> AttachParams {
    AttachParams {
        container: Some(AGENT_CONTAINER.to_string()),
        // Never written: open so that it closes with the session
        stdin: true,
        stdout: true,
        stderr,
        tty: false,
        ..Default::default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceStatus {
    Connecting,
    /// The cluster has no Cilium agent (it was created with another CNI)
    NoCilium,
    /// The agent exists but is not running yet
    WaitingForAgent,
    Streaming,
    /// Failed; retried after a pause
    Error(String),
}

#[derive(Debug, Clone)]
pub enum Update {
    Status(SourceStatus),
    Map(ServiceMap),
}

/// Start streaming. Updates stop when `cancel` fires or the receiver is
/// dropped.
pub fn spawn(
    client: Client,
    bpf_root: String,
    cancel: CancellationToken,
) -> mpsc::Receiver<Update> {
    let (tx, rx) = mpsc::channel(8);
    tokio::spawn(async move {
        tokio::select! {
            _ = cancel.cancelled() => {}
            _ = run(client, bpf_root, tx) => {}
        }
    });
    rx
}

async fn run(client: Client, bpf_root: String, tx: mpsc::Sender<Update>) {
    // Kept across reconnects, so a dropped stream doesn't empty the map
    let mut graph = TrafficGraph::new();
    let mut resume_after: Option<i64> = None;
    let _ = tx.send(Update::Status(SourceStatus::Connecting)).await;
    loop {
        let status = match stream(&client, &bpf_root, &tx, &mut graph, &mut resume_after).await {
            Ok(status) => status,
            Err(e) => {
                tracing::warn!("service map stream: {:#}", e);
                SourceStatus::Error(format!("{:#}", e))
            }
        };
        if tx.is_closed() {
            return;
        }
        let _ = tx.send(Update::Status(status)).await;
        tokio::time::sleep(RETRY).await;
    }
}

/// Cluster time in Unix nanoseconds. The node shares the local Docker host's
/// clock; a node running ahead is followed so fresh flows never look future.
fn now(newest_flow: Option<i64>) -> i64 {
    let local = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
    newest_flow.map_or(local, |f| f.max(local))
}

async fn agent_pod(client: &Client) -> Result<Option<String>> {
    let pods: Api<Pod> = Api::namespaced(client.clone(), NAMESPACE);
    let list = pods
        .list(&ListParams::default().labels(AGENT_SELECTOR))
        .await
        .context("listing Cilium agent pods")?;
    Ok(list
        .items
        .into_iter()
        .find(|p| {
            p.metadata.deletion_timestamp.is_none()
                && p.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Running")
        })
        .and_then(|p| p.metadata.name))
}

async fn services(client: &Client) -> Result<HashMap<Addr, String>> {
    let api: Api<Service> = Api::all(client.clone());
    let list = api
        .list(&ListParams::default())
        .await
        .context("listing services")?;
    let mut out = HashMap::new();
    for svc in list.items {
        let (Some(name), Some(ns)) = (svc.metadata.name, svc.metadata.namespace) else {
            continue;
        };
        let Some(spec) = svc.spec else { continue };
        let ips = spec
            .cluster_ips
            .unwrap_or_default()
            .into_iter()
            .chain(spec.cluster_ip);
        for ip in ips.filter_map(|ip| ip.parse().ok()) {
            for port in spec.ports.iter().flatten() {
                if let Ok(port) = u16::try_from(port.port) {
                    out.insert(Addr { ip, port }, format!("{}.{}", name, ns));
                }
            }
        }
    }
    Ok(out)
}

/// Next line of an optional stream; a missing stream never yields.
async fn next_line<R: AsyncRead + Unpin>(
    lines: &mut Option<Lines<BufReader<R>>>,
) -> Option<String> {
    match lines {
        Some(l) => l.next_line().await.ok().flatten(),
        None => std::future::pending().await,
    }
}

/// Run one connection to the agent. Returns the status to show while waiting
/// to reconnect.
async fn stream(
    client: &Client,
    bpf_root: &str,
    tx: &mpsc::Sender<Update>,
    graph: &mut TrafficGraph,
    resume_after: &mut Option<i64>,
) -> Result<SourceStatus> {
    let Some(pod) = agent_pod(client).await? else {
        let daemonsets: Api<DaemonSet> = Api::namespaced(client.clone(), NAMESPACE);
        let installed = daemonsets
            .get_opt("cilium")
            .await
            .context("looking up the Cilium DaemonSet")?
            .is_some();
        return Ok(if installed {
            SourceStatus::WaitingForAgent
        } else {
            SourceStatus::NoCilium
        });
    };

    match services(client).await {
        Ok(s) => graph.set_services(s),
        Err(e) => tracing::debug!("service map: {:#}", e),
    }

    let pods: Api<Pod> = Api::namespaced(client.clone(), NAMESPACE);

    let observe = [
        "sh",
        "-c",
        WATCHED,
        "sh",
        "hubble",
        "observe",
        "--follow",
        "--last",
        BACKLOG,
        "-o",
        "jsonpb",
        "--field-mask",
        FIELD_MASK,
    ];
    let mut flows_proc = Session(
        pods.exec(&pod, observe, &exec_params(true))
            .await
            .context("starting hubble observe in the Cilium agent")?,
    );
    let Some(flows_out) = flows_proc.0.stdout() else {
        bail!("hubble observe has no output stream");
    };
    let mut flows = BufReader::new(flows_out).lines();
    // The last complaint hubble printed, for the error shown when it exits
    let complaint = Arc::new(Mutex::new(String::new()));
    if let Some(err) = flows_proc.0.stderr() {
        let complaint = Arc::clone(&complaint);
        tokio::spawn(async move {
            let mut lines = BufReader::new(err).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::debug!("hubble observe: {}", line);
                if let Ok(mut last) = complaint.lock() {
                    *last = line;
                }
            }
        });
    }

    let ct_cmd = [
        "unshare", "-m", "sh", "-c", WATCHED, "sh", "sh", "-c", CT_SCRIPT, "sh", bpf_root,
    ];
    // Byte counts are extra: without them the map still has rates and timings
    let mut ct_proc = match pods.exec(&pod, ct_cmd, &exec_params(false)).await {
        Ok(p) => Some(Session(p)),
        Err(e) => {
            tracing::warn!("service map: no conntrack listing: {:#}", e);
            None
        }
    };
    let mut ct = ct_proc
        .as_mut()
        .and_then(|p| p.0.stdout())
        .map(|out| BufReader::new(out).lines());
    let mut ct_batch: Vec<CtEntry> = Vec::new();

    let _ = tx.send(Update::Status(SourceStatus::Streaming)).await;

    // The first map waits a tick, for the backlog to replay
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + TICK, TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut refresh = tokio::time::interval(SERVICES_REFRESH);
    refresh.reset();
    let mut newest: Option<i64> = *resume_after;
    // Flows replayed from the backlog after a reconnect were counted already
    let skip_until = *resume_after;

    let ended = loop {
        tokio::select! {
            line = flows.next_line() => {
                let line = match line {
                    Ok(Some(line)) => line,
                    Ok(None) => break "the flow stream ended".to_string(),
                    Err(e) => break format!("reading flows: {}", e),
                };
                let Some(flow) = hubble::parse_line(&line) else { continue };
                if skip_until.is_some_and(|t| flow.time_ns <= t) {
                    continue;
                }
                newest = Some(newest.map_or(flow.time_ns, |n| n.max(flow.time_ns)));
                graph.ingest(&flow);
            }
            line = next_line(&mut ct) => {
                match line {
                    Some(line) if line == END_MARKER => {
                        graph.apply_conntrack(&ct_batch, now(newest));
                        ct_batch.clear();
                    }
                    Some(line) => match conntrack::parse_line(&line) {
                        Some(entry) => ct_batch.push(entry),
                        None => tracing::debug!("conntrack listing: {}", line),
                    },
                    None => {
                        tracing::warn!("service map: conntrack listing ended");
                        ct = None;
                    }
                }
            }
            _ = tick.tick() => {
                if tx.is_closed() {
                    break String::new();
                }
                // A consumer that falls behind misses maps, not flows
                let _ = tx.try_send(Update::Map(graph.snapshot(now(newest))));
            }
            _ = refresh.tick() => {
                match services(client).await {
                    Ok(s) => graph.set_services(s),
                    Err(e) => tracing::debug!("service map: {:#}", e),
                }
            }
        }
    };

    *resume_after = newest;
    drop(flows_proc);
    drop(ct_proc);
    let complaint = complaint.lock().map(|c| c.clone()).unwrap_or_default();
    Ok(SourceStatus::Error(if complaint.is_empty() {
        ended
    } else {
        format!("{}: {}", ended, complaint)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    fn watched(args: &[&str]) -> std::process::Child {
        Command::new("sh")
            .args(["-c", WATCHED, "sh"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    }

    #[test]
    fn scripts_are_valid_shell() {
        for script in [WATCHED, CT_SCRIPT] {
            let ok = Command::new("sh")
                .args(["-n", "-c", script])
                .status()
                .unwrap();
            assert!(ok.success(), "sh -n rejected: {}", script);
        }
    }

    #[test]
    fn the_command_stops_when_stdin_closes() {
        let mut child = watched(&["sleep", "30"]);
        let started = Instant::now();
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn output_ends_when_the_command_exits_on_its_own() {
        let mut child = watched(&["echo", "done"]);
        // stdin stays open; the reader must still see EOF
        let mut out = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        assert_eq!(out, "done\n");
        child.wait().unwrap();
    }
}
