//! The custom commands from the config's `commands:` tree, and the dialog
//! that asks for a command's `@input` values.

use std::collections::HashSet;

use gpui::{div, prelude::*, px, AnyElement, Context, Div, FontWeight, SharedString};

use crate::config::{get_exec_placeholders, CommandEntry, ExecConfig, ExecutionTarget};
use crate::ui::components::FieldKind;

use crate::desktop::app::Workspace;

use super::panels::view_toolbar;
use super::theme;
use super::widgets::{button, empty_state, ButtonKind};

/// Indent per nesting level of a submenu
const LEVEL_INDENT: f32 = 16.;

/// Runnable commands not hidden by a `visible:` gate (their own or a parent's).
pub fn visible_count(
    entries: &[CommandEntry],
    path: &[usize],
    hidden: &HashSet<Vec<usize>>,
) -> usize {
    entries
        .iter()
        .enumerate()
        .map(|(ix, entry)| {
            let mut entry_path = path.to_vec();
            entry_path.push(ix);
            if hidden.contains(&entry_path) {
                return 0;
            }
            usize::from(entry.exec.is_some()) + visible_count(&entry.commands, &entry_path, hidden)
        })
        .sum()
}

/// Where a command runs, in a few words.
fn target_label(exec: &ExecConfig) -> String {
    match &exec.target {
        ExecutionTarget::Host => "host".to_string(),
        ExecutionTarget::Docker { container } => format!("docker · {}", container),
        ExecutionTarget::Kubernetes {
            namespace,
            selector,
            pod_name,
            ..
        } => {
            let pod = if pod_name.is_empty() {
                selector
            } else {
                pod_name
            };
            if namespace.is_empty() {
                format!("pod · {}", pod)
            } else {
                format!("pod · {}/{}", namespace, pod)
            }
        }
    }
}

