//! Service map view. Namespaces are boxes of workload cards in call order,
//! curves join the pairs that talk, and dots run along the busy ones from
//! caller to callee. The map pans, zooms and lets cards be dragged: one
//! element takes the pointer and works out what it is on from the last
//! frame's geometry (`service_map::Hits`). The side panel is in `detail`.

mod detail;
mod dots;

pub(super) use dots::shield;
pub use dots::{FlowDots, SharedPlan};

use std::rc::Rc;
use std::time::Instant;

use gpui::{
    canvas, div, fill, point, prelude::*, px, quad, size, AnyElement, BorderStyle, Bounds, Context,
    CursorStyle, DispatchPhase, Div, FontWeight, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PathBuilder, Pixels, Point, Rgba, ScrollDelta, ScrollWheelEvent,
    SharedString, Stateful, Window,
};

use crate::traffic::{
    format_duration, format_per_sec, format_rate, BytesState, EdgeHealth, MapEdge, MapNode,
    NodeKind, SourceStatus,
};

use crate::desktop::app::{View, Workspace};
use crate::desktop::service_map::scene::{
    self, Camera, Curve, Detail, GroupKey, LabelWish, Pt, Rect, BOX_HEAD,
};
use crate::desktop::service_map::{Frame, Hits, MinimapGeo, Thing, Traffic};

use super::theme;
use super::widgets::{button, dot, empty_state, ButtonKind};
use super::SIDEBAR_WIDTH;

const DETAIL_W: f32 = 340.;
/// Header, toolbar and status bar around the map, for sizing it before the
/// first paint
const CHROME_H: f32 = 52. + 46. + 28.;
const CHIP_H: f32 = 20.;
/// Advance of one character of the labels' 11 px monospace font
const CHIP_CHAR_W: f32 = 6.7;
const ARROW_LEN: f32 = 9.;
const ARROW_HALF: f32 = 4.5;
const MINIMAP: Pt = (184., 120.);
/// Distance between the map's edge and its floating controls
const INSET: f32 = 12.;

// ── Colours and words ────────────────────────────────────────────────────

fn health_color(health: EdgeHealth) -> Rgba {
    match health {
        EdgeHealth::Idle => theme::text_faint(),
        EdgeHealth::Ok => theme::accent(),
        EdgeHealth::Slow => theme::yellow(),
        EdgeHealth::Failing => theme::red(),
    }
}

fn with_alpha(mut c: Rgba, a: f32) -> Rgba {
    c.a = a;
    c
}

/// `a` blended `t` of the way towards `b`
fn mix(a: Rgba, b: Rgba, t: f32) -> Rgba {
    Rgba {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: a.a + (b.a - a.a) * t,
    }
}

/// Hues for namespaces, clear of the health colours the curves use
const NAMESPACE_HUES: [u32; 7] = [
    0xa78bfa, 0x2dd4bf, 0xf472b6, 0xa3e635, 0x22d3ee, 0xe879f9, 0x34d399,
];

/// A namespace's colour: the same on every run (picked by a hash of the
/// name), and a quiet grey for Kubernetes' own namespaces.
fn namespace_color(ns: &str) -> Rgba {
    if matches!(ns, "kube-system" | "kube-public" | "kube-node-lease") {
        return gpui::rgb(0x94a3b8);
    }
    // FNV-1a
    let hash = ns.bytes().fold(0x811c_9dc5u32, |h, b| {
        (h ^ b as u32).wrapping_mul(0x0100_0193)
    });
    gpui::rgb(NAMESPACE_HUES[hash as usize % NAMESPACE_HUES.len()])
}

fn group_color(key: &GroupKey) -> Rgba {
    key.namespace()
        .map_or_else(theme::text_muted, namespace_color)
}

fn node_color(node: &MapNode) -> Rgba {
    group_color(&GroupKey::of(node))
}

fn in_namespace(node: &MapNode) -> bool {
    matches!(node.kind, NodeKind::Workload | NodeKind::Pod)
}

/// Stroke width: thicker for busier pairs, on a log scale so one hot path
/// doesn't drown the rest
fn stroke_width(e: &MapEdge) -> f32 {
    let busy = e.conn_rate + e.bytes_rate.unwrap_or(0.0) / 16_384.0;
    1.5 + ((1.0 + busy).ln() as f32).min(4.0)
}

fn kind_badge(node: &MapNode, members: usize) -> &'static str {
    if members > 0 {
        return "NS";
    }
    match node.kind {
        NodeKind::Outside => "↗",
        NodeKind::Host => "⌂",
        NodeKind::Other => "?",
        NodeKind::Pod => "P",
        NodeKind::Workload => match node.kind_label.as_str() {
            "Deployment" => "D",
            "StatefulSet" => "S",
            "DaemonSet" => "DS",
            "Job" | "CronJob" => "J",
            "ReplicaSet" => "RS",
            _ => "W",
        },
    }
}

fn subtitle(node: &MapNode, members: usize) -> String {
    if members > 0 {
        return format!(
            "namespace · {} workload{} folded",
            members,
            if members == 1 { "" } else { "s" }
        );
    }
    match node.kind {
        NodeKind::Workload | NodeKind::Pod => format!("{} · {}", node.kind_label, node.namespace),
        NodeKind::Host => "kubelet · API server · host network".into(),
        NodeKind::Outside => "outside the cluster".into(),
        NodeKind::Other => "pod gone or unknown".into(),
    }
}

/// Services the client dialled, else the ports it reached
fn via(e: &MapEdge) -> String {
    if e.services.is_empty() {
        e.ports.join(", ")
    } else {
        format!("{}  ({})", e.services.join(", "), e.ports.join(", "))
    }
}

/// New connections per second and the median response; for pairs that only
/// reuse long-lived connections, the throughput, which is what moves there.
/// `compact` for the labels on the curves.
fn chip_text(e: &MapEdge, compact: bool) -> String {
    if !e.is_active() {
        return format!("idle {}", short_age(e.idle.as_secs()));
    }
    match (e.response, e.bytes_rate) {
        (Some(r), _) if compact => format!(
            "{} {}",
            format_per_sec(e.conn_rate),
            format_duration(r.p50).replace(' ', "")
        ),
        (Some(r), _) => format!(
            "{} · {}",
            format_per_sec(e.conn_rate),
            format_duration(r.p50)
        ),
        (None, Some(bytes)) if e.only_long_lived() && bytes > 0.0 => format_rate(bytes),
        // Open, but nothing new and nothing moving: say what it is, not "0"
        (None, _) if e.only_long_lived() => "keep-alive".to_string(),
        (None, _) => format_per_sec(e.conn_rate),
    }
}

