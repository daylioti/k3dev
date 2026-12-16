//! Samples from the k3dev agent (protocol 6): cumulative cgroup counters of
//! the cluster, its pods' subtree, every pod and every container.

use std::pin::Pin;
use std::time::Duration;

use anyhow::{Context, Result};
use bollard::container::LogOutput;
use futures_util::{Stream, StreamExt};
use serde::Deserialize;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::cluster::DockerManager;

fn unavailable() -> i64 {
    -1
}

/// Counters and gauges of one cgroup. -1 marks a value the kernel or cgroup
/// version doesn't provide.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Group {
    /// CPU time, µs (cumulative)
    #[serde(default)]
    pub cpu: u64,
    /// Time throttled by a CPU limit, µs (cumulative)
    #[serde(default)]
    pub thr: u64,
    /// Enforcement periods with runnable tasks (cumulative)
    #[serde(default)]
    pub nrp: u64,
    /// Of those, periods throttled (cumulative)
    #[serde(default)]
    pub nrt: u64,
    /// memory.current, bytes
    #[serde(default)]
    pub mem: u64,
    /// Inactive page cache, bytes
    #[serde(default)]
    pub mif: u64,
    /// Highest memory.current since the previous sample, bytes
    #[serde(default = "unavailable")]
    pub pk: i64,
    /// Bytes read from disk (cumulative)
    #[serde(default = "unavailable")]
    pub rd: i64,
    /// Bytes written to disk (cumulative)
    #[serde(default = "unavailable")]
    pub wr: i64,
    /// OOM kills (cumulative)
    #[serde(default = "unavailable")]
    pub oom: i64,
}

impl Default for Group {
    fn default() -> Self {
        Self {
            cpu: 0,
            thr: 0,
            nrp: 0,
            nrt: 0,
            mem: 0,
            mif: 0,
            pk: -1,
            rd: -1,
            wr: -1,
            oom: -1,
        }
    }
}

impl Group {
    /// Memory the kernel can't just drop: usage minus inactive page cache,
    /// what kubelet and `kubectl top` call the working set
    pub fn working_set(&self) -> u64 {
        self.mem.saturating_sub(self.mif)
    }
}

/// A pod's cgroup
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PodSample {
    /// Its cgroup directory, unique per pod
    pub dir: String,
    pub pod: String,
    pub ns: String,
    #[serde(flatten)]
    pub group: Group,
    /// Network namespace bytes received/sent (cumulative); -1 when it shares
    /// the node's namespace or they couldn't be read
    #[serde(default = "unavailable")]
    pub rx: i64,
    #[serde(default = "unavailable")]
    pub tx: i64,
}

