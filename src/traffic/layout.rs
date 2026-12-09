//! Column layout for the service map: callers to the left of what they call.
//!
//! A small layered ("Sugiyama") layout: cycles are broken by reversing back
//! edges, each node sits one column right of its furthest caller, and rows
//! within a column are ordered by the average row of their neighbours to cut
//! down on crossing edges. Deterministic for a given map, so the picture holds
//! still while the numbers update.

use std::collections::BTreeSet;

use super::graph::ServiceMap;

/// Down-and-up passes of the crossing reduction
const SWEEPS: usize = 4;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Layout {
    /// Node indices per column, left to right, each top to bottom
    pub columns: Vec<Vec<usize>>,
    /// (column, row) of each node
    pub position: Vec<(usize, usize)>,
}

impl Layout {
    pub fn rows(&self) -> usize {
        self.columns.iter().map(Vec::len).max().unwrap_or(0)
    }
}

pub fn layout(map: &ServiceMap) -> Layout {
    let n = map.nodes.len();
    if n == 0 {
        return Layout::default();
    }
    // Sources (outside, the node) first, then by name: the visiting order
    // decides which edge of a cycle counts as the back edge
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|a, b| {
        let (a, b) = (&map.nodes[*a], &map.nodes[*b]);
        (a.kind, &a.namespace, &a.name).cmp(&(b.kind, &b.namespace, &b.name))
    });

    let pairs: BTreeSet<(usize, usize)> = map
        .pairs()
        .into_iter()
        .filter(|(a, b)| a != b && *a < n && *b < n)
        .collect();
    let dag = acyclic(n, &order, &pairs);

    let mut succ = vec![Vec::new(); n];
    let mut pred = vec![Vec::new(); n];
    for &(a, b) in &dag {
        succ[a].push(b);
        pred[b].push(a);
    }

    let column = longest_path(n, &order, &succ, &pred);
    let width = column.iter().max().map_or(1, |c| c + 1);
    let mut columns: Vec<Vec<usize>> = vec![Vec::new(); width];
    for &v in &order {
        columns[column[v]].push(v);
    }

    // Neighbours in either direction pull a node towards their rows
    let mut neighbours = vec![Vec::new(); n];
    for &(a, b) in &pairs {
        neighbours[a].push(b);
        neighbours[b].push(a);
    }
    let mut rank = vec![0.0f64; n];
    let set_ranks = |columns: &Vec<Vec<usize>>, rank: &mut Vec<f64>| {
        for col in columns {
            for (row, &v) in col.iter().enumerate() {
                // Centred and scaled, so short and tall columns compare
                rank[v] = (row as f64 + 0.5) / col.len() as f64;
            }
        }
    };
    set_ranks(&columns, &mut rank);
    for sweep in 0..SWEEPS * 2 {
        let indices: Vec<usize> = if sweep % 2 == 0 {
            (1..width).collect()
        } else {
            (0..width.saturating_sub(1)).rev().collect()
        };
        for c in indices {
            let mut keyed: Vec<(f64, usize, usize)> = columns[c]
                .iter()
                .enumerate()
                .map(|(row, &v)| {
                    let near: Vec<f64> = neighbours[v]
                        .iter()
                        .filter(|u| column[**u] != c)
                        .map(|u| rank[*u])
                        .collect();
                    let key = if near.is_empty() {
                        rank[v]
                    } else {
                        near.iter().sum::<f64>() / near.len() as f64
                    };
                    (key, row, v)
                })
                .collect();
            keyed.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            columns[c] = keyed.into_iter().map(|(_, _, v)| v).collect();
            let len = columns[c].len() as f64;
            for (row, &v) in columns[c].iter().enumerate() {
                rank[v] = (row as f64 + 0.5) / len;
            }
        }
    }

    let mut position = vec![(0, 0); n];
    for (c, col) in columns.iter().enumerate() {
        for (row, &v) in col.iter().enumerate() {
            position[v] = (c, row);
        }
    }
    Layout { columns, position }
}