impl Workspace {
    pub(super) fn render_commands(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let total: usize = self
            .commands
            .iter()
            .enumerate()
            .map(|(ix, g)| visible_count(&g.commands, &[ix], &self.hidden_commands))
            .sum();
        let toolbar = view_toolbar("Commands").child(
            div()
                .text_xs()
                .text_color(theme::text_faint())
                .child(format!("{} commands", total)),
        );

        let mono = theme::mono(cx);
        let idle = self.op.is_none();
        let mut cards = Vec::new();
        let mut row_id = 0;
        for (group_ix, group) in self.commands.iter().enumerate() {
            let mut rows = Vec::new();
            self.command_rows(
                &group.commands,
                &[group_ix],
                0,
                idle,
                &mono,
                &mut row_id,
                &mut rows,
                cx,
            );
            if rows.is_empty() {
                continue;
            }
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
                            .child(group.name.clone()),
                    )
                    .children(rows),
            );
        }

        let list: AnyElement = if self.commands.is_empty() {
            empty_state(
                "No custom commands",
                "Add a `commands:` section to your k3dev.yml to run host, docker and pod \
                 commands from here.",
            )
            .into_any_element()
        } else if cards.is_empty() {
            empty_state(
                "No commands available right now",
                "Commands with a `visible:` check appear once it passes.",
            )
            .into_any_element()
        } else {
            div()
                .id("commands-list")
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
            .child(list)
            .into_any_element()
    }

    /// One row per entry of `entries`, recursing into submenus; hidden
    /// entries are left out together with everything under them.
    #[allow(clippy::too_many_arguments)]
    fn command_rows(
        &self,
        entries: &[CommandEntry],
        path: &[usize],
        depth: usize,
        idle: bool,
        mono: &SharedString,
        row_id: &mut usize,
        rows: &mut Vec<Div>,
        cx: &mut Context<Self>,
    ) {
        for (ix, entry) in entries.iter().enumerate() {
            let mut entry_path = path.to_vec();
            entry_path.push(ix);
            if self.hidden_commands.contains(&entry_path) {
                continue;
            }
            let indent = px(12. + LEVEL_INDENT * depth as f32);
            let text = div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .child(div().truncate().child(entry.name.clone()))
                .when_some(entry.description.clone(), |d, desc| {
                    d.child(
                        div()
                            .text_xs()
                            .text_color(theme::text_muted())
                            .truncate()
                            .child(desc),
                    )
                });

            match &entry.exec {
                Some(exec) => {
                    *row_id += 1;
                    let asks = !get_exec_placeholders(exec).is_empty();
                    let run_path = entry_path.clone();
                    rows.push(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .pl(indent)
                            .pr_3()
                            .py_1p5()
                            .border_t_1()
                            .border_color(theme::border())
                            .child(text)
                            .child(
                                div()
                                    .flex_none()
                                    .max_w(px(320.))
                                    .truncate()
                                    .font_family(mono.clone())
                                    .text_size(px(12.))
                                    .text_color(theme::text_faint())
                                    .child(target_label(exec)),
                            )
                            .child(
                                button(
                                    ("command-run", *row_id),
                                    if asks { "Run…" } else { "Run" },
                                    ButtonKind::Secondary,
                                    idle,
                                )
                                .when(idle, |b| {
                                    b.on_click(cx.listener(move |this, _, window, cx| {
                                        this.run_command(&run_path, window, cx)
                                    }))
                                }),
                            ),
                    );
                }
                // A submenu: its name as a label above its entries
                None if !entry.commands.is_empty() => rows.push(
                    div()
                        .flex()
                        .pl(indent)
                        .pr_3()
                        .py_1p5()
                        .border_t_1()
                        .border_color(theme::border())
                        .text_color(theme::text_muted())
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(text),
                ),
                None => {}
            }

            self.command_rows(
                &entry.commands,
                &entry_path,
                depth + 1,
                idle,
                mono,
                row_id,
                rows,
                cx,
            );
        }
    }

    pub(super) fn render_input(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(input) = self.input.as_ref() else {
            return div().into_any_element();
        };
        let form = &input.form;
        let focused = form.focused_index();
        let mono = theme::mono(cx);
        let target = input
            .command
            .exec
            .as_ref()
            .map(target_label)
            .unwrap_or_default();

        let fields = form.fields().iter().enumerate().map(|(field_ix, field)| {
            let is_focused = focused == Some(field_ix);
            let body: AnyElement = match &field.kind {
                FieldKind::Text {
                    value,
                    cursor_position,
                } => {
                    let split = value
                        .char_indices()
                        .nth(*cursor_position)
                        .map(|(i, _)| i)
                        .unwrap_or(value.len());
                    let (before, after) = value.split_at(split);
                    div()
                        .id(("input-text", field_ix))
                        .flex()
                        .items_center()
                        .h(px(30.))
                        .px_2()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .rounded_md()
                        .border_1()
                        .border_color(if is_focused {
                            theme::accent()
                        } else {
                            theme::border()
                        })
                        .bg(theme::bg())
                        .cursor_text()
                        .font_family(mono.clone())
                        .text_size(px(12.))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(input) = &mut this.input {
                                input.form.focus_field(field_ix);
                                window.focus(&input.focus);
                            }
                            cx.notify();
                        }))
                        .child(before.to_string())
                        .when(is_focused, |d| {
                            d.child(div().flex_none().w(px(1.5)).h(px(16.)).bg(theme::accent()))
                        })
                        .child(after.to_string())
                        .into_any_element()
                }
                FieldKind::Select { options, selected } => {
                    let picked: Vec<bool> = (0..options.len()).map(|i| i == *selected).collect();
                    option_list(field_ix, options, &picked, None, true, cx)
                }
                FieldKind::MultiSelect {
                    options,
                    checked,
                    cursor,
                } => {
                    let cursor = is_focused.then_some(*cursor);
                    option_list(field_ix, options, checked, cursor, false, cx)
                }
            };

            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .text_color(if is_focused {
                            theme::text()
                        } else {
                            theme::text_muted()
                        })
                        .child(field.prompt.clone())
                        .when(field.required, |d| {
                            d.child(div().text_color(theme::red()).child("*"))
                        }),
                )
                .child(body)
                .when_some(field.error.clone(), |d, error| {
                    d.child(div().text_xs().text_color(theme::red()).child(error))
                })
        });
        let fields: Vec<_> = fields.collect();
        let submit_focused = form.is_submit_focused();

        div()
            .id("command-input")
            .occlude()
            .absolute()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(gpui::black().opacity(0.5))
            .child(
                div()
                    .id("command-input-dialog")
                    .track_focus(&input.focus)
                    .on_key_down(cx.listener(Self::on_input_key))
                    .w(px(480.))
                    .max_h(px(600.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .p_5()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme::border())
                    .bg(theme::surface())
                    .shadow_lg()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(form.title().to_string()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_family(mono.clone())
                                    .text_color(theme::text_faint())
                                    .child(target),
                            ),
                    )
                    .children(fields)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .pt_1()
                            .child(
                                div()
                                    .flex_1()
                                    .text_xs()
                                    .text_color(theme::text_faint())
                                    .child("Tab next field · Enter run · Esc cancel"),
                            )
                            .child(
                                button("input-cancel", "Cancel", ButtonKind::Secondary, true)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_input(window, cx)
                                    })),
                            )
                            .child(
                                button("input-run", "Run", ButtonKind::Primary, true)
                                    .when(submit_focused, |b| b.border_color(theme::text()))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_input(window, cx)
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }
}

