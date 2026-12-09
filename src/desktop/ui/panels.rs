//! Ingress, Output and Diagnostics views.

use std::ops::Range;

use gpui::{div, prelude::*, px, uniform_list, AnyElement, Context, Div, FontWeight, Rgba, Window};

use crate::cluster::diagnostics::DiagnosticStatus;
use crate::cluster::IngressHealthStatus;
use crate::ui::components::OutputLine;

use crate::desktop::app::Workspace;
use crate::desktop::backend::DiagnosticsKind;

use super::pods::columns_for;
use super::theme;
use super::widgets::{button, dot, empty_state, heading, ButtonKind};
use super::{output_color, SIDEBAR_WIDTH};

pub(super) fn view_toolbar(title: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_3()
        .px_4()
        .h(px(46.))
        .border_b_1()
        .border_color(theme::border())
        .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
}

fn health_color(health: Option<&IngressHealthStatus>) -> Rgba {
    match health {
        Some(IngressHealthStatus::Healthy) => theme::green(),
        Some(IngressHealthStatus::Warning) => theme::yellow(),
        Some(IngressHealthStatus::Error) => theme::red(),
        Some(IngressHealthStatus::Unknown) | None => theme::text_faint(),
    }
}

impl Workspace {
    pub(super) fn render_ingress(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if !self.is_running() {
            return empty_state(
                "The cluster is not running",
                "Ingress hosts appear here once it is up.",
            )
            .into_any_element();
        }

        let idle = self.op.is_none();
        let toolbar = view_toolbar("Ingress")
            .child(
                div()
                    .text_xs()
                    .text_color(theme::text_faint())
                    .child(format!("{} hosts", self.ingress.len())),
            )
            .child(div().flex_1())
            .child(
                button("ingress-refresh", "Refresh", ButtonKind::Secondary, true)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_ingress(cx))),
            )
            .child(
                button(
                    "ingress-hosts",
                    "Update /etc/hosts",
                    ButtonKind::Secondary,
                    idle,
                )
                .when(idle, |b| {
                    b.on_click(cx.listener(|this, _, _, cx| this.update_hosts(cx)))
                }),
            );

        let banner = (!self.missing_hosts.is_empty()).then(|| {
            div()
                .flex()
                .items_center()
                .gap_3()
                .mx_4()
                .mt_3()
                .px_3()
                .py_2()
                .rounded_md()
                .border_1()
                .border_color(gpui::Hsla::from(theme::yellow()).opacity(0.5))
                .bg(gpui::Hsla::from(theme::yellow()).opacity(0.08))
                .child(div().flex_1().text_color(theme::yellow()).child(format!(
                    "Not in /etc/hosts: {}",
                    self.missing_hosts.join(", ")
                )))
                .child(
                    button("banner-hosts", "Fix", ButtonKind::Secondary, idle).when(idle, |b| {
                        b.on_click(cx.listener(|this, _, _, cx| this.update_hosts(cx)))
                    }),
                )
        });

        let error = self.ingress_error.clone().map(|e| {
            div()
                .mx_4()
                .mt_3()
                .text_xs()
                .text_color(theme::red())
                .child(e)
        });

        let mono = theme::mono(cx);
        let mut cards = Vec::new();
        for (entry_ix, entry) in self.ingress.iter().enumerate() {
            let rows = entry.paths.iter().enumerate().map(|(path_ix, path)| {
                let url = format!("http://{}{}", entry.host, path);
                let health = self.ingress_health.get(&format!("{}|{}", entry.host, path));
                let open_url = url.clone();
                let copy_url = url.clone();
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_3()
                    .py_1p5()
                    .border_t_1()
                    .border_color(theme::border())
                    .child(dot(health_color(health)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(mono.clone())
                            .text_size(px(12.))
                            .child(url),
                    )
                    .child(
                        button(
                            ("open", entry_ix * 1000 + path_ix),
                            "Open",
                            ButtonKind::Ghost,
                            true,
                        )
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.open_url(open_url.clone(), cx)),
                        ),
                    )
                    .child(
                        button(
                            ("copy", entry_ix * 1000 + path_ix),
                            "Copy",
                            ButtonKind::Ghost,
                            true,
                        )
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.copy_text(copy_url.clone(), cx)),
                        ),
                    )
            });
            cards.push(
                div()
                    .flex()
                    .flex_col()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme::border())
                    .bg(theme::panel())
                    .child(
                        div()
                            .px_3()
                            .py_2()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(entry.host.clone()),
                    )
                    .children(rows),
            );
        }

        let list: AnyElement = if self.ingress.is_empty() {
            empty_state(
                "No ingress hosts",
                "Ingress resources with a host rule show up here.",
            )
            .into_any_element()
        } else {
            div()
                .id("ingress-list")
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .gap_3()
                .p_4()
                .children(cards)
                .into_any_element()
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .child(toolbar)
            .children(banner)
            .children(error)
            .child(list)
            .into_any_element()
    }

    pub(super) fn render_output(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let title = if self.output_title.is_empty() {
            "Output".to_string()
        } else {
            self.output_title.clone()
        };
        let running = self.op.is_some();
        let has_output = !self.output.is_empty();

        let toolbar = view_toolbar(title)
            .when(running, |row| {
                row.child(
                    div()
                        .text_xs()
                        .text_color(theme::yellow())
                        .child("running…"),
                )
            })
            .child(div().flex_1())
            .when(running, |row| {
                row.child(
                    button("output-cancel", "Cancel", ButtonKind::Secondary, true)
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_op(cx))),
                )
            })
            .child(
                button("output-copy", "Copy", ButtonKind::Secondary, has_output).when(
                    has_output,
                    |b| {
                        b.on_click(cx.listener(|this, _, _, cx| {
                            let text = this
                                .output
                                .iter()
                                .map(|l: &OutputLine| l.content.as_str())
                                .collect::<Vec<_>>()
                                .join("\n");
                            this.copy_text(text, cx)
                        }))
                    },
                ),
            );

        if !has_output {
            return div()
                .flex()
                .flex_col()
                .size_full()
                .child(toolbar)
                .child(empty_state(
                    "No operation output yet",
                    "Start, stop or restart the cluster to follow its progress here.",
                ))
                .into_any_element();
        }

        let width = window.viewport_size().width - px(SIDEBAR_WIDTH) - px(40.);
        let cols = columns_for(window, cx, width);
        let count = self.output_wrapped(cols).len();
        if self.output_follow && count > 0 {
            self.output_follow = false;
            self.output_scroll
                .scroll_to_item(count - 1, gpui::ScrollStrategy::Bottom);
        }

        let list = uniform_list(
            "output-lines",
            count,
            cx.processor(move |this, range: Range<usize>, _window, _cx| {
                let lines = this.output_wrapped(cols);
                range
                    .filter_map(|ix| lines.get(ix).cloned())
                    .map(|(kind, text)| {
                        div()
                            .h(px(18.))
                            .whitespace_nowrap()
                            .text_color(output_color(kind))
                            .child(text)
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(self.output_scroll.clone())
        .flex_1()
        .px_4()
        .py_2()
        .font_family(theme::mono(cx))
        .text_size(px(12.))
        .line_height(px(18.));

        div()
            .flex()
            .flex_col()
            .size_full()
            .child(toolbar)
            .child(list)
            .into_any_element()
    }

    pub(super) fn render_diagnostics(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let running = self.diagnostics_running;
        let title = match self.diagnostics_kind {
            DiagnosticsKind::Full => "Diagnostics",
            DiagnosticsKind::Preflight => "Preflight check",
        };

        let summary = self.diagnostics.as_ref().map(|report| {
            let (mut passed, mut failed, mut skipped) = (0, 0, 0);
            for r in &report.results {
                match r.status {
                    DiagnosticStatus::Passed => passed += 1,
                    DiagnosticStatus::Failed(_) => failed += 1,
                    DiagnosticStatus::Skipped(_) => skipped += 1,
                    _ => {}
                }
            }
            let text = format!(
                "{} passed · {} failed · {} skipped",
                passed, failed, skipped
            );
            let color = if failed > 0 {
                theme::red()
            } else if report.finished {
                theme::green()
            } else {
                theme::text_muted()
            };
            div().text_xs().text_color(color).child(text)
        });

        let toolbar =
            view_toolbar(title)
                .when(running, |row| {
                    row.child(
                        div()
                            .text_xs()
                            .text_color(theme::yellow())
                            .child("running…"),
                    )
                })
                .children(summary)
                .child(div().flex_1())
                .child(
                    button(
                        "diag-run",
                        "Run diagnostics",
                        ButtonKind::Secondary,
                        !running,
                    )
                    .when(!running, |b| {
                        b.on_click(cx.listener(|this, _, _, cx| {
                            this.run_diagnostics(DiagnosticsKind::Full, cx)
                        }))
                    }),
                )
                .child(
                    button(
                        "diag-preflight",
                        "Preflight check",
                        ButtonKind::Secondary,
                        !running,
                    )
                    .when(!running, |b| {
                        b.on_click(cx.listener(|this, _, _, cx| {
                            this.run_diagnostics(DiagnosticsKind::Preflight, cx)
                        }))
                    }),
                );

        let Some(report) = self.diagnostics.as_ref() else {
            return div()
                .flex()
                .flex_col()
                .size_full()
                .child(toolbar)
                .child(empty_state(
                    "No diagnostics run yet",
                    "Diagnostics check a running cluster end to end; preflight checks whether one can start.",
                ))
                .into_any_element();
        };

        let mut sections: Vec<Div> = Vec::new();
        let mut current_category = "";
        for result in &report.results {
            if result.category != current_category {
                current_category = result.category;
                sections.push(
                    div()
                        .pt_3()
                        .pb_1()
                        .child(heading(result.category.to_uppercase())),
                );
            }
            let (icon, color, note): (&str, Rgba, Option<(String, Rgba)>) = match &result.status {
                DiagnosticStatus::Pending => ("○", theme::text_faint(), None),
                DiagnosticStatus::Running => ("◌", theme::yellow(), None),
                DiagnosticStatus::Passed => ("✓", theme::green(), None),
                DiagnosticStatus::Failed(msg) => {
                    ("✗", theme::red(), Some((msg.clone(), theme::red())))
                }
                DiagnosticStatus::Skipped(msg) => (
                    "–",
                    theme::text_faint(),
                    Some((msg.clone(), theme::text_faint())),
                ),
            };
            let duration = result
                .duration
                .map(|d| format!("{:.1}s", d.as_secs_f64()))
                .unwrap_or_default();
            sections.push(
                div()
                    .flex()
                    .flex_col()
                    .px_3()
                    .py_1p5()
                    .rounded_md()
                    .bg(theme::panel())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(div().w(px(14.)).text_color(color).child(icon))
                            .child(div().flex_1().child(result.name.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::text_faint())
                                    .child(duration),
                            ),
                    )
                    .when_some(note, |d, (msg, color)| {
                        d.child(div().pl(px(26.)).text_xs().text_color(color).child(msg))
                    }),
            );
        }

        div()
            .flex()
            .flex_col()
            .size_full()
            .child(toolbar)
            .child(
                div()
                    .id("diagnostics-list")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .gap_1()
                    .px_4()
                    .pb_4()
                    .children(sections),
            )
            .into_any_element()
    }
}