fn short_age(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{}s", s),
        s if s < 3600 => format!("{}m", s / 60),
        s => format!("{}h", s / 3600),
    }
}

fn node_matches(node: &MapNode, needle: &str) -> bool {
    node.name.to_lowercase().contains(needle)
        || node.namespace.to_lowercase().contains(needle)
        || node.kind_label.to_lowercase().contains(needle)
}

/// Nodes whose name, namespace or kind contains the search text, if any
fn search_matches(t: &Traffic) -> Option<Vec<bool>> {
    let needle = t.search.trim().to_lowercase();
    (!needle.is_empty()).then(|| {
        t.map
            .nodes
            .iter()
            .map(|n| node_matches(n, &needle))
            .collect()
    })
}

// ── What stands out ──────────────────────────────────────────────────────

/// Which nodes and edges stay bright: what the pointer is on, else what the
/// search found, else the selection, with everything it connects to.
struct Lit {
    dim: bool,
    nodes: Vec<bool>,
    edges: Vec<bool>,
}

impl Lit {
    fn new(t: &Traffic) -> Self {
        let map = &t.map;
        let mut nodes = vec![false; map.nodes.len()];
        let mut edges = vec![false; map.edges.len()];
        let hovered = t.hovered();
        let matches = search_matches(t);
        let (node, edge, group) = if hovered != (None, None, None) {
            hovered
        } else if matches.is_some() {
            (None, None, None)
        } else {
            (t.selected_node(), t.selected_edge(), t.selected_group())
        };
        let members: Vec<usize> = group
            .and_then(|g| t.arrangement.groups.get(g))
            .map(|g| g.nodes.clone())
            .unwrap_or_default();

        for (i, e) in map.edges.iter().enumerate() {
            let on = match (node, edge, &matches) {
                (Some(v), _, _) => e.from == v || e.to == v,
                (None, Some(s), _) => s == i,
                _ if group.is_some() => members.contains(&e.from) || members.contains(&e.to),
                (_, _, Some(m)) => {
                    // Found nodes and their pairs; the other ends stay dim
                    if m[e.from] || m[e.to] {
                        edges[i] = true;
                    }
                    continue;
                }
                _ => continue,
            };
            if on {
                edges[i] = true;
                nodes[e.from] = true;
                nodes[e.to] = true;
            }
        }
        if let Some(v) = node {
            nodes[v] = true;
        }
        for &v in &members {
            nodes[v] = true;
        }
        if let (None, None, None, Some(m)) = (node, edge, group, &matches) {
            for (v, found) in m.iter().enumerate() {
                nodes[v] |= *found;
            }
        }
        let dim = node.is_some() || edge.is_some() || group.is_some() || matches.is_some();
        Self { dim, nodes, edges }
    }

    fn node_faded(&self, v: usize) -> bool {
        self.dim && !self.nodes[v]
    }

    fn edge_faded(&self, i: usize) -> bool {
        self.dim && !self.edges[i]
    }
}

// ── Painting ─────────────────────────────────────────────────────────────

struct Stroke {
    curve: Curve,
    width: f32,
    color: Rgba,
    dashed: bool,
}

struct Panel {
    rect: Rect,
    fill: Rgba,
    border: Rgba,
    border_w: f32,
    radius: f32,
}

/// What the canvas under the cards paints
struct Backdrop {
    camera: Camera,
    panels: Vec<Panel>,
    strokes: Vec<Stroke>,
}

fn bounds_of(origin: Point<Pixels>, r: Rect) -> Bounds<Pixels> {
    Bounds::new(
        point(origin.x + px(r.x), origin.y + px(r.y)),
        size(px(r.w), px(r.h)),
    )
}

/// One paint layer: a single draw order for the whole backdrop, instead of
/// the per-primitive overlap search the scene does otherwise (well over a
/// thousand grid dots alone). Within it quads go before paths, which is
/// already the order here.
fn paint_backdrop(bounds: Bounds<Pixels>, b: Backdrop, window: &mut Window) {
    window.paint_layer(bounds, |window| paint_backdrop_layer(bounds, b, window));
}

fn paint_backdrop_layer(bounds: Bounds<Pixels>, b: Backdrop, window: &mut Window) {
    let origin = bounds.origin;
    let at = |p: Pt| point(origin.x + px(p.0), origin.y + px(p.1));
    let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));

    // A dot grid that moves with the camera, so panning and zooming read as
    // movement even over empty space
    let mut step = 24.0 * b.camera.zoom;
    while step < 22.0 {
        step *= 2.0;
    }
    let grid = with_alpha(theme::border(), 0.6);
    let (gx, gy) = (
        b.camera.pan.0.rem_euclid(step),
        b.camera.pan.1.rem_euclid(step),
    );
    let mut y = gy;
    while y < h {
        let mut x = gx;
        while x < w {
            window.paint_quad(fill(
                bounds_of(origin, Rect::new(x - 0.75, y - 0.75, 1.5, 1.5)),
                grid,
            ));
            x += step;
        }
        y += step;
    }

    for p in b.panels {
        window.paint_quad(quad(
            bounds_of(origin, p.rect),
            px(p.radius),
            p.fill,
            px(p.border_w),
            p.border,
            BorderStyle::Solid,
        ));
    }

    let arrow = (b.camera.zoom.sqrt()).clamp(0.7, 1.3);
    for s in b.strokes {
        let c = s.curve;
        let mut path = PathBuilder::stroke(px(s.width));
        if s.dashed {
            path = path.dash_array(&[px(6.), px(5.)]);
        }
        path.move_to(at(c.p0));
        path.cubic_bezier_to(at(c.p3), at(c.c1), at(c.c2));
        if let Ok(path) = path.build() {
            window.paint_path(path, s.color);
        }
        let (ux, uy) = c.end_dir();
        let len = ARROW_LEN * arrow;
        let base = (c.p3.0 - ux * len, c.p3.1 - uy * len);
        let half = ARROW_HALF * arrow + s.width / 2.0;
        let mut head = PathBuilder::fill();
        head.add_polygon(
            &[
                at(c.p3),
                at((base.0 - uy * half, base.1 + ux * half)),
                at((base.0 + uy * half, base.1 - ux * half)),
            ],
            true,
        );
        if let Ok(head) = head.build() {
            window.paint_path(head, s.color);
        }
    }
}

