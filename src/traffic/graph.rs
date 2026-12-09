//! Folding flow events and conntrack counters into a service map.
//!
//! Every event is oriented client → server (Cilium marks replies), so both
//! directions of a connection land on one connection record and one edge.
//! An edge joins two map nodes: workloads (a pod's owning Deployment,
//! StatefulSet…), bare pods, the node itself, or the outside world.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::net::Ipv4Addr;
use std::time::Duration;

use super::conntrack::{CtDir, CtEntry};
use super::hubble::{Addr, Endpoint, FlowEvent, Proto, Verdict};

/// Rates (connections/s, bytes/s) cover this much recent time.
pub const RATE_WINDOW: Duration = Duration::from_secs(10);
/// Latencies and error counts cover this much recent time.
pub const LATENCY_WINDOW: Duration = Duration::from_secs(60);
/// An edge with no traffic for this long leaves the map.
const EDGE_RETENTION: Duration = Duration::from_secs(15 * 60);
/// A connection is forgotten this long after its last event…
const CONN_IDLE: Duration = Duration::from_secs(120);
/// …or this long after it closed.
const CONN_CLOSED: Duration = Duration::from_secs(15);
/// Upper bound on tracked connections; the stalest go first.
const MAX_CONNS: usize = 50_000;
/// Upper bound on samples kept per series of one edge.
const MAX_SAMPLES: usize = 4096;
/// Cilium re-reports a busy flow every `monitorInterval` (5s). A UDP "answer"
/// slower than that is two unrelated reports, not a measured reply.
const UDP_MAX_ANSWER: Duration = Duration::from_secs(5);

// Cilium's reserved security identities
const IDENTITY_HOST: u32 = 1;
const IDENTITY_WORLD: u32 = 2;
const IDENTITY_REMOTE_NODE: u32 = 6;
const IDENTITY_KUBE_APISERVER: u32 = 7;
const IDENTITY_INGRESS: u32 = 8;
const IDENTITY_WORLD_IPV4: u32 = 9;
const IDENTITY_WORLD_IPV6: u32 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NodeKind {
    /// Traffic entering from, or leaving to, outside the cluster
    Outside,
    /// The node itself: kubelet probes, host-network pods, the API server
    Host,
    /// Pods of one Deployment, StatefulSet, DaemonSet, Job…
    Workload,
    /// A pod no controller owns
    Pod,
    /// A security identity no live pod carries (e.g. a deleted pod)
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapNode {
    pub id: String,
    pub name: String,
    pub namespace: String,
    pub kind: NodeKind,
    /// "Deployment", "Pod", "External", … for display
    pub kind_label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Latency {
    pub p50: Duration,
    pub p95: Duration,
    pub max: Duration,
    pub samples: usize,
}

/// Whether conntrack byte counters are available.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BytesState {
    /// No conntrack listing yet
    #[default]
    Waiting,
    Counted,
    /// The datapath runs without `bpf.ctAccounting`: every counter reads zero
    NotCounted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EdgeHealth {
    /// Nothing within the rate window
    Idle,
    Ok,
    /// Slow answers (p95 response at or above `SLOW_RESPONSE`)
    Slow,
    /// Dropped packets, or most connections ending in a reset
    Failing,
}

/// A p95 response time at or above this marks an edge as slow.
pub const SLOW_RESPONSE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq)]
pub struct MapEdge {
    /// Index into `ServiceMap::nodes` of the side that opened the connections
    pub from: usize,
    pub to: usize,
    /// Server ports, e.g. "80/TCP"
    pub ports: Vec<String>,
    /// Services the client dialled, "name.namespace"
    pub services: Vec<String>,
    /// New TCP connections or UDP exchanges per second
    pub conn_rate: f64,
    /// Bytes per second, both directions; `None` while not counted
    pub bytes_rate: Option<f64>,
    /// First request packet → first response packet, per connection
    pub response: Option<Latency>,
    /// SYN → SYN-ACK
    pub connect: Option<Latency>,
    /// Connections reset within the latency window
    pub resets: u64,
    /// Packets dropped within the latency window
    pub drops: u64,
    pub drop_reason: Option<String>,
    /// Opened within the rate/latency windows, for comparing against errors
    pub opened_recent: u64,
    pub total_connections: u64,
    pub total_bytes: u64,
    /// Time since the last event on this edge
    pub idle: Duration,
}

impl MapEdge {
    pub fn is_active(&self) -> bool {
        self.idle < RATE_WINDOW
    }

    /// Busy, but only over connections opened before the latency window.
    /// Timings come from a connection's first exchange, so pairs that reuse
    /// pooled (keep-alive) connections have none.
    pub fn only_long_lived(&self) -> bool {
        self.is_active() && self.opened_recent == 0
    }

