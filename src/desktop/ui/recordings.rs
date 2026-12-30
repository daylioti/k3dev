//! Recordings view: start and stop recordings, the list, the selected one's
//! report (tiles, charts, workloads) and comparisons.

use gpui::{div, prelude::*, px, AnyElement, Context, Div, FontWeight, Rgba, SharedString, Window};

use crate::recording::report::{
    fmt_bytes, fmt_change, fmt_cores, fmt_duration, fmt_value, lower_is_better, worth_showing,
    Comparison, Stats, METRICS,
};
use crate::recording::{Recording, Report, Status};

use crate::desktop::app::{Confirm, Workspace};

use super::panels::view_toolbar;
use super::theme;
use super::widgets::{badge, button, dot, empty_state, heading, ButtonKind};

const LIST_WIDTH: f32 = 320.;
const CHART_HEIGHT: f32 = 90.;

pub fn status_color(status: Status) -> Rgba {
    match status {
        Status::Starting | Status::Recording => theme::red(),
        Status::Done => theme::green(),
        Status::Failed | Status::Interrupted => theme::yellow(),
    }
}

/// `m:ss` (or `h:mm:ss`) since the recording started
pub fn elapsed(rec: &Recording) -> String {
    let secs = rec
        .meta
        .started_at
        .map_or(0, |t| (chrono::Utc::now() - t).num_seconds().max(0));
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, secs % 3600 / 60, secs % 60)
    } else {
        format!("{}:{:02}", secs / 60, secs % 60)
    }
}

fn tile(label: &'static str, value: String, sub: Option<String>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_0p5()
        .min_w(px(130.))
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(theme::border())
        .bg(theme::surface())
        .child(div().text_xs().text_color(theme::text_faint()).child(label))
        .child(
            div()
                .text_lg()
                .font_weight(FontWeight::SEMIBOLD)
                .child(value),
        )
        .when_some(sub, |d, sub| {
            d.child(div().text_xs().text_color(theme::text_muted()).child(sub))
        })
}

/// Bars of a series, scaled to its largest value
fn chart(title: &'static str, series: &[f64], fmt: impl Fn(f64) -> String) -> Div {
    let max = series.iter().copied().fold(0.0, f64::max);
    let bars = series.iter().map(|v| {
        let h = if max > 0.0 {
            (v / max * CHART_HEIGHT as f64) as f32
        } else {
            0.
        };
        div()
            .flex_1()
            .h(px(h.max(1.)))
            .rounded_t(px(1.))
            .bg(gpui::Hsla::from(theme::accent()).opacity(0.8))
    });
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap_1()
        .child(
            div()
                .flex()
                .justify_between()
                .text_xs()
                .child(div().text_color(theme::text_faint()).child(title))
                .child(
                    div()
                        .text_color(theme::text_muted())
                        .child(format!("max {}", fmt(max))),
                ),
        )
        .child(
            div()
                .flex()
                .items_end()
                .gap(px(1.))
                .h(px(CHART_HEIGHT))
                .px_1()
                .border_b_1()
                .border_color(theme::border())
                .children(bars),
        )
}

fn opt_bytes(v: Option<u64>) -> String {
    v.map_or("—".to_string(), |b| fmt_bytes(b as f64))
}

/// Widths of the workload table's columns after the name
const COLUMNS: [(&str, f32); 10] = [
    ("Pods", 44.),
    ("CPU avg", 64.),
    ("p95", 56.),
    ("CPU time", 72.),
    ("Throttled", 72.),
    ("Mem avg", 72.),
    ("Mem max", 72.),
    ("Peak/pod", 72.),
    ("Net in/out", 120.),
    ("Rst/OOM", 64.),
];