/// Bounding box of a curve's control points, which holds the whole curve
fn curve_bounds(c: &Curve) -> Rect {
    let xs = [c.p0.0, c.c1.0, c.c2.0, c.p3.0];
    let ys = [c.p0.1, c.c1.1, c.c2.1, c.p3.1];
    let (x0, x1) = (
        xs.iter().copied().fold(f32::INFINITY, f32::min),
        xs.iter().copied().fold(f32::NEG_INFINITY, f32::max),
    );
    let (y0, y1) = (
        ys.iter().copied().fold(f32::INFINITY, f32::min),
        ys.iter().copied().fold(f32::NEG_INFINITY, f32::max),
    );
    Rect::new(x0, y0, x1 - x0, y1 - y0)
}

// ── Elements ─────────────────────────────────────────────────────────────

/// How a card looks this frame
struct CardLook {
    color: Rgba,
    selected: bool,
    hovered: bool,
    faded: bool,
    /// Worst health of the pairs calling it
    health: EdgeHealth,
    /// New connections per second into it
    inbound: f64,
    /// Workloads folded into it (a collapsed namespace), else 0
    members: usize,
    /// Rate of the traffic inside a collapsed namespace
    inside: Option<f64>,
}

fn card_subtitle(node: &MapNode, look: &CardLook) -> String {
    if look.members > 0 {
        let mut s = format!(
            "{} workload{}",
            look.members,
            if look.members == 1 { "" } else { "s" }
        );
        if let Some(rate) = look.inside.filter(|r| *r > 0.0) {
            s.push_str(&format!(" · {} inside", format_per_sec(rate)));
        }
        return s;
    }
    if !in_namespace(node) {
        return subtitle(node, 0);
    }
    match look.health {
        EdgeHealth::Failing => format!("{} · errors", node.kind_label),
        EdgeHealth::Slow => format!("{} · slow", node.kind_label),
        _ => node.kind_label.clone(),
    }
}

/// A card's elements: the stacked sheets behind a collapsed namespace, then
/// the card itself.
fn card(node: &MapNode, r: Rect, zoom: f32, detail: Detail, look: &CardLook) -> Vec<AnyElement> {
    let special = !in_namespace(node);
    let collapsed = look.members > 0;
    let radius = (8.0 * zoom).clamp(3.0, 12.0);
    let border = if look.selected {
        theme::accent()
    } else if look.hovered {
        theme::accent_hover()
    } else {
        match look.health {
            EdgeHealth::Failing => with_alpha(theme::red(), 0.85),
            EdgeHealth::Slow => with_alpha(theme::yellow(), 0.85),
            _ if collapsed => with_alpha(look.color, 0.55),
            _ => theme::border(),
        }
    };
    let bg = if look.selected {
        theme::selected()
    } else if collapsed {
        mix(theme::surface(), look.color, 0.16)
    } else if detail == Detail::Minimal && !special {
        mix(theme::surface(), look.color, 0.28)
    } else {
        theme::surface()
    };

    let mut out = Vec::new();
    if collapsed {
        for step in [2.0, 1.0] {
            let off = 4.0 * step * zoom.clamp(0.5, 1.5);
            out.push(
                div()
                    .absolute()
                    .left(px(r.x + off))
                    .top(px(r.y + off))
                    .w(px(r.w))
                    .h(px(r.h))
                    .rounded(px(radius))
                    .border_1()
                    .border_color(with_alpha(look.color, 0.35))
                    .bg(mix(theme::bg(), look.color, 0.08))
                    .when(look.faded, |d| d.opacity(0.35))
                    .into_any_element(),
            );
        }
    }

    let stripe = (!special).then(|| {
        div()
            .absolute()
            .left_0()
            .top_0()
            .h_full()
            .w(px((3.0 * zoom).max(2.0)))
            .bg(look.color)
    });
    let base = div()
        .absolute()
        .left(px(r.x))
        .top(px(r.y))
        .w(px(r.w))
        .h(px(r.h))
        .rounded(px(radius))
        .border_1()
        .border_color(border)
        .bg(bg)
        .overflow_hidden()
        .flex()
        .items_center()
        .when(special, |d| d.border_dashed())
        .when(look.selected || look.hovered, |d| d.shadow_lg())
        .when(look.faded, |d| d.opacity(0.35))
        .children(stripe);

    let el = match detail {
        Detail::Full => base
            .gap(px(10.0 * zoom))
            .pl(px(12.0 * zoom))
            .pr(px(10.0 * zoom))
            .child(
                div()
                    .flex_none()
                    .size(px(26.0 * zoom))
                    .rounded(px(6.0 * zoom))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.0 * zoom))
                    .font_weight(FontWeight::BOLD)
                    .bg(if special {
                        theme::panel()
                    } else {
                        with_alpha(look.color, 0.18)
                    })
                    .text_color(if special {
                        theme::text_muted()
                    } else {
                        mix(look.color, theme::text(), 0.3)
                    })
                    .child(kind_badge(node, look.members)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0 * zoom))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(13.0 * zoom))
                                    .line_height(px(17.0 * zoom))
                                    .child(node.name.clone()),
                            )
                            .when(look.inbound > 0.0, |d| {
                                d.child(
                                    div()
                                        .flex_none()
                                        .text_size(px(11.0 * zoom))
                                        .text_color(theme::text_muted())
                                        .child(format!("↓{}", format_per_sec(look.inbound))),
                                )
                            }),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.0 * zoom))
                            .line_height(px(15.0 * zoom))
                            .text_color(match look.health {
                                EdgeHealth::Failing if !collapsed => theme::red(),
                                EdgeHealth::Slow if !collapsed => theme::yellow(),
                                _ => theme::text_faint(),
                            })
                            .child(card_subtitle(node, look)),
                    ),
            ),
        Detail::Compact => {
            let font = (14.0 * zoom).clamp(9.5, 12.0);
            base.pl(px((10.0 * zoom).max(5.0))).pr(px(4.0)).child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(font))
                    .line_height(px(font + 3.0))
                    .child(node.name.clone()),
            )
        }
        Detail::Minimal => base,
    };
    out.push(el.into_any_element());
    out
}