/// The edges with each back edge (one closing a cycle) reversed.
fn acyclic(
    n: usize,
    order: &[usize],
    pairs: &BTreeSet<(usize, usize)>,
) -> BTreeSet<(usize, usize)> {
    let mut out = vec![Vec::new(); n];
    for &(a, b) in pairs {
        out[a].push(b);
    }
    // 0 unvisited, 1 on the current path, 2 done
    let mut state = vec![0u8; n];
    let mut dag = BTreeSet::new();
    for &start in order {
        if state[start] != 0 {
            continue;
        }
        state[start] = 1;
        let mut stack = vec![(start, 0usize)];
        while let Some((v, i)) = stack.pop() {
            let Some(&w) = out[v].get(i) else {
                state[v] = 2;
                continue;
            };
            stack.push((v, i + 1));
            match state[w] {
                0 => {
                    dag.insert((v, w));
                    state[w] = 1;
                    stack.push((w, 0));
                }
                1 => {
                    dag.insert((w, v));
                }
                _ => {
                    dag.insert((v, w));
                }
            }
        }
    }
    // Reversing a back edge can duplicate an edge already going that way
    dag
}

/// Column of each node: one past its furthest caller.
fn longest_path(n: usize, order: &[usize], succ: &[Vec<usize>], pred: &[Vec<usize>]) -> Vec<usize> {
    let mut indegree: Vec<usize> = pred.iter().map(Vec::len).collect();
    let mut column = vec![0usize; n];
    let mut ready: Vec<usize> = order
        .iter()
        .copied()
        .filter(|v| indegree[*v] == 0)
        .collect();
    ready.reverse();
    while let Some(v) = ready.pop() {
        for &w in &succ[v] {
            column[w] = column[w].max(column[v] + 1);
            indegree[w] -= 1;
            if indegree[w] == 0 {
                ready.push(w);
            }
        }
    }
    column
}

#[cfg(test)]
mod tests {
    use super::super::graph::{MapEdge, MapNode, NodeKind};
    use super::*;
    use std::time::Duration;

    fn map(names: &[(&str, NodeKind)], edges: &[(usize, usize)]) -> ServiceMap {
        ServiceMap {
            nodes: names
                .iter()
                .map(|(name, kind)| MapNode {
                    id: name.to_string(),
                    name: name.to_string(),
                    namespace: String::new(),
                    kind: *kind,
                    kind_label: String::new(),
                })
                .collect(),
            edges: edges
                .iter()
                .map(|&(from, to)| MapEdge {
                    from,
                    to,
                    ports: Vec::new(),
                    services: Vec::new(),
                    conn_rate: 0.0,
                    bytes_rate: None,
                    response: None,
                    connect: None,
                    resets: 0,
                    drops: 0,
                    drop_reason: None,
                    opened_recent: 0,
                    total_connections: 0,
                    total_bytes: 0,
                    idle: Duration::ZERO,
                })
                .collect(),
            ..Default::default()
        }
    }

    const W: NodeKind = NodeKind::Workload;

    #[test]
    fn callers_sit_left_of_what_they_call() {
        // outside → ingress → web → db, web → cache, and ingress → db skips a column
        let m = map(
            &[
                ("db", W),
                ("web", W),
                ("ingress", W),
                ("outside", NodeKind::Outside),
                ("cache", W),
            ],
            &[(3, 2), (2, 1), (1, 0), (1, 4), (2, 0)],
        );
        let l = layout(&m);
        let col = |i: usize| l.position[i].0;
        assert_eq!((col(3), col(2), col(1)), (0, 1, 2));
        assert_eq!((col(0), col(4)), (3, 3));
        assert_eq!(l.columns.len(), 4);
        assert_eq!(l.rows(), 2);
    }

    #[test]
    fn cycles_and_self_calls_still_lay_out() {
        let m = map(
            &[("a", W), ("b", W), ("c", W)],
            &[(0, 1), (1, 2), (2, 0), (1, 1)],
        );
        let l = layout(&m);
        let mut cols: Vec<usize> = l.position.iter().map(|p| p.0).collect();
        cols.sort();
        assert_eq!(cols, vec![0, 1, 2]);
    }

    #[test]
    fn rows_follow_neighbours_to_avoid_crossings() {
        // Two independent chains, given in an order that crosses them
        let m = map(
            &[("a1", W), ("b1", W), ("a2", W), ("b2", W)],
            &[(0, 3), (1, 2)],
        );
        let l = layout(&m);
        // a1 → b2 and b1 → a2 end up on the same rows as their callers
        assert_eq!(l.position[0].1, l.position[3].1);
        assert_eq!(l.position[1].1, l.position[2].1);
    }

    #[test]
    fn is_stable_and_handles_empty_maps() {
        assert_eq!(layout(&ServiceMap::default()), Layout::default());
        let m = map(&[("a", W), ("b", W), ("c", W)], &[(0, 1), (0, 2)]);
        assert_eq!(layout(&m), layout(&m));
    }
}
