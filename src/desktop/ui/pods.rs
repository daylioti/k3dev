//! Pods view: filterable table plus the detail panel for the selected pod.

use std::ops::Range;

use gpui::{
    div, prelude::*, px, uniform_list, AnyElement, Context, Div, FontWeight, Pixels, Rgba,
    SharedString, Stateful, Window,
};

use crate::cluster::ContainerStats;
use crate::config::ResourceLimits;
use crate::desktop::app::{Confirm, PodKey, Workspace};
use crate::desktop::backend::{DetailKind, PodHealth};

use super::theme;
use super::widgets::{button, dot, empty_state, tab, ButtonKind};
use super::SIDEBAR_WIDTH;

const ROW_HEIGHT: f32 = 30.;
const MONO_SIZE: f32 = 12.;
const MONO_LINE: f32 = 18.;

fn health_color(health: PodHealth) -> Rgba {
    match health {
        PodHealth::Good => theme::green(),
        PodHealth::Progressing => theme::yellow(),
        PodHealth::Done => theme::text_faint(),
        PodHealth::Bad => theme::red(),
    }
}

fn cell(width: f32) -> Div {
    div().flex_none().w(px(width)).truncate()
}

/// Bytes per MB, as the stats report memory
const BYTES_PER_MB: f64 = 1024.0 * 1024.0;

/// Width of the CPU and memory columns: wider to fit the share of the
/// cluster's limit, when it has one
fn usage_widths(limits: &ResourceLimits) -> (f32, f32) {
    (
        if limits.cpu_millicores.is_some() {
            104.
        } else {
            64.
        },
        if limits.memory_bytes.is_some() {
            124.
        } else {
            72.
        },
    )
}

/// Millicores as "250m", or "1.25 cores" from one core up
fn cpu_amount(millicores: f64) -> String {
    if millicores >= 1000.0 {
        format!("{:.2} cores", millicores / 1000.0)
    } else {
        format!("{:.0}m", millicores)
    }
}

/// A pod's CPU: its share of the cluster's limit when there is one
/// ("250m · 6%"), else percent of one core
fn cpu_usage(stats: &ContainerStats, limit_millicores: Option<u64>) -> String {
    match limit_millicores {
        Some(limit) => {
            let used = stats.cpu_percent * 10.0;
            format!("{:.0}m · {:.0}%", used, used / limit as f64 * 100.0)
        }
        None => format!("{:.1}%", stats.cpu_percent),
    }
}

/// A pod's memory: its share of the cluster's limit when there is one
/// ("512 Mi · 6%"), else the amount alone
fn memory_usage(stats: &ContainerStats, limit_bytes: Option<u64>) -> String {
    match limit_bytes {
        Some(limit) => format!(
            "{:.0} Mi · {:.0}%",
            stats.memory_used_mb,
            stats.memory_used_mb * BYTES_PER_MB / limit as f64 * 100.0
        ),
        None => format!("{:.0} Mi", stats.memory_used_mb),
    }
}

/// Green, yellow from half the limit, red from four fifths
fn share_color(percent: f64) -> Rgba {
    if percent >= 80.0 {
        theme::red()
    } else if percent >= 50.0 {
        theme::yellow()
    } else {
        theme::green()
    }
}

