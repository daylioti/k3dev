//! Folding the watcher's samples into a service map.
//!
//! The watcher reports pairs of pods; the map joins workloads (a pod's owning
//! Deployment, StatefulSet…), bare pods, the node itself and the world
//! outside. Pods of one workload share a node, so their pairs add up.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::time::Duration;

use super::watch::{Addr, End, Proto, Sample};

/// Rates (requests/s, bytes/s) cover this much recent time.
pub const RATE_WINDOW: Duration = Duration::from_secs(10);
/// Latencies and error counts cover this much recent time.
pub const LATENCY_WINDOW: Duration = Duration::from_secs(60);
/// An edge with no traffic for this long leaves the map.
const EDGE_RETENTION: Duration = Duration::from_secs(15 * 60);
/// Upper bound on timings kept per series of one edge.
const MAX_SAMPLES: usize = 4096;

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
    /// A Service nothing answered for: it has no ready pods
    Service,
    /// A pod address nobody holds (e.g. of a deleted pod)
    Gone,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EdgeHealth {
    /// Nothing within the rate window
    Idle,
    Ok,
    /// Slow answers (p95 response at or above `SLOW_RESPONSE`)
    Slow,
    /// Connections nobody answered, or most of them ending in a reset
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
    /// Requests per second: each time the client sent something and the
    /// server's turn came, on new and on reused connections alike
    pub request_rate: f64,
    /// Bytes per second, both directions
    pub bytes_rate: f64,
    /// First packet of a request → first packet of its answer
    pub response: Option<Latency>,
    /// SYN → SYN-ACK
    pub connect: Option<Latency>,
    /// Connections reset within the latency window
    pub resets: u64,
    /// Connection attempts nobody answered within the latency window
    pub unanswered: u64,
    /// Opened within the latency window, for comparing against resets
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

    pub fn health(&self) -> EdgeHealth {
        if self.unanswered > 0 || (self.resets > 0 && self.resets * 2 >= self.opened_recent.max(1))
        {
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
    /// Requests seen so far
    pub requests: u64,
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
    /// the API server tie the node to nearly every workload, which buries the traffic between services.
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
            requests: self.requests,
        }
    }

    /// Whether any edge touches the node itself
    pub fn has_host_traffic(&self) -> bool {
        self.edges.iter().any(|e| {
            self.nodes[e.from].kind == NodeKind::Host || self.nodes[e.to].kind == NodeKind::Host
        })
    }
}

type EdgeKey = (String, String);

/// Counts by the time they were reported
#[derive(Default)]
struct Counts(VecDeque<(i64, u64)>);

impl Counts {
    fn add(&mut self, t: i64, n: u64) {
        match self.0.back_mut() {
            _ if n == 0 => {}
            // Several pairs of pods share an edge
            Some((last, count)) if *last == t => *count += n,
            _ => self.0.push_back((t, n)),
        }
    }

    /// Total reported after `from`
    fn since(&self, from: i64) -> u64 {
        self.0
            .iter()
            .filter(|(t, _)| *t > from)
            .map(|(_, n)| n)
            .sum()
    }

    fn expire(&mut self, before: i64) {
        while self.0.front().is_some_and(|(t, _)| *t < before) {
            self.0.pop_front();
        }
    }
}

#[derive(Default)]
struct EdgeAcc {
    ports: BTreeSet<(u16, Proto)>,
    services: BTreeSet<String>,
    opened: Counts,
    requests: Counts,
    resets: Counts,
    unanswered: Counts,
    bytes: Counts,
    /// (reported at, nanoseconds)
    response: VecDeque<(i64, u64)>,
    connect: VecDeque<(i64, u64)>,
    total_connections: u64,
    total_bytes: u64,
    last_ns: i64,
}

fn nanos(d: Duration) -> i64 {
    d.as_nanos() as i64
}

fn add_timings(series: &mut VecDeque<(i64, u64)>, t: i64, values: &[u64]) {
    series.extend(values.iter().map(|v| (t, *v)));
    let excess = series.len().saturating_sub(MAX_SAMPLES);
    series.drain(..excess);
}

/// Names from the Kubernetes API, for what the watcher only knows by address
/// or pod name.
#[derive(Default)]
pub struct Names {
    /// (namespace, pod) → owning (kind, name)
    pub owners: HashMap<(String, String), (String, String)>,
    /// Service address → "name.namespace"
    pub services: HashMap<Addr, String>,
}