fn stats_cells(s: &Stats) -> [String; 10] {
    let throttled = match s.throttled_pct {
        Some(p) if s.throttled_seconds > 0.0 => format!("{:.0}%", p),
        _ => "—".to_string(),
    };
    let net = match (s.net_rx, s.net_tx) {
        (None, None) => "—".to_string(),
        (rx, tx) => format!("{} / {}", opt_bytes(rx), opt_bytes(tx)),
    };
    [
        if s.replicas > 0 {
            s.replicas.to_string()
        } else {
            "—".to_string()
        },
        fmt_cores(s.cpu_avg),
        fmt_cores(s.cpu_p95),
        fmt_duration(s.cpu_seconds),
        throttled,
        fmt_bytes(s.mem_avg),
        fmt_bytes(s.mem_max as f64),
        opt_bytes(s.mem_peak),
        net,
        format!("{}/{}", s.restarts, s.oom_kills),
    ]
}

/// The least the name column is given: the other columns do not shrink, and
/// in a window that is not wide they would leave the name none
const NAME_MIN_WIDTH: f32 = 180.;

/// The width a row needs for its name and every column: narrower than that,
/// the table scrolls sideways
fn table_min_width() -> f32 {
    const GAP: f32 = 8.;
    const PADDING: f32 = 12.;
    let columns: f32 = COLUMNS.iter().map(|(_, width)| width + GAP).sum();
    NAME_MIN_WIDTH + columns + 2. * PADDING
}

fn table_row(name: Div, cells: Vec<Div>) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .px_3()
        .py_1()
        .min_w(px(table_min_width()))
        .border_b_1()
        .border_color(theme::border())
        .child(name.flex_1().min_w(px(NAME_MIN_WIDTH)).truncate())
        .children(
            cells
                .into_iter()
                .zip(COLUMNS)
                .map(|(cell, (_, w))| cell.w(px(w)).flex_none().text_right()),
        )
}

impl Workspace {
    pub(super) fn render_recordings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let focused = self.recording_name_focus.is_focused(window);
        let running = self.is_running();
        let active = self.recordings.active().cloned();
        let busy = self.recordings.busy;

