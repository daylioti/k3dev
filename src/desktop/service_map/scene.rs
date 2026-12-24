//! Where the service map's pieces sit, in world units (pixels at 100 %
//! zoom), and the camera that puts them on screen.
//!
//! Workloads keep the columns of `traffic::layout` (callers left of what they
//! call) and are grouped into one box per namespace. A box is a band of rows
//! across the columns its workloads use; boxes whose columns don't overlap
//! share a shelf, and shelves stack top to bottom. Rows inside a box follow
//! their neighbours' heights, across boxes too, to cut down on crossings.

use std::collections::{BTreeMap, HashMap};

use crate::traffic::{Layout, MapNode, NodeKind, ServiceMap};

pub const CARD_W: f32 = 212.;
pub const CARD_H: f32 = 56.;
/// Column pitch: a card plus the gap its curves and labels run through
pub const COL_W: f32 = 300.;
/// Row pitch inside a box
pub const ROW_H: f32 = 72.;
/// Space between a box's border and its cards
pub const BOX_PAD: f32 = 14.;
/// Band at the top of a box that holds its label
pub const BOX_HEAD: f32 = 28.;
/// Vertical gap between shelves of boxes
pub const SHELF_GAP: f32 = 36.;
pub const MIN_ZOOM: f32 = 0.15;
pub const MAX_ZOOM: f32 = 2.5;
/// Down-and-up passes of the row ordering
const SWEEPS: usize = 4;
/// How far curves that loop back to the same column swing out
const LOOP: f32 = 44.;

pub type Pt = (f32, f32);

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    pub fn center(&self) -> Pt {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    pub fn contains(&self, p: Pt) -> bool {
        p.0 >= self.x && p.0 <= self.right() && p.1 >= self.y && p.1 <= self.bottom()
    }

    pub fn intersects(&self, o: &Rect) -> bool {
        self.x < o.right() && o.x < self.right() && self.y < o.bottom() && o.y < self.bottom()
    }

    pub fn union(&self, o: &Rect) -> Rect {
        let (x, y) = (self.x.min(o.x), self.y.min(o.y));
        Rect::new(
            x,
            y,
            self.right().max(o.right()) - x,
            self.bottom().max(o.bottom()) - y,
        )
    }

    pub fn inflate(&self, dx: f32, dy: f32) -> Rect {
        Rect::new(
            self.x - dx,
            self.y - dy,
            self.w + 2.0 * dx,
            self.h + 2.0 * dy,
        )
    }
}

/// What a node is grouped by: its namespace, or what it stands for when it
/// isn't a pod.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GroupKey {
    Outside,
    Host,
    Namespace(String),
    Unknown,
}

impl GroupKey {
    pub fn of(node: &MapNode) -> Self {
        match node.kind {
            NodeKind::Outside => Self::Outside,
            NodeKind::Host => Self::Host,
            NodeKind::Gone => Self::Unknown,
            NodeKind::Workload | NodeKind::Pod | NodeKind::Service => {
                Self::Namespace(node.namespace.clone())
            }
        }
    }

    pub fn namespace(&self) -> Option<&str> {
        match self {
            Self::Namespace(ns) => Some(ns),
            _ => None,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Outside => "outside the cluster",
            Self::Host => "node",
            Self::Namespace(ns) => ns,
            Self::Unknown => "unknown",
        }
    }