/// The options of a select (`radio`) or multi-select field; a click picks
/// or toggles one.
fn option_list(
    field_ix: usize,
    options: &[String],
    picked: &[bool],
    cursor: Option<usize>,
    radio: bool,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let rows = options.iter().enumerate().map(|(option_ix, option)| {
        let on = picked.get(option_ix).copied().unwrap_or(false);
        let mark = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(px(14.))
            .border_1()
            .border_color(if on {
                theme::accent()
            } else {
                theme::text_faint()
            })
            .when(radio, |d| d.rounded_full())
            .when(!radio, |d| d.rounded_sm())
            .when(on, |d| {
                d.child(
                    div()
                        .size(px(8.))
                        .bg(theme::accent())
                        .when(radio, |d| d.rounded_full())
                        .when(!radio, |d| d.rounded_sm()),
                )
            });
        div()
            .id(("input-option", field_ix * 1000 + option_ix))
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .when(cursor == Some(option_ix), |d| d.bg(theme::selected()))
            .hover(|s| s.bg(theme::surface_hover()))
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some(input) = &mut this.input {
                    input.form.choose_option(field_ix, option_ix);
                    window.focus(&input.focus);
                }
                cx.notify();
            }))
            .child(mark)
            .child(option.clone())
    });
    div()
        .flex()
        .flex_col()
        .gap_0p5()
        .children(rows)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, runnable: bool, children: Vec<CommandEntry>) -> CommandEntry {
        CommandEntry {
            name: name.to_string(),
            description: None,
            exec: runnable.then(|| ExecConfig {
                target: ExecutionTarget::Host,
                workdir: String::new(),
                cmd: "true".to_string(),
                input: Default::default(),
            }),
            commands: children,
            visible: None,
        }
    }

    #[test]
    fn a_hidden_entry_hides_everything_under_it() {
        // group 0: [a, sub[b, c]]
        let entries = vec![
            entry("a", true, vec![]),
            entry(
                "sub",
                false,
                vec![entry("b", true, vec![]), entry("c", true, vec![])],
            ),
        ];
        let mut hidden = HashSet::new();
        assert_eq!(visible_count(&entries, &[0], &hidden), 3);

        hidden.insert(vec![0, 1, 0]);
        assert_eq!(visible_count(&entries, &[0], &hidden), 2);

        hidden.insert(vec![0, 1]);
        assert_eq!(visible_count(&entries, &[0], &hidden), 1);
    }

    #[test]
    fn target_labels_name_where_a_command_runs() {
        let mut exec = entry("x", true, vec![]).exec.unwrap();
        assert_eq!(target_label(&exec), "host");
        exec.target = ExecutionTarget::Kubernetes {
            namespace: "web".into(),
            selector: "app=shop".into(),
            pod_name: String::new(),
            container: String::new(),
        };
        assert_eq!(target_label(&exec), "pod · web/app=shop");
    }
}