        let name_field = div()
            .id("recording-name")
            .track_focus(&self.recording_name_focus)
            .on_key_down(cx.listener(Self::on_recording_name_key))
            .on_click(cx.listener(|this, _, window, cx| {
                this.recording_name_focus.focus(window);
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
            .map(|d| {
                if self.recordings.name.is_empty() && !focused {
                    d.child(
                        div()
                            .text_color(theme::text_faint())
                            .child("Name, e.g. before, after"),
                    )
                } else {
                    d.child(div().child(self.recordings.name.clone()))
                        .when(focused, |d| {
                            d.child(div().w(px(1.5)).h(px(16.)).bg(theme::accent()))
                        })
                }
            });

        let toolbar = view_toolbar("Recordings").map(|bar| match &active {
            Some(rec) => {
                let id = rec.meta.id.clone();
                bar.child(badge(
                    format!("REC {} {}", rec.label(), elapsed(rec)),
                    theme::red(),
                ))
                .child(
                    button(
                        "recording-stop",
                        "Stop recording",
                        ButtonKind::Danger,
                        !busy,
                    )
                    .when(!busy, |b| {
                        b.on_click(
                            cx.listener(move |this, _, _, cx| this.stop_recording(id.clone(), cx)),
                        )
                    }),
                )
            }
            None => {
                let can_start = running && !busy;
                bar.child(name_field)
                    .child(
                        button(
                            "recording-start",
                            if busy {
                                "Starting…"
                            } else {
                                "Start recording"
                            },
                            ButtonKind::Primary,
                            can_start,
                        )
                        .when(can_start, |b| {
                            b.on_click(
                                cx.listener(|this, _, window, cx| this.start_recording(window, cx)),
                            )
                        }),
                    )
                    .when(!running, |bar| {
                        bar.child(
                            div()
                                .text_xs()
                                .text_color(theme::text_faint())
                                .child("Start the cluster to record"),
                        )
                    })
            }
        });

        let has_report = self.recordings.selected_report().is_some();
        let can_compare = has_report && self.recordings.items.len() > 1;
        let picking = self.recordings.picking_base;
        let toolbar = toolbar
            .child(div().flex_1())
            .when(self.recordings.comparison.is_some(), |bar| {
                bar.child(
                    button(
                        "compare-back",
                        "Back to report",
                        ButtonKind::Secondary,
                        true,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.recordings.comparison = None;
                        cx.notify();
                    })),
                )
            })
            .child(
                button(
                    "compare-with",
                    if picking {
                        "Cancel compare"
                    } else {
                        "Compare with…"
                    },
                    ButtonKind::Secondary,
                    can_compare || picking,
                )
                .when(can_compare || picking, |b| {
                    b.on_click(cx.listener(|this, _, _, cx| this.pick_compare_base(cx)))
                }),
            );

        let body: AnyElement = if self.recordings.items.is_empty() {
            empty_state(
                "No recordings yet",
                "A recording measures CPU, memory, throttling, network and disk I/O of the \
                 cluster and each workload over a window: start one, run your load, stop it. \
                 Record again after a change and compare the two. Scripts and agents use \
                 `k3dev record start|stop|run|compare`.",
            )
            .into_any_element()
        } else {
            let detail: AnyElement = match (
                &self.recordings.comparison,
                self.recordings.selected_report(),
            ) {
                (Some(c), _) => self.render_comparison(c),
                (None, Some(r)) => self.render_report(r, cx),
                (None, None) => empty_state("Loading…", "").into_any_element(),
            };
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .child(self.render_recording_list(cx))
                .child(
                    div()
                        .id("recording-detail")
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .overflow_y_scroll()
                        .child(detail),
                )
                .into_any_element()
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .child(toolbar)
            .when(picking, |d| {
                d.child(
                    div()
                        .mx_4()
                        .mt_2()
                        .text_xs()
                        .text_color(theme::yellow())
                        .child("Click the recording to compare against (the base, e.g. “before”)"),
                )
            })
            .child(body)
            .into_any_element()
    }

    fn render_recording_list(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self.recordings.selected.clone();
        let rows = self.recordings.items.iter().map(|rec| {
            let id = rec.meta.id.clone();
            let is_selected = selected.as_ref() == Some(&id);
            let status = rec.status();
            let when = rec
                .meta
                .started_at
                .unwrap_or(rec.meta.created_at)
                .with_timezone(&chrono::Local)
                .format("%b %d %H:%M")
                .to_string();
            let numbers = match (&rec.meta.summary, status.is_active()) {
                (_, true) => format!("recording · {}", elapsed(rec)),
                (Some(h), false) => format!(
                    "{} · {} cores · {}",
                    fmt_duration(h.duration_secs),
                    fmt_cores(h.cpu_avg),
                    fmt_bytes(h.mem_max as f64)
                ),
                (None, false) => status.as_str().to_string(),
            };
            let click_id = id.clone();
            div()
                .id(SharedString::from(format!("rec-{}", id)))
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .cursor_pointer()
                .border_b_1()
                .border_color(theme::border())
                .when(is_selected, |d| d.bg(theme::selected()))
                .when(!is_selected, |d| d.hover(|s| s.bg(theme::surface_hover())))
                .on_click(
                    cx.listener(move |this, _, _, cx| this.select_recording(click_id.clone(), cx)),
                )
                .child(dot(status_color(status)))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .flex()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .truncate()
                                        .child(rec.label().to_string()),
                                )
                                .child(div().text_xs().text_color(theme::text_faint()).child(when)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme::text_muted())
                                .truncate()
                                .child(numbers),
                        ),
                )
        });
        div()
            .id("recording-list")
            .flex()
            .flex_col()
            .flex_none()
            .w(px(LIST_WIDTH))
            .h_full()
            .overflow_y_scroll()
            .border_r_1()
            .border_color(theme::border())
            .children(rows)
    }

    fn render_report(&self, report: &Report, cx: &mut Context<Self>) -> AnyElement {
        let mono = theme::mono(cx);
        let rec = self.recordings.selected_recording();
        let status = rec.map_or(report.status, |r| r.status());
        let window_text = match (report.started_at, report.ended_at) {
            (Some(s), Some(e)) => format!(
                "{} → {}",
                s.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S"),
                e.with_timezone(&chrono::Local).format("%H:%M:%S")
            ),
            (Some(s), None) => s
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string(),
            _ => "not started".to_string(),
        };
        let id = report.id.clone();
        let header = div()
            .flex()
            .items_center()
            .gap_3()
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(report.label().to_string()),
            )
            .child(badge(status.as_str(), status_color(status)))
            .child(
                div()
                    .text_xs()
                    .text_color(theme::text_muted())
                    .child(format!("{} · {}", report.id, window_text)),
            )
            .child(div().flex_1())
            .when(!status.is_active(), |d| {
                d.child(
                    button("recording-delete", "Delete", ButtonKind::Danger, true).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.confirm = Some(Confirm::DeleteRecording { id: id.clone() });
                            cx.notify();
                        }),
                    ),
                )
            });

        let mut extra: Vec<String> = report
            .labels
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect();
        if let Some(cmd) = &report.command {
            extra.push(format!(
                "$ {}{}",
                cmd.argv.join(" "),
                cmd.exit_code
                    .map_or(String::new(), |c| format!("  (exit {})", c))
            ));
        }

        let mut col = div()
            .flex()
            .flex_col()
            .gap_4()
            .p_4()
            .child(header)
            .when(!extra.is_empty(), |d| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(theme::text_muted())
                        .font_family(mono.clone())
                        .child(extra.join("   ")),
                )
            })
            .when_some(report.error.clone(), |d, e| {
                d.child(div().text_xs().text_color(theme::red()).child(e))
            });

        let Some(r) = &report.resources else {
            return col.into_any_element();
        };
        for note in &r.notes {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(theme::yellow())
                    .child(note.clone()),
            );
        }
        if report.intervals == 0 {
            return col.into_any_element();
        }

        let c = &r.cluster;
        let throttled = match c.throttled_pct {
            Some(p) => Some(format!("{:.0}% of periods", p)),
            None => Some("no CPU limit".to_string()),
        };
        let cores = r.cpus.map(|n| format!("of {} CPUs", n)).unwrap_or_default();
        let tiles = div()
            .flex()
            .flex_wrap()
            .gap_2()
            .child(tile(
                "Duration",
                fmt_duration(report.duration_secs),
                Some(format!("{} samples", report.intervals)),
            ))
            .child(tile(
                "CPU avg (cores)",
                fmt_cores(c.cpu_avg),
                Some(format!(
                    "p95 {} · max {} {}",
                    fmt_cores(c.cpu_p95),
                    fmt_cores(c.cpu_max),
                    cores
                )),
            ))
            .child(tile("CPU time", fmt_duration(c.cpu_seconds), None))
            .child(tile(
                "Memory avg",
                fmt_bytes(c.mem_avg),
                Some("working set".to_string()),
            ))
            .child(tile(
                "Memory max",
                fmt_bytes(c.mem_max as f64),
                c.mem_peak
                    .map(|p| format!("kernel peak {}", fmt_bytes(p as f64))),
            ))
            .child(tile(
                "Throttled",
                fmt_duration(c.throttled_seconds),
                throttled,
            ));

        let charts = div()
            .flex()
            .gap_4()
            .child(chart("Cluster CPU (cores)", &c.cpu_series, fmt_cores))
            .child(chart(
                "Cluster memory (working set)",
                &c.mem_series,
                fmt_bytes,
            ));

        let header_row = table_row(
            div().child("Workload"),
            COLUMNS.iter().map(|(h, _)| div().child(*h)).collect(),
        )
        .text_xs()
        .text_color(theme::text_faint());
        let system_row = table_row(
            div()
                .text_color(theme::text_muted())
                .child("System (k3s server)"),
            stats_cells(&r.system)
                .into_iter()
                .map(|v| div().child(v))
                .collect(),
        );
        let rows = r.workloads.iter().map(|w| {
            table_row(
                div()
                    .flex()
                    .flex_col()
                    .child(div().truncate().child(w.name.clone()))
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(theme::text_faint())
                            .child(if w.namespace.is_empty() {
                                w.kind.clone()
                            } else {
                                format!("{} · {}", w.namespace, w.kind)
                            }),
                    ),
                stats_cells(&w.stats)
                    .into_iter()
                    .map(|v| div().child(v))
                    .collect(),
            )
        });
        let table = div()
            .id("recording-workloads")
            .flex()
            .flex_col()
            .overflow_x_scroll()
            .rounded_md()
            .border_1()
            .border_color(theme::border())
            .font_family(mono)
            .text_size(px(12.))
            .child(header_row)
            .child(system_row)
            .children(rows);

        col.child(tiles)
            .child(charts)
            .child(heading("WORKLOADS"))
            .child(table)
            .into_any_element()
    }

    fn render_comparison(&self, c: &Comparison) -> AnyElement {
        let side = |label: &'static str, s: &crate::recording::report::Side| {
            div()
                .flex()
                .gap_2()
                .child(
                    div()
                        .w(px(48.))
                        .text_color(theme::text_faint())
                        .child(label),
                )
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(s.name.clone().unwrap_or_else(|| s.id.clone())),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme::text_muted())
                        .child(format!("{} · {}", s.id, fmt_duration(s.duration_secs))),
                )
        };
        let mut col = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .child(side("Base", &c.base))
            .child(side("Other", &c.other));

        for row in [&c.cluster, &c.system]
            .into_iter()
            .chain(c.workloads.iter())
        {
            let mut table = div()
                .flex()
                .flex_col()
                .rounded_md()
                .border_1()
                .border_color(theme::border())
                .text_size(px(12.))
                .child(
                    div()
                        .flex()
                        .px_3()
                        .py_1p5()
                        .bg(theme::surface())
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(div().flex_1().child(row.key.clone()))
                        .children(["Base", "Other", "Change"].map(|h| {
                            div()
                                .w(px(96.))
                                .text_right()
                                .text_xs()
                                .text_color(theme::text_faint())
                                .child(h)
                        })),
                );
            for (name, label, unit, _) in METRICS {
                let Some(d) = row.metrics.get(*name) else {
                    continue;
                };
                if !worth_showing(*unit, d) {
                    continue;
                }
                let value = |v: Option<f64>| v.map_or("—".to_string(), |v| fmt_value(*unit, v));
                let color = match d.change_pct {
                    Some(p) if p.abs() >= 1.0 && lower_is_better(name) => {
                        if p < 0.0 {
                            theme::green()
                        } else {
                            theme::red()
                        }
                    }
                    _ => theme::text_muted(),
                };
                table = table.child(
                    div()
                        .flex()
                        .px_3()
                        .py_1()
                        .border_t_1()
                        .border_color(theme::border())
                        .child(
                            div()
                                .flex_1()
                                .text_color(theme::text_muted())
                                .child(row.label(name, label)),
                        )
                        .child(div().w(px(96.)).text_right().child(value(d.base)))
                        .child(div().w(px(96.)).text_right().child(value(d.other)))
                        .child(
                            div()
                                .w(px(96.))
                                .text_right()
                                .text_color(color)
                                .child(fmt_change(d.change_pct)),
                        ),
                );
            }
            col = col.child(table);
        }
        col.into_any_element()
    }
}