    /// Traffic enters from outside and from the node, so those come first
    fn rank(&self) -> u8 {
        match self {
            Self::Outside => 0,
            Self::Host => 1,
            Self::Namespace(_) => 2,
            Self::Unknown => 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub key: GroupKey,
    /// Node indices
    pub nodes: Vec<usize>,
    /// Drawn as a labelled box. A collapsed namespace's card stands for the
    /// namespace itself, and nodes outside any namespace label themselves.
    pub boxed: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Arrangement {
    /// Top-left of each node's card
    pub cards: Vec<Pt>,
    /// Top to bottom, then left to right
    pub groups: Vec<Group>,
    /// Index into `groups` of each node
    pub group_of: Vec<usize>,
}

fn group_height(rows: usize, boxed: bool) -> f32 {
    let cards = rows as f32 * ROW_H - (ROW_H - CARD_H);
    if boxed {
        cards + BOX_HEAD + 2.0 * BOX_PAD
    } else {
        cards
    }
}

/// Place every card. `collapsed[v]` marks a node that stands for a whole
/// collapsed namespace.
pub fn arrange(map: &ServiceMap, layout: &Layout, collapsed: &[bool]) -> Arrangement {
    let n = map.nodes.len();
    if n == 0 {
        return Arrangement::default();
    }
    let column = |v: usize| layout.position.get(v).map_or(0, |p| p.0);
    let width = (0..n).map(column).max().unwrap_or(0) + 1;

    let mut keyed: BTreeMap<GroupKey, Vec<usize>> = BTreeMap::new();
    for (v, node) in map.nodes.iter().enumerate() {
        keyed.entry(GroupKey::of(node)).or_default().push(v);
    }
    let mut groups: Vec<Group> = keyed
        .into_iter()
        .map(|(key, nodes)| {
            let folded = nodes
                .iter()
                .any(|&v| collapsed.get(v).copied().unwrap_or(false));
            Group {
                boxed: key.namespace().is_some() && !folded,
                key,
                nodes,
            }
        })
        .collect();
    let span = |g: &Group| {
        let cols = g.nodes.iter().map(|&v| column(v));
        (cols.clone().min().unwrap_or(0), cols.max().unwrap_or(0))
    };
    // Namespaces by where their first workload sits: callers above callees
    groups.sort_by_cached_key(|g| (g.key.rank(), span(g).0, g.key.clone()));

    let mut group_of = vec![0; n];
    for (gi, g) in groups.iter().enumerate() {
        for &v in &g.nodes {
            group_of[v] = gi;
        }
    }

    // Each group's members per column, by name to start with
    let mut cells: Vec<Vec<Vec<usize>>> = groups
        .iter()
        .map(|g| {
            let mut cols = vec![Vec::new(); width];
            for &v in &g.nodes {
                cols[column(v)].push(v);
            }
            for col in &mut cols {
                col.sort_by(|a, b| map.nodes[*a].name.cmp(&map.nodes[*b].name));
            }
            cols
        })
        .collect();
    let rows: Vec<usize> = cells
        .iter()
        .map(|cols| cols.iter().map(Vec::len).max().unwrap_or(0).max(1))
        .collect();

    // First shelf whose boxes leave this one's columns free
    let mut shelves: Vec<(Vec<(usize, usize)>, f32)> = Vec::new();
    let mut shelf_of = vec![0; groups.len()];
    for (gi, g) in groups.iter().enumerate() {
        let (a, b) = span(g);
        let free = shelves
            .iter()
            .position(|(spans, _)| spans.iter().all(|&(c, d)| b < c || a > d));
        let s = free.unwrap_or_else(|| {
            shelves.push((Vec::new(), 0.0));
            shelves.len() - 1
        });
        shelves[s].0.push((a, b));
        shelves[s].1 = shelves[s].1.max(group_height(rows[gi], g.boxed));
        shelf_of[gi] = s;
    }
    let mut tops = Vec::with_capacity(shelves.len());
    let mut y = 0.0;
    for (_, height) in &shelves {
        tops.push(y);
        y += height + SHELF_GAP;
    }

    let place = |cards: &mut Vec<Pt>, gi: usize, c: usize, list: &[usize]| {
        let inner = if groups[gi].boxed {
            BOX_HEAD + BOX_PAD
        } else {
            0.0
        };
        // Shorter columns centre against the box's tallest
        let shift = (rows[gi] - list.len()) as f32 * ROW_H / 2.0;
        for (r, &v) in list.iter().enumerate() {
            cards[v] = (
                c as f32 * COL_W,
                tops[shelf_of[gi]] + inner + shift + r as f32 * ROW_H,
            );
        }
    };
    let mut cards = vec![(0.0, 0.0); n];
    for (gi, cols) in cells.iter().enumerate() {
        for (c, list) in cols.iter().enumerate() {
            place(&mut cards, gi, c, list);
        }
    }

    // Neighbours in other columns pull a card towards their height
    let mut neighbours = vec![Vec::new(); n];
    for e in &map.edges {
        if e.from != e.to && e.from < n && e.to < n {
            neighbours[e.from].push(e.to);
            neighbours[e.to].push(e.from);
        }
    }
    for sweep in 0..SWEEPS * 2 {
        let order: Vec<usize> = if sweep % 2 == 0 {
            (0..width).collect()
        } else {
            (0..width).rev().collect()
        };
        for c in order {
            for (gi, cols) in cells.iter_mut().enumerate() {
                let list = &mut cols[c];
                if list.len() < 2 {
                    continue;
                }
                let mut keyed: Vec<(f32, usize, usize)> = list
                    .iter()
                    .enumerate()
                    .map(|(r, &v)| {
                        let near: Vec<f32> = neighbours[v]
                            .iter()
                            .filter(|&&u| column(u) != c)
                            .map(|&u| cards[u].1)
                            .collect();
                        let key = if near.is_empty() {
                            cards[v].1
                        } else {
                            near.iter().sum::<f32>() / near.len() as f32
                        };
                        (key, r, v)
                    })
                    .collect();
                keyed.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
                *list = keyed.into_iter().map(|(_, _, v)| v).collect();
                place(&mut cards, gi, c, list);
            }
        }
    }

    Arrangement {
        cards,
        groups,
        group_of,
    }
}

/// A group's box around its cards as they are now, header band included.
pub fn box_rect(group: &Group, cards: &[Rect]) -> Option<Rect> {
    if !group.boxed {
        return None;
    }
    let mut members = group.nodes.iter().filter_map(|&v| cards.get(v));
    let first = *members.next()?;
    let r = members.fold(first, |acc, c| acc.union(c));
    Some(Rect::new(
        r.x - BOX_PAD,
        r.y - BOX_PAD - BOX_HEAD,
        r.w + 2.0 * BOX_PAD,
        r.h + 2.0 * BOX_PAD + BOX_HEAD,
    ))
}

/// Everything drawn: cards, boxes, and room on the right for curves that
/// loop back into their own column.
pub fn extent(cards: &[Rect], boxes: &[Option<Rect>]) -> Rect {
    let all = cards.iter().chain(boxes.iter().flatten());
    let r = all.copied().reduce(|a, b| a.union(&b)).unwrap_or_default();
    Rect::new(r.x, r.y, r.w + LOOP, r.h)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Curve {
    pub p0: Pt,
    pub c1: Pt,
    pub c2: Pt,
    pub p3: Pt,
}

impl Curve {
    pub fn at(&self, t: f32) -> Pt {
        let u = 1.0 - t;
        let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
        (
            a * self.p0.0 + b * self.c1.0 + c * self.c2.0 + d * self.p3.0,
            a * self.p0.1 + b * self.c1.1 + c * self.c2.1 + d * self.p3.1,
        )
    }

    /// Unit direction of travel where the curve ends
    pub fn end_dir(&self) -> Pt {
        let from = if self.c2 == self.p3 {
            self.at(0.95)
        } else {
            self.c2
        };
        let (dx, dy) = (self.p3.0 - from.0, self.p3.1 - from.1);
        let len = (dx * dx + dy * dy).sqrt().max(1e-3);
        (dx / len, dy / len)
    }

    pub fn map(&self, f: impl Fn(Pt) -> Pt) -> Curve {
        Curve {
            p0: f(self.p0),
            c1: f(self.c1),
            c2: f(self.c2),
            p3: f(self.p3),
        }
    }

    /// `n + 1` points from start to end
    pub fn samples(&self, n: usize) -> Vec<Pt> {
        (0..=n).map(|i| self.at(i as f32 / n as f32)).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Side {
    Left,
    Right,
}

/// Curve ends meeting each side of a card: (height of the other end, edge,
/// whether this is the edge's start)
type Ends = HashMap<(usize, Side), Vec<(f32, usize, bool)>>;

/// One curve per edge, between the sides of the two cards that face each
/// other; `None` for a node calling itself. Where several curves meet one
/// side of a card they spread along it, ordered by the height of their other
/// end, so they don't cross at the card or share one arrowhead.
pub fn curves(map: &ServiceMap, cards: &[Rect]) -> Vec<Option<Curve>> {
    const GAP: f32 = 12.;
    let n = cards.len();
    let sides: Vec<Option<(Side, Side)>> = map
        .edges
        .iter()
        .map(|e| {
            if e.from == e.to || e.from >= n || e.to >= n {
                return None;
            }
            let (a, b) = (cards[e.from], cards[e.to]);
            Some(if b.x >= a.right() + GAP {
                (Side::Right, Side::Left)
            } else if b.right() + GAP <= a.x {
                (Side::Left, Side::Right)
            } else {
                (Side::Right, Side::Right)
            })
        })
        .collect();

    let mut ends: Ends = HashMap::new();
    for (i, s) in sides.iter().enumerate() {
        let Some((s0, s1)) = *s else { continue };
        let e = &map.edges[i];
        ends.entry((e.from, s0))
            .or_default()
            .push((cards[e.to].center().1, i, true));
        ends.entry((e.to, s1))
            .or_default()
            .push((cards[e.from].center().1, i, false));
    }
    let mut start = vec![(0.0, 0.0); map.edges.len()];
    let mut end = vec![(0.0, 0.0); map.edges.len()];
    for ((v, side), mut list) in ends {
        list.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        let card = cards[v];
        let x = match side {
            Side::Left => card.x,
            Side::Right => card.right(),
        };
        let count = list.len();
        for (k, (_, i, is_start)) in list.into_iter().enumerate() {
            let f = if count == 1 {
                0.5
            } else {
                0.25 + 0.5 * k as f32 / (count - 1) as f32
            };
            let p = (x, card.y + card.h * f);
            if is_start {
                start[i] = p;
            } else {
                end[i] = p;
            }
        }
    }

    sides
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let (s0, s1) = (*s)?;
            let (p0, p3) = (start[i], end[i]);
            let (dx, dy) = ((p3.0 - p0.0).abs(), (p3.1 - p0.1).abs());
            let out = |side: Side| if side == Side::Right { 1.0 } else { -1.0 };
            let (reach, lift) = if s0 == s1 {
                (LOOP + dy * 0.15, 0.0)
            } else if dx > COL_W * 1.5 && dy < ROW_H {
                // Skipping columns along one row: arc over the cards between
                (dx * 0.3, ROW_H * 0.55)
            } else {
                ((dx * 0.5).max(30.0), 0.0)
            };
            Some(Curve {
                p0,
                c1: (p0.0 + out(s0) * reach, p0.1 - lift),
                c2: (p3.0 + out(s1) * reach, p3.1 - lift),
                p3,
            })
        })
        .collect()
}

/// Shortest distance from `p` to the polyline through `points`.
pub fn distance_to(points: &[Pt], p: Pt) -> f32 {
    points
        .windows(2)
        .map(|w| {
            let (a, b) = (w[0], w[1]);
            let (vx, vy) = (b.0 - a.0, b.1 - a.1);
            let len2 = vx * vx + vy * vy;
            let t = if len2 > 0.0 {
                (((p.0 - a.0) * vx + (p.1 - a.1) * vy) / len2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let (cx, cy) = (a.0 + vx * t, a.1 + vy * t);
            ((p.0 - cx).powi(2) + (p.1 - cy).powi(2)).sqrt()
        })
        .fold(f32::INFINITY, f32::min)
}

/// A label wanted on a curve: (edge, curve, width, height, must show).
pub type LabelWish = (usize, Curve, f32, f32, bool);

/// Labels on curves, placed greedily in the order given: each goes to the
/// first of a few spots along its curve that is clear of the obstacles and
/// of the labels placed before it, or is left out. One marked `must` takes
/// the middle of its curve regardless.
pub fn place_labels(wishes: &[LabelWish], obstacles: &[Rect]) -> Vec<(usize, Rect)> {
    const SPOTS: [f32; 5] = [0.5, 0.38, 0.62, 0.28, 0.72];
    let mut placed: Vec<(usize, Rect)> = Vec::new();
    for &(edge, curve, w, h, must) in wishes {
        let at = |t: f32| {
            let (x, y) = curve.at(t);
            Rect::new(x - w / 2.0, y - h / 2.0, w, h)
        };
        let clear = |r: &Rect| {
            !obstacles.iter().any(|o| o.intersects(r))
                && !placed
                    .iter()
                    .any(|(_, p)| p.inflate(3.0, 2.0).intersects(r))
        };
        let spot = if must {
            Some(at(0.5))
        } else {
            SPOTS.iter().map(|&t| at(t)).find(clear)
        };
        if let Some(r) = spot {
            placed.push((edge, r));
        }
    }
    placed
}

/// How much a card shows at a zoom level
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detail {
    /// Badge, name, kind and rate
    Full,
    /// The name alone
    Compact,
    /// A coloured block; the name shows on hover
    Minimal,
}

pub fn detail(zoom: f32) -> Detail {
    if zoom >= 0.75 {
        Detail::Full
    } else if zoom >= 0.4 {
        Detail::Compact
    } else {
        Detail::Minimal
    }
}

/// World → screen: `screen = world * zoom + pan`, relative to the map's
/// top-left corner.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Camera {
    pub zoom: f32,
    pub pan: Pt,
}

impl Default for Camera {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan: (0.0, 0.0),
        }
    }
}

impl Camera {
    pub fn to_screen(self, p: Pt) -> Pt {
        (p.0 * self.zoom + self.pan.0, p.1 * self.zoom + self.pan.1)
    }

    pub fn to_world(self, p: Pt) -> Pt {
        (
            (p.0 - self.pan.0) / self.zoom,
            (p.1 - self.pan.1) / self.zoom,
        )
    }

    pub fn rect(&self, r: Rect) -> Rect {
        let (x, y) = self.to_screen((r.x, r.y));
        Rect::new(x, y, r.w * self.zoom, r.h * self.zoom)
    }

    /// Zoomed to `zoom`, keeping the world point under `anchor` (screen) in place
    pub fn zoomed_at(&self, anchor: Pt, zoom: f32) -> Camera {
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let world = self.to_world(anchor);
        Camera {
            zoom,
            pan: (anchor.0 - world.0 * zoom, anchor.1 - world.1 * zoom),
        }
    }

    /// `world` (a world point) at the middle of a `size` screen
    pub fn centered_on(zoom: f32, world: Pt, size: Pt) -> Camera {
        Camera {
            zoom,
            pan: (size.0 / 2.0 - world.0 * zoom, size.1 / 2.0 - world.1 * zoom),
        }
    }

    /// `world` (a world rect) as large as fits in `size` with `margin` around
    /// it, but no larger than `max_zoom`
    pub fn fit(world: Rect, size: Pt, margin: f32, max_zoom: f32) -> Camera {
        let fit = ((size.0 - 2.0 * margin).max(1.0) / world.w.max(1.0))
            .min((size.1 - 2.0 * margin).max(1.0) / world.h.max(1.0));
        Camera::centered_on(
            fit.min(max_zoom).clamp(MIN_ZOOM, MAX_ZOOM),
            world.center(),
            size,
        )
    }

    /// `k` of the way to `target`: zoom on a log scale, the point in the
    /// middle of the screen in a straight line
    pub fn toward(&self, target: &Camera, k: f32, size: Pt) -> Camera {
        let mid = (size.0 / 2.0, size.1 / 2.0);
        let (a, b) = (self.to_world(mid), target.to_world(mid));
        let zoom = (self.zoom.ln() + (target.zoom.ln() - self.zoom.ln()) * k).exp();
        Camera::centered_on(zoom, (a.0 + (b.0 - a.0) * k, a.1 + (b.1 - a.1) * k), size)
    }

    pub fn close_to(&self, other: &Camera) -> bool {
        (self.zoom / other.zoom - 1.0).abs() < 0.002
            && (self.pan.0 - other.pan.0).abs() < 0.5
            && (self.pan.1 - other.pan.1).abs() < 0.5
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traffic::{layout, MapEdge};
    use std::time::Duration;

    fn node(name: &str, ns: &str, kind: NodeKind) -> MapNode {
        MapNode {
            id: format!("{}/{}", ns, name),
            name: name.into(),
            namespace: ns.into(),
            kind,
            kind_label: String::new(),
        }
    }

    fn edge(from: usize, to: usize) -> MapEdge {
        MapEdge {
            from,
            to,
            ports: Vec::new(),
            services: Vec::new(),
            request_rate: 1.0,
            bytes_rate: 0.0,
            response: None,
            connect: None,
            resets: 0,
            unanswered: 0,
            opened_recent: 1,
            total_connections: 1,
            total_bytes: 0,
            idle: Duration::ZERO,
        }
    }

    const W: NodeKind = NodeKind::Workload;

    /// outside → shop/web → shop/api → billing/pay, shop/api → shop/db
    fn shop() -> ServiceMap {
        ServiceMap {
            nodes: vec![
                node("outside", "", NodeKind::Outside),
                node("web", "shop", W),
                node("api", "shop", W),
                node("pay", "billing", W),
                node("db", "shop", W),
            ],
            edges: vec![edge(0, 1), edge(1, 2), edge(2, 3), edge(2, 4)],
            ..Default::default()
        }
    }

    fn rects(a: &Arrangement) -> Vec<Rect> {
        a.cards
            .iter()
            .map(|&(x, y)| Rect::new(x, y, CARD_W, CARD_H))
            .collect()
    }

    #[test]
    fn namespaces_get_boxes_that_do_not_overlap() {
        let map = shop();
        let a = arrange(&map, &layout(&map), &[false; 5]);
        let cards = rects(&a);
        let keys: Vec<&GroupKey> = a.groups.iter().map(|g| &g.key).collect();
        assert_eq!(
            keys,
            vec![
                &GroupKey::Outside,
                &GroupKey::Namespace("shop".into()),
                &GroupKey::Namespace("billing".into()),
            ]
        );
        assert!(!a.groups[0].boxed);
        let boxes: Vec<Rect> = a
            .groups
            .iter()
            .filter_map(|g| box_rect(g, &cards))
            .collect();
        assert_eq!(boxes.len(), 2);
        assert!(!boxes[0].intersects(&boxes[1]));
        // Every card sits inside its own box and no other
        for (v, card) in cards.iter().enumerate() {
            let g = &a.groups[a.group_of[v]];
            if let Some(b) = box_rect(g, &cards) {
                assert!(b.contains((card.x, card.y)) && b.contains((card.right(), card.bottom())));
            }
            for other in &cards[v + 1..] {
                assert!(!card.intersects(other));
            }
        }
        // Callers stay left of what they call
        assert!(cards[0].x < cards[1].x && cards[1].x < cards[2].x);
        assert!(cards[2].x < cards[3].x);
    }

    #[test]
    fn boxes_with_free_columns_share_a_shelf() {
        // a/x → b/y: one column each, side by side on one shelf
        let map = ServiceMap {
            nodes: vec![node("x", "a", W), node("y", "b", W)],
            edges: vec![edge(0, 1)],
            ..Default::default()
        };
        let a = arrange(&map, &layout(&map), &[false; 2]);
        assert_eq!(a.cards[0].1, a.cards[1].1);
        // shop spans columns 1-3 and billing sits in 3: billing goes below
        let map = shop();
        let a = arrange(&map, &layout(&map), &[false; 5]);
        assert!(a.cards[3].1 > a.cards[1].1 + CARD_H);
    }

    #[test]
    fn a_collapsed_namespace_has_no_box() {
        let map = ServiceMap {
            nodes: vec![node("web", "shop", W), node("billing", "billing", W)],
            edges: vec![edge(0, 1)],
            ..Default::default()
        };
        let a = arrange(&map, &layout(&map), &[false, true]);
        let billing = &a.groups[a.group_of[1]];
        assert!(!billing.boxed);
        assert!(a.groups[a.group_of[0]].boxed);
    }

    #[test]
    fn curves_leave_the_side_facing_the_callee_and_spread_out() {
        let map = shop();
        let a = arrange(&map, &layout(&map), &[false; 5]);
        let cards = rects(&a);
        let curves = curves(&map, &cards);
        let api_out: Vec<Curve> = [2, 3].iter().map(|&i| curves[i].unwrap()).collect();
        for c in &api_out {
            assert_eq!(c.p0.0, cards[2].right());
        }
        // api calls two workloads: two starting points on its right side
        assert_ne!(api_out[0].p0.1, api_out[1].p0.1);
        let web_in = curves[0].unwrap();
        assert_eq!(web_in.p3.0, cards[1].x);
        assert_eq!(web_in.p3, (cards[1].x, cards[1].y + CARD_H / 2.0));
    }

    #[test]
    fn hit_distance_and_labels() {
        let line = [(0.0, 0.0), (10.0, 0.0)];
        assert_eq!(distance_to(&line, (5.0, 3.0)), 3.0);
        assert_eq!(distance_to(&line, (13.0, 4.0)), 5.0);

        let c = Curve {
            p0: (0.0, 0.0),
            c1: (90.0, 0.0),
            c2: (210.0, 0.0),
            p3: (300.0, 0.0),
        };
        // Two labels on one curve: the second moves along it
        let placed = place_labels(&[(0, c, 20.0, 10.0, false), (1, c, 20.0, 10.0, false)], &[]);
        assert_eq!(placed.len(), 2);
        assert!(!placed[0].1.intersects(&placed[1].1));
        // A label with every spot covered is left out, unless it must show
        let wall = [Rect::new(-10.0, -50.0, 400.0, 100.0)];
        assert!(place_labels(&[(0, c, 20.0, 10.0, false)], &wall).is_empty());
        assert_eq!(place_labels(&[(0, c, 20.0, 10.0, true)], &wall).len(), 1);
    }

    #[test]
    fn camera_maths() {
        let cam = Camera {
            zoom: 0.5,
            pan: (10.0, 20.0),
        };
        let p = (123.0, -45.0);
        let back = cam.to_world(cam.to_screen(p));
        assert!((back.0 - p.0).abs() < 1e-3 && (back.1 - p.1).abs() < 1e-3);

        // Zooming keeps the anchor's world point under it
        let anchor = (300.0, 200.0);
        let zoomed = cam.zoomed_at(anchor, 1.5);
        let (a, b) = (cam.to_world(anchor), zoomed.to_world(anchor));
        assert!((a.0 - b.0).abs() < 1e-3 && (a.1 - b.1).abs() < 1e-3);
        assert_eq!(cam.zoomed_at(anchor, 100.0).zoom, MAX_ZOOM);

        // Fitting puts the whole rect on screen, centred
        let world = Rect::new(0.0, 0.0, 2000.0, 500.0);
        let fit = Camera::fit(world, (1000.0, 800.0), 40.0, 1.0);
        let on_screen = fit.rect(world);
        assert!(on_screen.x >= 39.9 && on_screen.right() <= 960.1);
        assert!((on_screen.center().1 - 400.0).abs() < 1e-3);
        // Small maps stay at 100 %
        let small = Camera::fit(
            Rect::new(0.0, 0.0, 100.0, 100.0),
            (1000.0, 800.0),
            40.0,
            1.0,
        );
        assert_eq!(small.zoom, 1.0);

        // Halfway there, then all the way
        let size = (1000.0, 800.0);
        let half = cam.toward(&fit, 0.5, size);
        assert!(half.zoom > fit.zoom.min(cam.zoom) && half.zoom < fit.zoom.max(cam.zoom));
        assert!(cam.toward(&fit, 1.0, size).close_to(&fit));
    }
}
