//! Service map overlay: who talks to whom, drawn as boxes and lines, with a
//! table of rates, throughput and latencies for each pair underneath.

use ratatui::{
    layout::{Constraint, Direction, Layout as Split, Rect},
    style::{Color, Modifier, Style},
    symbols::Marker,
    text::{Line, Span},
    widgets::{
        canvas::{Canvas, Line as CanvasLine},
        Block, BorderType, Borders, Cell, Clear, Paragraph, Row, Table, TableState, Wrap,
    },
    Frame,
};

use crate::traffic::{
    format_bytes, format_duration, format_per_sec, format_rate, BytesState, EdgeHealth, Latency,
    Layout, MapEdge, MapNode, NodeKind, ServiceMap, SourceStatus, Update,
};
use crate::ui::styles::Styles;
use crate::ui::theme::Theme;

/// Widest a node box gets; wider columns just leave more room for lines
const MAX_BOX_WIDTH: u16 = 28;
/// Below this a column only fits a one-line label
const MIN_BOXED_COLUMN: u16 = 14;
/// Segments per drawn curve
const CURVE_STEPS: usize = 16;

pub struct ServiceMapView {
    styles: Styles,
    status: SourceStatus,
    /// Everything the source reported
    full: ServiceMap,
    /// What is shown: `full`, or `full` without the node's own traffic
    map: ServiceMap,
    layout: Layout,
    show_host: bool,
    /// Edge indices in table order
    rows: Vec<usize>,
    selected: Option<(String, String)>,
    table: TableState,
}

impl ServiceMapView {
    pub fn with_theme(theme: Theme) -> Self {
        Self {
            styles: Styles::from_theme(theme),
            status: SourceStatus::Connecting,
            full: ServiceMap::default(),
            map: ServiceMap::default(),
            layout: Layout::default(),
            show_host: false,
            rows: Vec::new(),
            selected: None,
            table: TableState::default(),
        }
    }

    /// Clear everything for a new stream
    pub fn reset(&mut self) {
        self.status = SourceStatus::Connecting;
        self.full = ServiceMap::default();
        self.rebuild();
        self.selected = None;
    }

    pub fn apply(&mut self, update: Update) {
        match update {
            Update::Status(status) => self.status = status,
            Update::Map(map) => {
                self.full = map;
                self.rebuild();
            }
        }
    }

    pub fn toggle_host(&mut self) {
        self.show_host = !self.show_host;
        self.rebuild();
    }

    fn rebuild(&mut self) {
        self.map = if self.show_host {
            self.full.clone()
        } else {
            self.full.without_host()
        };
        self.layout = crate::traffic::layout(&self.map);

        // Busy pairs first, each group by name, so rows only move when a
        // pair starts or stops talking
        let map = &self.map;
        let mut rows: Vec<usize> = (0..map.edges.len()).collect();
        rows.sort_by_key(|&i| {
            let e = &map.edges[i];
            (
                !e.is_active(),
                label(&map.nodes[e.from]),
                label(&map.nodes[e.to]),
            )
        });
        self.rows = rows;

        let position = self
            .selected
            .as_ref()
            .and_then(|key| self.map.find_edge(key))
            .and_then(|edge| self.rows.iter().position(|r| *r == edge));
        match (position, self.rows.is_empty()) {
            (Some(p), _) => self.table.select(Some(p)),
            (None, true) => {
                self.table.select(None);
                self.selected = None;
            }
            (None, false) => self.select_row(0),
        }
    }

    fn select_row(&mut self, row: usize) {
        let Some(&edge) = self.rows.get(row) else {
            return;
        };
        self.table.select(Some(row));
        self.selected = Some(self.map.edge_key(&self.map.edges[edge]));
    }

    pub fn select_next(&mut self) {
        let next = self.table.selected().map_or(0, |r| r + 1);
        self.select_row(next.min(self.rows.len().saturating_sub(1)));
    }

    pub fn select_prev(&mut self) {
        let prev = self.table.selected().map_or(0, |r| r.saturating_sub(1));
        self.select_row(prev);
    }

