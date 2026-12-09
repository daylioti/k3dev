//! The service map's state: the latest map from the flow stream, how it is
//! folded and laid out, where the camera looks, and what the pointer is
//! doing. Rendering lives in `ui::traffic`.

pub mod fold;
pub mod scene;

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::time::Instant;

use gpui::{Bounds, Pixels};
use tokio_util::sync::CancellationToken;

use crate::traffic::{self, ServiceMap, SourceStatus};

use fold::NamespaceInfo;
use scene::{Arrangement, Camera, Curve, GroupKey, Pt, Rect, CARD_H, CARD_W};

/// Easing time constant: cards and camera cover ~63 % of the way to where
/// they are going in this many seconds
const EASE: f32 = 0.09;
/// How far the pointer moves before a press turns into a drag
const DRAG_SLOP: f32 = 4.0;
/// Space kept around the map when it is fitted to the screen
const FIT_MARGIN: f32 = 36.0;
/// How close the pointer must come to a curve to pick it
const CURVE_REACH: f32 = 6.0;

/// Something on the map, by id, so it survives the map updating
#[derive(Debug, Clone, PartialEq)]
pub enum Thing {
    Node(String),
    Edge((String, String)),
    Group(GroupKey),
    /// The collapse button on a namespace's box
    Toggle(GroupKey),
}

/// What sits under a point of the last frame, by index into the map
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Target {
    Empty,
    Node(usize),
    Edge(usize),
    Group(usize),
    Toggle(usize),
}

/// The minimap's placement: `rect` on screen shows `world` scaled by `scale`
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MinimapGeo {
    pub rect: Rect,
    pub world: Rect,
    pub scale: f32,
}

impl MinimapGeo {
    pub fn to_world(self, p: Pt) -> Pt {
        (
            self.world.x + (p.0 - self.rect.x) / self.scale,
            self.world.y + (p.1 - self.rect.y) / self.scale,
        )
    }
}

/// Screen geometry of the last frame, relative to the map's corner, for
/// working out what the pointer is on. Cleared whenever the map changes.
#[derive(Debug, Default)]
pub struct Hits {
    pub cards: Vec<(usize, Rect)>,
    pub chips: Vec<(usize, Rect)>,
    /// Header bands of the namespace boxes, by group index
    pub heads: Vec<(usize, Rect)>,
    pub toggles: Vec<(usize, Rect)>,
    /// Points along each curve and how thick it is drawn
    pub curves: Vec<(usize, Vec<Pt>, f32)>,
    pub minimap: Option<MinimapGeo>,
}

impl Hits {
    /// Topmost first: labels, cards, collapse buttons, box headers, curves
    pub fn target(&self, p: Pt) -> Target {
        let find = |list: &[(usize, Rect)]| {
            list.iter()
                .rev()
                .find(|(_, r)| r.contains(p))
                .map(|(i, _)| *i)
        };
        if let Some(i) = find(&self.chips) {
            return Target::Edge(i);
        }
        if let Some(i) = find(&self.cards) {
            return Target::Node(i);
        }
        if let Some(i) = find(&self.toggles) {
            return Target::Toggle(i);
        }
        if let Some(i) = find(&self.heads) {
            return Target::Group(i);
        }
        self.curves
            .iter()
            .map(|(i, points, width)| (*i, scene::distance_to(points, p) - width / 2.0))
            .filter(|(_, d)| *d <= CURVE_REACH)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map_or(Target::Empty, |(i, _)| Target::Edge(i))
    }
}

enum Grab {
    /// The map itself; the camera's pan when the button went down
    Pan(Pt),
    /// Cards, with their world positions when the button went down
    Cards(Vec<(String, Pt)>),
    Minimap,
}

/// A mouse button held down on the map
pub struct Press {
    /// Relative to the map's corner
    start: Pt,
    on: Option<Thing>,
    grab: Grab,
    moved: bool,
}

/// One frame of the map, on screen
pub struct Frame {
    pub camera: Camera,
    /// Card of each node
    pub cards: Vec<Rect>,
    /// Box of each group; None for groups drawn without one
    pub boxes: Vec<Option<Rect>>,
    /// Curve of each edge; None for a node calling itself
    pub curves: Vec<Option<Curve>>,
    /// Everything, in world units
    pub world: Rect,
    /// Something is still easing into place
    pub moving: bool,
}

