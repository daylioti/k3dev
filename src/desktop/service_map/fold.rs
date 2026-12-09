//! Namespaces folded away on the service map: collapsed into one card that
//! carries their traffic, or hidden with it.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::traffic::{EdgeHealth, Latency, MapEdge, MapNode, NodeKind, ServiceMap};

/// `kind_label` of the card a collapsed namespace becomes
pub const NAMESPACE_KIND: &str = "Namespace";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Folded {
    pub map: ServiceMap,
    /// Per node: how many workloads a collapsed namespace's card stands for,
    /// 0 for any other node
    pub members: Vec<usize>,
    /// Per edge: how many pairs it combines (more than one only where a
    /// collapsed namespace merged them)
    pub pairs: Vec<usize>,
}

fn in_namespace(node: &MapNode) -> bool {
    matches!(node.kind, NodeKind::Workload | NodeKind::Pod)
}

/// The map with the `hidden` namespaces left out and each `collapsed` one
/// folded into a single node. A node left with no edges (it only talked to
/// hidden namespaces) goes too.
pub fn fold(map: &ServiceMap, collapsed: &BTreeSet<String>, hidden: &BTreeSet<String>) -> Folded {
    let mut nodes: Vec<MapNode> = Vec::new();
    let mut members: Vec<usize> = Vec::new();
    let mut remap: Vec<Option<usize>> = vec![None; map.nodes.len()];
    let mut namespace_node: HashMap<&str, usize> = HashMap::new();
    for (i, node) in map.nodes.iter().enumerate() {
        let ns = node.namespace.as_str();
        if in_namespace(node) && hidden.contains(ns) {
            continue;
        }
        if in_namespace(node) && collapsed.contains(ns) {
            let at = *namespace_node.entry(ns).or_insert_with(|| {
                nodes.push(MapNode {
                    id: format!("namespace:{}", ns),
                    name: ns.to_string(),
                    namespace: ns.to_string(),
                    kind: NodeKind::Workload,
                    kind_label: NAMESPACE_KIND.into(),
                });
                members.push(0);
                nodes.len() - 1
            });
            members[at] += 1;
            remap[i] = Some(at);
        } else {
            remap[i] = Some(nodes.len());
            nodes.push(node.clone());
            members.push(0);
        }
    }

    let mut edges: Vec<MapEdge> = Vec::new();
    let mut pairs: Vec<usize> = Vec::new();
    let mut index: HashMap<(usize, usize), usize> = HashMap::new();
    for e in &map.edges {
        let (Some(from), Some(to)) = (
            remap.get(e.from).copied().flatten(),
            remap.get(e.to).copied().flatten(),
        ) else {
            continue;
        };
        match index.get(&(from, to)) {
            Some(&at) => {
                merge(&mut edges[at], e);
                pairs[at] += 1;
            }
            None => {
                index.insert((from, to), edges.len());
                edges.push(MapEdge {
                    from,
                    to,
                    ..e.clone()
                });
                pairs.push(1);
            }
        }
    }

    // Drop nodes nothing connects to any more
    let mut used = vec![false; nodes.len()];
    for e in &edges {
        used[e.from] = true;
        used[e.to] = true;
    }
    let mut keep = vec![None; nodes.len()];
    let (mut kept_nodes, mut kept_members) = (Vec::new(), Vec::new());
    for (i, node) in nodes.into_iter().enumerate() {
        if used[i] {
            keep[i] = Some(kept_nodes.len());
            kept_nodes.push(node);
            kept_members.push(members[i]);
        }
    }
    for e in &mut edges {
        e.from = keep[e.from].unwrap_or(0);
        e.to = keep[e.to].unwrap_or(0);
    }

    Folded {
        map: ServiceMap {
            nodes: kept_nodes,
            edges,
            flows: map.flows,
            bytes: map.bytes,
        },
        members: kept_members,
        pairs,
    }
}