impl Names {
    /// The map node an end of a pair belongs to
    fn describe(&self, end: &End, port: u16) -> MapNode {
        let reserved = |id: &str, name: &str, kind: NodeKind, label: &str| MapNode {
            id: format!("reserved:{}", id),
            name: name.into(),
            namespace: String::new(),
            kind,
            kind_label: label.into(),
        };
        match end {
            End::Pod { namespace, name } => {
                let owner = self.owners.get(&(namespace.clone(), name.clone()));
                let (kind, owner) = match owner {
                    Some((kind, owner)) => (kind.as_str(), owner),
                    None => ("Pod", name),
                };
                MapNode {
                    id: format!("{}/{}/{}", namespace, kind, owner),
                    name: owner.clone(),
                    namespace: namespace.clone(),
                    kind: if kind == "Pod" {
                        NodeKind::Pod
                    } else {
                        NodeKind::Workload
                    },
                    kind_label: kind.to_string(),
                }
            }
            End::Node => reserved("host", "node", NodeKind::Host, "Host"),
            End::Gone => reserved("gone", "gone pod", NodeKind::Gone, "Unknown"),
            End::Ip(ip) => match self.services.get(&Addr { ip: *ip, port }) {
                Some(service) => {
                    let (name, namespace) = service.split_once('.').unwrap_or((service, ""));
                    MapNode {
                        id: format!("{}/Service/{}", namespace, name),
                        name: name.to_string(),
                        namespace: namespace.to_string(),
                        kind: NodeKind::Service,
                        kind_label: "Service".into(),
                    }
                }
                None => reserved("world", "outside", NodeKind::Outside, "External"),
            },
        }
    }
}

/// Accumulated state behind the map. Times are the watcher's, in Unix
/// nanoseconds.
#[derive(Default)]
pub struct TrafficGraph {
    nodes: HashMap<String, MapNode>,
    edges: HashMap<EdgeKey, EdgeAcc>,
    /// First sample of the current stream
    since: Option<i64>,
    now: i64,
    requests: u64,
}

impl TrafficGraph {
    pub fn new() -> Self {
        Self::default()
    }

    /// A new watcher took over; nothing was counted in between.
    pub fn restart(&mut self) {
        self.since = None;
    }

    pub fn ingest(&mut self, sample: &Sample, names: &Names) {
        let t = sample.t;
        self.now = t;
        self.since.get_or_insert(t);

        for pair in &sample.pairs {
            let from = names.describe(&pair.from, pair.port);
            let to = names.describe(&pair.to, pair.port);
            let key = (from.id.clone(), to.id.clone());
            for node in [from, to] {
                self.nodes.entry(node.id.clone()).or_insert(node);
            }
            let edge = self.edges.entry(key).or_default();
            edge.ports.insert((pair.port, pair.proto));
            edge.services.extend(
                pair.dialled
                    .iter()
                    .filter_map(|a| names.services.get(a))
                    .cloned(),
            );
            edge.opened.add(t, pair.opened);
            edge.requests.add(t, pair.requests);
            edge.resets.add(t, pair.resets);
            edge.unanswered.add(t, pair.unanswered);
            edge.bytes.add(t, pair.bytes);
            add_timings(&mut edge.response, t, &pair.response);
            add_timings(&mut edge.connect, t, &pair.connect);
            edge.total_connections += pair.opened;
            edge.total_bytes += pair.bytes;
            self.requests += pair.requests;
            // A pair the kernel merely remembers talked before the map
            // opened: show it, but not as busy
            let seen = if pair.has_traffic() {
                t
            } else {
                t - nanos(RATE_WINDOW)
            };
            edge.last_ns = edge.last_ns.max(seen);
        }
        self.expire();
    }

    fn expire(&mut self) {
        let from = self.now - nanos(LATENCY_WINDOW);
        for edge in self.edges.values_mut() {
            for counts in [
                &mut edge.opened,
                &mut edge.requests,
                &mut edge.resets,
                &mut edge.unanswered,
                &mut edge.bytes,
            ] {
                counts.expire(from);
            }
            for series in [&mut edge.response, &mut edge.connect] {
                while series.front().is_some_and(|(t, _)| *t < from) {
                    series.pop_front();
                }
            }
        }
        let now = self.now;
        self.edges
            .retain(|_, e| now - e.last_ns <= nanos(EDGE_RETENTION));
    }

