//! Recordings overlay: the cluster's recordings on top, the selected one's
//! report (or a comparison of two) below. Start, stop, mark a base, compare
//! and delete from the keyboard.

use chrono::{DateTime, Utc};
use crossterm::event::KeyCode;
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Cell, Clear, Paragraph, Row, Table, TableState},
    Frame,
};

use crate::recording::report::{
    self, fmt_bytes, fmt_change, fmt_cores, fmt_duration, fmt_value, Comparison, METRICS,
};
use crate::recording::{Recording, Report, Status};
use crate::ui::styles::Styles;
use crate::ui::theme::Theme;

/// What the app should do after a key
#[derive(Debug, Clone, PartialEq)]
pub enum RecordingsAction {
    None,
    Close,
    /// Load this recording's report
    Select(String),
    /// Start a recording with this name
    Start(Option<String>),
    Stop(String),
    Delete(String),
    Compare {
        base: String,
        other: String,
    },
}

pub struct RecordingsView {
    styles: Styles,
    /// Newest first
    items: Vec<Recording>,
    table: TableState,
    selected: Option<String>,
    report: Option<(String, Report)>,
    comparison: Option<Comparison>,
    base: Option<String>,
    scroll: u16,
    /// The name being typed for a new recording
    prompt: Option<String>,
    /// A recording waiting for `y` to be deleted
    confirm_delete: Option<String>,
    /// A start or stop in flight
    busy: bool,
    message: Option<(String, bool)>,
}

impl RecordingsView {
    pub fn with_theme(theme: Theme) -> Self {
        Self {
            styles: Styles::from_theme(theme),
            items: Vec::new(),
            table: TableState::default(),
            selected: None,
            report: None,
            comparison: None,
            base: None,
            scroll: 0,
            prompt: None,
            confirm_delete: None,
            busy: false,
            message: None,
        }
    }

    /// The cluster's recordings, oldest first (as the store lists them).
    /// Returns the selected one's id when its report needs (re)loading: it
    /// changed, it is still recording, or it has ended since.
    pub fn set_recordings(&mut self, mut list: Vec<Recording>) -> Option<String> {
        list.reverse();
        self.items = list;
        let before = self.selected.clone();
        if !self
            .selected
            .as_ref()
            .is_some_and(|id| self.items.iter().any(|r| &r.meta.id == id))
        {
            self.selected = self.items.first().map(|r| r.meta.id.clone());
        }
        if self
            .base
            .as_ref()
            .is_some_and(|id| !self.items.iter().any(|r| &r.meta.id == id))
        {
            self.base = None;
        }
        let selected = self.selected.clone()?;
        let status = self.selected_recording().map(|r| r.status());
        let live = status.is_some_and(|s| s.is_active());
        let loaded = self
            .report
            .as_ref()
            .is_some_and(|(id, r)| *id == selected && Some(r.status) == status);
        (before.as_ref() != Some(&selected) || live || !loaded).then_some(selected)
    }

    pub fn set_report(&mut self, id: &str, report: Report) {
        if self.selected.as_deref() == Some(id) {
            if self.report.as_ref().is_none_or(|(old, _)| old != id) {
                self.scroll = 0;
            }
            self.report = Some((id.to_string(), report));
        }
    }

    pub fn set_comparison(&mut self, comparison: Comparison) {
        self.comparison = Some(comparison);
        self.scroll = 0;
    }

    /// A line under the list; errors in red
    pub fn set_message(&mut self, message: impl Into<String>, error: bool) {
        self.message = Some((message.into(), error));
    }

    /// Select a recording, e.g. one just started
    pub fn select(&mut self, id: &str) {
        if self.selected.as_deref() != Some(id) {
            self.selected = Some(id.to_string());
            self.comparison = None;
            self.scroll = 0;
        }
    }