/// The service map view: the latest map from the flow stream and how it is
/// shown. The stream only runs while the view is on screen.
pub struct Traffic {
    pub status: SourceStatus,
    /// Everything the stream reported
    full: ServiceMap,
    /// What is drawn: `full` without the node's own traffic unless
    /// `show_host`, with namespaces folded
    pub map: ServiceMap,
    /// Per node of `map`: workloads behind a collapsed namespace's card, else 0
    pub members: Vec<usize>,
    /// Per edge of `map`: how many pairs it combines
    pub pairs: Vec<usize>,
    pub arrangement: Arrangement,
    /// Every namespace with traffic, shown or not
    pub namespaces: Vec<NamespaceInfo>,
    pub show_host: bool,
    pub collapsed: BTreeSet<String>,
    pub hidden: BTreeSet<String>,
    /// Edge indices for keyboard stepping: busy pairs first, then by name
    pub rows: Vec<usize>,
    pub selected_edge: Option<(String, String)>,
    pub selected_node: Option<String>,
    pub selected_group: Option<GroupKey>,
    pub hover: Option<Thing>,
    /// The map's search box
    pub search: String,
    /// Dots running along the busy curves
    pub animate: bool,
    pub legend: bool,

    pub camera: Camera,
    /// Where the camera glides to; None once it is there
    camera_target: Option<Camera>,
    /// Keep the whole map in view, until the user pans or zooms
    pub auto_fit: bool,
    camera_placed: bool,
    /// Where each card is now, by node id; eases towards its place
    positions: HashMap<String, Pt>,
    /// Cards the user dragged somewhere, by node id
    pub pins: HashMap<String, Pt>,
    last_frame: Option<Instant>,
    pub press: Option<Press>,
    pub hits: Hits,
    /// The map area's bounds in the window, as last painted
    pub area: Rc<Cell<Bounds<Pixels>>>,

    pub(crate) cancel: Option<CancellationToken>,
    /// Bumped per stream, so updates from a stopped one are dropped
    pub(crate) session: u64,
}

impl Traffic {
    pub fn new() -> Self {
        Self {
            status: SourceStatus::Connecting,
            full: ServiceMap::default(),
            map: ServiceMap::default(),
            members: Vec::new(),
            pairs: Vec::new(),
            arrangement: Arrangement::default(),
            namespaces: Vec::new(),
            show_host: false,
            collapsed: BTreeSet::new(),
            hidden: BTreeSet::new(),
            rows: Vec::new(),
            selected_edge: None,
            selected_node: None,
            selected_group: None,
            hover: None,
            search: String::new(),
            animate: true,
            legend: true,
            camera: Camera::default(),
            camera_target: None,
            auto_fit: true,
            camera_placed: false,
            positions: HashMap::new(),
            pins: HashMap::new(),
            last_frame: None,
            press: None,
            hits: Hits::default(),
            area: Rc::new(Cell::new(Bounds::default())),
            cancel: None,
            session: 0,
        }
    }

    /// Back to an empty map for another cluster, keeping how the user likes
    /// it shown
    pub fn reset(&mut self) {
        self.stop();
        let fresh = Traffic {
            session: self.session,
            show_host: self.show_host,
            collapsed: std::mem::take(&mut self.collapsed),
            hidden: std::mem::take(&mut self.hidden),
            animate: self.animate,
            legend: self.legend,
            area: Rc::clone(&self.area),
            ..Traffic::new()
        };
        *self = fresh;
    }