/// A namespace box's label, in its header band, or above the box when the
/// band is too thin to read at this zoom.
#[allow(clippy::too_many_arguments)]
fn group_label(
    name: &str,
    count: Option<usize>,
    r: Rect,
    top: f32,
    height: f32,
    font: f32,
    color: Rgba,
    faded: bool,
    toggle: Option<bool>,
) -> Div {
    div()
        .absolute()
        .left(px(r.x))
        .top(px(top))
        .w(px(r.w))
        .h(px(height))
        .pl(px(10.))
        .pr(px(5.))
        .flex()
        .items_center()
        .gap(px(6.))
        .text_size(px(font))
        .line_height(px(font + 4.))
        .when(faded, |d| d.opacity(0.45))
        .child(div().flex_none().size(px(8.)).rounded(px(2.)).bg(color))
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(mix(color, theme::text(), 0.45))
                .child(name.to_string()),
        )
        .when_some(count, |d, count| {
            d.child(
                div()
                    .flex_none()
                    .text_color(theme::text_faint())
                    .child(count.to_string()),
            )
        })
        .child(div().flex_1())
        .when_some(toggle, |d, hot| {
            d.child(
                div()
                    .flex_none()
                    .size(px(18.))
                    .rounded(px(4.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(if hot {
                        theme::text()
                    } else {
                        theme::text_muted()
                    })
                    .when(hot, |d| d.bg(theme::surface_hover()))
                    .child("▾"),
            )
        })
}

/// The minimap's contents, in its own coordinates
struct Minimap {
    geo: MinimapGeo,
    boxes: Vec<(Rect, Rgba)>,
    cards: Vec<(Rect, Rgba)>,
    view: Rect,
}

fn minimap_element(m: Minimap) -> impl IntoElement {
    let r = m.geo.rect;
    div()
        .absolute()
        .left(px(r.x))
        .top(px(r.y))
        .w(px(r.w))
        .h(px(r.h))
        .rounded_lg()
        .border_1()
        .border_color(theme::border())
        .bg(with_alpha(theme::panel(), 0.94))
        .shadow_md()
        .overflow_hidden()
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, (), window, _| {
                    let o = bounds.origin;
                    for (b, c) in m.boxes {
                        window.paint_quad(quad(
                            bounds_of(o, b),
                            px(3.),
                            with_alpha(c, 0.14),
                            px(1.),
                            with_alpha(c, 0.5),
                            BorderStyle::Solid,
                        ));
                    }
                    for (b, c) in m.cards {
                        window.paint_quad(fill(bounds_of(o, b), c));
                    }
                    window.paint_quad(quad(
                        bounds_of(o, m.view),
                        px(2.),
                        with_alpha(theme::accent(), 0.1),
                        px(1.),
                        theme::accent(),
                        BorderStyle::Solid,
                    ));
                },
            )
            .size_full(),
        )
}

/// Everything drawn for one frame, and where it is for the pointer
struct Built {
    backdrop: Backdrop,
    lanes: Vec<dots::Lane>,
    /// Map-coordinate rects the flow dots stay off
    blocked: Vec<Rect>,
    hits: Hits,
    labels: Vec<AnyElement>,
    cards: Vec<AnyElement>,
    chips: Vec<AnyElement>,
    tooltip: Option<AnyElement>,
    minimap: Option<Minimap>,
}