    pub fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
    }

    fn selected_recording(&self) -> Option<&Recording> {
        let id = self.selected.as_ref()?;
        self.items.iter().find(|r| &r.meta.id == id)
    }

    /// The footer's indicator: `● REC name m:ss` for a running recording
    pub fn badge(&self, now: DateTime<Utc>) -> Option<String> {
        rec_badge(&self.items, now)
    }

    /// Pasted text goes into the name being typed. Anywhere else each
    /// character would act as a key.
    pub fn paste(&mut self, text: &str) {
        if let Some(name) = &mut self.prompt {
            name.extend(text.chars().filter(|c| !c.is_control()));
        }
    }

    /// `toggle` is true for the key that opens the overlay, which closes it
    pub fn handle_key(&mut self, code: KeyCode, toggle: bool) -> RecordingsAction {
        if let Some(name) = &mut self.prompt {
            match code {
                KeyCode::Enter => {
                    let name = name.trim().to_string();
                    self.prompt = None;
                    return RecordingsAction::Start((!name.is_empty()).then_some(name));
                }
                KeyCode::Esc => self.prompt = None,
                KeyCode::Backspace => {
                    name.pop();
                }
                KeyCode::Char(c) => name.push(c),
                _ => {}
            }
            return RecordingsAction::None;
        }
        if let Some(id) = self.confirm_delete.take() {
            if code == KeyCode::Char('y') {
                return RecordingsAction::Delete(id);
            }
            return RecordingsAction::None;
        }
        if toggle {
            return RecordingsAction::Close;
        }
        match code {
            KeyCode::Esc if self.comparison.is_some() => {
                self.comparison = None;
                self.scroll = 0;
                RecordingsAction::None
            }
            KeyCode::Esc | KeyCode::Char('q') => RecordingsAction::Close,
            KeyCode::Up | KeyCode::Char('k') => self.select_by(-1),
            KeyCode::Down | KeyCode::Char('j') => self.select_by(1),
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_sub(10);
                RecordingsAction::None
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_add(10);
                RecordingsAction::None
            }
            KeyCode::Home => {
                self.scroll = 0;
                RecordingsAction::None
            }
            KeyCode::Char('s') if !self.busy => {
                let active: Vec<&Recording> = self
                    .items
                    .iter()
                    .filter(|r| r.status().is_active())
                    .collect();
                match self.selected_recording() {
                    Some(r) if r.status().is_active() => RecordingsAction::Stop(r.meta.id.clone()),
                    _ if active.len() == 1 => RecordingsAction::Stop(active[0].meta.id.clone()),
                    _ => {
                        self.prompt = Some(String::new());
                        RecordingsAction::None
                    }
                }
            }
            KeyCode::Char('m') => {
                if let Some(id) = self.selected.clone() {
                    if self.base.as_ref() == Some(&id) {
                        self.base = None;
                        self.set_message("Base cleared", false);
                    } else {
                        self.set_message(
                            format!("Base: {} (select another and press c)", id),
                            false,
                        );
                        self.base = Some(id);
                    }
                }
                RecordingsAction::None
            }
            KeyCode::Char('c') => match (&self.base, &self.selected) {
                (Some(base), Some(other)) if base != other => RecordingsAction::Compare {
                    base: base.clone(),
                    other: other.clone(),
                },
                (Some(_), _) => {
                    self.set_message("Select a recording other than the base", true);
                    RecordingsAction::None
                }
                (None, _) => {
                    self.set_message("Mark a base with m first", true);
                    RecordingsAction::None
                }
            },
            KeyCode::Char('D') => {
                match self.selected_recording() {
                    Some(r) if r.status().is_active() => {
                        self.set_message("Stop it before deleting it", true)
                    }
                    Some(r) => self.confirm_delete = Some(r.meta.id.clone()),
                    None => {}
                }
                RecordingsAction::None
            }
            _ => RecordingsAction::None,
        }
    }

    fn select_by(&mut self, delta: isize) -> RecordingsAction {
        let current = self
            .selected
            .as_ref()
            .and_then(|id| self.items.iter().position(|r| &r.meta.id == id))
            .unwrap_or(0);
        let next = current
            .saturating_add_signed(delta)
            .min(self.items.len().saturating_sub(1));
        match self.items.get(next) {
            Some(r) if Some(&r.meta.id) != self.selected.as_ref() => {
                self.selected = Some(r.meta.id.clone());
                self.comparison = None;
                self.scroll = 0;
                RecordingsAction::Select(r.meta.id.clone())
            }
            _ => RecordingsAction::None,
        }
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect) {
        frame.render_widget(Clear, area);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Double)
            .border_style(self.styles.border_focused)
            .title(" Recordings ")
            .title_bottom(
                Line::from(vec![
                    Span::styled(" s start/stop ", self.styles.muted_text),
                    Span::styled(" m mark base ", self.styles.muted_text),
                    Span::styled(" c compare ", self.styles.muted_text),
                    Span::styled(" D delete ", self.styles.muted_text),
                    Span::styled(" PgUp/PgDn scroll ", self.styles.muted_text),
                    Span::styled(" Esc close ", self.styles.muted_text),
                ])
                .right_aligned(),
            );
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let list_height = (self.items.len().max(1) as u16 + 1)
            .min(inner.height / 3)
            .max(3);
        let parts = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(list_height),
                Constraint::Length(1),
                Constraint::Min(3),
            ])
            .split(inner);
        self.render_list(frame, parts[0]);
        self.render_status_line(frame, parts[1]);
        let lines = match &self.comparison {
            Some(c) => self.comparison_lines(c),
            None => self.report_lines(),
        };
        let body = Rect {
            x: parts[2].x + 1,
            width: parts[2].width.saturating_sub(1),
            ..parts[2]
        };
        let max_scroll = (lines.len() as u16).saturating_sub(body.height);
        self.scroll = self.scroll.min(max_scroll);
        frame.render_widget(Paragraph::new(lines).scroll((self.scroll, 0)), body);
    }

    fn render_list(&mut self, frame: &mut Frame, area: Rect) {
        if self.items.is_empty() {
            frame.render_widget(
                Paragraph::new(Line::styled(
                    " No recordings yet. Press s to start one, or run `k3dev record start`.",
                    self.styles.muted_text,
                )),
                area,
            );
            return;
        }
        let header = Row::new(
            [
                "",
                "RECORDING",
                "STATUS",
                "STARTED",
                "DURATION",
                "CPU AVG",
                "MEM MAX",
            ]
            .map(|h| Cell::from(h).style(self.styles.muted_text)),
        );
        let rows: Vec<Row> = self
            .items
            .iter()
            .map(|r| {
                let status = r.status();
                let marker = if status.is_active() {
                    Span::styled("●", self.styles.error_text)
                } else if self.base.as_ref() == Some(&r.meta.id) {
                    Span::styled("◆", self.styles.warning_text)
                } else {
                    Span::raw(" ")
                };
                let status_style = match status {
                    Status::Recording | Status::Starting => self.styles.error_text,
                    Status::Done => self.styles.success_text,
                    Status::Failed | Status::Interrupted => self.styles.warning_text,
                };
                let started = r
                    .meta
                    .started_at
                    .unwrap_or(r.meta.created_at)
                    .with_timezone(&chrono::Local)
                    .format("%m-%d %H:%M:%S")
                    .to_string();
                let (duration, cpu, mem) = match &r.meta.summary {
                    Some(h) => (
                        fmt_duration(h.duration_secs),
                        fmt_cores(h.cpu_avg),
                        fmt_bytes(h.mem_max as f64),
                    ),
                    None => ("—".into(), "—".into(), "—".into()),
                };
                Row::new(vec![
                    Cell::from(marker),
                    Cell::from(r.meta.id.clone()),
                    Cell::from(Span::styled(status.as_str(), status_style)),
                    Cell::from(started),
                    Cell::from(duration),
                    Cell::from(cpu),
                    Cell::from(mem),
                ])
            })
            .collect();
        let index = self
            .selected
            .as_ref()
            .and_then(|id| self.items.iter().position(|r| &r.meta.id == id));
        self.table.select(index);
        let table = Table::new(
            rows,
            [
                Constraint::Length(1),
                Constraint::Length(34),
                Constraint::Length(11),
                Constraint::Length(14),
                Constraint::Length(9),
                Constraint::Length(8),
                Constraint::Length(9),
                Constraint::Min(0),
            ],
        )
        .header(header)
        .row_highlight_style(self.styles.selected.add_modifier(Modifier::BOLD));
        frame.render_stateful_widget(table, area, &mut self.table);
    }

    fn render_status_line(&self, frame: &mut Frame, area: Rect) {
        let line = if let Some(name) = &self.prompt {
            Line::from(vec![
                Span::styled(" Name: ", self.styles.info_text),
                Span::raw(format!("{}▏", name)),
                Span::styled("  Enter start · Esc cancel", self.styles.muted_text),
            ])
        } else if let Some(id) = &self.confirm_delete {
            Line::styled(format!(" Delete {}? y/n", id), self.styles.warning_text)
        } else if self.busy {
            Line::styled(" Working…", self.styles.warning_text)
        } else if let Some((text, error)) = &self.message {
            let style = if *error {
                self.styles.error_text
            } else {
                self.styles.success_text
            };
            Line::styled(format!(" {}", text), style)
        } else {
            Line::from("")
        };
        frame.render_widget(Paragraph::new(line), area);
    }

    fn report_lines(&self) -> Vec<Line<'static>> {
        let Some((_, report)) = self
            .report
            .as_ref()
            .filter(|(id, _)| self.selected.as_ref() == Some(id))
        else {
            return vec![Line::styled(" Loading…", self.styles.muted_text)];
        };
        report::render_report(report)
            .into_iter()
            .enumerate()
            .map(|(i, text)| {
                let style = if i == 0 {
                    Style::default().add_modifier(Modifier::BOLD)
                } else if text.starts_with("Note:") || text.starts_with("Error") {
                    self.styles.warning_text
                } else if text.contains(" CPU AVG ") {
                    self.styles.muted_text
                } else {
                    Style::default()
                };
                Line::styled(text, style)
            })
            .collect()
    }

    fn comparison_lines(&self, c: &Comparison) -> Vec<Line<'static>> {
        let side = |s: &report::Side| {
            format!(
                "{} ({}, {})",
                s.name.as_deref().unwrap_or(&s.id),
                s.id,
                fmt_duration(s.duration_secs)
            )
        };
        let mut lines = vec![
            Line::styled(
                format!("Base   {}", side(&c.base)),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Line::styled(
                format!("Other  {}", side(&c.other)),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Line::styled("Esc back to the report".to_string(), self.styles.muted_text),
            Line::from(""),
            Line::styled(
                format!("{:<34} {:>11} {:>11} {:>9}", "", "BASE", "OTHER", "CHANGE"),
                self.styles.muted_text,
            ),
        ];
        for row in [&c.cluster, &c.system]
            .into_iter()
            .chain(c.workloads.iter())
        {
            lines.push(Line::styled(
                row.key.clone(),
                Style::default().add_modifier(Modifier::BOLD),
            ));
            for (name, label, unit, _) in METRICS {
                let Some(d) = row.metrics.get(*name) else {
                    continue;
                };
                if !report::worth_showing(*unit, d) {
                    continue;
                }
                let value = |v: Option<f64>| v.map_or("—".to_string(), |v| fmt_value(*unit, v));
                let change_style = match d.change_pct {
                    Some(p) if p.abs() >= 1.0 && report::lower_is_better(name) => {
                        if p < 0.0 {
                            self.styles.success_text
                        } else {
                            self.styles.error_text
                        }
                    }
                    _ => Style::default(),
                };
                lines.push(Line::from(vec![
                    Span::raw(format!(
                        "  {:<32} {:>11} {:>11} ",
                        row.label(name, label),
                        value(d.base),
                        value(d.other)
                    )),
                    Span::styled(format!("{:>9}", fmt_change(d.change_pct)), change_style),
                ]));
            }
        }
        lines
    }
}