    /// The map as of the last sample: rates over `RATE_WINDOW`, latencies and
    /// errors over `LATENCY_WINDOW`.
    pub fn snapshot(&self) -> ServiceMap {
        let now = self.now;
        let rate_from = now - nanos(RATE_WINDOW);
        // Right after the stream starts the window is only partly covered
        let covered = self
            .since
            .map_or(0, |s| now - s)
            .clamp(nanos(Duration::from_secs(1)), nanos(RATE_WINDOW));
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
                let rate =
                    |counts: &Counts| counts.since(rate_from) as f64 / (covered as f64 / 1e9);
                let recent = |counts: &Counts| counts.since(i64::MIN);
                MapEdge {
                    from: index[&key.0],
                    to: index[&key.1],
                    ports: e
                        .ports
                        .iter()
                        .map(|(port, proto)| format!("{}/{}", port, proto.as_str()))
                        .collect(),
                    services: e.services.iter().cloned().collect(),
                    request_rate: rate(&e.requests),
                    bytes_rate: rate(&e.bytes),
                    response: latency(&e.response),
                    connect: latency(&e.connect),
                    resets: recent(&e.resets),
                    unanswered: recent(&e.unanswered),
                    opened_recent: recent(&e.opened),
                    total_connections: e.total_connections,
                    total_bytes: e.total_bytes,
                    idle: Duration::from_nanos((now - e.last_ns).max(0) as u64),
                }
            })
            .collect();

        ServiceMap {
            nodes,
            edges,
            requests: self.requests,
        }
    }
}

fn latency(samples: &VecDeque<(i64, u64)>) -> Option<Latency> {
    let mut values: Vec<u64> = samples.iter().map(|(_, d)| *d).collect();
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let n = values.len();
    // Nearest-rank percentile
    let pick = |q: f64| values[((q * n as f64).ceil() as usize).clamp(1, n) - 1];
    Some(Latency {
        p50: Duration::from_nanos(pick(0.50)),
        p95: Duration::from_nanos(pick(0.95)),
        max: Duration::from_nanos(values[n - 1]),
        samples: n,
    })
}

#[cfg(test)]
mod tests {
    use super::super::watch::Pair;
    use super::*;
    use std::net::Ipv4Addr;

    const SEC: i64 = 1_000_000_000;
    const VIP: Addr = Addr {
        ip: Ipv4Addr::new(10, 43, 0, 9),
        port: 80,
    };

    fn pod(name: &str) -> End {
        End::Pod {
            namespace: "demo".into(),
            name: name.into(),
        }
    }

    fn names() -> Names {
        let owned = |pod: &str, name: &str| {
            (
                ("demo".to_string(), pod.to_string()),
                ("Deployment".to_string(), name.to_string()),
            )
        };
        Names {
            owners: HashMap::from([owned("web-1", "web"), owned("web-2", "web")]),
            services: HashMap::from([(VIP, "web.demo".to_string())]),
        }
    }

    fn pair(from: End, to: End) -> Pair {
        Pair {
            from,
            to,
            port: 80,
            proto: Proto::Tcp,
            dialled: Vec::new(),
            opened: 0,
            requests: 0,
            resets: 0,
            unanswered: 0,
            bytes: 0,
            connect: Vec::new(),
            response: Vec::new(),
        }
    }

    fn sample(t: i64, pairs: Vec<Pair>) -> Sample {
        Sample {
            t: t * SEC,
            lost: 0,
            pairs,
        }
    }

