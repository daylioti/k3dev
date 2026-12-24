//! Feeding the service map from a running cluster.
//!
//! `k3dev-net watch` runs in the server container for as long as the map is
//! open and prints a sample a second. It names pods; the Kubernetes API says
//! which workload owns each and what the Service addresses are called.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
use futures_util::StreamExt;
use k8s_openapi::api::core::v1::{Pod, Service};
use kube::api::{Api, ListParams};
use kube::Client;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::graph::{Names, ServiceMap, TrafficGraph};
use super::watch::{self, Addr, End, Sample};
use crate::cluster::k3s::ensure_net;
use crate::cluster::{ClusterConfig, DockerManager};
use crate::recording::workloads::owner_of;

const RETRY: Duration = Duration::from_secs(5);
/// A sample comes every second; silence this long means the watcher is stuck
const STALL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceStatus {
    Connecting,
    /// The cluster was created by a k3dev that used another pod network
    OtherNetwork,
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
    config: Arc<ClusterConfig>,
    cancel: CancellationToken,
) -> mpsc::Receiver<Update> {
    let (tx, rx) = mpsc::channel(8);
    tokio::spawn(async move {
        tokio::select! {
            _ = cancel.cancelled() => {}
            _ = tx.closed() => {}
            _ = run(client, config, tx.clone()) => {}
        }
    });
    rx
}

async fn run(client: Client, config: Arc<ClusterConfig>, tx: mpsc::Sender<Update>) {
    // Kept across reconnects, so a dropped stream doesn't empty the map
    let mut graph = TrafficGraph::new();
    let mut names = Lookup::new(client);
    let _ = tx.send(Update::Status(SourceStatus::Connecting)).await;
    loop {
        let status = match stream(&config, &tx, &mut graph, &mut names).await {
            Ok(status) => status,
            Err(e) => {
                tracing::warn!("service map stream: {:#}", e);
                SourceStatus::Error(format!("{:#}", e))
            }
        };
        if tx.send(Update::Status(status)).await.is_err() {
            return;
        }
        tokio::time::sleep(RETRY).await;
    }
}

/// Names from the Kubernetes API, fetched again whenever a sample mentions
/// something new. Each unknown is asked about once, unless the listing
/// failed: an address that is no Service stays unknown.
struct Lookup {
    client: Client,
    names: Names,
    asked_pods: HashSet<(String, String)>,
    asked_addrs: HashSet<Addr>,
}

impl Lookup {
    fn new(client: Client) -> Self {
        Self {
            client,
            names: Names::default(),
            asked_pods: HashSet::new(),
            asked_addrs: HashSet::new(),
        }
    }

    async fn learn(&mut self, sample: &Sample) {
        let (mut new_pod, mut new_addr) = (false, false);
        for pair in &sample.pairs {
            for end in [&pair.from, &pair.to] {
                if let End::Pod { namespace, name } = end {
                    new_pod |= self.asked_pods.insert((namespace.clone(), name.clone()));
                }
            }
            let to = match pair.to {
                End::Ip(ip) => Some(Addr {
                    ip,
                    port: pair.port,
                }),
                _ => None,
            };
            for addr in pair.dialled.iter().copied().chain(to) {
                new_addr |= self.asked_addrs.insert(addr);
            }
        }
        let (pods, services) = tokio::join!(
            async {
                match new_pod {
                    true => self.owners().await,
                    false => Ok(None),
                }
            },
            async {
                match new_addr {
                    true => self.services().await,
                    false => Ok(None),
                }
            }
        );
        match pods {
            // Deleted pods keep their owner: their last traffic still counts
            Ok(Some(owners)) => self.names.owners.extend(owners),
            Ok(None) => {}
            Err(e) => {
                tracing::debug!("service map: listing pods: {}", e);
                self.asked_pods.clear();
            }
        }
        match services {
            Ok(Some(services)) => self.names.services = services,
            Ok(None) => {}
            Err(e) => {
                tracing::debug!("service map: listing services: {}", e);
                self.asked_addrs.clear();
            }
        }
    }

    async fn owners(&self) -> kube::Result<Option<Vec<((String, String), (String, String))>>> {
        let api: Api<Pod> = Api::all(self.client.clone());
        let pods = api.list(&ListParams::default()).await?;
        let owners = pods.items.iter().filter_map(|pod| {
            let meta = &pod.metadata;
            Some(((meta.namespace.clone()?, meta.name.clone()?), owner_of(pod)))
        });
        Ok(Some(owners.collect()))
    }

    async fn services(&self) -> kube::Result<Option<std::collections::HashMap<Addr, String>>> {
        let api: Api<Service> = Api::all(self.client.clone());
        let list = api.list(&ListParams::default()).await?;
        let mut out = std::collections::HashMap::new();
        for svc in list.items {
            let (Some(name), Some(ns), Some(spec)) =
                (svc.metadata.name, svc.metadata.namespace, svc.spec)
            else {
                continue;
            };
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
        Ok(Some(out))
    }
}

/// Run one watcher until it ends. Returns the status to show while waiting
/// to start the next.
async fn stream(
    config: &ClusterConfig,
    tx: &mpsc::Sender<Update>,
    graph: &mut TrafficGraph,
    names: &mut Lookup,
) -> Result<SourceStatus> {
    let docker = DockerManager::from_default_socket()?;
    let container = &config.container_name;
    let conflist = crate::cluster::network::CONFLIST;
    if !docker
        .exec_status(container, &["test", "-f", conflist])
        .await?
    {
        return Ok(SourceStatus::OtherNetwork);
    }
    ensure_net(&docker, container).await?;

    let pods = config.pod_cidr();
    let exec = docker
        .client
        .create_exec(
            container,
            CreateExecOptions {
                cmd: Some(vec!["/usr/local/bin/k3dev-net", "watch", &pods]),
                attach_stdin: Some(true),
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                ..Default::default()
            },
        )
        .await
        .context("Failed to start the traffic watcher")?;
    let started = docker
        .client
        .start_exec(&exec.id, Some(StartExecOptions::default()))
        .await
        .context("Failed to start the traffic watcher")?;
    let StartExecResults::Attached { mut output, input } = started else {
        bail!("The traffic watcher did not attach");
    };
    // Open for as long as this reads: the watcher exits once its stdin closes
    let _input = input;

    graph.restart();
    let mut streaming = false;
    let mut buf = Vec::new();
    let mut complaint = String::new();
    loop {
        let chunk = match tokio::time::timeout(STALL, output.next()).await {
            Err(_) => bail!("The traffic watcher stopped sending samples"),
            Ok(None) if complaint.is_empty() => bail!("The traffic watcher exited"),
            Ok(None) => bail!("The traffic watcher exited: {}", complaint.trim()),
            Ok(Some(chunk)) => chunk.context("The traffic watcher's stream failed")?,
        };
        match chunk {
            LogOutput::StdErr { message } => {
                complaint = String::from_utf8_lossy(&message).into_owned();
                continue;
            }
            chunk => buf.extend_from_slice(&chunk.into_bytes()),
        }
        while let Some(end) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=end).collect();
            let sample = watch::parse(&String::from_utf8_lossy(&line))?;
            if sample.lost > 0 {
                tracing::debug!("service map: {} packets not looked at", sample.lost);
            }
            names.learn(&sample).await;
            graph.ingest(&sample, &names.names);
            if !streaming {
                streaming = true;
                let _ = tx.send(Update::Status(SourceStatus::Streaming)).await;
            }
            // A consumer that falls behind misses maps, not traffic
            let _ = tx.try_send(Update::Map(graph.snapshot()));
        }
    }
}