/// `● REC name m:ss` for the most recent running recording; `+N` when more
/// run
pub fn rec_badge(recordings: &[Recording], now: DateTime<Utc>) -> Option<String> {
    let active: Vec<&Recording> = recordings
        .iter()
        .filter(|r| r.status().is_active())
        .collect();
    let latest = active.iter().max_by_key(|r| r.meta.created_at)?;
    let secs = latest
        .meta
        .started_at
        .map_or(0, |t| (now - t).num_seconds().max(0));
    let elapsed = if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, secs % 3600 / 60, secs % 60)
    } else {
        format!("{}:{:02}", secs / 60, secs % 60)
    };
    let more = match active.len() {
        1 => String::new(),
        n => format!(" +{}", n - 1),
    };
    Some(format!("● REC {} {}{}", latest.label(), elapsed, more))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::store::tests::{meta, temp_root};

    fn recording(root: &std::path::Path, name: &str, status: Status) -> Recording {
        let mut m = meta(Some(name));
        m.status = status;
        if status.is_active() {
            m.pid = Some(std::process::id());
        }
        let rec = Recording::create_in(root, m).unwrap();
        if status.is_active() {
            // This test stands in for the recorder, lock held to the end
            std::mem::forget(rec.hold_lock().unwrap());
        }
        rec
    }

    fn view(root: &std::path::Path, list: &[(&str, Status)]) -> RecordingsView {
        let mut v = RecordingsView::with_theme(Theme::default());
        let recs = list
            .iter()
            .map(|(name, status)| recording(root, name, *status))
            .collect();
        v.set_recordings(recs);
        v
    }

    #[test]
    fn badge_shows_the_running_recording_and_its_time() {
        let root = temp_root("badge");
        let mut running = meta(Some("load"));
        running.status = Status::Recording;
        running.pid = Some(std::process::id());
        let now = Utc::now();
        running.started_at = Some(now - chrono::Duration::seconds(75));
        let running = Recording::create_in(&root, running).unwrap();
        let _lock = running.hold_lock().unwrap();
        let done = recording(&root, "old", Status::Done);
        assert_eq!(
            rec_badge(&[done.clone(), running.clone()], now).as_deref(),
            Some("● REC load 1:15")
        );
        assert_eq!(rec_badge(&[done], now), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn s_prompts_for_a_name_and_enter_starts() {
        let root = temp_root("prompt");
        let mut v = view(&root, &[("old", Status::Done)]);
        assert_eq!(
            v.handle_key(KeyCode::Char('s'), false),
            RecordingsAction::None
        );
        for c in "after".chars() {
            assert_eq!(
                v.handle_key(KeyCode::Char(c), false),
                RecordingsAction::None
            );
        }
        // Keys that mean something else type into the prompt
        v.handle_key(KeyCode::Char('q'), true);
        v.handle_key(KeyCode::Backspace, false);
        assert_eq!(
            v.handle_key(KeyCode::Enter, false),
            RecordingsAction::Start(Some("after".into()))
        );
        // An empty name starts an unnamed recording
        v.handle_key(KeyCode::Char('s'), false);
        assert_eq!(
            v.handle_key(KeyCode::Enter, false),
            RecordingsAction::Start(None)
        );
        // Esc cancels the prompt, not the overlay
        v.handle_key(KeyCode::Char('s'), false);
        assert_eq!(v.handle_key(KeyCode::Esc, false), RecordingsAction::None);
        assert_eq!(v.handle_key(KeyCode::Esc, false), RecordingsAction::Close);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_recording_that_ended_is_loaded_once_more() {
        let root = temp_root("ended");
        let mut v = view(&root, &[("load", Status::Done)]);
        let rec = v.items[0].clone();
        let mut live = rec.meta.clone();
        live.status = Status::Recording;
        v.set_report(&rec.meta.id, report::build(&live, &[]));
        assert_eq!(
            v.set_recordings(vec![rec.clone()]),
            Some(rec.meta.id.clone())
        );
        v.set_report(&rec.meta.id, report::build(&rec.meta, &[]));
        assert_eq!(v.set_recordings(vec![rec]), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pasting_types_into_the_name_and_nowhere_else() {
        let root = temp_root("paste");
        let mut v = view(&root, &[("load", Status::Recording)]);
        v.paste("cache-test\n");
        assert!(v.prompt.is_none() && !v.busy);
        v.prompt = Some("v2 ".to_string());
        v.paste("cache-test\n");
        assert_eq!(v.prompt.as_deref(), Some("v2 cache-test"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn s_stops_the_running_recording() {
        let root = temp_root("stop");
        let mut v = view(&root, &[("old", Status::Done), ("live", Status::Recording)]);
        let live = v.items[0].meta.id.clone();
        // The running one is newest, so selected first; select the other
        v.handle_key(KeyCode::Char('j'), false);
        assert_eq!(
            v.handle_key(KeyCode::Char('s'), false),
            RecordingsAction::Stop(live)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn navigation_selects_and_asks_for_the_report() {
        let root = temp_root("nav");
        let mut v = view(&root, &[("a", Status::Done), ("b", Status::Done)]);
        let (b, a) = (v.items[0].meta.id.clone(), v.items[1].meta.id.clone());
        assert_eq!(
            v.handle_key(KeyCode::Char('j'), false),
            RecordingsAction::Select(a.clone())
        );
        // At the end it stays put
        assert_eq!(v.handle_key(KeyCode::Down, false), RecordingsAction::None);
        assert_eq!(
            v.handle_key(KeyCode::Up, false),
            RecordingsAction::Select(b)
        );
        assert_eq!(
            v.handle_key(KeyCode::Char('R'), true),
            RecordingsAction::Close
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_started_recording_can_be_selected() {
        let root = temp_root("pick-new");
        let mut v = view(&root, &[("old", Status::Done)]);
        let old = v.items[0].meta.id.clone();
        let live = recording(&root, "live", Status::Recording);
        // A listing alone keeps the selection
        let list = vec![v.items[0].clone(), live.clone()];
        v.set_recordings(list.clone());
        assert_eq!(v.selected.as_deref(), Some(old.as_str()));
        v.select(&live.meta.id);
        assert_eq!(v.set_recordings(list), Some(live.meta.id.clone()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn compare_needs_a_marked_base() {
        let root = temp_root("compare");
        let mut v = view(&root, &[("before", Status::Done), ("after", Status::Done)]);
        let (after, before) = (v.items[0].meta.id.clone(), v.items[1].meta.id.clone());
        assert_eq!(
            v.handle_key(KeyCode::Char('c'), false),
            RecordingsAction::None
        );
        assert!(v.message.as_ref().is_some_and(|(_, error)| *error));
        v.handle_key(KeyCode::Char('j'), false);
        v.handle_key(KeyCode::Char('m'), false);
        assert_eq!(v.base.as_deref(), Some(before.as_str()));
        v.handle_key(KeyCode::Char('k'), false);
        assert_eq!(
            v.handle_key(KeyCode::Char('c'), false),
            RecordingsAction::Compare {
                base: before,
                other: after
            }
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn delete_asks_first_and_refuses_a_running_one() {
        let root = temp_root("del");
        let mut v = view(&root, &[("old", Status::Done), ("live", Status::Recording)]);
        let old = v.items[1].meta.id.clone();
        assert_eq!(
            v.handle_key(KeyCode::Char('D'), false),
            RecordingsAction::None
        );
        assert!(v.confirm_delete.is_none());
        v.handle_key(KeyCode::Char('j'), false);
        assert_eq!(
            v.handle_key(KeyCode::Char('D'), false),
            RecordingsAction::None
        );
        assert_eq!(
            v.handle_key(KeyCode::Char('n'), false),
            RecordingsAction::None
        );
        v.handle_key(KeyCode::Char('D'), false);
        assert_eq!(
            v.handle_key(KeyCode::Char('y'), false),
            RecordingsAction::Delete(old)
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
