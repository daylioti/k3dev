//! The service map's side panel: the selected pair, workload or namespace,
//! or, with nothing selected, the namespaces and the pairs worth a look.

use gpui::{
    div, prelude::*, px, AnyElement, Context, Div, ElementId, FontWeight, SharedString, Stateful,
};

use crate::traffic::graph::{LATENCY_WINDOW, RATE_WINDOW};
use crate::traffic::{
    format_bytes, format_duration, format_per_sec, format_rate, BytesState, EdgeHealth, Latency,
    NodeKind, ServiceMap,
};

use crate::desktop::app::Workspace;
use crate::desktop::service_map::scene::GroupKey;

use super::super::theme;
use super::super::widgets::{button, dot, heading, ButtonKind};
use super::{
    chip_text, group_color, health_color, in_namespace, namespace_color, node_color, short_age,
    subtitle, via, with_alpha, DETAIL_W,
};

fn metric(
    label: &'static str,
    value: impl Into<SharedString>,
    hint: impl Into<SharedString>,
) -> Div {
    let hint = hint.into();
    div()
        .flex()
        .flex_col()
        .gap_0p5()
        .child(
            div()
                .flex()
                .flex_wrap()
                .justify_between()
                .items_baseline()
                .gap_x_2()
                .child(div().text_xs().text_color(theme::text_muted()).child(label))
                .child(div().font_weight(FontWeight::SEMIBOLD).child(value.into())),
        )
        .when(!hint.is_empty(), |d| {
            d.child(div().text_xs().text_color(theme::text_faint()).child(hint))
        })
}

/// p50, p95 and max on one bar scaled to the max
fn latency_bar(l: Latency) -> Div {
    const W: f32 = 300.;
    let max = l.max.as_secs_f64().max(1e-9);
    let x = |d: std::time::Duration| (d.as_secs_f64() / max) as f32 * W;
    div()
        .relative()
        .w(px(W))
        .h(px(8.))
        .rounded_full()
        .bg(theme::surface())
        .child(
            div()
                .absolute()
                .left_0()
                .top_0()
                .h_full()
                .w(px(x(l.p95).max(2.)))
                .rounded_full()
                .bg(with_alpha(theme::yellow(), 0.35)),
        )
        .child(
            div()
                .absolute()
                .left_0()
                .top_0()
                .h_full()
                .w(px(x(l.p50).max(2.)))
                .rounded_full()
                .bg(theme::accent()),
        )
}

fn latency_section(
    title: &'static str,
    l: Option<Latency>,
    explain: &'static str,
    long_lived: bool,
) -> Div {
    let body = match l {
        None => div()
            .text_xs()
            .text_color(theme::text_faint())
            .child(if long_lived {
                "Not timed: only new connections are, and this pair reuses \
                 long-lived (keep-alive) ones"
            } else {
                "No samples in the last minute"
            }),
        Some(l) => div()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(latency_bar(l))
            .child(
                div()
                    .flex()
                    .gap_3()
                    .text_xs()
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .items_center()
                            .child(dot(theme::accent()))
                            .child(format!("p50 {}", format_duration(l.p50))),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .items_center()
                            .child(dot(theme::yellow()))
                            .child(format!("p95 {}", format_duration(l.p95))),
                    )
                    .child(
                        div()
                            .text_color(theme::text_muted())
                            .child(format!("max {}", format_duration(l.max))),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme::text_faint())
                    .child(format!("{} samples", l.samples)),
            ),
    };
    div()
        .flex()
        .flex_col()
        .gap_1p5()
        .child(heading(title))
        .child(body)
        .child(
            div()
                .text_xs()
                .text_color(theme::text_faint())
                .child(explain),
        )
}

fn section(title: &'static str) -> Div {
    div().flex().flex_col().gap_2().child(heading(title))
}

/// "from → to", or "inside ns" for a collapsed namespace's own traffic
fn pair_label(map: &ServiceMap, i: usize) -> String {
    let e = &map.edges[i];
    if e.from == e.to {
        format!("inside {}", map.nodes[e.from].name)
    } else {
        format!("{} → {}", map.nodes[e.from].name, map.nodes[e.to].name)
    }
}

/// A small text button for rows of the panel
fn link(id: impl Into<ElementId>, label: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .px_1p5()
        .py_0p5()
        .rounded_md()
        .text_xs()
        .text_color(theme::text_muted())
        .cursor_pointer()
        .hover(|s| s.bg(theme::surface_hover()).text_color(theme::text()))
        .child(label)
}