/// Adds `b`'s traffic to `a`. Rates and counts add up; timings keep the
/// slowest pair's, since percentiles of separate pairs don't combine.
fn merge(a: &mut MapEdge, b: &MapEdge) {
    for port in &b.ports {
        if !a.ports.contains(port) {
            a.ports.push(port.clone());
        }
    }
    for service in &b.services {
        if !a.services.contains(service) {
            a.services.push(service.clone());
        }
    }
    a.conn_rate += b.conn_rate;
    a.bytes_rate = match (a.bytes_rate, b.bytes_rate) {
        (Some(x), Some(y)) => Some(x + y),
        (x, y) => x.or(y),
    };
    a.response = slowest(a.response, b.response);
    a.connect = slowest(a.connect, b.connect);
    a.resets += b.resets;
    a.drops += b.drops;
    if a.drop_reason.is_none() {
        a.drop_reason = b.drop_reason.clone();
    }
    a.opened_recent += b.opened_recent;
    a.total_connections += b.total_connections;
    a.total_bytes += b.total_bytes;
    a.idle = a.idle.min(b.idle);
}

fn slowest(a: Option<Latency>, b: Option<Latency>) -> Option<Latency> {
    match (a, b) {
        (Some(a), Some(b)) => Some(Latency {
            p50: a.p50.max(b.p50),
            p95: a.p95.max(b.p95),
            max: a.max.max(b.max),
            samples: a.samples + b.samples,
        }),
        (x, y) => x.or(y),
    }
}

/// One namespace with traffic, for the list in the side panel
#[derive(Debug, Clone, PartialEq)]
pub struct NamespaceInfo {
    pub name: String,
    pub workloads: usize,
    /// Worst health of the pairs touching it
    pub health: EdgeHealth,
    /// New connections per second into it from other namespaces and outside
    pub rate_in: f64,
}