/// The fields of a container entry the recorder uses
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ContainerSample {
    pub id: String,
    pub pod: String,
    pub ns: String,
    #[serde(default)]
    pub thr: u64,
    #[serde(default)]
    pub nrp: u64,
    #[serde(default)]
    pub nrt: u64,
    /// The pod cgroup directory it sits in
    #[serde(default)]
    pub pd: String,
    /// The kubelet's restart attempt from the container name: 0 for a
    /// container's first run, n after n restarts
    #[serde(default)]
    pub at: u32,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Sample {
    /// When the agent read it, µs since the epoch. Counted on from the
    /// agent's start, so setting the clock doesn't move it.
    pub ts: u64,
    /// Taken for a `request`, not because it was due
    #[serde(default)]
    pub rq: bool,
    /// No names: Docker hasn't answered the agent yet
    #[serde(default)]
    pub nl: bool,
    #[serde(default)]
    pub root: Group,
    #[serde(default)]
    pub kp: Group,
    #[serde(default)]
    pub pods: Vec<PodSample>,
    #[serde(default)]
    pub containers: Vec<ContainerSample>,
}

impl Sample {
    /// Counters that couldn't be read this time stay where they were in
    /// `prev`, so what they missed counts once they can be read again
    pub fn keep_network_of(&mut self, prev: &Sample) {
        for pod in self.pods.iter_mut().filter(|p| p.rx < 0) {
            let before = prev.pods.iter().find(|p| p.dir == pod.dir && p.rx > 0);
            if let Some(before) = before {
                (pod.rx, pod.tx) = (before.rx, before.tx);
            }
        }
    }
}

/// Pod name the agent gives containers it couldn't name (pause containers,
/// the server container)
pub const UNKNOWN_POD: &str = "_unknown";

/// Parse one line of agent output
pub fn parse_sample(line: &str) -> Result<Sample> {
    let line = line.trim();
    anyhow::ensure!(
        !line.is_empty() && !line.starts_with("{\"error\""),
        "Agent returned an error: {}",
        line.chars().take(200).collect::<String>()
    );
    serde_json::from_str(line).context("Failed to parse agent sample")
}

/// One agent left running in the cluster's container (`--watch`), sampling
/// every period and on request
pub struct AgentStream {
    output: Pin<Box<dyn Stream<Item = Result<LogOutput, bollard::errors::Error>> + Send>>,
    input: Pin<Box<dyn AsyncWrite + Send>>,
    buf: Vec<u8>,
    /// Silence this long means the agent is stuck (it waits a few seconds
    /// for Docker when it needs names)
    stall: Duration,
}

impl AgentStream {
    /// Start the agent. Its first sample follows right away.
    pub async fn start(
        docker: &DockerManager,
        container: &str,
        cgroup_root: &str,
        period: Duration,
    ) -> Result<Self> {
        use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};

        let secs = format!("{}", period.as_secs_f64());
        let root = cgroup_root.trim_start_matches('/');
        let exec = docker
            .client
            .create_exec(
                container,
                CreateExecOptions {
                    cmd: Some(vec!["/usr/local/bin/k3dev-agent", "--watch", &secs, root]),
                    attach_stdin: Some(true),
                    attach_stdout: Some(true),
                    ..Default::default()
                },
            )
            .await
            .context("Failed to start the agent")?;
        let started = docker
            .client
            .start_exec(&exec.id, Some(StartExecOptions::default()))
            .await
            .context("Failed to start the agent")?;
        let StartExecResults::Attached { output, input } = started else {
            anyhow::bail!("The agent did not attach");
        };
        Ok(Self {
            output,
            input,
            buf: Vec::new(),
            stall: period * 3 + Duration::from_secs(10),
        })
    }

    /// Ask for a sample now. `next` marks it `rq`; samples that were
    /// already on their way come first.
    pub async fn request(&mut self) -> Result<()> {
        self.input
            .write_all(b"\n")
            .await
            .context("The agent stopped listening")?;
        self.input
            .flush()
            .await
            .context("The agent stopped listening")
    }

    /// The next sample. Fails when the agent ends, stalls or reports an
    /// error.
    pub async fn next(&mut self) -> Result<Sample> {
        loop {
            if let Some(end) = self.buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=end).collect();
                let line = String::from_utf8_lossy(&line);
                if line.trim().is_empty() {
                    continue;
                }
                return parse_sample(&line);
            }
            let chunk = match tokio::time::timeout(self.stall, self.output.next()).await {
                Err(_) => anyhow::bail!("The agent stopped sending samples"),
                Ok(None) => anyhow::bail!("The agent exited"),
                Ok(Some(chunk)) => chunk.context("The agent's stream failed")?,
            };
            if let LogOutput::StdOut { message } | LogOutput::Console { message } = chunk {
                self.buf.extend_from_slice(&message);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_protocol_6_sample() {
        let line = r#"{"ts":5,"containers":[{"id":"c1","pod":"web","ns":"shop","cpu":1,"cq":-1,"cp":100000,"mem":0,"mif":0,"ml":-1,"thr":7,"nrp":8,"nrt":9,"pd":"pod1"}],
            "root":{"cpu":100,"thr":0,"nrp":0,"nrt":0,"mem":50,"mif":10,"pk":-1,"rd":1,"wr":2,"oom":0},
            "kp":{"cpu":60,"thr":0,"nrp":0,"nrt":0,"mem":30,"mif":5,"pk":-1,"rd":1,"wr":2,"oom":0},
            "pods":[{"dir":"pod1","pod":"web","ns":"shop","cpu":60,"thr":0,"nrp":0,"nrt":0,"mem":30,"mif":5,"pk":40,"rd":1,"wr":2,"oom":0,"rx":11,"tx":12}]}"#;
        let s = parse_sample(line).unwrap();
        assert_eq!(s.root.cpu, 100);
        assert_eq!(s.root.working_set(), 40);
        assert_eq!(s.pods[0].group.pk, 40);
        assert_eq!((s.pods[0].rx, s.pods[0].tx), (11, 12));
        assert_eq!(s.containers[0].pd, "pod1");
        assert_eq!(s.containers[0].thr, 7);
    }

    #[test]
    fn older_agent_output_reads_as_unavailable() {
        let s = parse_sample(r#"{"ts":5,"containers":[]}"#).unwrap();
        assert!(!s.rq && !s.nl);
        assert_eq!(s.root.pk, -1);
        assert_eq!(s.root.oom, -1);
        assert!(s.pods.is_empty());
    }

    #[test]
    fn agent_error_is_an_error() {
        assert!(parse_sample(r#"{"error":"boom"}"#).is_err());
        assert!(parse_sample("").is_err());
    }
}