    pub fn health(&self) -> EdgeHealth {
        if self.drops > 0 || (self.resets > 0 && self.resets * 2 >= self.opened_recent.max(1)) {
            EdgeHealth::Failing
        } else if self.response.is_some_and(|r| r.p95 >= SLOW_RESPONSE) {
            EdgeHealth::Slow
        } else if self.is_active() {
            EdgeHealth::Ok
        } else {
            EdgeHealth::Idle
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ServiceMap {
    pub nodes: Vec<MapNode>,
    pub edges: Vec<MapEdge>,
    /// Flow events folded in so far
    pub flows: u64,
    pub bytes: BytesState,
}

impl ServiceMap {
    /// Edges as (from, to) pairs, for the layout.
    pub fn pairs(&self) -> Vec<(usize, usize)> {
        self.edges.iter().map(|e| (e.from, e.to)).collect()
    }

    pub fn edge_key(&self, edge: &MapEdge) -> (String, String) {
        (
            self.nodes[edge.from].id.clone(),
            self.nodes[edge.to].id.clone(),
        )
    }

    pub fn find_edge(&self, key: &(String, String)) -> Option<usize> {
        self.edges
            .iter()
            .position(|e| self.nodes[e.from].id == key.0 && self.nodes[e.to].id == key.1)
    }

    /// The map without edges to or from the node itself. Kubelet probes and
    /// host-network pods (the API server, Cilium) tie the node to nearly every
    /// workload, which buries the traffic between services.
    pub fn without_host(&self) -> ServiceMap {
        let is_host = |i: usize| self.nodes[i].kind == NodeKind::Host;
        let kept: Vec<&MapEdge> = self
            .edges
            .iter()
            .filter(|e| !is_host(e.from) && !is_host(e.to))
            .collect();
        let mut remap = vec![None; self.nodes.len()];
        let mut nodes = Vec::new();
        for e in &kept {
            for i in [e.from, e.to] {
                if remap[i].is_none() {
                    remap[i] = Some(nodes.len());
                    nodes.push(self.nodes[i].clone());
                }
            }
        }
        let edges = kept
            .into_iter()
            .filter_map(|e| {
                Some(MapEdge {
                    from: remap[e.from]?,
                    to: remap[e.to]?,
                    ..e.clone()
                })
            })
            .collect();
        ServiceMap {
            nodes,
            edges,
            flows: self.flows,
            bytes: self.bytes,
        }
    }

    /// Whether any edge touches the node itself
    pub fn has_host_traffic(&self) -> bool {
        self.edges.iter().any(|e| {
            self.nodes[e.from].kind == NodeKind::Host || self.nodes[e.to].kind == NodeKind::Host
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ConnKey {
    proto: Proto,
    client: Addr,
    server: Addr,
}

type EdgeKey = (String, String);

struct Conn {
    edge: EdgeKey,
    last_ns: i64,
    syn_ns: Option<i64>,
    synack_seen: bool,
    request_ns: Option<i64>,
    answered: bool,
    closed_ns: Option<i64>,
    reset: bool,
}

impl Conn {
    fn new(edge: EdgeKey, t: i64) -> Self {
        Self {
            edge,
            last_ns: t,
            syn_ns: None,
            synack_seen: false,
            request_ns: None,
            answered: false,
            closed_ns: None,
            reset: false,
        }
    }
}

#[derive(Default)]
struct EdgeAcc {
    ports: BTreeSet<(u16, Proto)>,
    services: BTreeSet<String>,
    opened: VecDeque<i64>,
    bytes: VecDeque<(i64, u64)>,
    response: VecDeque<(i64, i64)>,
    connect: VecDeque<(i64, i64)>,
    resets: VecDeque<i64>,
    drops: VecDeque<i64>,
    drop_reason: Option<String>,
    total_connections: u64,
    total_bytes: u64,
    last_ns: i64,
}

impl EdgeAcc {
    fn open(&mut self, t: i64) {
        push(&mut self.opened, t);
        self.total_connections += 1;
    }
}

fn push<T>(queue: &mut VecDeque<T>, value: T) {
    if queue.len() >= MAX_SAMPLES {
        queue.pop_front();
    }
    queue.push_back(value);
}

fn nanos(d: Duration) -> i64 {
    d.as_nanos() as i64
}

/// The map node an endpoint belongs to.
fn describe(ep: &Endpoint) -> MapNode {
    if !ep.pod.is_empty() {
        return match &ep.workload {
            Some((kind, name)) => MapNode {
                id: format!("{}/{}/{}", ep.namespace, kind, name),
                name: name.clone(),
                namespace: ep.namespace.clone(),
                kind: NodeKind::Workload,
                kind_label: kind.clone(),
            },
            None => MapNode {
                id: format!("{}/Pod/{}", ep.namespace, ep.pod),
                name: ep.pod.clone(),
                namespace: ep.namespace.clone(),
                kind: NodeKind::Pod,
                kind_label: "Pod".into(),
            },
        };
    }
    let (id, name, kind, label) = match ep.identity {
        IDENTITY_WORLD | IDENTITY_WORLD_IPV4 | IDENTITY_WORLD_IPV6 | IDENTITY_INGRESS => (
            "reserved:world".to_string(),
            "outside".to_string(),
            NodeKind::Outside,
            "External",
        ),
        IDENTITY_HOST | IDENTITY_KUBE_APISERVER | IDENTITY_REMOTE_NODE => (
            "reserved:host".to_string(),
            "node".to_string(),
            NodeKind::Host,
            "Host",
        ),
        other => (
            format!("identity:{}", other),
            format!("identity {}", other),
            NodeKind::Other,
            "Unknown",
        ),
    };
    MapNode {
        id,
        name,
        namespace: ep.namespace.clone(),
        kind,
        kind_label: label.into(),
    }
}

/// Accumulated state behind the map. Times are Unix nanoseconds on the
/// cluster's clock; callers pass "now" so this stays deterministic.
#[derive(Default)]
pub struct TrafficGraph {
    nodes: HashMap<String, MapNode>,
    /// Pod IPs from flows, to place conntrack entries of connections whose
    /// flow events were not seen (opened before the stream started)
    pod_ips: HashMap<Ipv4Addr, String>,
    conns: HashMap<ConnKey, Conn>,
    edges: HashMap<EdgeKey, EdgeAcc>,
    /// Service address → "name.namespace"
    services: HashMap<Addr, String>,
    /// Cilium's Service id → the Service address, from conntrack
    rev_nat: HashMap<u16, Addr>,
    /// Bytes per connection in the last conntrack listing
    ct_bytes: Option<HashMap<ConnKey, u64>>,
    /// When the recent conntrack listings were taken, oldest first
    ct_listings: VecDeque<i64>,
    bytes: BytesState,
    first_flow_ns: Option<i64>,
    flows: u64,
}

impl TrafficGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_services(&mut self, services: HashMap<Addr, String>) {
        self.services = services;
    }

    fn learn(&mut self, ep: &Endpoint, ip: Ipv4Addr) -> String {
        let node = describe(ep);
        let id = node.id.clone();
        // Only pod IPs are stable enough to place conntrack entries by: the
        // node's own address shows up as both "node" and "outside" (NodePort
        // traffic is masqueraded to it)
        if matches!(node.kind, NodeKind::Workload | NodeKind::Pod) {
            self.pod_ips.insert(ip, id.clone());
        }
        self.nodes.entry(id.clone()).or_insert(node);
        id
    }

    pub fn ingest(&mut self, f: &FlowEvent) {
        self.flows += 1;
        let t = f.time_ns;
        if self.first_flow_ns.is_none_or(|first| t < first) {
            self.first_flow_ns = Some(t);
        }

        let (client_ep, server_ep, client, server) = if f.is_reply {
            (&f.dst_ep, &f.src_ep, f.dst, f.src)
        } else {
            (&f.src_ep, &f.dst_ep, f.src, f.dst)
        };
        let edge_key = (
            self.learn(client_ep, client.ip),
            self.learn(server_ep, server.ip),
        );

        if f.verdict == Verdict::Dropped {
            let edge = self.edges.entry(edge_key).or_default();
            edge.last_ns = edge.last_ns.max(t);
            edge.ports.insert((server.port, f.proto));
            push(&mut edge.drops, t);
            if f.drop_reason.is_some() {
                edge.drop_reason = f.drop_reason.clone();
            }
            return;
        }

        let key = ConnKey {
            proto: f.proto,
            client,
            server,
        };
        let opening = f.proto == Proto::Tcp && !f.is_reply && f.flags.syn && !f.flags.ack;
        let conn = self
            .conns
            .entry(key)
            .or_insert_with(|| Conn::new(edge_key.clone(), t));
        if opening && (conn.closed_ns.is_some() || conn.edge != edge_key) {
            // A SYN on a closed (or re-addressed) connection is the port being reused
            *conn = Conn::new(edge_key, t);
        } else if !f.is_reply && conn.edge != edge_key {
            // The node's own address can carry a different identity in each
            // direction (outside on the way in, the node on the way back), so
            // the request direction names the client
            conn.edge = edge_key;
        }
        conn.last_ns = conn.last_ns.max(t);

        let edge = self.edges.entry(conn.edge.clone()).or_default();
        edge.last_ns = edge.last_ns.max(t);
        edge.ports.insert((server.port, f.proto));

        match f.proto {
            Proto::Tcp => {
                let flags = f.flags;
                if opening && conn.syn_ns.is_none() {
                    conn.syn_ns = Some(t);
                    edge.open(t);
                }
                if f.is_reply && flags.syn && flags.ack && !conn.synack_seen {
                    conn.synack_seen = true;
                    if let Some(syn) = conn.syn_ns {
                        if t >= syn {
                            push(&mut edge.connect, (t, t - syn));
                        }
                    }
                }
                // Only on connections seen from their SYN: a connection met
                // mid-stream reports PSH on periodic updates, not on the first
                // request and answer
                if flags.psh && conn.syn_ns.is_some() {
                    if !f.is_reply {
                        conn.request_ns.get_or_insert(t);
                    } else if let Some(request) = conn.request_ns {
                        if !conn.answered && t >= request {
                            conn.answered = true;
                            push(&mut edge.response, (t, t - request));
                        }
                    }
                }
                if flags.rst && !conn.reset {
                    conn.reset = true;
                    push(&mut edge.resets, t);
                }
                if (flags.rst || flags.fin) && conn.closed_ns.is_none() {
                    conn.closed_ns = Some(t);
                }
            }
            Proto::Udp => {
                if !f.is_reply {
                    if conn.request_ns.is_none() {
                        conn.request_ns = Some(t);
                        edge.open(t);
                    }
                } else if let Some(request) = conn.request_ns {
                    let wait = t - request;
                    if !conn.answered && wait >= 0 && wait <= nanos(UDP_MAX_ANSWER) {
                        conn.answered = true;
                        push(&mut edge.response, (t, wait));
                    }
                }
            }
        }
    }

    /// Fold in one full conntrack listing taken at `now`.
    pub fn apply_conntrack(&mut self, entries: &[CtEntry], now: i64) {
        // Bytes and Service id per connection
        let mut conns: HashMap<ConnKey, (u64, u16)> = HashMap::new();
        for e in entries {
            if e.dir == CtDir::Svc {
                if e.rev_nat != 0 {
                    self.rev_nat.insert(e.rev_nat, e.dst);
                }
                continue;
            }
            // IN and OUT entries of one connection carry the same counters;
            // only the client's OUT entry names the Service
            let key = ConnKey {
                proto: e.proto,
                client: e.src,
                server: e.dst,
            };
            let conn = conns.entry(key).or_insert((0, 0));
            conn.0 = conn.0.max(e.bytes);
            if e.rev_nat != 0 {
                conn.1 = e.rev_nat;
            }
        }
        let bytes: HashMap<ConnKey, u64> = conns.iter().map(|(k, (b, _))| (*k, *b)).collect();

        if bytes.values().any(|b| *b > 0) {
            self.bytes = BytesState::Counted;
        } else if !bytes.is_empty() && self.bytes == BytesState::Waiting {
            self.bytes = BytesState::NotCounted;
        }

        // The first listing is the baseline: bytes moved before it are not
        // "recent", so only later growth counts
        let previous = self.ct_bytes.take();
        for (key, &(total, rev_nat)) in &conns {
            let delta = match &previous {
                None => 0,
                Some(prev) => total.saturating_sub(prev.get(key).copied().unwrap_or(0)),
            };
            let service = self
                .rev_nat
                .get(&rev_nat)
                .and_then(|vip| self.services.get(vip))
                .cloned();
            if delta == 0 && service.is_none() {
                continue;
            }
            let Some(edge_key) = self.edge_of(key) else {
                continue;
            };
            let edge = self.edges.entry(edge_key).or_default();
            if let Some(service) = service {
                edge.services.insert(service);
            }
            if delta > 0 {
                // One sample per edge and listing, however many connections
                match edge.bytes.back_mut() {
                    Some((t, moved)) if *t == now => *moved += delta,
                    _ => push(&mut edge.bytes, (now, delta)),
                }
                edge.total_bytes += delta;
                edge.last_ns = edge.last_ns.max(now);
                edge.ports.insert((key.server.port, key.proto));
            }
        }
        self.ct_bytes = Some(bytes);
        push(&mut self.ct_listings, now);
        while self.ct_listings.len() > 64 {
            self.ct_listings.pop_front();
        }
    }

    fn edge_of(&self, key: &ConnKey) -> Option<EdgeKey> {
        if let Some(conn) = self.conns.get(key) {
            return Some(conn.edge.clone());
        }
        let client = self.pod_ips.get(&key.client.ip)?;
        let server = self.pod_ips.get(&key.server.ip)?;
        Some((client.clone(), server.clone()))
    }

    fn expire(&mut self, now: i64) {
        let latency_from = now - nanos(LATENCY_WINDOW);
        for edge in self.edges.values_mut() {
            while edge.opened.front().is_some_and(|t| *t < latency_from) {
                edge.opened.pop_front();
            }
            while edge.bytes.front().is_some_and(|(t, _)| *t < latency_from) {
                edge.bytes.pop_front();
            }
            for series in [&mut edge.response, &mut edge.connect] {
                while series.front().is_some_and(|(t, _)| *t < latency_from) {
                    series.pop_front();
                }
            }
            for series in [&mut edge.resets, &mut edge.drops] {
                while series.front().is_some_and(|t| *t < latency_from) {
                    series.pop_front();
                }
            }
        }
        let retention = nanos(EDGE_RETENTION);
        self.edges.retain(|_, e| now - e.last_ns <= retention);

        let (idle, closed) = (nanos(CONN_IDLE), nanos(CONN_CLOSED));
        self.conns.retain(|_, c| match c.closed_ns {
            Some(at) => now - at <= closed,
            None => now - c.last_ns <= idle,
        });
        if self.conns.len() > MAX_CONNS {
            let mut ages: Vec<i64> = self.conns.values().map(|c| c.last_ns).collect();
            ages.sort_unstable();
            let cutoff = ages[self.conns.len() - MAX_CONNS];
            self.conns.retain(|_, c| c.last_ns >= cutoff);
        }
    }

    /// The map as of `now`: rates over `RATE_WINDOW`, latencies and errors
    /// over `LATENCY_WINDOW`.
    pub fn snapshot(&mut self, now: i64) -> ServiceMap {
        self.expire(now);
        let rate_from = now - nanos(RATE_WINDOW);
        let latency_from = now - nanos(LATENCY_WINDOW);
        // Right after the stream starts the windows are only partly covered
        let covered = |since: Option<i64>| {
            let span = since
                .map_or(0, |s| now - s)
                .clamp(nanos(Duration::from_secs(1)), nanos(RATE_WINDOW));
            span as f64 / 1e9
        };
        let conn_window = covered(self.first_flow_ns);
        // Bytes arrive per listing: divide by the whole listing intervals
        // that end inside the window, so the listing period adds no jitter.
        // A large table is listed less often than the window, so the latest
        // interval stands in while it is recent. The first listing is a
        // baseline without deltas.
        let listings = &self.ct_listings;
        let bytes_span = listings
            .iter()
            .position(|t| *t >= rate_from)
            .or_else(|| {
                listings
                    .back()
                    .filter(|t| now - **t <= nanos(RATE_WINDOW) * 3)
                    .map(|_| listings.len() - 1)
            })
            .map(|k| k.max(1))
            .filter(|k| *k < listings.len())
            .map(|k| (listings[k - 1], listings[listings.len() - 1]));

        let mut keys: Vec<&EdgeKey> = self.edges.keys().collect();
        keys.sort();
        let mut ids: Vec<&String> = keys.iter().flat_map(|(a, b)| [a, b]).collect();
        ids.sort();
        ids.dedup();
        let index: HashMap<&String, usize> =
            ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        let nodes = ids
            .iter()
            .filter_map(|id| self.nodes.get(*id).cloned())
            .collect::<Vec<_>>();
        // A node missing from `nodes` would shift every index after it
        debug_assert_eq!(nodes.len(), ids.len());

        let edges = keys
            .iter()
            .map(|key| {
                let e = &self.edges[*key];
                let opened = e.opened.iter().filter(|t| **t >= rate_from).count();
                let mut ports: Vec<(u16, Proto)> = e.ports.iter().copied().collect();
                ports.sort();
                MapEdge {
                    from: index[&key.0],
                    to: index[&key.1],
                    ports: ports
                        .iter()
                        .map(|(port, proto)| format!("{}/{}", port, proto.as_str()))
                        .collect(),
                    services: e.services.iter().cloned().collect(),
                    conn_rate: opened as f64 / conn_window,
                    bytes_rate: (self.bytes == BytesState::Counted).then(|| {
                        let Some((start, end)) = bytes_span else {
                            return 0.0;
                        };
                        let moved: u64 = e
                            .bytes
                            .iter()
                            .filter(|(t, _)| *t > start && *t <= end)
                            .map(|(_, b)| *b)
                            .sum();
                        moved as f64 / ((end - start).max(1) as f64 / 1e9)
                    }),
                    response: latency(&e.response, latency_from),
                    connect: latency(&e.connect, latency_from),
                    resets: e.resets.len() as u64,
                    drops: e.drops.len() as u64,
                    drop_reason: e.drop_reason.clone(),
                    opened_recent: e.opened.len() as u64,
                    total_connections: e.total_connections,
                    total_bytes: e.total_bytes,
                    idle: Duration::from_nanos((now - e.last_ns).max(0) as u64),
                }
            })
            .collect();

        ServiceMap {
            nodes,
            edges,
            flows: self.flows,
            bytes: self.bytes,
        }
    }
}

fn latency(samples: &VecDeque<(i64, i64)>, from: i64) -> Option<Latency> {
    let mut values: Vec<i64> = samples
        .iter()
        .filter(|(t, _)| *t >= from)
        .map(|(_, d)| *d)
        .collect();
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let n = values.len();
    // Nearest-rank percentile
    let pick = |q: f64| values[((q * n as f64).ceil() as usize).clamp(1, n) - 1];
    let duration = |ns: i64| Duration::from_nanos(ns.max(0) as u64);
    Some(Latency {
        p50: duration(pick(0.50)),
        p95: duration(pick(0.95)),
        max: duration(values[n - 1]),
        samples: n,
    })
}

#[cfg(test)]
mod tests {
    use super::super::conntrack;
    use super::super::hubble::{fixtures::*, parse_line};
    use super::*;

    const SEC: i64 = 1_000_000_000;

    fn ingest_all(graph: &mut TrafficGraph, lines: &[&str]) -> i64 {
        let mut last = 0;
        for line in lines {
            let f = parse_line(line).unwrap();
            last = f.time_ns;
            graph.ingest(&f);
        }
        last
    }

    fn edge<'a>(map: &'a ServiceMap, from: &str, to: &str) -> &'a MapEdge {
        let i = map
            .find_edge(&(from.to_string(), to.to_string()))
            .unwrap_or_else(|| panic!("no edge {} -> {} in {:?}", from, to, map.nodes));
        &map.edges[i]
    }

    #[test]
    fn measures_handshake_and_first_response_of_a_connection() {
        let mut g = TrafficGraph::new();
        let t = ingest_all(&mut g, &[SYN, SYN_ACK, ACK, REQUEST, RESPONSE]);
        let map = g.snapshot(t);

        let e = edge(&map, "demo/Pod/probe", "demo/Deployment/nginx");
        assert_eq!(e.ports, vec!["80/TCP"]);
        assert_eq!(e.total_connections, 1);
        // 847343784 - 847323166
        assert_eq!(e.connect.unwrap().p50, Duration::from_nanos(20_618));
        // 847485870 - 847390603
        let response = e.response.unwrap();
        assert_eq!(response.p50, Duration::from_nanos(95_267));
        assert_eq!(response.samples, 1);
        assert!(e.is_active());
        assert_eq!(e.health(), EdgeHealth::Ok);

        let nginx = &map.nodes[e.to];
        assert_eq!(nginx.name, "nginx");
        assert_eq!(nginx.kind, NodeKind::Workload);
        assert_eq!(nginx.kind_label, "Deployment");
        assert_eq!(map.nodes[e.from].kind, NodeKind::Pod);
    }

    #[test]
    fn times_udp_exchanges_like_dns_lookups() {
        let mut g = TrafficGraph::new();
        let t = ingest_all(&mut g, &[DNS_QUERY, DNS_ANSWER]);
        let map = g.snapshot(t);
        let e = edge(&map, "demo/Pod/probe", "kube-system/Deployment/coredns");
        assert_eq!(e.ports, vec!["53/UDP"]);
        assert_eq!(e.total_connections, 1);
        assert_eq!(e.response.unwrap().p50, Duration::from_nanos(186_148));
        assert!(e.connect.is_none());
    }

    #[test]
    fn names_reserved_identities() {
        let mut g = TrafficGraph::new();
        let t = ingest_all(&mut g, &[PROBE_FROM_NODE]);
        let map = g.snapshot(t);
        let e = edge(&map, "reserved:host", "kube-system/Deployment/coredns");
        assert_eq!(map.nodes[e.from].kind, NodeKind::Host);
        assert_eq!(map.nodes[e.from].name, "node");
        // Seen mid-connection (a FIN): no new connection, no timings
        assert_eq!(e.total_connections, 0);
        assert!(e.response.is_none());
    }

    #[test]
    fn rates_cover_the_recent_window_and_age_out() {
        let mut g = TrafficGraph::new();
        let base = parse_line(SYN).unwrap();
        for i in 0..20 {
            let mut f = base.clone();
            f.time_ns = base.time_ns + i * SEC / 2;
            f.src.port = 40_000 + i as u16;
            g.ingest(&f);
        }
        let end = base.time_ns + 10 * SEC;
        let map = g.snapshot(end);
        let e = &map.edges[0];
        assert_eq!(e.total_connections, 20);
        assert!((e.conn_rate - 2.0).abs() < 0.11, "rate {}", e.conn_rate);

        let later = g.snapshot(end + 30 * SEC);
        assert_eq!(later.edges[0].conn_rate, 0.0);
        assert_eq!(later.edges[0].health(), EdgeHealth::Idle);
        assert_eq!(later.edges[0].total_connections, 20);

        let gone = g.snapshot(end + 16 * 60 * SEC);
        assert!(gone.edges.is_empty());
        assert!(gone.nodes.is_empty());
    }

    #[test]
    fn resets_and_drops_mark_an_edge_failing() {
        let mut g = TrafficGraph::new();
        let syn = parse_line(SYN).unwrap();
        g.ingest(&syn);
        let mut rst = parse_line(SYN_ACK).unwrap();
        rst.flags = Default::default();
        rst.flags.rst = true;
        g.ingest(&rst);
        let map = g.snapshot(syn.time_ns);
        assert_eq!(map.edges[0].resets, 1);
        assert_eq!(map.edges[0].health(), EdgeHealth::Failing);

        let mut g = TrafficGraph::new();
        let mut drop = syn.clone();
        drop.verdict = Verdict::Dropped;
        drop.drop_reason = Some("POLICY_DENIED".into());
        g.ingest(&drop);
        let map = g.snapshot(syn.time_ns);
        assert_eq!(map.edges[0].drops, 1);
        assert_eq!(map.edges[0].drop_reason.as_deref(), Some("POLICY_DENIED"));
        assert_eq!(map.edges[0].health(), EdgeHealth::Failing);
    }

    #[test]
    fn counts_conntrack_bytes_after_the_baseline_and_names_services() {
        let mut g = TrafficGraph::new();
        let t = ingest_all(&mut g, &[SYN, SYN_ACK]);
        let mut services = HashMap::new();
        services.insert(
            Addr {
                ip: Ipv4Addr::new(10, 49, 41, 168),
                port: 80,
            },
            "nginx.demo".to_string(),
        );
        g.set_services(services);

        let listing = |bytes: u64| {
            [
                format!("TCP IN 10.48.0.69:44972 -> 10.48.0.12:80 expires=1 Packets=3 Bytes={} RxFlagsSeen=0x02", bytes),
                format!("TCP OUT 10.48.0.69:44972 -> 10.48.0.12:80 expires=1 Packets=3 Bytes={} RxFlagsSeen=0x02 RevNAT=1", bytes),
                "TCP SVC 10.48.0.69:44972 -> 10.49.41.168:80 expires=1 Packets=1 Bytes=60 RevNAT=1".to_string(),
                // The same client port, at the same time, to another Service:
                // it must not name the nginx edge
                "TCP SVC 10.48.0.69:44972 -> 10.49.99.99:8080 Bytes=60 RevNAT=7".to_string(),
            ]
            .iter()
            .filter_map(|l| conntrack::parse_line(l))
            .collect::<Vec<_>>()
        };

        g.apply_conntrack(&listing(1_000), t);
        let map = g.snapshot(t);
        let e = edge(&map, "demo/Pod/probe", "demo/Deployment/nginx");
        assert_eq!(map.bytes, BytesState::Counted);
        assert_eq!(e.bytes_rate, Some(0.0));
        assert_eq!(e.services, vec!["nginx.demo"]);

        g.apply_conntrack(&listing(31_000), t + 3 * SEC);
        let map = g.snapshot(t + 3 * SEC);
        let e = edge(&map, "demo/Pod/probe", "demo/Deployment/nginx");
        assert_eq!(e.total_bytes, 30_000);
        assert!((e.bytes_rate.unwrap() - 10_000.0).abs() < 1.0);
    }

    #[test]
    fn throughput_holds_steady_whatever_the_listing_phase() {
        let mut g = TrafficGraph::new();
        let t = ingest_all(&mut g, &[SYN, SYN_ACK]);
        let listing = |bytes: u64| {
            conntrack::parse_line(&format!(
                "TCP IN 10.48.0.69:44972 -> 10.48.0.12:80 Bytes={}",
                bytes
            ))
            .unwrap()
        };
        // 5 KB/s, listed every 5 s
        for i in 0..6 {
            g.apply_conntrack(&[listing(i * 25_000)], t + i as i64 * 5 * SEC);
        }
        let last = t + 25 * SEC;
        // The window edge falls between listings and right on one: same rate
        for offset in [0, SEC, 3 * SEC, 12 * SEC] {
            let map = g.snapshot(last + offset);
            let rate = map.edges[0].bytes_rate.unwrap();
            assert!(
                (rate - 5_000.0).abs() < 1.0,
                "{} at +{}s",
                rate,
                offset / SEC
            );
        }
    }

    #[test]
    fn busy_edges_keep_every_connection_in_the_rate() {
        let mut g = TrafficGraph::new();
        let t = ingest_all(&mut g, &[SYN, SYN_ACK]);
        // More connections on one pair than the sample cap
        let listing = |bytes: u64| -> Vec<CtEntry> {
            (0..MAX_SAMPLES as u16 + 500)
                .map(|port| {
                    conntrack::parse_line(&format!(
                        "TCP IN 10.48.0.69:{} -> 10.48.0.12:80 Bytes={}",
                        10_000 + port,
                        bytes
                    ))
                    .unwrap()
                })
                .collect()
        };
        g.apply_conntrack(&listing(0), t);
        g.apply_conntrack(&listing(100), t + 5 * SEC);
        let map = g.snapshot(t + 5 * SEC);
        let expected = (MAX_SAMPLES + 500) as f64 * 100.0 / 5.0;
        assert_eq!(map.edges[0].bytes_rate, Some(expected));
    }

    #[test]
    fn reports_when_the_datapath_does_not_count_bytes() {
        let mut g = TrafficGraph::new();
        let off =
            conntrack::parse_line("TCP IN 10.0.0.1:1 -> 10.0.0.2:2 expires=1 Packets=0 Bytes=0")
                .unwrap();
        assert_eq!(g.snapshot(0).bytes, BytesState::Waiting);
        g.apply_conntrack(&[off], 0);
        let map = g.snapshot(0);
        assert_eq!(map.bytes, BytesState::NotCounted);
    }

    #[test]
    fn a_reused_port_starts_a_new_connection() {
        let mut g = TrafficGraph::new();
        let syn = parse_line(SYN).unwrap();
        let mut fin = syn.clone();
        fin.flags = Default::default();
        fin.flags.fin = true;
        fin.flags.ack = true;
        let mut again = syn.clone();
        again.time_ns += SEC;
        g.ingest(&syn);
        g.ingest(&fin);
        g.ingest(&again);
        let map = g.snapshot(again.time_ns);
        assert_eq!(map.edges[0].total_connections, 2);
    }

    #[test]
    fn replies_follow_the_connection_when_identities_differ_by_direction() {
        // Ingress through the node: the request arrives as "outside", the
        // answer leaves towards "the node"
        let request = r#"{"flow":{"time":"2026-11-26T22:54:40.924000000Z","verdict":"FORWARDED","IP":{"source":"10.48.0.51","destination":"10.48.0.79"},"l4":{"TCP":{"source_port":35461,"destination_port":8000,"flags":{"PSH":true,"ACK":true}}},"source":{"identity":2},"destination":{"identity":7081,"namespace":"kube-system","pod_name":"traefik-6674f7f745-qk2b6","workloads":[{"name":"traefik","kind":"Deployment"}]},"is_reply":false}}"#;
        let answer = r#"{"flow":{"time":"2026-11-26T22:54:40.924400000Z","verdict":"FORWARDED","IP":{"source":"10.48.0.79","destination":"10.48.0.51"},"l4":{"TCP":{"source_port":8000,"destination_port":35461,"flags":{"PSH":true,"ACK":true}}},"source":{"identity":7081,"namespace":"kube-system","pod_name":"traefik-6674f7f745-qk2b6","workloads":[{"name":"traefik","kind":"Deployment"}]},"destination":{"identity":1},"is_reply":true}}"#;
        let mut g = TrafficGraph::new();
        let t = ingest_all(&mut g, &[request, answer]);
        let bytes = conntrack::parse_line(
            "TCP IN 10.48.0.51:35461 -> 10.48.0.79:8000 expires=1 Packets=4 Bytes=0",
        )
        .unwrap();
        g.apply_conntrack(&[bytes], t);
        let grown = CtEntry {
            bytes: 2_000,
            ..bytes
        };
        g.apply_conntrack(&[grown], t + SEC);
        let map = g.snapshot(t + SEC);
        assert_eq!(map.edges.len(), 1, "{:?}", map.edges);
        let e = edge(&map, "reserved:world", "kube-system/Deployment/traefik");
        assert_eq!(e.total_bytes, 2_000);
    }

    #[test]
    fn hiding_the_node_drops_its_edges_and_orphans() {
        let mut g = TrafficGraph::new();
        let t = ingest_all(&mut g, &[PROBE_FROM_NODE, SYN, SYN_ACK]);
        let map = g.snapshot(t);
        assert_eq!((map.nodes.len(), map.edges.len()), (4, 2));
        assert!(map.has_host_traffic());

        let services = map.without_host();
        assert!(!services.has_host_traffic());
        assert_eq!(services.edges.len(), 1);
        // coredns only talked to the node
        assert_eq!(services.nodes.len(), 2);
        let e = &services.edges[0];
        assert_eq!(services.nodes[e.from].name, "probe");
        assert_eq!(services.nodes[e.to].name, "nginx");
    }

    #[test]
    fn percentiles_use_nearest_rank() {
        let samples: VecDeque<(i64, i64)> = (1..=100).map(|i| (0, i * 1_000)).collect();
        let l = latency(&samples, 0).unwrap();
        assert_eq!(l.p50, Duration::from_micros(50));
        assert_eq!(l.p95, Duration::from_micros(95));
        assert_eq!(l.max, Duration::from_micros(100));
        assert_eq!(l.samples, 100);
        assert!(latency(&VecDeque::new(), 0).is_none());
    }
}