/// Lay out one frame of the map. With `dots`, also the lanes the flow dots
/// run along; `plan` is where the dots layer learns what to stay off.
fn build(
    t: &Traffic,
    frame: &Frame,
    area: Pt,
    dots: bool,
    plan: &SharedPlan,
    mono: SharedString,
) -> Built {
    let map = &t.map;
    let cam = frame.camera;
    let zoom = cam.zoom;
    let detail = scene::detail(zoom);
    let lit = Lit::new(t);
    let screen = Rect::new(0.0, 0.0, area.0, area.1);
    let on_screen = |r: &Rect| r.intersects(&screen.inflate(60.0, 60.0));
    let (hover_node, hover_edge, hover_group) = t.hovered();
    let (sel_node, sel_edge, sel_group) =
        (t.selected_node(), t.selected_edge(), t.selected_group());
    let mut hits = Hits::default();

    // Namespace boxes and their labels
    let mut panels = Vec::new();
    let mut labels = Vec::new();
    let mut titles = Vec::new();
    for (g, group) in t.arrangement.groups.iter().enumerate() {
        let Some(r) = frame.boxes.get(g).copied().flatten() else {
            continue;
        };
        if !on_screen(&r) {
            continue;
        }
        let color = group_color(&group.key);
        let selected = sel_group == Some(g);
        let hovered = hover_group == Some(g);
        let faded = lit.dim && !group.nodes.iter().any(|&v| lit.nodes[v]);
        let (mut fill_a, mut line_a) = if selected {
            (0.10, 0.9)
        } else if hovered {
            (0.075, 0.6)
        } else {
            (0.045, 0.3)
        };
        if faded {
            fill_a *= 0.5;
            line_a *= 0.4;
        }
        panels.push(Panel {
            rect: r,
            fill: with_alpha(color, fill_a),
            border: with_alpha(color, line_a),
            border_w: if selected { 2.0 } else { 1.0 },
            radius: (12.0 * zoom).clamp(5.0, 16.0),
        });
        let font = (12.0 * zoom).clamp(11.0, 15.0);
        let band = BOX_HEAD * zoom;
        let (top, height) = if band >= font + 8.0 {
            (r.y, band)
        } else {
            (r.y - font - 10.0, font + 10.0)
        };
        // A narrow box gives up the count, then the toggle, before the name
        let char_w = font * 0.6;
        let name_w = group.key.label().chars().count() as f32 * char_w;
        let count_w = 6.0 + group.nodes.len().to_string().len() as f32 * char_w;
        let room = r.w - 29.0;
        let show_toggle = room >= name_w + 24.0;
        let show_count = room >= name_w + count_w + if show_toggle { 24.0 } else { 0.0 };
        hits.heads
            .push((g, Rect::new(r.x, top, r.w, (r.y + band) - top)));
        let text_w = 29.0 + name_w + if show_count { count_w } else { 0.0 };
        titles.push(Rect::new(r.x, top, text_w.min(r.w), height));
        if show_toggle {
            let toggle = Rect::new(r.right() - 26.0, top, 26.0, height);
            hits.toggles.push((g, toggle));
            titles.push(toggle);
        }
        let toggle_hot = t.hover == Some(Thing::Toggle(group.key.clone()));
        labels.push(
            group_label(
                group.key.label(),
                show_count.then_some(group.nodes.len()),
                r,
                top,
                height,
                font,
                color,
                faded,
                show_toggle.then_some(toggle_hot),
            )
            .into_any_element(),
        );
    }

    // Curves, quiet ones first, and the dots running along them
    let width_scale = zoom.sqrt().clamp(0.6, 1.3);
    let mut order: Vec<usize> = (0..map.edges.len()).collect();
    order.sort_by_key(|&i| {
        (
            Some(i) == sel_edge || Some(i) == hover_edge,
            !lit.edge_faded(i),
            map.edges[i].health(),
        )
    });
    let mut strokes = Vec::new();
    let mut lanes = Vec::new();
    for &i in &order {
        let e = &map.edges[i];
        let Some(curve) = frame.curves.get(i).copied().flatten() else {
            continue;
        };
        if !on_screen(&curve_bounds(&curve)) {
            continue;
        }
        let health = e.health();
        let faded = lit.edge_faded(i);
        let mut color = health_color(health);
        let mut width = stroke_width(e) * width_scale;
        if Some(i) == sel_edge {
            color = theme::accent_hover();
            width += 1.0;
        } else if Some(i) == hover_edge {
            color = mix(color, gpui::rgb(0xffffff), 0.25);
            width += 0.8;
        }
        if faded {
            color = with_alpha(color, 0.12);
        } else if health == EdgeHealth::Idle {
            color = with_alpha(color, 0.75);
        }
        hits.curves.push((i, curve.samples(20), width));
        if dots && e.is_active() && !faded {
            // Spaced closer the busier the pair
            let busy = e.conn_rate + e.bytes_rate.unwrap_or(0.0) / 16_384.0;
            let spacing = (150.0 / (1.0 + 0.7 * (1.0 + busy).ln() as f32)).clamp(34.0, 150.0);
            let color = with_alpha(mix(health_color(health), gpui::rgb(0xffffff), 0.45), 0.95);
            lanes.extend(dots::Lane::new(
                &curve,
                spacing,
                1.6 + width * 0.3,
                color,
                i,
            ));
        }
        strokes.push(Stroke {
            curve,
            width,
            color,
            dashed: health == EdgeHealth::Idle,
        });
    }

    // Cards; the selected and hovered ones on top
    let n = map.nodes.len();
    let mut inbound = vec![0.0f64; n];
    let mut inside = vec![None; n];
    let mut worst = vec![EdgeHealth::Idle; n];
    for e in &map.edges {
        if e.from == e.to {
            inside[e.to] = Some(e.conn_rate);
        } else {
            inbound[e.to] += e.conn_rate;
            worst[e.to] = worst[e.to].max(e.health());
        }
    }
    let mut card_order: Vec<usize> = (0..n).collect();
    card_order.sort_by_key(|&v| (Some(v) == sel_node, Some(v) == hover_node));
    let mut cards = Vec::new();
    for v in card_order {
        let Some(r) = frame.cards.get(v).copied() else {
            continue;
        };
        if !on_screen(&r) {
            continue;
        }
        hits.cards.push((v, r));
        let node = &map.nodes[v];
        let look = CardLook {
            color: node_color(node),
            selected: Some(v) == sel_node
                || sel_edge.is_some_and(|s| map.edges[s].from == v || map.edges[s].to == v),
            hovered: Some(v) == hover_node,
            faded: lit.node_faded(v),
            health: worst[v],
            inbound: inbound[v],
            members: t.members.get(v).copied().unwrap_or(0),
            inside: inside[v],
        };
        cards.extend(card(node, r, zoom, detail, &look));
    }

    // Labels on the curves: the selected and hovered pair always, the rest
    // where there is room, troubled and busy pairs first
    let show_labels = detail != Detail::Minimal;
    let mut wish_order: Vec<usize> = (0..map.edges.len()).collect();
    let must = |i: usize| Some(i) == sel_edge || Some(i) == hover_edge;
    wish_order.sort_by(|&a, &b| {
        let (ea, eb) = (&map.edges[a], &map.edges[b]);
        (must(b), eb.health())
            .cmp(&(must(a), ea.health()))
            .then(eb.conn_rate.total_cmp(&ea.conn_rate))
    });
    let wishes: Vec<LabelWish> = wish_order
        .iter()
        .filter_map(|&i| {
            let e = &map.edges[i];
            let curve = frame.curves.get(i).copied().flatten()?;
            let want = must(i) || (show_labels && e.is_active() && !lit.edge_faded(i));
            if !want || (!must(i) && !on_screen(&curve_bounds(&curve))) {
                return None;
            }
            let w = chip_text(e, true).chars().count() as f32 * CHIP_CHAR_W + 16.0;
            Some((i, curve, w, CHIP_H, must(i)))
        })
        .collect();
    let mut obstacles: Vec<Rect> = hits.cards.iter().map(|(_, r)| *r).collect();
    obstacles.extend(titles.iter().copied());
    let mut chips = Vec::new();
    for (i, r) in scene::place_labels(&wishes, &obstacles) {
        let e = &map.edges[i];
        let health = e.health();
        let selected = Some(i) == sel_edge;
        hits.chips.push((i, r));
        chips.push(
            div()
                .absolute()
                .left(px(r.x))
                .top(px(r.y))
                .w(px(r.w))
                .h(px(r.h))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .border_1()
                .border_color(if selected {
                    theme::accent_hover()
                } else {
                    with_alpha(health_color(health), 0.6)
                })
                .bg(if selected {
                    theme::selected()
                } else {
                    theme::panel()
                })
                .font_family(mono.clone())
                .text_size(px(11.))
                .text_color(if health == EdgeHealth::Idle {
                    theme::text_faint()
                } else {
                    theme::text()
                })
                .when(Some(i) == hover_edge, |d| {
                    d.border_color(theme::accent_hover())
                })
                .child(chip_text(e, true))
                .into_any_element(),
        );
    }

    // Names are hidden or cut short when zoomed out: say it on hover
    let tooltip =
        hover_node
            .filter(|_| detail != Detail::Full && !t.dragging())
            .and_then(|v| {
                let r = frame.cards.get(v).copied()?;
                let node = &map.nodes[v];
                let members = t.members.get(v).copied().unwrap_or(0);
                let top = if r.bottom() + 70.0 < area.1 {
                    r.bottom() + 6.0
                } else {
                    r.y - 64.0
                };
                Some(
                    div()
                        .absolute()
                        .left(px(r.x.clamp(4.0, (area.0 - 260.0).max(4.0))))
                        .top(px(top))
                        .max_w(px(280.))
                        .px_2()
                        .py_1p5()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .rounded_md()
                        .bg(theme::panel())
                        .border_1()
                        .border_color(theme::border())
                        .shadow_lg()
                        .text_xs()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .child(dot(node_color(node)))
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(node.name.clone()),
                                ),
                        )
                        .child(
                            div()
                                .text_color(theme::text_muted())
                                .child(subtitle(node, members)),
                        )
                        .when(inbound[v] > 0.0, |d| {
                            d.child(div().text_color(theme::text_faint()).child(format!(
                                "{} new connections in",
                                format_per_sec(inbound[v])
                            )))
                        })
                        .child(shield(plan))
                        .into_any_element(),
                )
            });

    // A minimap once the map no longer fits
    let seen = cam.rect(frame.world);
    let fits = screen.contains((seen.x, seen.y)) && screen.contains((seen.right(), seen.bottom()));
    let minimap = (!fits && n > 0 && area.1 > 320.0 && area.0 > 420.0).then(|| {
        let (mw, mh) = MINIMAP;
        let rect = Rect::new(area.0 - mw - INSET, area.1 - mh - INSET - 46.0, mw, mh);
        let world = frame.world;
        let scale = ((mw - 16.0) / world.w.max(1.0)).min((mh - 16.0) / world.h.max(1.0));
        let shown = Rect::new(
            world.center().0 - mw / 2.0 / scale,
            world.center().1 - mh / 2.0 / scale,
            mw / scale,
            mh / scale,
        );
        let geo = MinimapGeo {
            rect,
            world: shown,
            scale,
        };
        let local = |screen_rect: Rect| {
            let (x, y) = cam.to_world((screen_rect.x, screen_rect.y));
            Rect::new(
                (x - shown.x) * scale,
                (y - shown.y) * scale,
                screen_rect.w / zoom * scale,
                screen_rect.h / zoom * scale,
            )
        };
        let boxes = t
            .arrangement
            .groups
            .iter()
            .zip(&frame.boxes)
            .filter_map(|(g, b)| b.map(|b| (local(b), group_color(&g.key))))
            .collect();
        let cards = frame
            .cards
            .iter()
            .zip(&map.nodes)
            .map(|(c, node)| (local(*c), with_alpha(node_color(node), 0.85)))
            .collect();
        Minimap {
            geo,
            boxes,
            cards,
            view: local(screen),
        }
    });
    hits.minimap = minimap.as_ref().map(|m| m.geo);

    // What the dots must not cover; floating panels add themselves as they
    // are laid out (`shield`)
    let mut blocked: Vec<Rect> = hits.cards.iter().map(|(_, r)| *r).collect();
    blocked.extend(hits.chips.iter().map(|(_, r)| *r));
    blocked.extend(titles);
    blocked.extend(hits.minimap.map(|m| m.rect));

    Built {
        backdrop: Backdrop {
            camera: cam,
            panels,
            strokes,
        },
        lanes,
        blocked,
        hits,
        labels,
        cards,
        chips,
        tooltip,
        minimap,
    }
}