    fn selected_edge(&self) -> Option<usize> {
        self.table
            .selected()
            .and_then(|r| self.rows.get(r).copied())
    }

    fn health_color(&self, health: EdgeHealth) -> Color {
        let p = &self.styles.palette;
        match health {
            EdgeHealth::Idle => p.muted,
            EdgeHealth::Ok => p.success,
            EdgeHealth::Slow => p.warning,
            EdgeHealth::Failing => p.error,
        }
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect) {
        frame.render_widget(Clear, area);

        let status = match &self.status {
            SourceStatus::Streaming => {
                let mut s = format!(" {} flows ", self.map.flows);
                if self.map.bytes == BytesState::NotCounted {
                    s.push_str("· bytes not counted ");
                }
                Span::styled(s, self.styles.success_text)
            }
            SourceStatus::Error(_) => Span::styled(" reconnecting… ", self.styles.error_text),
            _ => Span::styled(" connecting… ", self.styles.warning_text),
        };
        let host_hint = match (self.show_host, self.full.has_host_traffic()) {
            (_, false) => "",
            (true, true) => " n hide node traffic ",
            (false, true) => " n show node traffic ",
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Double)
            .border_style(self.styles.border_focused)
            .title(" Service map · Cilium/Hubble ")
            .title_bottom(
                Line::from(vec![
                    Span::styled(" Esc close ", self.styles.muted_text),
                    Span::styled(" j/k select ", self.styles.muted_text),
                    Span::styled(host_hint, self.styles.muted_text),
                    status,
                ])
                .right_aligned(),
            );
        let inner = block.inner(area);
        frame.render_widget(block, area);

        if self.map.edges.is_empty() {
            self.render_empty(frame, inner);
            return;
        }

        let table_height = (self.rows.len() as u16 + 2).clamp(4, (inner.height * 2 / 5).max(4));
        let parts = Split::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(5),
                Constraint::Length(table_height),
                Constraint::Length(4),
            ])
            .split(inner);
        self.render_graph(frame, parts[0]);
        self.render_table(frame, parts[1]);
        self.render_detail(frame, parts[2]);
    }

    fn render_empty(&self, frame: &mut Frame, area: Rect) {
        let (text, style) = match &self.status {
            SourceStatus::Connecting => (
                "Connecting to the Cilium agent…".to_string(),
                self.styles.muted_text,
            ),
            SourceStatus::WaitingForAgent => (
                "Waiting for the Cilium agent to start…".to_string(),
                self.styles.muted_text,
            ),
            SourceStatus::NoCilium => (
                "This cluster has no Cilium agent, so nothing records its flows.\n\
                 Clusters created by older k3dev versions run flannel: delete the cluster \
                 and start it again to get the service map."
                    .to_string(),
                self.styles.warning_text,
            ),
            SourceStatus::Error(e) => (
                format!("Lost the flow stream, retrying: {}", e),
                self.styles.error_text,
            ),
            SourceStatus::Streaming if self.full.edges.is_empty() => (
                "No traffic seen yet. Pairs show up here as pods talk to each other.".to_string(),
                self.styles.muted_text,
            ),
            SourceStatus::Streaming => (
                "Only node traffic so far (probes, API server). Press n to show it.".to_string(),
                self.styles.muted_text,
            ),
        };
        let y = area.y + area.height / 2;
        let rect = Rect::new(
            area.x + 2,
            y.saturating_sub(1),
            area.width.saturating_sub(4),
            3,
        );
        frame.render_widget(
            Paragraph::new(text)
                .style(style)
                .alignment(ratatui::layout::Alignment::Center)
                .wrap(Wrap { trim: true }),
            rect,
        );
    }

    fn render_graph(&self, frame: &mut Frame, area: Rect) {
        let cols = self.layout.columns.len().max(1) as u16;
        let rows = self.layout.rows().max(1);
        let col_w = area.width / cols;
        let boxed = col_w >= MIN_BOXED_COLUMN && area.height as usize >= rows * 3;
        let box_h: u16 = if boxed { 3 } else { 1 };
        let box_w = if boxed {
            (col_w.saturating_sub(6)).min(MAX_BOX_WIDTH)
        } else {
            col_w.saturating_sub(3).max(1)
        };
        let slot = area.height as f64 / rows as f64;

        // Box of each node, or None when its row didn't fit
        let mut boxes: Vec<Option<Rect>> = vec![None; self.map.nodes.len()];
        for (c, column) in self.layout.columns.iter().enumerate() {
            // Shorter columns are centred against the tallest
            let offset = (rows - column.len()) as f64 / 2.0;
            for (r, &node) in column.iter().enumerate() {
                let top = area.y as f64 + (offset + r as f64) * slot + (slot - box_h as f64) / 2.0;
                let y = top.round().max(area.y as f64) as u16;
                if y + box_h > area.y + area.height {
                    continue;
                }
                let x = area.x + c as u16 * col_w + col_w.saturating_sub(box_w) / 2;
                boxes[node] = Some(Rect::new(x, y, box_w, box_h));
            }
        }

        let selected = self.selected_edge();
        let mut order: Vec<usize> = (0..self.map.edges.len()).collect();
        // Quiet edges underneath, the selected one on top
        order.sort_by_key(|&i| (Some(i) == selected, self.map.edges[i].health()));

        let to_canvas = |(x, y): (u16, u16)| -> (f64, f64) {
            (
                x.saturating_sub(area.x) as f64,
                area.height as f64 - y.saturating_sub(area.y) as f64 - 0.5,
            )
        };
        let mut curves = Vec::new();
        let mut arrows = Vec::new();
        for &i in &order {
            let e = &self.map.edges[i];
            let (Some(from), Some(to)) = (boxes[e.from], boxes[e.to]) else {
                continue;
            };
            if e.from == e.to {
                continue;
            }
            let color = if Some(i) == selected {
                self.styles.palette.highlight
            } else {
                self.health_color(e.health())
            };
            let (fc, tc) = (self.layout.position[e.from].0, self.layout.position[e.to].0);
            let fy = from.y + from.height / 2;
            let ty = to.y + to.height / 2;
            // Control points in canvas units (y grows upwards)
            let (p0, p3, c1, c2, arrow) = if tc > fc {
                // Right side of the caller to the left side of the callee;
                // edges skipping columns arc into the gap between rows, clear
                // of the boxes they pass
                let p0 = to_canvas((from.right(), fy));
                let p3 = to_canvas((to.x.saturating_sub(1), ty));
                let dx = p3.0 - p0.0;
                let (k, lift) = if tc - fc > 1 {
                    (0.3, slot * 0.75)
                } else {
                    (0.5, 0.0)
                };
                (
                    p0,
                    p3,
                    (p0.0 + dx * k, p0.1 + lift),
                    (p3.0 - dx * k, p3.1 + lift),
                    (to.x.saturating_sub(1), ty, "▶"),
                )
            } else if tc < fc {
                // Backwards: under the boxes, bottom to bottom
                let p0 = to_canvas((from.x + from.width / 2, from.bottom()));
                let p3 = to_canvas((to.x + to.width / 2, to.bottom() + 1));
                let low = p0.1.min(p3.1) - slot * 0.6;
                (
                    p0,
                    p3,
                    (p0.0, low),
                    (p3.0, low),
                    (to.x + to.width / 2, to.bottom(), "▲"),
                )
            } else {
                // Same column: round the right-hand side
                let p0 = to_canvas((from.right(), fy));
                let p3 = to_canvas((to.right() + 1, ty));
                (
                    p0,
                    p3,
                    (p0.0 + 3.0, p0.1),
                    (p3.0 + 3.0, p3.1),
                    (to.right(), ty, "◀"),
                )
            };
            curves.push((p0, c1, c2, p3, color));
            arrows.push((arrow, color));
        }

        let canvas = Canvas::default()
            .marker(Marker::Braille)
            .x_bounds([0.0, area.width as f64])
            .y_bounds([0.0, area.height as f64])
            .paint(|ctx| {
                for &(p0, c1, c2, p3, color) in &curves {
                    let mut prev = p0;
                    for step in 1..=CURVE_STEPS {
                        let t = step as f64 / CURVE_STEPS as f64;
                        let p = bezier(p0, c1, c2, p3, t);
                        ctx.draw(&CanvasLine::new(prev.0, prev.1, p.0, p.1, color));
                        prev = p;
                    }
                }
            });
        frame.render_widget(canvas, area);

        let buf = frame.buffer_mut();
        for ((x, y, symbol), color) in arrows {
            if x >= area.x && x < area.right() && y < area.bottom() {
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_symbol(symbol).set_fg(color);
                }
            }
        }

        let (sel_from, sel_to) = selected
            .map(|i| (self.map.edges[i].from, self.map.edges[i].to))
            .map_or((None, None), |(a, b)| (Some(a), Some(b)));
        for (i, rect) in boxes.iter().enumerate() {
            let Some(rect) = *rect else { continue };
            let node = &self.map.nodes[i];
            let highlighted = Some(i) == sel_from || Some(i) == sel_to;
            let name_style = if highlighted {
                self.styles.selected
            } else {
                self.styles.normal_text.add_modifier(Modifier::BOLD)
            };
            frame.render_widget(Clear, rect);
            if boxed {
                let block = Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(if highlighted {
                        self.styles.border_focused
                    } else {
                        self.styles.border_unfocused
                    })
                    .title(Span::styled(label(node), name_style));
                frame.render_widget(
                    Paragraph::new(Span::styled(subtitle(node), self.styles.muted_text))
                        .block(block),
                    rect,
                );
            } else {
                frame.render_widget(
                    Paragraph::new(Span::styled(format!("[{}]", label(node)), name_style)),
                    rect,
                );
            }
        }
    }

    fn render_table(&mut self, frame: &mut Frame, area: Rect) {
        let header = Row::new([
            "FROM",
            "TO",
            "VIA",
            "CONN/S",
            "THROUGHPUT",
            "RESPONSE p50/p95",
            "CONNECT",
            "ERRORS",
        ])
        .style(self.styles.title);
        let dash = || "—".to_string();
        let rows: Vec<Row> = self
            .rows
            .iter()
            .map(|&i| {
                let e = &self.map.edges[i];
                let health = e.health();
                let text = if health == EdgeHealth::Idle {
                    self.styles.muted_text
                } else {
                    self.styles.normal_text
                };
                let throughput = match (e.bytes_rate, self.map.bytes) {
                    (Some(rate), _) => format_rate(rate),
                    (None, BytesState::NotCounted) => "n/a".to_string(),
                    (None, _) => dash(),
                };
                Row::new([
                    Cell::from(Span::styled(
                        format!("● {}", label(&self.map.nodes[e.from])),
                        Style::default().fg(self.health_color(health)),
                    )),
                    Cell::from(label(&self.map.nodes[e.to])),
                    Cell::from(via(e)),
                    Cell::from(format_per_sec(e.conn_rate)),
                    Cell::from(throughput),
                    Cell::from(e.response.map_or_else(dash, |l| {
                        format!("{} / {}", format_duration(l.p50), format_duration(l.p95))
                    })),
                    Cell::from(e.connect.map_or_else(dash, |l| format_duration(l.p50))),
                    Cell::from(errors(e).unwrap_or_else(dash)),
                ])
                .style(text)
            })
            .collect();
        let table = Table::new(
            rows,
            [
                Constraint::Fill(2),
                Constraint::Fill(2),
                Constraint::Fill(2),
                Constraint::Length(8),
                Constraint::Length(11),
                Constraint::Length(18),
                Constraint::Length(9),
                Constraint::Length(14),
            ],
        )
        .header(header)
        .row_highlight_style(self.styles.selected)
        .block(
            Block::default()
                .borders(Borders::TOP)
                .border_style(self.styles.border_unfocused),
        );
        frame.render_stateful_widget(table, area, &mut self.table);
    }

    fn render_detail(&self, frame: &mut Frame, area: Rect) {
        let Some(i) = self.selected_edge() else {
            return;
        };
        let e = &self.map.edges[i];
        let (from, to) = (&self.map.nodes[e.from], &self.map.nodes[e.to]);
        let muted = self.styles.muted_text;
        let normal = self.styles.normal_text;

        let mut first = vec![
            Span::styled(label(from), self.styles.title),
            Span::styled(format!(" ({})", subtitle(from)), muted),
            Span::styled("  →  ", normal),
            Span::styled(label(to), self.styles.title),
            Span::styled(format!(" ({})", subtitle(to)), muted),
            Span::styled(format!("   {}", via(e)), normal),
        ];
        if !e.is_active() {
            first.push(Span::styled(
                format!("   idle {}", format_duration(e.idle)),
                muted,
            ));
        }

        let mut totals = format!("{} connections", e.total_connections);
        if self.map.bytes == BytesState::Counted {
            totals.push_str(&format!(", {} moved", format_bytes(e.total_bytes as f64)));
        }
        let timings = if e.response.is_none() && e.only_long_lived() {
            vec![Span::styled(
                "not timed: only new connections are, and this pair reuses long-lived ones",
                muted,
            )]
        } else {
            vec![
                Span::styled("response ", muted),
                Span::styled(latency_detail(e.response), normal),
                Span::styled("   connect ", muted),
                Span::styled(latency_detail(e.connect), normal),
            ]
        };
        let mut second = timings;
        second.extend([
            Span::styled("   since the map opened: ", muted),
            Span::styled(totals, normal),
        ]);

        let mut third = vec![Span::styled(
            "rates over the last 10s, timings and errors over the last minute",
            muted,
        )];
        if let Some(errors) = errors(e) {
            third.insert(
                0,
                Span::styled(format!("{}   ", errors), self.styles.error_text),
            );
        }
        if let Some(reason) = &e.drop_reason {
            third.insert(
                1,
                Span::styled(format!("last drop: {}   ", reason), self.styles.error_text),
            );
        }

        frame.render_widget(
            Paragraph::new(vec![
                Line::from(first),
                Line::from(second),
                Line::from(third),
            ])
            .block(
                Block::default()
                    .borders(Borders::TOP)
                    .border_style(self.styles.border_unfocused),
            ),
            area,
        );
    }
}

