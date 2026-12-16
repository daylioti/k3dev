//! Rendering. `Workspace` (in `app`) holds the state; these modules turn it
//! into elements.

mod commands;
mod panels;
mod pods;
mod recordings;
pub mod theme;
pub(crate) mod traffic;
pub mod widgets;

use std::rc::Rc;

use gpui::{
    actions, div, prelude::*, px, AnyElement, AnyView, Context, Div, Entity, FontWeight,
    KeyDownEvent, MouseButton, Rgba, SharedString, StyleRefinement, Window,
};

use crate::cluster::ClusterStatus;
use crate::ui::components::{ClusterAction, OutputType};

use crate::desktop::app::{Confirm, View, Workspace};
use traffic::FlowDots;
use widgets::{badge, button, heading, ButtonKind};

actions!(
    k3dev_desktop,
    [Quit, Refresh, Dismiss, SelectNext, SelectPrev, FocusFilter]
);

pub const SIDEBAR_WIDTH: f32 = 220.;

pub fn status_label(status: Option<ClusterStatus>) -> (&'static str, Rgba) {
    match status {
        None => ("Checking…", theme::text_muted()),
        Some(ClusterStatus::Running) => ("Running", theme::green()),
        Some(ClusterStatus::Starting) => ("Starting", theme::yellow()),
        Some(ClusterStatus::Paused) => ("Paused", theme::yellow()),
        Some(ClusterStatus::Stopped) => ("Stopped", theme::text_muted()),
        Some(ClusterStatus::NotCreated) => ("Not created", theme::text_muted()),
        Some(ClusterStatus::RuntimeNotRunning) => ("Docker not running", theme::red()),
        Some(ClusterStatus::Unknown) => ("Unknown", theme::text_muted()),
    }
}

pub fn output_color(kind: OutputType) -> Rgba {
    match kind {
        OutputType::Info => theme::text(),
        OutputType::Success => theme::green(),
        OutputType::Error => theme::red(),
        OutputType::Warning => theme::yellow(),
    }
}

/// The window's root: the workspace as a cached view, with the service map's
/// flow dots in a layer over it. A frame that only moves the dots repaints
/// them alone; the workspace's last frame is replayed as it was. The
/// workspace renders again only when it changes (`cx.notify()` on it).
pub struct Shell {
    workspace: AnyView,
    dots: Entity<FlowDots>,
}

impl Shell {
    pub fn new(workspace: Entity<Workspace>, window: &Window, cx: &mut Context<Self>) -> Self {
        let plan = Rc::clone(&workspace.read(cx).dot_plan);
        let software = window.gpu_specs().is_some_and(|g| g.is_software_emulated);
        Self {
            workspace: AnyView::from(workspace).cached(StyleRefinement::default().size_full()),
            dots: cx.new(|_| FlowDots::new(plan, software)),
        }
    }
}

impl Render for Shell {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .relative()
            .size_full()
            .child(self.workspace.clone())
            .child(self.dots.clone())
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // No dots unless the map paints this frame and asks for them
        self.dot_plan.borrow_mut().clear();
        if self.title_dirty {
            window.set_window_title(&format!("k3dev — {}", self.cluster_name()));
            self.title_dirty = false;
        }

        let content: AnyElement = match self.view {
            View::Pods => self.render_pods(window, cx),
            View::Ingress => self.render_ingress(cx),
            View::Commands => self.render_commands(cx),
            View::Output => self.render_output(window, cx),
            View::Diagnostics => self.render_diagnostics(cx),
            View::Traffic => self.render_traffic(window, cx),
            View::Recordings => self.render_recordings(window, cx),
        };

        div()
            .key_context("Workspace")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &Refresh, _, cx| {
                this.refresh_all(cx);
                this.notify_user("Refreshing…", OutputType::Info, cx);
            }))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| this.dismiss(window, cx)))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_selection(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_selection(-1, cx)))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if this.view == View::Traffic {
                    this.traffic_key(ev, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FocusFilter, window, cx| {
                if this.input.is_some() {
                    return;
                }
                if this.view == View::Traffic {
                    this.focus_traffic_search(window, cx);
                    return;
                }
                this.view = View::Pods;
                this.filter_focus.focus(window);
                cx.notify();
            }))
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::bg())
            .font_family(theme::ui(cx))
            .text_color(theme::text())
            .text_sm()
            .child(self.render_header(cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_sidebar(cx))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .child(content),
                    ),
            )
            .child(self.render_status_bar())
            .when(self.switcher.is_some(), |root| {
                root.child(self.render_switcher(cx))
            })
            .when(self.confirm.is_some(), |root| {
                root.child(self.render_confirm(cx))
            })
            .when(self.input.is_some(), |root| {
                root.child(self.render_input(cx))
            })
            .when(self.notice.is_some(), |root| {
                root.child(self.render_notice())
            })
    }
}