fn age(created: Option<i64>) -> String {
    let Some(created) = created else {
        return "—".into();
    };
    let secs = (chrono::Utc::now().timestamp() - created).max(0);
    match secs {
        s if s < 60 => format!("{}s", s),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

/// How many monospace characters fit in `width`.
pub fn columns_for(window: &mut Window, cx: &mut Context<Workspace>, width: Pixels) -> usize {
    let font = gpui::font(theme::mono(cx));
    let text = window.text_system();
    let font_id = text.resolve_font(&font);
    let advance = text
        .em_advance(font_id, px(MONO_SIZE))
        .unwrap_or(px(MONO_SIZE * 0.6));
    ((width / advance).floor() as usize).max(20)
}

impl Workspace {
    pub(super) fn render_pods(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.is_running() {
            return empty_state(
                "The cluster is not running",
                "Start it from the toolbar to see its pods.",
            )
            .into_any_element();
        }

        let viewport = window.viewport_size();
        let detail_height = (viewport.height * 0.45).max(px(220.));

        div()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .child(self.render_pods_toolbar(window, cx))
            .child(pods_header(&self.cluster.limits))
            .child(self.render_pod_table(cx))
            .when(self.selected.is_some(), |col| {
                col.child(self.render_detail(window, cx, detail_height))
            })
            .into_any_element()
    }

    fn render_pods_toolbar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let focused = self.filter_focus.is_focused(window);
        let shown = self.visible.len();
        let total = self.pods.len();

        let filter = div()
            .id("pod-filter")
            .track_focus(&self.filter_focus)
            .on_key_down(cx.listener(Self::on_filter_key))
            .on_click(cx.listener(|this, _, window, cx| {
                this.filter_focus.focus(window);
                cx.notify();
            }))
            .flex()
            .items_center()
            .w(px(320.))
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
                if self.filter.is_empty() && !focused {
                    d.child(
                        div()
                            .text_color(theme::text_faint())
                            .child("Filter pods (Ctrl+F)"),
                    )
                } else {
                    d.child(div().child(self.filter.clone()))
                        .when(focused, |d| {
                            d.child(div().w(px(1.5)).h(px(16.)).bg(theme::accent()))
                        })
                }
            });

        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_3()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(theme::border())
            .child(filter)
            .child(
                div()
                    .text_xs()
                    .text_color(theme::text_faint())
                    .child(if shown == total {
                        format!("{} pods", total)
                    } else {
                        format!("{} of {} pods", shown, total)
                    }),
            )
            .children(self.cluster_usage())
            .when_some(
                self.pods_error.clone().filter(|_| self.pods_loaded),
                |row, err| {
                    row.child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_xs()
                            .text_color(theme::red())
                            .child(err),
                    )
                },
            )
            .child(div().flex_1())
            .child(
                button("pods-refresh", "Refresh", ButtonKind::Secondary, true)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_all(cx))),
            )
    }

    /// What all pods together use of the cluster's limits, one entry per
    /// limit set, e.g. "CPU 1.25 cores of 4 CPUs · 31%"
    fn cluster_usage(&self) -> Vec<Div> {
        let limits = self.cluster.limits;
        let mut usage = Vec::new();
        if let (Some(limit), Some(text)) = (limits.cpu_millicores, limits.cpu_text()) {
            let used: f64 = self.stats.values().map(|s| s.cpu_percent * 10.0).sum();
            let percent = used / limit as f64 * 100.0;
            usage.push((
                format!("CPU {} of {} · {:.0}%", cpu_amount(used), text, percent),
                percent,
            ));
        }
        if let (Some(limit), Some(text)) = (limits.memory_bytes, limits.memory_text()) {
            let used: f64 = self.stats.values().map(|s| s.memory_used_mb).sum();
            let percent = used * BYTES_PER_MB / limit as f64 * 100.0;
            let amount = if used >= 1024.0 {
                format!("{:.1} GiB", used / 1024.0)
            } else {
                format!("{:.0} MiB", used)
            };
            usage.push((
                format!("Memory {} of {} · {:.0}%", amount, text, percent),
                percent,
            ));
        }
        usage
            .into_iter()
            .map(|(text, percent)| {
                // Gives way to the Refresh button when the window is narrow
                div()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(share_color(percent))
                    .child(text)
            })
            .collect()
    }

    fn render_pod_table(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.visible.is_empty() {
            if let (false, Some(err)) = (self.pods_loaded, self.pods_error.clone()) {
                return empty_state("Can't reach the cluster API", err).into_any_element();
            }
            let (title, detail) = if !self.pods_loaded {
                ("Loading pods…", "")
            } else if self.pods.is_empty() {
                ("No pods", "Nothing is scheduled on this cluster yet.")
            } else {
                ("No pods match the filter", "Press Esc to clear it.")
            };
            return empty_state(title, detail).into_any_element();
        }

        uniform_list(
            "pods",
            self.visible.len(),
            cx.processor(|this, range: Range<usize>, _window, cx| this.render_pod_rows(range, cx)),
        )
        .track_scroll(self.pods_scroll.clone())
        .flex_1()
        .min_h(px(ROW_HEIGHT * 3.))
        .into_any_element()
    }

    fn render_pod_rows(
        &mut self,
        range: Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<Stateful<Div>> {
        range
            .filter_map(|ix| {
                let pod = self.pods.get(*self.visible.get(ix)?)?;
                let key = PodKey {
                    namespace: pod.namespace.clone(),
                    name: pod.name.clone(),
                };
                let selected = self.selected.as_ref() == Some(&key);
                let stats = self.stats.get(&(pod.namespace.clone(), pod.name.clone()));
                let health = pod.health();
                let limits = self.cluster.limits;
                let (cpu, mem) = match stats {
                    Some(s) => (
                        cpu_usage(s, limits.cpu_millicores),
                        memory_usage(s, limits.memory_bytes),
                    ),
                    None => ("—".into(), "—".into()),
                };
                let (cpu_width, mem_width) = usage_widths(&limits);

                Some(
                    div()
                        .id(("pod", ix))
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_3()
                        .h(px(ROW_HEIGHT))
                        .px_4()
                        .border_b_1()
                        .border_color(theme::border())
                        .cursor_pointer()
                        .when(selected, |d| d.bg(theme::selected()))
                        .when(!selected, |d| d.hover(|s| s.bg(theme::surface_hover())))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            // Leave the filter so arrow keys move the selection
                            this.focus.focus(window);
                            this.select_pod(key.clone(), cx)
                        }))
                        .child(dot(health_color(health)))
                        .child(
                            cell(150.)
                                .text_color(theme::text_muted())
                                .child(pod.namespace.clone()),
                        )
                        .child(div().flex_1().min_w_0().truncate().child(pod.name.clone()))
                        .child(cell(50.).child(pod.ready.clone()))
                        .child(
                            cell(140.)
                                .text_color(health_color(health))
                                .child(pod.status.clone()),
                        )
                        .child(cell(64.).child(pod.restarts.to_string()))
                        .child(cell(cpu_width).text_color(theme::text_muted()).child(cpu))
                        .child(cell(mem_width).text_color(theme::text_muted()).child(mem))
                        .child(
                            cell(48.)
                                .text_color(theme::text_muted())
                                .child(age(pod.created)),
                        ),
                )
            })
            .collect()
    }

    fn render_detail(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        height: Pixels,
    ) -> impl IntoElement {
        let pod = self.selected_pod().cloned();
        let key = self.selected.clone();
        let kind = self.detail.kind;

        let (title, meta, containers) = match (&pod, &key) {
            (Some(p), _) => (
                p.name.clone(),
                format!(
                    "{}  ·  {}  ·  {}{}",
                    p.namespace,
                    p.status,
                    if p.ip.is_empty() { "no IP" } else { &p.ip },
                    if p.node.is_empty() {
                        String::new()
                    } else {
                        format!("  ·  {}", p.node)
                    }
                ),
                p.containers.clone(),
            ),
            (None, Some(k)) => (
                k.name.clone(),
                format!("{}  ·  gone", k.namespace),
                Vec::new(),
            ),
            (None, None) => (String::new(), String::new(), Vec::new()),
        };

        let tabs = div()
            .flex()
            .items_center()
            .child(
                tab("tab-logs", "Logs", kind == DetailKind::Logs).on_click(
                    cx.listener(|this, _, _, cx| this.set_detail_kind(DetailKind::Logs, cx)),
                ),
            )
            .child(
                tab("tab-describe", "Describe", kind == DetailKind::Describe).on_click(
                    cx.listener(|this, _, _, cx| this.set_detail_kind(DetailKind::Describe, cx)),
                ),
            )
            .child(
                tab("tab-events", "Timeline", kind == DetailKind::Events).on_click(
                    cx.listener(|this, _, _, cx| this.set_detail_kind(DetailKind::Events, cx)),
                ),
            );

        let container_chips = (kind == DetailKind::Logs && containers.len() > 1).then(|| {
            div()
                .flex()
                .gap_1()
                .children(containers.into_iter().enumerate().map(|(ix, c)| {
                    let active = self.detail.container.as_deref() == Some(c.as_str());
                    let label = c.clone();
                    div()
                        .id(("container", ix))
                        .px_2()
                        .py_0p5()
                        .rounded_md()
                        .text_xs()
                        .cursor_pointer()
                        .border_1()
                        .border_color(if active {
                            theme::accent()
                        } else {
                            theme::border()
                        })
                        .text_color(if active {
                            theme::text()
                        } else {
                            theme::text_muted()
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_detail_container(c.clone(), cx)
                        }))
                        .child(label)
                }))
        });

        let delete_target = pod.as_ref().map(|p| (p.namespace.clone(), p.name.clone()));

        let toolbar = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .px_4()
            .border_b_1()
            .border_color(theme::border())
            .child(tabs)
            .children(container_chips)
            .child(div().flex_1())
            .when(self.detail.loading, |row| {
                row.child(
                    div()
                        .text_xs()
                        .text_color(theme::text_faint())
                        .child("Loading…"),
                )
            })
            .child(
                button("detail-refresh", "Refresh", ButtonKind::Ghost, true)
                    .on_click(cx.listener(|this, _, _, cx| this.load_detail(cx))),
            )
            .child(
                button(
                    "detail-copy",
                    "Copy",
                    ButtonKind::Ghost,
                    !self.detail.lines.is_empty(),
                )
                .on_click(cx.listener(|this, _, _, cx| this.copy_detail(cx))),
            )
            .child(
                button(
                    "detail-shell",
                    "Copy shell cmd",
                    ButtonKind::Ghost,
                    pod.is_some(),
                )
                .on_click(cx.listener(|this, _, _, cx| this.copy_exec_command(cx))),
            )
            .child(
                button(
                    "detail-delete",
                    "Delete pod",
                    ButtonKind::Danger,
                    delete_target.is_some(),
                )
                .when_some(delete_target, |b, (namespace, name)| {
                    b.on_click(cx.listener(move |this, _, _, cx| {
                        this.confirm = Some(Confirm::DeletePod {
                            namespace: namespace.clone(),
                            name: name.clone(),
                        });
                        cx.notify();
                    }))
                }),
            );

        let width = window.viewport_size().width - px(SIDEBAR_WIDTH) - px(40.);
        let cols = columns_for(window, cx, width);
        let body: AnyElement = if let Some(err) = self.detail.error.clone() {
            div()
                .p_4()
                .text_color(theme::red())
                .child(err)
                .into_any_element()
        } else if self.detail.lines.is_empty() {
            empty_state(
                if self.detail.loading {
                    "Loading…"
                } else {
                    "Nothing to show"
                },
                "",
            )
            .into_any_element()
        } else {
            let count = self.detail.wrapped(cols).len();
            if self.detail.scroll_to_end && count > 0 {
                self.detail.scroll_to_end = false;
                self.detail
                    .scroll
                    .scroll_to_item(count - 1, gpui::ScrollStrategy::Bottom);
            }
            let mono = theme::mono(cx);
            uniform_list(
                "detail-lines",
                count,
                cx.processor(move |this, range: Range<usize>, _window, _cx| {
                    let lines = this.detail.wrapped(cols);
                    range
                        .filter_map(|ix| lines.get(ix).cloned())
                        .map(|line: SharedString| {
                            div().h(px(MONO_LINE)).whitespace_nowrap().child(line)
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .track_scroll(self.detail.scroll.clone())
            .flex_1()
            .px_4()
            .py_2()
            .font_family(mono)
            .text_size(px(MONO_SIZE))
            .line_height(px(MONO_LINE))
            .into_any_element()
        };

        div()
            .flex()
            .flex_col()
            .flex_none()
            .h(height)
            .border_t_1()
            .border_color(theme::border())
            .bg(theme::panel())
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_3()
                    .px_4()
                    .pt_3()
                    .pb_1()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(title),
                    )
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_xs()
                            .text_color(theme::text_muted())
                            .child(meta),
                    )
                    .child(
                        button("detail-close", "✕", ButtonKind::Ghost, true)
                            .on_click(cx.listener(|this, _, _, cx| this.close_detail(cx))),
                    ),
            )
            .child(toolbar)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .bg(theme::bg())
                    .child(body),
            )
    }
}

fn pods_header(limits: &ResourceLimits) -> impl IntoElement {
    let (cpu_width, mem_width) = usage_widths(limits);
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_3()
        .h(px(28.))
        .px_4()
        .border_b_1()
        .border_color(theme::border())
        .bg(theme::panel())
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::text_faint())
        .child(div().flex_none().w(px(8.)))
        .child(cell(150.).child("NAMESPACE"))
        .child(div().flex_1().child("NAME"))
        .child(cell(50.).child("READY"))
        .child(cell(140.).child("STATUS"))
        .child(cell(64.).child("RESTARTS"))
        .child(cell(cpu_width).child("CPU"))
        .child(cell(mem_width).child("MEMORY"))
        .child(cell(48.).child("AGE"))
}