/// A namespace's name with its colour swatch
fn namespace_chip(ns: &str) -> Div {
    div()
        .flex()
        .items_center()
        .gap_1p5()
        .child(
            div()
                .flex_none()
                .size(px(8.))
                .rounded(px(2.))
                .bg(namespace_color(ns)),
        )
        .child(ns.to_string())
}

fn title_block(title: impl Into<SharedString>, color: gpui::Rgba, line: String) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(div().flex_none().size(px(10.)).rounded(px(3.)).bg(color))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title.into()),
                ),
        )
        .child(div().text_xs().text_color(theme::text_muted()).child(line))
}

impl Workspace {
    pub(super) fn render_traffic_detail(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let content: AnyElement = if let Some(i) = self.traffic.selected_edge() {
            self.render_edge_detail(i).into_any_element()
        } else if let Some(n) = self.traffic.selected_node() {
            self.render_node_detail(n, cx).into_any_element()
        } else if let Some(g) = self.traffic.selected_group() {
            self.render_group_detail(g, cx).into_any_element()
        } else {
            self.render_map_overview(cx).into_any_element()
        };
        div()
            .id("traffic-detail")
            .flex()
            .flex_col()
            .flex_none()
            .w(px(DETAIL_W))
            .h_full()
            .overflow_y_scroll()
            .p_4()
            .gap_5()
            .bg(theme::panel())
            .border_l_1()
            .border_color(theme::border())
            .child(content)
    }