impl Workspace {
    fn render_header(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let status = self.status;
        let (label, color) = status_label(status);
        let idle = self.op.is_none();

        let can_start = idle
            && matches!(
                status,
                Some(
                    ClusterStatus::Stopped
                        | ClusterStatus::NotCreated
                        | ClusterStatus::Paused
                        | ClusterStatus::Unknown
                )
            );
        let can_stop = idle
            && matches!(
                status,
                Some(ClusterStatus::Running | ClusterStatus::Starting | ClusterStatus::Paused)
            );
        let can_restart = idle && status == Some(ClusterStatus::Running);
        let can_destroy = idle
            && matches!(
                status,
                Some(
                    ClusterStatus::Running
                        | ClusterStatus::Stopped
                        | ClusterStatus::Paused
                        | ClusterStatus::Starting
                        | ClusterStatus::Unknown
                )
            );

        let action_button = |id: &'static str,
                             text: &'static str,
                             kind: ButtonKind,
                             enabled: bool,
                             action: ClusterAction,
                             cx: &mut Context<Self>| {
            button(id, text, kind, enabled).when(enabled, |b| {
                b.on_click(cx.listener(move |this, _, _, cx| this.request_action(action, cx)))
            })
        };

        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_3()
            .h(px(52.))
            .px_4()
            .bg(theme::panel())
            .border_b_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .size(px(22.))
                            .rounded_md()
                            .bg(theme::accent())
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(gpui::rgb(0x0d1424))
                            .child("k3"),
                    )
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::text_muted())
                            .child("k3dev"),
                    ),
            )
            .child(div().w(px(1.)).h(px(20.)).bg(theme::border()))
            .child(
                div()
                    .id("cluster-switcher")
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::surface_hover()))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_switcher(cx)))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child(SharedString::from(self.cluster_name().to_string())),
                    )
                    .child(div().text_xs().text_color(theme::text_muted()).child("▾")),
            )
            .child(badge(label, color))
            .child(div().flex_1())
            .when_some(self.recordings.active().cloned(), |row, rec| {
                let id = rec.meta.id.clone();
                let busy = self.recordings.busy;
                row.child(
                    div()
                        .id("rec-badge")
                        .cursor_pointer()
                        .on_click(
                            cx.listener(|this, _, _, cx| this.show_view(View::Recordings, cx)),
                        )
                        .child(badge(
                            format!("REC {} {}", rec.label(), recordings::elapsed(&rec)),
                            theme::red(),
                        )),
                )
                .child(
                    button("rec-stop", "Stop recording", ButtonKind::Secondary, !busy).when(
                        !busy,
                        |b| {
                            b.on_click(cx.listener(move |this, _, _, cx| {
                                this.stop_recording(id.clone(), cx)
                            }))
                        },
                    ),
                )
                .child(div().w(px(1.)).h(px(20.)).bg(theme::border()))
            })
            .when_some(self.op.as_ref().map(|op| op.title.clone()), |row, title| {
                row.child(
                    div()
                        .text_xs()
                        .text_color(theme::yellow())
                        .child(format!("{}…", title)),
                )
                .child(
                    button("cancel-op", "Cancel", ButtonKind::Secondary, true)
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_op(cx))),
                )
            })
            .child(action_button(
                "start",
                "Start",
                ButtonKind::Primary,
                can_start,
                ClusterAction::Start,
                cx,
            ))
            .child(action_button(
                "stop",
                "Stop",
                ButtonKind::Secondary,
                can_stop,
                ClusterAction::Stop,
                cx,
            ))
            .child(action_button(
                "restart",
                "Restart",
                ButtonKind::Secondary,
                can_restart,
                ClusterAction::Restart,
                cx,
            ))
            .child(action_button(
                "destroy",
                "Destroy",
                ButtonKind::Danger,
                can_destroy,
                ClusterAction::Destroy { all: false },
                cx,
            ))
    }

    fn render_sidebar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let nav = |id: &'static str,
                   label: &'static str,
                   count: Option<usize>,
                   view: View,
                   active: View,
                   cx: &mut Context<Self>| {
            let is_active = view == active;
            div()
                .id(id)
                .flex()
                .items_center()
                .justify_between()
                .px_3()
                .py_1p5()
                .rounded_md()
                .cursor_pointer()
                .when(is_active, |d| {
                    d.bg(theme::selected()).text_color(theme::text())
                })
                .when(!is_active, |d| {
                    d.text_color(theme::text_muted())
                        .hover(|s| s.bg(theme::surface_hover()).text_color(theme::text()))
                })
                .on_click(cx.listener(move |this, _, _, cx| this.show_view(view, cx)))
                .child(label)
                .when_some(count, |d, n| {
                    d.child(
                        div()
                            .text_xs()
                            .text_color(theme::text_faint())
                            .child(n.to_string()),
                    )
                })
        };

        let running = self.is_running();
        let pods = running.then_some(self.pods.len());
        let hosts = running.then_some(self.ingress.len());
        let command_count: usize = self
            .commands
            .iter()
            .enumerate()
            .map(|(ix, g)| commands::visible_count(&g.commands, &[ix], &self.hidden_commands))
            .sum();
        let command_count = (command_count > 0).then_some(command_count);
        let active = self.view;

        let side_action = |id: &'static str, text: &'static str, enabled: bool| {
            button(id, text, ButtonKind::Ghost, enabled)
                .w_full()
                .justify_start()
        };
        let idle = self.op.is_none();

        let info_row = |key: &'static str, value: String| {
            div()
                .flex()
                .justify_between()
                .gap_2()
                .text_xs()
                .child(div().text_color(theme::text_faint()).child(key))
                .child(
                    div()
                        .text_color(theme::text_muted())
                        .truncate()
                        .child(value),
                )
        };

        div()
            .id("sidebar")
            .flex()
            .flex_col()
            .flex_none()
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .overflow_y_scroll()
            .gap_4()
            .p_3()
            .bg(theme::panel())
            .border_r_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(nav("nav-pods", "Pods", pods, View::Pods, active, cx))
                    .child(nav(
                        "nav-traffic",
                        "Service map",
                        None,
                        View::Traffic,
                        active,
                        cx,
                    ))
                    .child(nav(
                        "nav-ingress",
                        "Ingress",
                        hosts,
                        View::Ingress,
                        active,
                        cx,
                    ))
                    .child(nav(
                        "nav-commands",
                        "Commands",
                        command_count,
                        View::Commands,
                        active,
                        cx,
                    ))
                    .child(nav(
                        "nav-recordings",
                        "Recordings",
                        None,
                        View::Recordings,
                        active,
                        cx,
                    ))
                    .child(nav("nav-output", "Output", None, View::Output, active, cx))
                    .child(nav(
                        "nav-diagnostics",
                        "Diagnostics",
                        None,
                        View::Diagnostics,
                        active,
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(heading("CLUSTER"))
                    .child(info_row("Domain", self.cluster.domain.clone()))
                    .child(info_row("API port", self.cluster.api_port.to_string()))
                    .child(info_row("k3s", self.cluster.k3s_version.clone()))
                    .child(info_row("Container", self.cluster.container_name.clone()))
                    .map(|section| {
                        let limits = self.cluster.limits;
                        match (limits.cpu_text(), limits.memory_text()) {
                            (None, None) => section.child(info_row("Limits", "none".to_string())),
                            (cpu, memory) => section
                                .when_some(cpu, |s, cpu| s.child(info_row("CPU limit", cpu)))
                                .when_some(memory, |s, memory| {
                                    s.child(info_row("Memory limit", memory))
                                }),
                        }
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(heading("ACTIONS"))
                    .child(
                        side_action("act-hosts", "Update /etc/hosts", idle && running)
                            .when(idle && running, |b| {
                                b.on_click(cx.listener(|this, _, _, cx| this.update_hosts(cx)))
                            }),
                    )
                    .child(
                        side_action("act-info", "Cluster info", idle).when(idle, |b| {
                            b.on_click(cx.listener(|this, _, _, cx| {
                                this.request_action(ClusterAction::Info, cx)
                            }))
                        }),
                    )
                    .child(
                        side_action("act-diag", "Run diagnostics", true).on_click(cx.listener(
                            |this, _, _, cx| this.request_action(ClusterAction::Diagnostics, cx),
                        )),
                    )
                    .child(
                        side_action("act-preflight", "Preflight check", true).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.request_action(ClusterAction::PreflightCheck, cx)
                            }),
                        ),
                    )
                    .child(
                        side_action("act-snapshots", "Delete snapshots", idle).when(idle, |b| {
                            b.on_click(cx.listener(|this, _, _, cx| {
                                this.request_action(ClusterAction::DeleteSnapshots, cx)
                            }))
                        }),
                    )
                    .child(
                        side_action("act-open", "Open config…", true)
                            .on_click(cx.listener(|this, _, _, cx| this.open_config_dialog(cx))),
                    ),
            )
    }

    fn render_status_bar(&self) -> impl IntoElement {
        let config = self
            .config_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "built-in defaults (no k3dev.yml found)".to_string());
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_4()
            .h(px(26.))
            .px_3()
            .bg(theme::panel())
            .border_t_1()
            .border_color(theme::border())
            .text_xs()
            .text_color(theme::text_faint())
            .child(
                div()
                    .flex_1()
                    .truncate()
                    .child(format!("Config: {}", config)),
            )
            .when(!self.missing_hosts.is_empty(), |bar| {
                bar.child(div().text_color(theme::yellow()).child(format!(
                    "{} host(s) missing from /etc/hosts",
                    self.missing_hosts.len()
                )))
            })
            .child(concat!("k3dev desktop ", env!("CARGO_PKG_VERSION")))
    }

    fn render_switcher(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let current = self.cluster_name().to_string();
        let entries = self.switcher.clone().unwrap_or_default();

        let list = entries.into_iter().enumerate().map(|(ix, (name, entry))| {
            let is_current = name == current;
            let path = entry.config_path.clone();
            div()
                .id(("switch", ix))
                .flex()
                .flex_col()
                .px_3()
                .py_2()
                .cursor_pointer()
                .rounded_md()
                .when(is_current, |d| d.bg(theme::selected()))
                .hover(|s| s.bg(theme::surface_hover()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.switch_config(path.clone(), cx);
                }))
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(name))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme::text_muted())
                                .child(entry.domain.clone()),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme::text_faint())
                        .truncate()
                        .child(entry.config_path.display().to_string()),
                )
        });
        let list: Vec<_> = list.collect();

        backdrop(cx, false).child(
            div()
                .id("switcher-menu")
                .occlude()
                .absolute()
                .top(px(46.))
                .left(px(96.))
                .w(px(380.))
                .max_h(px(420.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_0p5()
                .p_1()
                .rounded_lg()
                .border_1()
                .border_color(theme::border())
                .bg(theme::surface())
                .shadow_lg()
                .child(div().px_3().py_1().child(heading("CLUSTERS")))
                .children(list)
                .child(div().h(px(1.)).my_1().bg(theme::border()))
                .child(
                    div()
                        .id("switch-open")
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .cursor_pointer()
                        .text_color(theme::accent())
                        .hover(|s| s.bg(theme::surface_hover()))
                        .on_click(cx.listener(|this, _, _, cx| this.open_config_dialog(cx)))
                        .child("Open config file…"),
                ),
        )
    }

    fn render_confirm(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, body, accept): (String, String, &str) = match self.confirm.as_ref() {
            Some(Confirm::Destroy) => (
                format!("Destroy cluster “{}”?", self.cluster_name()),
                "This permanently removes the cluster's containers and volumes, including all \
                 persistent-volume data. Snapshot images are kept — use Delete snapshots to \
                 remove them."
                    .into(),
                "Destroy",
            ),
            Some(Confirm::DeleteSnapshots) => (
                "Delete snapshots?".into(),
                "This removes all snapshot images. The next cluster start will be slower.".into(),
                "Delete snapshots",
            ),
            Some(Confirm::DeletePod { namespace, name }) => (
                format!("Delete pod {}/{}?", namespace, name),
                "Pods owned by a controller (Deployment, StatefulSet…) are recreated.".into(),
                "Delete pod",
            ),
            Some(Confirm::DeleteRecording { id }) => (
                format!("Delete recording {}?", id),
                "Its samples and report are removed for good.".into(),
                "Delete recording",
            ),
            None => (String::new(), String::new(), ""),
        };

        backdrop(cx, true).child(
            div()
                .id("confirm")
                .occlude()
                .absolute()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .w(px(440.))
                        .flex()
                        .flex_col()
                        .gap_3()
                        .p_5()
                        .rounded_lg()
                        .border_1()
                        .border_color(theme::border())
                        .bg(theme::surface())
                        .shadow_lg()
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(title),
                        )
                        .child(div().text_color(theme::text_muted()).child(body))
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_2()
                                .pt_2()
                                .child(
                                    button("confirm-cancel", "Cancel", ButtonKind::Secondary, true)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirm = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    button(
                                        "confirm-accept",
                                        accept.to_string(),
                                        ButtonKind::Danger,
                                        true,
                                    )
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.confirm_accept(cx)),
                                    ),
                                ),
                        ),
                ),
        )
    }

    fn render_notice(&self) -> impl IntoElement {
        let (text, kind) = self
            .notice
            .as_ref()
            .map(|n| (n.text.clone(), n.kind))
            .unwrap_or((String::new(), OutputType::Info));
        let accent = match kind {
            OutputType::Info => theme::accent(),
            other => output_color(other),
        };
        div()
            .absolute()
            .bottom(px(40.))
            .right(px(16.))
            .max_w(px(460.))
            .px_4()
            .py_2p5()
            .rounded_lg()
            .border_1()
            .border_l_4()
            .border_color(accent)
            .bg(theme::surface())
            .shadow_lg()
            .child(text)
            .child(traffic::shield(&self.dot_plan))
    }
}

/// Full-window layer behind a popover; a click on it closes the popover.
fn backdrop(cx: &mut Context<Workspace>, dim: bool) -> Div {
    div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .when(dim, |d| d.bg(gpui::black().opacity(0.5)))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.switcher = None;
                this.confirm = None;
                cx.notify();
            }),
        )
}