    fn edge<'a>(map: &'a ServiceMap, from: &str, to: &str) -> &'a MapEdge {
        let i = map
            .find_edge(&(from.to_string(), to.to_string()))
            .unwrap_or_else(|| panic!("no edge {} -> {} in {:?}", from, to, map.nodes));
        &map.edges[i]
    }

    #[test]
    fn pods_of_a_workload_share_a_node_and_add_up() {
        let mut g = TrafficGraph::new();
        let to = |name: &str, took: u64| Pair {
            dialled: vec![VIP],
            opened: 1,
            requests: 3,
            connect: vec![20_000],
            response: vec![took],
            ..pair(pod("probe"), pod(name))
        };
        g.ingest(
            &sample(100, vec![to("web-1", 1_000_000), to("web-2", 3_000_000)]),
            &names(),
        );
        let map = g.snapshot();
        let e = edge(&map, "demo/Pod/probe", "demo/Deployment/web");
        assert_eq!(map.edges.len(), 1);
        assert_eq!(e.ports, vec!["80/TCP"]);
        assert_eq!(e.services, vec!["web.demo"]);
        assert_eq!(e.total_connections, 2);
        assert_eq!(e.request_rate, 6.0);
        assert_eq!(e.response.unwrap().max, Duration::from_millis(3));
        assert_eq!(e.connect.unwrap().samples, 2);
        assert_eq!(e.health(), EdgeHealth::Ok);
        assert_eq!(map.nodes[e.to].kind, NodeKind::Workload);
        assert_eq!(map.nodes[e.from].kind, NodeKind::Pod);
        assert_eq!(map.requests, 6);
    }

    #[test]
    fn remembered_connections_show_up_idle() {
        let mut g = TrafficGraph::new();
        g.ingest(
            &sample(100, vec![pair(pod("probe"), pod("web-1"))]),
            &names(),
        );
        let map = g.snapshot();
        assert_eq!(map.edges[0].health(), EdgeHealth::Idle);
        // Listed again by the next watcher: no older than it was
        let busy = Pair {
            requests: 1,
            ..pair(pod("probe"), pod("web-1"))
        };
        g.ingest(&sample(101, vec![busy]), &names());
        g.restart();
        g.ingest(
            &sample(102, vec![pair(pod("probe"), pod("web-1"))]),
            &names(),
        );
        assert!(g.snapshot().edges[0].is_active());
    }

    #[test]
    fn rates_cover_the_recent_window_and_age_out() {
        let mut g = TrafficGraph::new();
        for t in 100..=120 {
            let busy = Pair {
                requests: 2,
                bytes: 5_000,
                ..pair(pod("probe"), pod("web-1"))
            };
            g.ingest(&sample(t, vec![busy]), &names());
        }
        let map = g.snapshot();
        assert_eq!(map.edges[0].request_rate, 2.0);
        assert_eq!(map.edges[0].bytes_rate, 5_000.0);

        g.ingest(&sample(150, vec![]), &names());
        let map = g.snapshot();
        assert_eq!(map.edges[0].request_rate, 0.0);
        assert_eq!(map.edges[0].health(), EdgeHealth::Idle);

        g.ingest(&sample(120 + 16 * 60, vec![]), &names());
        let map = g.snapshot();
        assert!(map.edges.is_empty() && map.nodes.is_empty());
    }

    #[test]
    fn resets_and_silence_mark_an_edge_failing() {
        let mut g = TrafficGraph::new();
        let refused = Pair {
            opened: 2,
            resets: 1,
            ..pair(pod("probe"), pod("web-1"))
        };
        // A Service without pods is named, a real outside address is not
        let silent = |ip| Pair {
            opened: 9,
            unanswered: 1,
            ..pair(pod("probe"), End::Ip(ip))
        };
        g.ingest(
            &sample(
                100,
                vec![refused, silent(VIP.ip), silent(Ipv4Addr::new(1, 1, 1, 1))],
            ),
            &names(),
        );
        let map = g.snapshot();
        assert_eq!(map.edges.len(), 3);
        assert!(map.edges.iter().all(|e| e.health() == EdgeHealth::Failing));
        let e = edge(&map, "demo/Pod/probe", "demo/Service/web");
        assert_eq!(map.nodes[e.to].kind, NodeKind::Service);
        edge(&map, "demo/Pod/probe", "reserved:world");
    }

    #[test]
    fn hiding_the_node_drops_its_edges_and_orphans() {
        let mut g = TrafficGraph::new();
        g.ingest(
            &sample(
                100,
                vec![
                    pair(End::Node, pod("dns")),
                    pair(pod("probe"), pod("web-1")),
                ],
            ),
            &names(),
        );
        let map = g.snapshot();
        assert_eq!((map.nodes.len(), map.edges.len()), (4, 2));
        assert!(map.has_host_traffic());

        let services = map.without_host();
        assert!(!services.has_host_traffic());
        assert_eq!((services.nodes.len(), services.edges.len()), (2, 1));
        let e = &services.edges[0];
        assert_eq!(services.nodes[e.from].name, "probe");
        assert_eq!(services.nodes[e.to].name, "web");
    }

    #[test]
    fn percentiles_use_nearest_rank() {
        let samples: VecDeque<(i64, u64)> = (1..=100).map(|i| (0, i * 1_000)).collect();
        let l = latency(&samples).unwrap();
        assert_eq!(l.p50, Duration::from_micros(50));
        assert_eq!(l.p95, Duration::from_micros(95));
        assert_eq!(l.max, Duration::from_micros(100));
        assert_eq!(l.samples, 100);
        assert!(latency(&VecDeque::new()).is_none());
    }
}