    fn render_edge_detail(&self, i: usize) -> Div {
        let map = &self.traffic.map;
        let e = &map.edges[i];
        let (from, to) = (&map.nodes[e.from], &map.nodes[e.to]);
        let (from_members, to_members) = (
            self.traffic.members.get(e.from).copied().unwrap_or(0),
            self.traffic.members.get(e.to).copied().unwrap_or(0),
        );
        let pairs = self.traffic.pairs.get(i).copied().unwrap_or(1);
        let health = e.health();
        let (state, state_color) = match health {
            EdgeHealth::Idle => (
                format!("Idle for {}", short_age(e.idle.as_secs())),
                theme::text_faint(),
            ),
            EdgeHealth::Ok => ("Healthy".to_string(), theme::green()),
            EdgeHealth::Slow => ("Slow responses".to_string(), theme::yellow()),
            EdgeHealth::Failing => ("Errors".to_string(), theme::red()),
        };
        let rate_hint = format!("last {} s", RATE_WINDOW.as_secs());
        let throughput = match (e.bytes_rate, map.bytes) {
            (Some(rate), _) => metric("Throughput", format_rate(rate), "both directions"),
            (None, BytesState::NotCounted) => metric(
                "Throughput",
                "n/a",
                "This cluster's datapath doesn't count bytes; recreate it to see throughput.",
            ),
            (None, _) => metric("Throughput", "—", "first counters arrive within seconds"),
        };
        let mut totals = format!("{} connections", e.total_connections);
        if map.bytes == BytesState::Counted {
            totals.push_str(&format!(" · {}", format_bytes(e.total_bytes as f64)));
        }
        let errors_hint = match &e.drop_reason {
            Some(reason) => format!("last drop: {}", reason),
            None => format!("last {} s", LATENCY_WINDOW.as_secs()),
        };
        let end = |name: &str, color: gpui::Rgba| {
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .min_w_0()
                .child(div().flex_none().size(px(8.)).rounded(px(2.)).bg(color))
                .child(div().truncate().child(name.to_string()))
        };

        div()
            .flex()
            .flex_col()
            .gap_5()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(end(&from.name, node_color(from)))
                            .child(div().text_color(theme::text_faint()).child("→"))
                            .child(end(&to.name, node_color(to))),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::text_muted())
                            .child(via(e)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_xs()
                            .text_color(state_color)
                            .child(dot(state_color))
                            .child(state),
                    )
                    .when(pairs > 1, |d| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(theme::text_faint())
                                .child(format!(
                                    "Combines {} pairs of a collapsed namespace: rates add up, \
                             timings are the slowest pair's.",
                                    pairs
                                )),
                        )
                    }),
            )
            .child(
                section("TRAFFIC")
                    .child(metric(
                        "Connections",
                        format!("{} /s", format_per_sec(e.conn_rate).trim_end_matches("/s")),
                        format!("new TCP connections or UDP exchanges, {}", rate_hint),
                    ))
                    .child(throughput)
                    .child(metric("Since the map opened", totals, "")),
            )
            .child(latency_section(
                "RESPONSE TIME",
                e.response,
                "First request packet to the first answer, per connection: \
                 how long the server took to start responding.",
                e.only_long_lived(),
            ))
            .child(latency_section(
                "CONNECT TIME",
                e.connect,
                "TCP handshake, SYN to SYN-ACK: network and accept-queue delay.",
                e.only_long_lived(),
            ))
            .child(
                section("ERRORS")
                    .child(metric("Connections reset", e.resets.to_string(), ""))
                    .child(metric("Packets dropped", e.drops.to_string(), errors_hint)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme::text_faint())
                    .child(format!(
                        "From {} ({}) to {} ({}). Rates cover the last {} s; timings and \
                         errors the last minute.",
                        from.name,
                        subtitle(from, from_members),
                        to.name,
                        subtitle(to, to_members),
                        RATE_WINDOW.as_secs()
                    )),
            )
    }

    fn edge_row(&self, i: usize, label: String, cx: &mut Context<Self>) -> impl IntoElement {
        let e = &self.traffic.map.edges[i];
        self.edge_row_with(i, label, chip_text(e, false), cx)
    }

    /// A pair's row with `value` on the right
    fn edge_row_with(
        &self,
        i: usize,
        label: String,
        value: String,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let e = &self.traffic.map.edges[i];
        let health = e.health();
        div()
            .id(("svc-row", i))
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1p5()
            .rounded_md()
            .cursor_pointer()
            .hover(|s| s.bg(theme::surface_hover()))
            .on_click(cx.listener(move |this, _, _, cx| this.select_traffic_edge(i, cx)))
            .child(dot(health_color(health)))
            .child(div().flex_1().min_w_0().truncate().child(label))
            .child(
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(theme::text_muted())
                    .child(value),
            )
    }

    fn node_row(&self, v: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let map = &self.traffic.map;
        let node = &map.nodes[v];
        let inbound: f64 = map
            .edges
            .iter()
            .filter(|e| e.to == v && e.from != v)
            .map(|e| e.conn_rate)
            .sum();
        let worst = map
            .edges
            .iter()
            .filter(|e| e.to == v)
            .map(|e| e.health())
            .max()
            .unwrap_or(EdgeHealth::Idle);
        div()
            .id(("svc-node-row", v))
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1p5()
            .rounded_md()
            .cursor_pointer()
            .hover(|s| s.bg(theme::surface_hover()))
            .on_click(cx.listener(move |this, _, _, cx| this.select_traffic_node(v, cx)))
            .child(dot(health_color(worst)))
            .child(div().flex_1().min_w_0().truncate().child(node.name.clone()))
            .child(
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(theme::text_faint())
                    .child(node.kind_label.clone()),
            )
            .when(inbound > 0.0, |d| {
                d.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(theme::text_muted())
                        .child(format!("↓{}", format_per_sec(inbound))),
                )
            })
    }

    fn render_node_detail(&self, n: usize, cx: &mut Context<Self>) -> Div {
        let map = &self.traffic.map;
        let node = &map.nodes[n];
        let members = self.traffic.members.get(n).copied().unwrap_or(0);
        let calls: Vec<usize> = (0..map.edges.len())
            .filter(|&i| map.edges[i].from == n && map.edges[i].to != n)
            .collect();
        let callers: Vec<usize> = (0..map.edges.len())
            .filter(|&i| map.edges[i].to == n && map.edges[i].from != n)
            .collect();
        let inside = (0..map.edges.len()).find(|&i| map.edges[i].from == n && map.edges[i].to == n);
        let list =
            |title: &'static str, edges: &[usize], outgoing: bool, cx: &mut Context<Self>| {
                let mut col = section(title);
                if edges.is_empty() {
                    col = col.child(
                        div()
                            .text_xs()
                            .text_color(theme::text_faint())
                            .child("None seen"),
                    );
                }
                col.children(edges.iter().map(|&i| {
                    let e = &map.edges[i];
                    let other = if outgoing { e.to } else { e.from };
                    self.edge_row(i, map.nodes[other].name.clone(), cx)
                }))
            };
        let ns = node.namespace.clone();
        let pods_filter = if members > 0 {
            node.namespace.clone()
        } else {
            node.name.clone()
        };

        div()
            .flex()
            .flex_col()
            .gap_5()
            .child(title_block(
                node.name.clone(),
                node_color(node),
                subtitle(node, members),
            ))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        button("node-zoom", "Zoom to", ButtonKind::Secondary, true).on_click(
                            cx.listener(|this, _, _, cx| this.traffic_zoom_to_selection(cx)),
                        ),
                    )
                    .when(members > 0, |d| {
                        let (a, b) = (ns.clone(), ns.clone());
                        d.child(
                            button(
                                "node-expand",
                                "Expand namespace",
                                ButtonKind::Secondary,
                                true,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| this.traffic_toggle_collapse(a.clone(), cx),
                            )),
                        )
                        .child(
                            button("node-hide", "Hide", ButtonKind::Ghost, true).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.traffic_toggle_hidden(b.clone(), cx)
                                }),
                            ),
                        )
                    })
                    .when(
                        matches!(node.kind, NodeKind::Workload | NodeKind::Pod),
                        |d| {
                            d.child(
                                button("node-pods", "Show pods", ButtonKind::Ghost, true).on_click(
                                    cx.listener(move |this, _, _, cx| {
                                        this.show_pods_matching(pods_filter.clone(), cx)
                                    }),
                                ),
                            )
                        },
                    ),
            )
            .when_some(inside, |d, i| {
                d.child(section("INSIDE THE NAMESPACE").child(self.edge_row(
                    i,
                    format!("between its {} workloads", members),
                    cx,
                )))
            })
            .child(list("CALLS", &calls, true, cx))
            .child(list("CALLED BY", &callers, false, cx))
    }

    fn render_group_detail(&self, g: usize, cx: &mut Context<Self>) -> Div {
        let t = &self.traffic;
        let map = &t.map;
        let group = &t.arrangement.groups[g];
        let members = &group.nodes;
        let inside = |v: usize| members.contains(&v);
        let incoming: Vec<usize> = (0..map.edges.len())
            .filter(|&i| inside(map.edges[i].to) && !inside(map.edges[i].from))
            .collect();
        let outgoing: Vec<usize> = (0..map.edges.len())
            .filter(|&i| inside(map.edges[i].from) && !inside(map.edges[i].to))
            .collect();
        let internal: Vec<usize> = (0..map.edges.len())
            .filter(|&i| inside(map.edges[i].from) && inside(map.edges[i].to))
            .collect();
        let rate_in: f64 = incoming.iter().map(|&i| map.edges[i].conn_rate).sum();
        let pair = |i: usize| pair_label(map, i);
        let ns = group.key.namespace().map(str::to_string);
        let line = match &group.key {
            GroupKey::Namespace(_) => format!(
                "Namespace · {} workload{} · {} in",
                members.len(),
                if members.len() == 1 { "" } else { "s" },
                format_per_sec(rate_in)
            ),
            other => other.label().to_string(),
        };
        let edge_list = |title: &'static str, edges: &[usize], cx: &mut Context<Self>| {
            let mut col = section(title);
            if edges.is_empty() {
                col = col.child(
                    div()
                        .text_xs()
                        .text_color(theme::text_faint())
                        .child("None seen"),
                );
            }
            col.children(edges.iter().map(|&i| self.edge_row(i, pair(i), cx)))
        };

        div()
            .flex()
            .flex_col()
            .gap_5()
            .child(title_block(
                group.key.label().to_string(),
                group_color(&group.key),
                line,
            ))
            .when_some(ns, |d, ns| {
                let (a, b, c) = (ns.clone(), ns.clone(), ns);
                d.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            button("ns-collapse", "Collapse", ButtonKind::Secondary, true)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.traffic_toggle_collapse(a.clone(), cx)
                                })),
                        )
                        .child(
                            button("ns-zoom", "Zoom to", ButtonKind::Secondary, true).on_click(
                                cx.listener(|this, _, _, cx| this.traffic_zoom_to_selection(cx)),
                            ),
                        )
                        .child(button("ns-hide", "Hide", ButtonKind::Ghost, true).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.traffic_toggle_hidden(b.clone(), cx)
                            }),
                        ))
                        .child(
                            button("ns-pods", "Show pods", ButtonKind::Ghost, true).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.show_pods_matching(c.clone(), cx)
                                }),
                            ),
                        ),
                )
            })
            .child(section("WORKLOADS").children(members.iter().map(|&v| self.node_row(v, cx))))
            .child(edge_list("INTO THE NAMESPACE", &incoming, cx))
            .child(edge_list("OUT OF IT", &outgoing, cx))
            .when(!internal.is_empty(), |d| {
                d.child(edge_list("INSIDE", &internal, cx))
            })
    }

    fn namespace_rows(&self, cx: &mut Context<Self>) -> Div {
        let t = &self.traffic;
        let mut col = section("NAMESPACES");
        for (k, info) in t.namespaces.iter().enumerate() {
            let hidden = t.hidden.contains(&info.name);
            let collapsed = t.is_collapsed(&info.name);
            let (a, b, c) = (info.name.clone(), info.name.clone(), info.name.clone());
            let row = div()
                .id(("ns-row", k))
                .flex()
                .items_center()
                .gap_2()
                .px_2()
                .py_1()
                .rounded_md()
                .when(!hidden, |d| {
                    d.cursor_pointer()
                        .hover(|s| s.bg(theme::surface_hover()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.traffic.is_collapsed(&a) {
                                let id = format!("namespace:{}", a);
                                if let Some(v) = this.traffic.node_index(&id) {
                                    this.select_traffic_node(v, cx);
                                }
                            } else {
                                this.select_traffic_group(GroupKey::Namespace(a.clone()), cx);
                            }
                        }))
                })
                .when(hidden, |d| d.opacity(0.5))
                .child(dot(if hidden {
                    theme::text_faint()
                } else {
                    health_color(info.health)
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(namespace_chip(&info.name)),
                )
                .child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(theme::text_faint())
                        .child(info.workloads.to_string()),
                )
                .when(!hidden, |d| {
                    d.child(
                        link(
                            ("ns-fold", k),
                            if collapsed { "Expand" } else { "Collapse" },
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.traffic_toggle_collapse(b.clone(), cx)
                        })),
                    )
                })
                .child(
                    link(("ns-hide", k), if hidden { "Show" } else { "Hide" }).on_click(
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.traffic_toggle_hidden(c.clone(), cx)
                        }),
                    ),
                );
            col = col.child(row);
        }
        if t.hidden.len() > 1 {
            col = col.child(
                div().child(link("ns-show-all", "Show all").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.traffic.show_all();
                        cx.notify();
                    },
                ))),
            );
        }
        col
    }

    fn render_map_overview(&self, cx: &mut Context<Self>) -> Div {
        let map = &self.traffic.map;
        let active = map.edges.iter().filter(|e| e.is_active()).count();
        let workloads: usize = map
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| in_namespace(n))
            .map(|(v, _)| self.traffic.members.get(v).copied().unwrap_or(0).max(1))
            .sum();
        let shown_namespaces = self
            .traffic
            .namespaces
            .iter()
            .filter(|ns| !self.traffic.hidden.contains(&ns.name))
            .count();
        let mut busiest: Vec<usize> = (0..map.edges.len()).collect();
        busiest.sort_by(|&a, &b| map.edges[b].conn_rate.total_cmp(&map.edges[a].conn_rate));
        busiest.truncate(6);
        let mut slowest: Vec<usize> = (0..map.edges.len())
            .filter(|&i| map.edges[i].response.is_some())
            .collect();
        slowest.sort_by_key(|&i| std::cmp::Reverse(map.edges[i].response.map(|r| r.p95)));
        slowest.truncate(4);
        let failing: Vec<usize> = (0..map.edges.len())
            .filter(|&i| map.edges[i].health() == EdgeHealth::Failing)
            .collect();
        let pair = |i: usize| pair_label(map, i);

        div()
            .flex()
            .flex_col()
            .gap_5()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(format!(
                        "{} workloads in {} namespaces",
                        workloads, shown_namespaces
                    )))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::text_muted())
                            .child(format!("{} pairs talking now", active)),
                    )
                    .child(div().text_xs().text_color(theme::text_faint()).child(
                        "Click a card, a box or a curve for details. ↑/↓ step through pairs.",
                    )),
            )
            .when(!self.traffic.namespaces.is_empty(), |col| {
                col.child(self.namespace_rows(cx))
            })
            .when(!failing.is_empty(), |col| {
                col.child(
                    section("ERRORS")
                        .children(failing.iter().map(|&i| self.edge_row(i, pair(i), cx))),
                )
            })
            .when(!busiest.is_empty(), |col| {
                col.child(
                    section("BUSIEST")
                        .children(busiest.iter().map(|&i| self.edge_row(i, pair(i), cx))),
                )
            })
            .when(!slowest.is_empty(), |col| {
                col.child(section("SLOWEST (p95)").children(slowest.iter().map(|&i| {
                    let p95 = map.edges[i]
                        .response
                        .map(|r| format!("p95 {}", format_duration(r.p95)));
                    self.edge_row_with(i, pair(i), p95.unwrap_or_default(), cx)
                })))
            })
            .child(div().text_xs().text_color(theme::text_faint()).child(
                "Measured in the kernel by Cilium's eBPF datapath: no sidecars, \
                         no changes to the apps.",
            ))
    }
}