fn bezier(p0: (f64, f64), p1: (f64, f64), p2: (f64, f64), p3: (f64, f64), t: f64) -> (f64, f64) {
    let u = 1.0 - t;
    let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
    (
        a * p0.0 + b * p1.0 + c * p2.0 + d * p3.0,
        a * p0.1 + b * p1.1 + c * p2.1 + d * p3.1,
    )
}

fn label(node: &MapNode) -> String {
    node.name.clone()
}

fn subtitle(node: &MapNode) -> String {
    match node.kind {
        NodeKind::Workload | NodeKind::Pod => format!("{} · {}", node.kind_label, node.namespace),
        NodeKind::Host => "kubelet, API server, host network".to_string(),
        NodeKind::Outside => "outside the cluster".to_string(),
        NodeKind::Other => "pod gone or unknown".to_string(),
    }
}

/// Services the client dialled, else the ports it reached
fn via(e: &MapEdge) -> String {
    if e.services.is_empty() {
        e.ports.join(", ")
    } else {
        format!("{} ({})", e.services.join(", "), e.ports.join(", "))
    }
}

fn errors(e: &MapEdge) -> Option<String> {
    let mut parts = Vec::new();
    if e.resets > 0 {
        parts.push(format!("{} reset", e.resets));
    }
    if e.drops > 0 {
        parts.push(format!("{} dropped", e.drops));
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

fn latency_detail(l: Option<Latency>) -> String {
    match l {
        None => "—".to_string(),
        Some(l) => format!(
            "p50 {} · p95 {} · max {} ({} samples)",
            format_duration(l.p50),
            format_duration(l.p95),
            format_duration(l.max),
            l.samples
        ),
    }
}