/// A small flat button for the map's floating controls
fn tool(id: &'static str, label: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(26.))
        .min_w(px(26.))
        .px_1p5()
        .rounded_md()
        .text_sm()
        .text_color(theme::text_muted())
        .cursor_pointer()
        .hover(|s| s.bg(theme::surface_hover()).text_color(theme::text()))
        .child(label.into())
}

fn legend_line(color: Rgba, dashed: bool, label: &'static str) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex_none()
                .w(px(22.))
                .h(px(2.))
                .border_t_2()
                .border_color(color)
                .when(dashed, |d| d.border_dashed()),
        )
        .child(label)
}

impl Workspace {
    pub(super) fn render_traffic(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.is_running() {
            return empty_state(
                "The cluster is not running",
                "Start it to see which workloads talk to each other.",
            )
            .into_any_element();
        }

        let all_hidden = self.traffic.map.edges.is_empty()
            && !self.traffic.hidden.is_empty()
            && self
                .traffic
                .namespaces
                .iter()
                .any(|ns| self.traffic.hidden.contains(&ns.name));
        let body: AnyElement = if all_hidden {
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .child(div().flex().flex_1().min_w_0().child(empty_state(
                    "Everything on the map is hidden",
                    "Show namespaces again from the list on the right.",
                )))
                .child(self.render_traffic_detail(cx))
                .into_any_element()
        } else if self.traffic.map.edges.is_empty() {
            self.traffic_empty_state().into_any_element()
        } else {
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .child(self.render_traffic_graph(window, cx))
                .child(self.render_traffic_detail(cx))
                .into_any_element()
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .child(self.render_traffic_toolbar(window, cx))
            .child(body)
            .into_any_element()
    }

    fn traffic_empty_state(&self) -> Div {
        match &self.traffic.status {
            SourceStatus::Connecting => empty_state(
                "Connecting to the Cilium agent…",
                "Flows are read from Hubble inside the agent pod.",
            ),
            SourceStatus::WaitingForAgent => empty_state(
                "Waiting for the Cilium agent",
                "The agent pod is not running yet; the map starts as soon as it is.",
            ),
            SourceStatus::NoCilium => empty_state(
                "This cluster has no Cilium agent",
                "Nothing records its flows. Clusters created by older k3dev versions \
                 run flannel: delete the cluster and start it again to get the service map.",
            ),
            SourceStatus::Error(e) => empty_state("Lost the flow stream, retrying", e.clone()),
            SourceStatus::Streaming if self.traffic.has_any_traffic() => empty_state(
                "Only node traffic so far",
                "Kubelet probes and API server calls are hidden. Show them from the toolbar.",
            ),
            SourceStatus::Streaming => empty_state(
                "No traffic yet",
                "Pairs of workloads appear here as soon as they talk to each other.",
            ),
        }
    }

    fn render_traffic_toolbar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (status, color) = match &self.traffic.status {
            SourceStatus::Streaming => (
                format!("Live · {} flows", self.traffic.map.flows),
                theme::green(),
            ),
            SourceStatus::Error(_) => ("Reconnecting".to_string(), theme::red()),
            SourceStatus::NoCilium => ("No Cilium".to_string(), theme::text_faint()),
            _ => ("Connecting".to_string(), theme::yellow()),
        };
        let host_label = if self.traffic.show_host {
            "Hide node traffic"
        } else {
            "Show node traffic"
        };
        let motion_label = if self.traffic.animate {
            "Pause flow"
        } else {
            "Animate flow"
        };
        let focused = self.traffic_search_focus.is_focused(window);
        let found = search_matches(&self.traffic).map(|m| m.iter().filter(|f| **f).count());

        let search = div()
            .id("traffic-search")
            .track_focus(&self.traffic_search_focus)
            .on_key_down(cx.listener(Self::on_traffic_search_key))
            .on_click(cx.listener(|this, _, window, cx| {
                this.traffic_search_focus.focus(window);
                cx.notify();
            }))
            .flex()
            .items_center()
            .w(px(240.))
            .h(px(28.))
            .px_2()
            .gap_1()
            .rounded_md()
            .border_1()
            .border_color(if focused {
                theme::accent()
            } else {
                theme::border()
            })
            .bg(theme::bg())
            .cursor_text()
            .child(div().text_color(theme::text_faint()).child("⌕"))
            .map(|d| {
                if self.traffic.search.is_empty() && !focused {
                    d.child(
                        div()
                            .text_color(theme::text_faint())
                            .child("Find a workload (Ctrl+F)"),
                    )
                } else {
                    d.child(div().child(self.traffic.search.clone()))
                        .when(focused, |d| {
                            d.child(div().w(px(1.5)).h(px(16.)).bg(theme::accent()))
                        })
                        .child(div().flex_1())
                        .when_some(found, |d, count| {
                            d.child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(if count == 0 {
                                        theme::red()
                                    } else {
                                        theme::text_muted()
                                    })
                                    .child(if count == 0 {
                                        "none".to_string()
                                    } else {
                                        format!("{} · ↵", count)
                                    }),
                            )
                        })
                }
            });

        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_3()
            .px_4()
            .h(px(46.))
            .border_b_1()
            .border_color(theme::border())
            .child(div().font_weight(FontWeight::SEMIBOLD).child("Service map"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .bg(theme::surface())
                    .text_xs()
                    .child(dot(color))
                    .child(status),
            )
            .child(search)
            .when(self.traffic.map.bytes == BytesState::NotCounted, |row| {
                row.child(
                    div()
                        .text_xs()
                        .text_color(theme::yellow())
                        .child("Byte counters off: recreate the cluster for throughput"),
                )
            })
            .child(div().flex_1())
            .child(
                button("traffic-motion", motion_label, ButtonKind::Ghost, true).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.traffic.animate = !this.traffic.animate;
                        cx.notify();
                    }),
                ),
            )
            .when(self.traffic.has_host_traffic(), |row| {
                row.child(
                    button("traffic-host", host_label, ButtonKind::Secondary, true)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_host_traffic(cx))),
                )
            })
    }

    fn render_traffic_graph(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let now = Instant::now();
        let area = self.traffic.area_size().unwrap_or_else(|| {
            let viewport = window.viewport_size();
            (
                f32::from(viewport.width) - SIDEBAR_WIDTH - DETAIL_W,
                f32::from(viewport.height) - CHROME_H,
            )
        });
        let frame = self.traffic.frame(now, area);
        // Keep frames coming, one a display refresh, while something eases
        // into place
        if frame.moving {
            window.request_animation_frame();
        }
        // The dots run in their own layer (`FlowDots`), not under a popover
        let dots = self.traffic.animate
            && window.is_window_active()
            && self.switcher.is_none()
            && self.confirm.is_none()
            && self.input.is_none();

        let built = build(
            &self.traffic,
            &frame,
            area,
            dots,
            &self.dot_plan,
            theme::mono(cx),
        );
        self.traffic.hits = built.hits;
        {
            let mut plan = self.dot_plan.borrow_mut();
            plan.lanes = built.lanes;
            plan.blocked = built.blocked;
        }
        let plan = Rc::clone(&self.dot_plan);

        let cursor = if self.traffic.dragging() {
            CursorStyle::ClosedHand
        } else if self.traffic.hover.is_some() {
            CursorStyle::PointingHand
        } else {
            CursorStyle::OpenHand
        };
        let area_cell = self.traffic.area.clone();
        let pressing = self.traffic.pressing();
        let entity = cx.entity();
        let backdrop = built.backdrop;

        div()
            .id("traffic-graph")
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .bg(theme::bg())
            .cursor(cursor)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    this.traffic_mouse_down(ev, window, cx)
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| this.traffic_release(cx)),
            )
            .on_mouse_move(
                cx.listener(|this, ev: &MouseMoveEvent, _, cx| this.traffic_mouse_move(ev, cx)),
            )
            .on_scroll_wheel(
                cx.listener(|this, ev: &ScrollWheelEvent, _, cx| this.traffic_scroll(ev, cx)),
            )
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if !hovered && this.traffic.pointer_left() {
                    cx.notify();
                }
            }))
            .child(
                canvas(
                    move |bounds, _, _| {
                        area_cell.set(bounds);
                        if dots {
                            plan.borrow_mut().area = Some(bounds);
                        }
                    },
                    move |bounds, (), window, _| {
                        paint_backdrop(bounds, backdrop, window);
                        // A drag keeps going outside the map, and must end
                        // wherever the button comes up
                        if pressing {
                            let e = entity.clone();
                            window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _, cx| {
                                if phase == DispatchPhase::Bubble {
                                    e.update(cx, |this, cx| this.traffic_mouse_move(ev, cx));
                                }
                            });
                            let e = entity.clone();
                            window.on_mouse_event(move |ev: &MouseUpEvent, phase, _, cx| {
                                if phase == DispatchPhase::Bubble && ev.button == MouseButton::Left
                                {
                                    e.update(cx, |this, cx| this.traffic_release(cx));
                                }
                            });
                        }
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .children(built.labels)
            .children(built.cards)
            .children(built.chips)
            .children(built.tooltip)
            .children(built.minimap.map(minimap_element))
            .child(self.render_traffic_controls(cx))
            .child(self.render_traffic_legend(cx))
            .into_any_element()
    }

    fn render_traffic_controls(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let zoom = self.traffic.camera.zoom;
        div()
            .absolute()
            .right(px(INSET))
            .bottom(px(INSET))
            .flex()
            .items_center()
            .gap_0p5()
            .p_1()
            .rounded_lg()
            .bg(theme::panel())
            .border_1()
            .border_color(theme::border())
            .shadow_md()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_move(|_, _, cx| cx.stop_propagation())
            .child(shield(&self.dot_plan))
            .child(
                tool("map-zoom-out", "−").on_click(cx.listener(|this, _, _, cx| {
                    this.traffic.zoom_step(0.8);
                    cx.notify();
                })),
            )
            .child(
                tool("map-zoom-actual", format!("{:.0}%", zoom * 100.0))
                    .w(px(52.))
                    .font_family(theme::mono(cx))
                    .text_xs()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.traffic.zoom_actual();
                        cx.notify();
                    })),
            )
            .child(
                tool("map-zoom-in", "+").on_click(cx.listener(|this, _, _, cx| {
                    this.traffic.zoom_step(1.25);
                    cx.notify();
                })),
            )
            .child(div().w(px(1.)).h(px(16.)).mx_1().bg(theme::border()))
            .child(
                tool("map-fit", "Fit")
                    .when(self.traffic.auto_fit, |d| {
                        d.text_color(theme::accent_hover())
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.traffic.fit();
                        cx.notify();
                    })),
            )
            .when(!self.traffic.pins.is_empty(), |d| {
                d.child(tool("map-unpin", "Reset layout").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.traffic.reset_layout();
                        cx.notify();
                    },
                )))
            })
    }

    fn render_traffic_legend(&self, cx: &mut Context<Self>) -> AnyElement {
        let shell = div()
            .absolute()
            .left(px(INSET))
            .bottom(px(INSET))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_move(|_, _, cx| cx.stop_propagation())
            .child(shield(&self.dot_plan));
        if !self.traffic.legend {
            return shell
                .child(
                    tool("map-legend-open", "? Legend")
                        .bg(theme::panel())
                        .border_1()
                        .border_color(theme::border())
                        .shadow_md()
                        .text_xs()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.traffic.legend = true;
                            cx.notify();
                        })),
                )
                .into_any_element();
        }
        shell
            .w(px(272.))
            .p_3()
            .flex()
            .flex_col()
            .gap_1p5()
            .rounded_lg()
            .bg(with_alpha(theme::panel(), 0.96))
            .border_1()
            .border_color(theme::border())
            .shadow_lg()
            .text_xs()
            .text_color(theme::text_muted())
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child("Reading the map"),
                    )
                    .child(
                        tool("map-legend-close", "×")
                            .h(px(20.))
                            .min_w(px(20.))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.traffic.legend = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(legend_line(theme::accent(), false, "Healthy"))
            .child(legend_line(
                theme::yellow(),
                false,
                "Slow: p95 response ≥ 500 ms",
            ))
            .child(legend_line(
                theme::red(),
                false,
                "Errors: resets or dropped packets",
            ))
            .child(legend_line(theme::text_faint(), true, "Idle for 10 s"))
            .child(
                div()
                    .pt_1()
                    .child("Thicker lines carry more traffic; dots run from caller to callee."),
            )
            .child(
                div().child(
                    "Boxes are namespaces. ▾ or a double-click folds one into a single card.",
                ),
            )
            .child(div().pt_1().text_color(theme::text_faint()).child(
                "Drag to pan · wheel or Ctrl+scroll to zoom · drag cards or box \
                 headers to move them · 0 fit · F zoom to selection",
            ))
            .into_any_element()
    }

    // ── Pointer and keys ─────────────────────────────────────────────────

    /// A window position relative to the map's corner
    fn traffic_point(&self, p: Point<Pixels>) -> Pt {
        let origin = self.traffic.area.get().origin;
        (f32::from(p.x - origin.x), f32::from(p.y - origin.y))
    }

    fn traffic_mouse_down(
        &mut self,
        ev: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Out of the search box, so the map's keys work
        self.focus.focus(window);
        let at = self.traffic_point(ev.position);
        self.traffic.pointer_down(at, ev.click_count);
        cx.notify();
    }

    fn traffic_mouse_move(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        let at = self.traffic_point(ev.position);
        if self.traffic.pressing() {
            // The release happened where nothing saw it
            if ev.pressed_button != Some(MouseButton::Left) {
                self.traffic_release(cx);
            } else if self.traffic.pointer_drag(at) {
                cx.notify();
            }
        } else if self.traffic.pointer_move(at) {
            cx.notify();
        }
    }

    fn traffic_release(&mut self, cx: &mut Context<Self>) {
        if self.traffic.pressing() {
            self.traffic.pointer_up();
            cx.notify();
        }
    }

    fn traffic_scroll(&mut self, ev: &ScrollWheelEvent, cx: &mut Context<Self>) {
        let at = self.traffic_point(ev.position);
        let lines = matches!(ev.delta, ScrollDelta::Lines(_));
        let d = ev.delta.pixel_delta(px(20.));
        let zoom = ev.modifiers.control || ev.modifiers.platform;
        self.traffic
            .wheel(at, (f32::from(d.x), f32::from(d.y)), lines, zoom);
        cx.stop_propagation();
        cx.notify();
    }

    /// Keys on the map (not in its search box): zoom, fit, zoom to selection
    pub(super) fn traffic_key(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &ev.keystroke;
        if self.traffic_search_focus.is_focused(window)
            || self.input.is_some()
            || ks.modifiers.control
            || ks.modifiers.platform
            || ks.modifiers.alt
        {
            return;
        }
        let key = ks.key_char.as_deref().unwrap_or(&ks.key);
        if self.traffic.key(key) {
            cx.stop_propagation();
            cx.notify();
        }
    }

    pub(super) fn focus_traffic_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.traffic_search_focus.focus(window);
        cx.notify();
    }

    fn on_traffic_search_key(&mut self, ev: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        if ks.modifiers.control || ks.modifiers.platform || ks.modifiers.alt {
            return;
        }
        match ks.key.as_str() {
            "backspace" => {
                self.traffic.search.pop();
            }
            "enter" => self.traffic_find_next(),
            "up" | "down" | "tab" => return,
            _ => match ks.key_char.as_deref() {
                Some(ch) if !ch.chars().any(char::is_control) => self.traffic.search.push_str(ch),
                _ => return,
            },
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Select the next workload the search finds and bring it into view
    fn traffic_find_next(&mut self) {
        let Some(found) = search_matches(&self.traffic) else {
            return;
        };
        let hits: Vec<usize> = (0..found.len()).filter(|&v| found[v]).collect();
        if hits.is_empty() {
            return;
        }
        let after = self.traffic.selected_node();
        let next = after
            .and_then(|cur| hits.iter().copied().find(|&v| v > cur))
            .unwrap_or(hits[0]);
        self.traffic.select_node(next);
        self.traffic.reveal_selection();
    }

    // ── Actions from the side panel ──────────────────────────────────────

    pub(super) fn select_traffic_group(&mut self, key: GroupKey, cx: &mut Context<Self>) {
        self.traffic.select_group(key);
        self.traffic.reveal_selection();
        cx.notify();
    }

    pub(super) fn traffic_toggle_collapse(&mut self, ns: String, cx: &mut Context<Self>) {
        self.traffic.toggle_collapse(&ns);
        cx.notify();
    }

    pub(super) fn traffic_toggle_hidden(&mut self, ns: String, cx: &mut Context<Self>) {
        self.traffic.toggle_hidden(&ns);
        cx.notify();
    }

    pub(super) fn traffic_zoom_to_selection(&mut self, cx: &mut Context<Self>) {
        self.traffic.zoom_to_selection();
        cx.notify();
    }

    /// The pods view, filtered down to a workload's or namespace's pods
    pub(super) fn show_pods_matching(&mut self, needle: String, cx: &mut Context<Self>) {
        self.filter = needle;
        self.recompute_visible();
        self.show_view(View::Pods, cx);
    }
}