/// Every namespace in `map` (unfolded), by name.
pub fn namespaces(map: &ServiceMap) -> Vec<NamespaceInfo> {
    let mut by_name: BTreeMap<&str, NamespaceInfo> = BTreeMap::new();
    for node in map.nodes.iter().filter(|n| in_namespace(n)) {
        by_name
            .entry(node.namespace.as_str())
            .or_insert_with(|| NamespaceInfo {
                name: node.namespace.clone(),
                workloads: 0,
                health: EdgeHealth::Idle,
                rate_in: 0.0,
            })
            .workloads += 1;
    }
    let ns_of = |i: usize| {
        map.nodes
            .get(i)
            .filter(|n| in_namespace(n))
            .map(|n| n.namespace.as_str())
    };
    for e in &map.edges {
        let (from, to) = (ns_of(e.from), ns_of(e.to));
        for ns in [from, to].into_iter().flatten() {
            if let Some(info) = by_name.get_mut(ns) {
                info.health = info.health.max(e.health());
            }
        }
        if let Some(to) = to {
            if from != Some(to) {
                if let Some(info) = by_name.get_mut(to) {
                    info.rate_in += e.conn_rate;
                }
            }
        }
    }
    by_name.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn node(name: &str, ns: &str, kind: NodeKind) -> MapNode {
        MapNode {
            id: format!("{}/{}", ns, name),
            name: name.into(),
            namespace: ns.into(),
            kind,
            kind_label: "Deployment".into(),
        }
    }

    fn edge(from: usize, to: usize, rate: f64, p95_ms: Option<u64>) -> MapEdge {
        MapEdge {
            from,
            to,
            ports: vec!["80/TCP".into()],
            services: Vec::new(),
            conn_rate: rate,
            bytes_rate: Some(100.0),
            response: p95_ms.map(|ms| Latency {
                p50: Duration::from_millis(ms / 2),
                p95: Duration::from_millis(ms),
                max: Duration::from_millis(ms * 2),
                samples: 10,
            }),
            connect: None,
            resets: 0,
            drops: 0,
            drop_reason: None,
            opened_recent: 5,
            total_connections: 50,
            total_bytes: 1000,
            idle: Duration::from_secs(1),
        }
    }

    const W: NodeKind = NodeKind::Workload;

    /// outside → shop/web → shop/api → billing/pay, billing/pay → billing/ledger,
    /// shop/api → kube-system/dns
    fn map() -> ServiceMap {
        ServiceMap {
            nodes: vec![
                node("outside", "", NodeKind::Outside),
                node("web", "shop", W),
                node("api", "shop", W),
                node("pay", "billing", W),
                node("ledger", "billing", W),
                node("dns", "kube-system", W),
            ],
            edges: vec![
                edge(0, 1, 2.0, None),
                edge(1, 2, 3.0, Some(20)),
                edge(2, 3, 1.0, Some(40)),
                edge(3, 4, 4.0, Some(600)),
                edge(2, 5, 5.0, None),
            ],
            ..Default::default()
        }
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn nothing_folded_is_the_same_map() {
        let m = map();
        let f = fold(&m, &BTreeSet::new(), &BTreeSet::new());
        assert_eq!(f.map, m);
        assert_eq!(f.members, vec![0; 6]);
        assert_eq!(f.pairs, vec![1; 5]);
    }

    #[test]
    fn collapsing_merges_a_namespace_and_its_traffic() {
        let f = fold(&map(), &set(&["shop"]), &BTreeSet::new());
        let names: Vec<&str> = f.map.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["outside", "shop", "pay", "ledger", "dns"]);
        assert_eq!(f.members, vec![0, 2, 0, 0, 0]);
        let shop = &f.map.nodes[1];
        assert_eq!(shop.id, "namespace:shop");
        assert_eq!(shop.kind_label, NAMESPACE_KIND);

        // web → api became traffic inside the namespace
        let inner = f
            .map
            .edges
            .iter()
            .find(|e| e.from == 1 && e.to == 1)
            .unwrap();
        assert_eq!(inner.conn_rate, 3.0);
        assert_eq!(f.map.edges.len(), 5);

        // Two namespaces collapsed: billing's pair turns internal, and its
        // timings keep the slowest pair's
        let f = fold(&map(), &set(&["shop", "billing"]), &BTreeSet::new());
        let billing = f
            .map
            .nodes
            .iter()
            .position(|n| n.name == "billing")
            .unwrap();
        let shop_billing = f
            .map
            .edges
            .iter()
            .position(|e| e.from == 1 && e.to == billing)
            .unwrap();
        assert_eq!(f.pairs[shop_billing], 1);
        let inner = f
            .map
            .edges
            .iter()
            .find(|e| e.from == billing && e.to == billing)
            .unwrap();
        assert_eq!(inner.response.unwrap().p95, Duration::from_millis(600));
    }

    #[test]
    fn merged_pairs_add_up() {
        // web and api both call dns; collapsing shop merges the two pairs
        let mut m = map();
        m.edges.push(edge(1, 5, 1.0, Some(10)));
        m.edges[4].response = Some(Latency {
            p50: Duration::from_millis(3),
            p95: Duration::from_millis(5),
            max: Duration::from_millis(9),
            samples: 4,
        });
        let f = fold(&m, &set(&["shop"]), &BTreeSet::new());
        let dns = f.map.nodes.iter().position(|n| n.name == "dns").unwrap();
        let at = f
            .map
            .edges
            .iter()
            .position(|e| e.from == 1 && e.to == dns)
            .unwrap();
        let e = &f.map.edges[at];
        assert_eq!(f.pairs[at], 2);
        assert_eq!(e.conn_rate, 6.0);
        assert_eq!(e.bytes_rate, Some(200.0));
        assert_eq!(e.total_connections, 100);
        let r = e.response.unwrap();
        assert_eq!((r.p95, r.samples), (Duration::from_millis(10), 14));
    }

    #[test]
    fn hiding_drops_a_namespace_and_what_only_talked_to_it() {
        let f = fold(&map(), &BTreeSet::new(), &set(&["shop"]));
        let names: Vec<&str> = f.map.nodes.iter().map(|n| n.name.as_str()).collect();
        // outside only called shop, dns was only called by it
        assert_eq!(names, vec!["pay", "ledger"]);
        assert_eq!(f.map.edges.len(), 1);
        assert_eq!((f.map.edges[0].from, f.map.edges[0].to), (0, 1));
    }

    #[test]
    fn lists_namespaces_with_their_health() {
        let list = namespaces(&map());
        let names: Vec<&str> = list.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["billing", "kube-system", "shop"]);
        assert_eq!(list[0].workloads, 2);
        // ledger answers slowly
        assert_eq!(list[0].health, EdgeHealth::Slow);
        // into shop: outside → web (2/s); web → api stays inside
        assert_eq!(list[2].rate_in, 2.0);
        assert_eq!(list[2].health, EdgeHealth::Ok);
    }
}