    pub(crate) fn stop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.session += 1;
    }

    pub(crate) fn apply(&mut self, update: traffic::Update) {
        match update {
            traffic::Update::Status(status) => self.status = status,
            traffic::Update::Map(map) => {
                self.full = map;
                self.rebuild();
            }
        }
    }

    pub fn has_host_traffic(&self) -> bool {
        self.full.has_host_traffic()
    }

    /// Whether the stream has delivered anything at all, node traffic included
    pub fn has_any_traffic(&self) -> bool {
        !self.full.edges.is_empty()
    }

    pub fn rebuild(&mut self) {
        let base = if self.show_host {
            self.full.clone()
        } else {
            self.full.without_host()
        };
        self.namespaces = fold::namespaces(&base);
        let folded = fold::fold(&base, &self.collapsed, &self.hidden);
        self.map = folded.map;
        self.members = folded.members;
        self.pairs = folded.pairs;
        let layout = traffic::layout(&self.map);
        let collapsed: Vec<bool> = self.members.iter().map(|&m| m > 0).collect();
        self.arrangement = scene::arrange(&self.map, &layout, &collapsed);

        let map = &self.map;
        let mut rows: Vec<usize> = (0..map.edges.len()).collect();
        rows.sort_by_key(|&i| {
            let e = &map.edges[i];
            (
                !e.is_active(),
                map.nodes[e.from].name.clone(),
                map.nodes[e.to].name.clone(),
            )
        });
        self.rows = rows;
        // Indices from the last frame no longer match
        self.hits = Hits::default();
    }

    // ── Selection ────────────────────────────────────────────────────────

    pub fn selected_edge(&self) -> Option<usize> {
        self.selected_edge
            .as_ref()
            .and_then(|key| self.map.find_edge(key))
    }

    pub fn selected_node(&self) -> Option<usize> {
        let id = self.selected_node.as_ref()?;
        self.node_index(id)
    }

    pub fn selected_group(&self) -> Option<usize> {
        let key = self.selected_group.as_ref()?;
        self.group_index(key)
    }

    pub fn node_index(&self, id: &str) -> Option<usize> {
        self.map.nodes.iter().position(|n| n.id == id)
    }

    pub fn group_index(&self, key: &GroupKey) -> Option<usize> {
        self.arrangement.groups.iter().position(|g| &g.key == key)
    }

    pub fn has_selection(&self) -> bool {
        self.selected_edge.is_some()
            || self.selected_node.is_some()
            || self.selected_group.is_some()
    }

    pub fn clear_selection(&mut self) {
        self.selected_edge = None;
        self.selected_node = None;
        self.selected_group = None;
    }

    pub fn select_edge(&mut self, edge: usize) {
        self.clear_selection();
        self.selected_edge = self.map.edges.get(edge).map(|e| self.map.edge_key(e));
    }

    pub fn select_node(&mut self, node: usize) {
        self.clear_selection();
        self.selected_node = self.map.nodes.get(node).map(|n| n.id.clone());
    }

    pub fn select_group(&mut self, key: GroupKey) {
        self.clear_selection();
        self.selected_group = Some(key);
    }

    pub(crate) fn step(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let current = self
            .selected_edge()
            .and_then(|edge| self.rows.iter().position(|r| *r == edge));
        let next = match current {
            Some(pos) => (pos as isize + delta).clamp(0, self.rows.len() as isize - 1) as usize,
            None => 0,
        };
        self.select_edge(self.rows[next]);
        self.reveal_selection();
    }

    pub fn hovered(&self) -> (Option<usize>, Option<usize>, Option<usize>) {
        match &self.hover {
            Some(Thing::Node(id)) => (self.node_index(id), None, None),
            Some(Thing::Edge(key)) => (None, self.map.find_edge(key), None),
            Some(Thing::Group(key)) | Some(Thing::Toggle(key)) => {
                (None, None, self.group_index(key))
            }
            None => (None, None, None),
        }
    }

    fn thing(&self, target: Target) -> Option<Thing> {
        match target {
            Target::Empty => None,
            Target::Node(v) => self.map.nodes.get(v).map(|n| Thing::Node(n.id.clone())),
            Target::Edge(i) => self
                .map
                .edges
                .get(i)
                .map(|e| Thing::Edge(self.map.edge_key(e))),
            Target::Group(g) => self
                .arrangement
                .groups
                .get(g)
                .map(|g| Thing::Group(g.key.clone())),
            Target::Toggle(g) => self
                .arrangement
                .groups
                .get(g)
                .map(|g| Thing::Toggle(g.key.clone())),
        }
    }

    // ── Namespaces ───────────────────────────────────────────────────────

    pub fn is_collapsed(&self, ns: &str) -> bool {
        self.collapsed.contains(ns)
    }

    /// Fold a namespace into one card or open it up again. The card grows
    /// out of (or shrinks into) where the workloads are.
    pub fn toggle_collapse(&mut self, ns: &str) {
        let folding = !self.collapsed.contains(ns);
        let card_id = format!("namespace:{}", ns);
        let in_ns = |key: GroupKey| key == GroupKey::Namespace(ns.to_string());
        let from: Option<Pt> = if folding {
            let points: Vec<Pt> = self
                .map
                .nodes
                .iter()
                .filter(|n| in_ns(GroupKey::of(n)))
                .filter_map(|n| self.positions.get(&n.id).copied())
                .collect();
            (!points.is_empty()).then(|| {
                let k = points.len() as f32;
                (
                    points.iter().map(|p| p.0).sum::<f32>() / k,
                    points.iter().map(|p| p.1).sum::<f32>() / k,
                )
            })
        } else {
            self.positions.get(&card_id).copied()
        };
        let selected_inside = self
            .selected_group
            .as_ref()
            .is_some_and(|k| k.namespace() == Some(ns))
            || self
                .selected_node()
                .is_some_and(|v| in_ns(GroupKey::of(&self.map.nodes[v])));
        if folding {
            self.collapsed.insert(ns.to_string());
        } else {
            self.collapsed.remove(ns);
        }
        self.rebuild();

        if let Some(p) = from {
            if folding {
                self.positions.insert(card_id.clone(), p);
            } else {
                for node in self.map.nodes.iter().filter(|n| in_ns(GroupKey::of(n))) {
                    self.positions.insert(node.id.clone(), p);
                }
            }
        }
        if selected_inside {
            self.clear_selection();
            if folding {
                self.selected_node = Some(card_id);
            } else {
                self.selected_group = Some(GroupKey::Namespace(ns.to_string()));
            }
        }
    }

    pub fn toggle_hidden(&mut self, ns: &str) {
        if !self.hidden.remove(ns) {
            self.hidden.insert(ns.to_string());
        }
        self.rebuild();
    }

    pub fn show_all(&mut self) {
        self.hidden.clear();
        self.rebuild();
    }

    // ── Frames ───────────────────────────────────────────────────────────

    /// Where each card is going: where the user put it, else its place
    fn targets(&self) -> Vec<Pt> {
        self.map
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| {
                self.pins
                    .get(&n.id)
                    .copied()
                    .unwrap_or_else(|| self.arrangement.cards.get(i).copied().unwrap_or((0.0, 0.0)))
            })
            .collect()
    }

    fn card_rects(points: &[Pt]) -> Vec<Rect> {
        points
            .iter()
            .map(|&(x, y)| Rect::new(x, y, CARD_W, CARD_H))
            .collect()
    }

    fn boxes(&self, cards: &[Rect]) -> Vec<Option<Rect>> {
        self.arrangement
            .groups
            .iter()
            .map(|g| scene::box_rect(g, cards))
            .collect()
    }

    /// The map as it will be once everything settles, in world units
    fn settled_extent(&self) -> Rect {
        let cards = Self::card_rects(&self.targets());
        scene::extent(&cards, &self.boxes(&cards))
    }

    /// Move everything one step closer to where it is going and lay out the
    /// frame for a map area of `size`.
    pub fn frame(&mut self, now: Instant, size: Pt) -> Frame {
        let dt = self
            .last_frame
            .map_or(0.0, |t| now.duration_since(t).as_secs_f32())
            .min(0.1);
        self.last_frame = Some(now);
        let k = 1.0 - (-dt / EASE).exp();
        let mut moving = false;

        let targets = self.targets();
        let mut points = Vec::with_capacity(targets.len());
        for (node, &target) in self.map.nodes.iter().zip(&targets) {
            let pos = self.positions.entry(node.id.clone()).or_insert(target);
            let (dx, dy) = (target.0 - pos.0, target.1 - pos.1);
            if dx.abs() < 0.5 && dy.abs() < 0.5 {
                *pos = target;
            } else {
                pos.0 += dx * k;
                pos.1 += dy * k;
                moving = true;
            }
            points.push(*pos);
        }
        if self.positions.len() > self.map.nodes.len() {
            let ids: HashSet<&str> = self.map.nodes.iter().map(|n| n.id.as_str()).collect();
            self.positions.retain(|id, _| ids.contains(id.as_str()));
        }

        let cards = Self::card_rects(&points);
        let boxes = self.boxes(&cards);
        let world = scene::extent(&cards, &boxes);

        if self.auto_fit && !self.map.nodes.is_empty() {
            self.camera_target = Some(Camera::fit(self.settled_extent(), size, FIT_MARGIN, 1.0));
        }
        if !self.camera_placed && !self.map.nodes.is_empty() {
            if let Some(target) = self.camera_target {
                self.camera = target;
            }
            self.camera_placed = true;
        }
        if let Some(target) = self.camera_target {
            if self.camera.close_to(&target) {
                self.camera = target;
                if !self.auto_fit {
                    self.camera_target = None;
                }
            } else {
                self.camera = self.camera.toward(&target, k, size);
                moving = true;
            }
        }

        let cam = self.camera;
        Frame {
            camera: cam,
            curves: scene::curves(&self.map, &cards)
                .into_iter()
                .map(|c| c.map(|c| c.map(|p| cam.to_screen(p))))
                .collect(),
            cards: cards.iter().map(|r| cam.rect(*r)).collect(),
            boxes: boxes.iter().map(|b| b.map(|r| cam.rect(r))).collect(),
            world,
            moving,
        }
    }

    // ── Camera ───────────────────────────────────────────────────────────

    /// The map area's size, from the last paint
    pub fn area_size(&self) -> Option<Pt> {
        let size = self.area.get().size;
        let (w, h) = (f32::from(size.width), f32::from(size.height));
        (w > 1.0 && h > 1.0).then_some((w, h))
    }

    /// The user moved the camera: stop following the map
    fn take_camera(&mut self) {
        self.auto_fit = false;
        self.camera_target = None;
    }

    /// Glide to `camera`
    fn glide(&mut self, camera: Camera) {
        self.auto_fit = false;
        self.camera_target = Some(camera);
    }

    /// The camera as it will be once a glide ends
    fn camera_goal(&self) -> Camera {
        self.camera_target.unwrap_or(self.camera)
    }

    pub fn fit(&mut self) {
        self.auto_fit = true;
    }

    /// Zoom by `factor` about the middle of the map area
    pub fn zoom_step(&mut self, factor: f32) {
        let Some(size) = self.area_size() else { return };
        let goal = self.camera_goal();
        self.glide(goal.zoomed_at((size.0 / 2.0, size.1 / 2.0), goal.zoom * factor));
    }

    pub fn zoom_actual(&mut self) {
        let Some(size) = self.area_size() else { return };
        let goal = self.camera_goal();
        self.glide(goal.zoomed_at((size.0 / 2.0, size.1 / 2.0), 1.0));
    }

    /// Glide so `world` fills the map area, up to a little past 100 %
    pub fn look_at(&mut self, world: Rect) {
        let Some(size) = self.area_size() else { return };
        self.glide(Camera::fit(
            world.inflate(24.0, 24.0),
            size,
            FIT_MARGIN,
            1.25,
        ));
    }

    /// Bring `world` on screen at a readable size, if it isn't already
    fn reveal(&mut self, world: Rect) {
        let Some(size) = self.area_size() else { return };
        let goal = self.camera_goal();
        let screen = Rect::new(0.0, 0.0, size.0, size.1).inflate(-24.0, -24.0);
        let seen = goal.rect(world);
        let on_screen =
            screen.contains((seen.x, seen.y)) && screen.contains((seen.right(), seen.bottom()));
        if on_screen && goal.zoom >= 0.5 {
            return;
        }
        // Centred, as close as 80 % (or nearer if already there) while it fits
        let zoom = goal.zoom.max(0.8);
        self.glide(Camera::fit(
            world.inflate(24.0, 24.0),
            size,
            FIT_MARGIN,
            zoom,
        ));
    }

    /// World rect of a node's card where it is going
    fn card_goal(&self, v: usize) -> Option<Rect> {
        let (x, y) = *self.targets().get(v)?;
        Some(Rect::new(x, y, CARD_W, CARD_H))
    }

    /// The selection's world rect: a card, a pair's two cards, or a box
    pub fn selection_rect(&self) -> Option<Rect> {
        if let Some(v) = self.selected_node() {
            return self.card_goal(v);
        }
        if let Some(i) = self.selected_edge() {
            let e = &self.map.edges[i];
            return Some(self.card_goal(e.from)?.union(&self.card_goal(e.to)?));
        }
        let g = self.selected_group()?;
        let cards = Self::card_rects(&self.targets());
        let group = &self.arrangement.groups[g];
        scene::box_rect(group, &cards).or_else(|| {
            group
                .nodes
                .iter()
                .filter_map(|&v| cards.get(v).copied())
                .reduce(|a, b| a.union(&b))
        })
    }

    pub fn reveal_selection(&mut self) {
        if let Some(r) = self.selection_rect() {
            self.reveal(r);
        }
    }

    pub fn zoom_to_selection(&mut self) {
        if let Some(r) = self.selection_rect() {
            self.look_at(r);
        }
    }

    pub fn reset_layout(&mut self) {
        self.pins.clear();
    }

    // ── Pointer and keys (positions relative to the map's corner) ────────

    /// Mouse wheel or trackpad. A wheel (whole lines) zooms about the
    /// pointer, as on a map; a trackpad pans; with Ctrl or Cmd both zoom.
    pub fn wheel(&mut self, at: Pt, delta: Pt, lines: bool, zoom: bool) {
        if zoom || (lines && delta.0 == 0.0) {
            let factor = (delta.1 * 0.0025).exp();
            let camera = self.camera;
            self.take_camera();
            self.camera = camera.zoomed_at(at, camera.zoom * factor);
        } else {
            self.take_camera();
            self.camera.pan.0 += delta.0;
            self.camera.pan.1 += delta.1;
        }
    }

    /// Returns whether anything changed
    pub fn key(&mut self, key: &str) -> bool {
        match key {
            "+" | "=" => self.zoom_step(1.25),
            "-" | "_" => self.zoom_step(0.8),
            "0" => self.fit(),
            "1" => self.zoom_actual(),
            "f" => self.zoom_to_selection(),
            _ => return false,
        }
        true
    }

    /// Whether the hover changed
    pub fn pointer_move(&mut self, at: Pt) -> bool {
        if self.press.is_some() {
            return false;
        }
        let hover = self.thing(self.hits.target(at));
        if hover == self.hover {
            return false;
        }
        self.hover = hover;
        true
    }

    pub fn pointer_left(&mut self) -> bool {
        self.hover.take().is_some()
    }

    pub fn pointer_down(&mut self, at: Pt, clicks: usize) {
        if let Some(mini) = self.hits.minimap {
            if mini.rect.contains(at) {
                self.press = Some(Press {
                    start: at,
                    on: None,
                    grab: Grab::Minimap,
                    moved: true,
                });
                self.center_on(mini.to_world(at));
                return;
            }
        }
        let target = self.hits.target(at);
        if clicks >= 2 {
            self.press = None;
            self.double_click(target, at);
            return;
        }
        let place = |id: &str| self.positions.get(id).map(|p| (id.to_string(), *p));
        let grab = match target {
            Target::Node(v) => Grab::Cards(place(&self.map.nodes[v].id).into_iter().collect()),
            Target::Group(g) => Grab::Cards(
                self.arrangement.groups[g]
                    .nodes
                    .iter()
                    .filter_map(|&v| place(&self.map.nodes[v].id))
                    .collect(),
            ),
            _ => Grab::Pan(self.camera.pan),
        };
        self.press = Some(Press {
            start: at,
            on: self.thing(target),
            grab,
            moved: false,
        });
    }

    /// Whether anything moved
    pub fn pointer_drag(&mut self, at: Pt) -> bool {
        let Some(mut press) = self.press.take() else {
            return false;
        };
        let d = (at.0 - press.start.0, at.1 - press.start.1);
        if !press.moved && d.0.hypot(d.1) < DRAG_SLOP {
            self.press = Some(press);
            return false;
        }
        press.moved = true;
        match &press.grab {
            Grab::Pan(from) => {
                self.take_camera();
                self.camera.pan = (from.0 + d.0, from.1 + d.1);
            }
            Grab::Cards(cards) => {
                // Hold the view still while arranging: a refit would pull the
                // card out from under the pointer
                self.take_camera();
                let zoom = self.camera.zoom;
                for (id, from) in cards {
                    let p = (from.0 + d.0 / zoom, from.1 + d.1 / zoom);
                    self.pins.insert(id.clone(), p);
                    self.positions.insert(id.clone(), p);
                }
            }
            Grab::Minimap => {
                if let Some(mini) = self.hits.minimap {
                    self.center_on(mini.to_world(at));
                }
            }
        }
        self.press = Some(press);
        true
    }

    /// A press that didn't turn into a drag is a click on what it went down on
    pub fn pointer_up(&mut self) {
        let Some(press) = self.press.take() else {
            return;
        };
        if press.moved {
            return;
        }
        match press.on {
            Some(Thing::Node(id)) => {
                self.clear_selection();
                self.selected_node = Some(id);
            }
            Some(Thing::Edge(key)) => {
                self.clear_selection();
                self.selected_edge = Some(key);
            }
            Some(Thing::Group(key)) => self.select_group(key),
            Some(Thing::Toggle(key)) => {
                if let Some(ns) = key.namespace().map(str::to_string) {
                    self.toggle_collapse(&ns);
                }
            }
            None => self.clear_selection(),
        }
    }

    pub fn pressing(&self) -> bool {
        self.press.is_some()
    }

    pub fn dragging(&self) -> bool {
        self.press.as_ref().is_some_and(|p| p.moved)
    }

    fn double_click(&mut self, target: Target, at: Pt) {
        match target {
            Target::Node(v) if self.members.get(v).copied().unwrap_or(0) > 0 => {
                let ns = self.map.nodes[v].namespace.clone();
                self.toggle_collapse(&ns);
            }
            Target::Node(v) => {
                self.select_node(v);
                self.zoom_to_selection();
            }
            Target::Edge(i) => {
                self.select_edge(i);
                self.zoom_to_selection();
            }
            Target::Group(g) | Target::Toggle(g) => {
                if let Some(ns) = self.arrangement.groups[g]
                    .key
                    .namespace()
                    .map(str::to_string)
                {
                    self.toggle_collapse(&ns);
                }
            }
            Target::Empty => {
                let goal = self.camera_goal();
                self.glide(goal.zoomed_at(at, goal.zoom * 1.6));
            }
        }
    }

    fn center_on(&mut self, world: Pt) {
        let Some(size) = self.area_size() else { return };
        let zoom = self.camera.zoom;
        self.take_camera();
        self.camera = Camera::centered_on(zoom, world, size);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traffic::{MapEdge, MapNode, NodeKind};
    use gpui::{point, px, size};
    use std::time::Duration;

    fn node(name: &str, ns: &str) -> MapNode {
        MapNode {
            id: format!("{}/Deployment/{}", ns, name),
            name: name.into(),
            namespace: ns.into(),
            kind: NodeKind::Workload,
            kind_label: "Deployment".into(),
        }
    }

    fn edge(from: usize, to: usize) -> MapEdge {
        MapEdge {
            from,
            to,
            ports: Vec::new(),
            services: Vec::new(),
            conn_rate: 1.0,
            bytes_rate: None,
            response: None,
            connect: None,
            resets: 0,
            drops: 0,
            drop_reason: None,
            opened_recent: 1,
            total_connections: 1,
            total_bytes: 0,
            idle: Duration::ZERO,
        }
    }

    fn traffic() -> Traffic {
        let mut t = Traffic::new();
        t.area.set(Bounds {
            origin: point(px(0.), px(0.)),
            size: size(px(1000.), px(700.)),
        });
        t.apply(traffic::Update::Map(ServiceMap {
            nodes: vec![
                node("web", "shop"),
                node("api", "shop"),
                node("pay", "billing"),
            ],
            edges: vec![edge(0, 1), edge(1, 2)],
            ..Default::default()
        }));
        t
    }

    /// Run frames until nothing moves
    fn settle(t: &mut Traffic) -> Frame {
        let mut now = Instant::now();
        for _ in 0..400 {
            now += Duration::from_millis(16);
            let f = t.frame(now, (1000.0, 700.0));
            if !f.moving {
                return f;
            }
        }
        panic!("still moving");
    }

    fn hits_from(t: &mut Traffic, f: &Frame) {
        t.hits.cards = f.cards.iter().copied().enumerate().collect();
    }

    #[test]
    fn first_frame_fits_the_map_and_settles() {
        let mut t = traffic();
        let f = settle(&mut t);
        let screen = Rect::new(0.0, 0.0, 1000.0, 700.0);
        for c in &f.cards {
            assert!(screen.contains((c.x, c.y)) && screen.contains((c.right(), c.bottom())));
        }
        assert!(t.auto_fit);
    }

    #[test]
    fn clicking_selects_and_dragging_moves_a_card() {
        let mut t = traffic();
        let f = settle(&mut t);
        hits_from(&mut t, &f);
        let api = f.cards[1].center();

        t.pointer_down(api, 1);
        t.pointer_up();
        assert_eq!(t.selected_node(), Some(1));

        t.pointer_down(api, 1);
        assert!(t.pointer_drag((api.0 + 50.0, api.1 + 20.0)));
        t.pointer_up();
        // Still selected: a drag is not a click
        assert_eq!(t.selected_node(), Some(1));
        let pinned = t.pins[&t.map.nodes[1].id];
        let zoom = t.camera.zoom;
        assert!((pinned.0 - (t.arrangement.cards[1].0 + 50.0 / zoom)).abs() < 1e-3);
        // and the view holds still, so the card stays under the pointer
        assert!(!t.auto_fit);
        t.fit();

        // A click on empty space clears the selection; a drag there pans
        t.pointer_down((5.0, 5.0), 1);
        t.pointer_up();
        assert!(!t.has_selection());
        let pan = t.camera.pan;
        t.pointer_down((5.0, 5.0), 1);
        t.pointer_drag((105.0, 5.0));
        t.pointer_up();
        assert_eq!(t.camera.pan, (pan.0 + 100.0, pan.1));
        assert!(!t.auto_fit);
    }

    #[test]
    fn collapsing_grows_the_card_out_of_its_workloads() {
        let mut t = traffic();
        settle(&mut t);
        t.select_node(1);
        t.toggle_collapse("shop");
        assert_eq!(t.map.nodes.len(), 2);
        // The selection moves to the namespace's card
        assert_eq!(t.selected_node.as_deref(), Some("namespace:shop"));
        // which starts between where web and api were, then eases to its place
        let f = t.frame(Instant::now() + Duration::from_secs(10), (1000.0, 700.0));
        assert!(f.moving);
        t.toggle_collapse("shop");
        assert_eq!(t.map.nodes.len(), 3);
        assert_eq!(t.selected_group, Some(GroupKey::Namespace("shop".into())));
    }

    #[test]
    fn wheel_zooms_about_the_pointer_and_keys_glide() {
        let mut t = traffic();
        settle(&mut t);
        let at = (400.0, 300.0);
        let before = t.camera.to_world(at);
        t.wheel(at, (0.0, 120.0), true, false);
        assert!(!t.auto_fit);
        let after = t.camera.to_world(at);
        assert!((before.0 - after.0).abs() < 1e-3 && (before.1 - after.1).abs() < 1e-3);

        // Trackpad pans
        let pan = t.camera.pan;
        t.wheel(at, (10.0, -20.0), false, false);
        assert_eq!(t.camera.pan, (pan.0 + 10.0, pan.1 - 20.0));

        let zoom = t.camera.zoom;
        assert!(t.key("+"));
        let f = settle(&mut t);
        assert!((f.camera.zoom - (zoom * 1.25).min(scene::MAX_ZOOM)).abs() < 1e-3);
        assert!(t.key("0"));
        assert!(t.auto_fit);
        assert!(!t.key("x"));
    }
}
