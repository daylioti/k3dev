//! Event handling for keyboard and mouse input
//!
//! This module contains all event handling logic for the App.

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

use crate::cluster::ClusterStatus;
use crate::config::RefreshTask;
use crate::keybindings::KeyAction;
use crate::ui::components::DetailTab;

use super::{App, AppMode, FocusArea};

impl App {
    pub(super) fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        // Use keybinding resolver to determine action
        let action = self.keybinding_resolver.resolve(code, modifiers);

        // Handle Quit action first - should always work regardless of mode
        if matches!(action, KeyAction::Quit) && self.mode == AppMode::Normal {
            self.should_quit = true;
            return;
        }

        // Handle shell mode — must be before Cancel so Ctrl+C goes to shell
        if self.mode == AppMode::Shell {
            // Esc or Ctrl+] exits shell mode
            if code == KeyCode::Esc
                || (code == KeyCode::Char(']') && modifiers.contains(KeyModifiers::CONTROL))
            {
                self.mode = AppMode::Normal;
                self.pod_detail_panel.set_shell_interactive(false);
                return;
            }
            // Forward all other keys to shell stdin
            if let Some(session) = &self.shell_session {
                if let Some(bytes) =
                    crate::ui::components::shell_view::key_to_bytes(code, modifiers)
                {
                    session.write(&bytes);
                }
            }
            return;
        }

        // Handle Cancel action (Ctrl+C) - cancels execution or quits
        if matches!(action, KeyAction::Cancel) {
            if let Some(token) = self.cancel_token.take() {
                token.cancel();
                self.output.add_warning("Cancelling...");
                self.is_executing = false;
            } else {
                self.should_quit = true;
            }
            return;
        }

        // Handle input mode separately (modal - doesn't use resolver)
        if self.mode == AppMode::Input {
            self.handle_input_key(code, modifiers);
            return;
        }

        // Handle help mode (modal)
        if self.mode == AppMode::Help {
            let visible_height = self
                .current_layout
                .as_ref()
                .map(|l| (l.pod_stats.height as usize).saturating_sub(4))
                .unwrap_or(20);

            match code {
                KeyCode::Char('?') | KeyCode::Esc | KeyCode::Char('q') => {
                    self.mode = AppMode::Normal;
                    self.help_overlay.reset_scroll();
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.help_overlay.scroll_up();
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.help_overlay.scroll_down();
                }
                KeyCode::PageUp => {
                    self.help_overlay.page_up(visible_height);
                }
                KeyCode::PageDown => {
                    self.help_overlay.page_down(visible_height);
                }
                KeyCode::Home => {
                    self.help_overlay.reset_scroll();
                }
                _ => {}
            }
            return;
        }

        // Handle output popup mode (modal)
        if self.mode == AppMode::OutputPopup {
            // A child is waiting on its tty: keys are input, not popup controls
            if let Some(input) = &self.tty_input {
                match code {
                    KeyCode::Esc => self.mode = AppMode::Normal,
                    KeyCode::Up | KeyCode::PageUp => self.output_popup.scroll_up(),
                    KeyCode::Down | KeyCode::PageDown => self.output_popup.scroll_down(20),
                    _ => {
                        if let Some(bytes) =
                            crate::ui::components::shell_view::key_to_bytes(code, modifiers)
                        {
                            let _ = input.try_send(bytes);
                        }
                    }
                }
                return;
            }
            match code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                    self.mode = AppMode::Normal;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.output_popup.scroll_up();
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    // Get visible lines for scroll calculation
                    let visible = self
                        .current_layout
                        .as_ref()
                        .map(|_| 20) // approximate visible lines
                        .unwrap_or(20);
                    self.output_popup.scroll_down(visible);
                }
                _ => {}
            }
            return;
        }

        // Handle command palette mode (modal)
        if self.mode == AppMode::CommandPalette {
            match code {
                KeyCode::Esc => {
                    self.mode = AppMode::Normal;
                    self.command_palette.reset();
                }
                KeyCode::Enter => {
                    if let Some(cmd) = self.command_palette.selected_command() {
                        let cmd_id = cmd.id.clone();
                        // Record execution for recent commands before resetting
                        self.command_palette.record_execution(&cmd_id);
                        self.mode = AppMode::Normal;
                        self.command_palette.reset();
                        self.execute_palette_command(cmd_id);
                    }
                }
                KeyCode::Up => self.command_palette.move_up(),
                KeyCode::Down => self.command_palette.move_down(),
                KeyCode::Backspace => self.command_palette.handle_backspace(),
                KeyCode::Char('j') if modifiers.contains(KeyModifiers::CONTROL) => {
                    self.command_palette.move_down();
                }
                KeyCode::Char('k') if modifiers.contains(KeyModifiers::CONTROL) => {
                    self.command_palette.move_up();
                }
                KeyCode::Char('n') if modifiers.contains(KeyModifiers::CONTROL) => {
                    self.command_palette.move_down();
                }
                KeyCode::Char('p') if modifiers.contains(KeyModifiers::CONTROL) => {
                    self.command_palette.move_up();
                }
                KeyCode::Char(c) => self.command_palette.handle_char(c),
                _ => {}
            }
            return;
        }

        // Handle cluster switcher mode (modal)
        if self.mode == AppMode::ClusterSwitch {
            match code {
                KeyCode::Esc => self.close_cluster_switcher(),
                KeyCode::Enter => self.confirm_cluster_switch(),
                KeyCode::Up => self.cluster_switcher.move_up(),
                KeyCode::Down => self.cluster_switcher.move_down(),
                KeyCode::Backspace => self.cluster_switcher.handle_backspace(),
                KeyCode::Char('j') if modifiers.contains(KeyModifiers::CONTROL) => {
                    self.cluster_switcher.move_down();
                }
                KeyCode::Char('k') if modifiers.contains(KeyModifiers::CONTROL) => {
                    self.cluster_switcher.move_up();
                }
                KeyCode::Char('n') if modifiers.contains(KeyModifiers::CONTROL) => {
                    self.cluster_switcher.move_down();
                }
                KeyCode::Char('p') if modifiers.contains(KeyModifiers::CONTROL) => {
                    self.cluster_switcher.move_up();
                }
                KeyCode::Char(c) => self.cluster_switcher.handle_char(c),
                _ => {}
            }
            return;
        }

        // Handle confirm destroy mode (modal)
        if self.mode == AppMode::ConfirmDestroy {
            match code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.confirm_destroy();
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.cancel_destroy();
                }
                _ => {}
            }
            return;
        }

        // Handle diagnostics overlay mode (modal)
        if self.mode == AppMode::Diagnostics {
            match code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.mode = AppMode::Normal;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.diagnostics_overlay.scroll_up();
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.diagnostics_overlay.scroll_down();
                }
                KeyCode::Char('r') if self.diagnostics_overlay.is_finished() => {
                    self.run_diagnostics();
                }
                _ => {}
            }
            return;
        }

        // Handle service map overlay mode (modal)
        if self.mode == AppMode::ServiceMap {
            match code {
                KeyCode::Esc | KeyCode::Char('q') => self.close_service_map(),
                KeyCode::Up | KeyCode::Char('k') => self.service_map.select_prev(),
                KeyCode::Down | KeyCode::Char('j') => self.service_map.select_next(),
                KeyCode::Char('n') => self.service_map.toggle_host(),
                _ if action == KeyAction::ServiceMap => self.close_service_map(),
                _ => {}
            }
            return;
        }

        // Handle recordings overlay mode (modal)
        if self.mode == AppMode::Recordings {
            let action = self
                .recordings
                .handle_key(code, action == KeyAction::Recordings);
            self.apply_recordings_action(action);
            return;
        }

        // Don't handle other keys while executing
        if self.is_executing {
            return;
        }

        // Handle menu search mode
        if self.menu.is_search_mode() && self.focus == FocusArea::Content {
            match code {
                KeyCode::Esc => {
                    self.menu.exit_search_mode();
                    self.update_pod_highlights();
                }
                KeyCode::Enter => {
                    // Execute selected item and exit search mode
                    self.menu.exit_search_mode();
                    self.handle_enter();
                }
                KeyCode::Up | KeyCode::Char('k') if modifiers.contains(KeyModifiers::CONTROL) => {
                    self.menu.move_up();
                    self.update_pod_highlights();
                }
                KeyCode::Down | KeyCode::Char('j') if modifiers.contains(KeyModifiers::CONTROL) => {
                    self.menu.move_down();
                    self.update_pod_highlights();
                }
                KeyCode::Up => {
                    self.menu.move_up();
                    self.update_pod_highlights();
                }
                KeyCode::Down => {
                    self.menu.move_down();
                    self.update_pod_highlights();
                }
                KeyCode::Backspace => {
                    self.menu.search_handle_backspace();
                    // Exit search mode if query becomes empty
                    if self.menu.search_query().is_empty() {
                        self.menu.exit_search_mode();
                    }
                    self.update_pod_highlights();
                }
                KeyCode::Char(c) => {
                    self.menu.search_handle_char(c);
                    self.update_pod_highlights();
                }
                _ => {}
            }
            return;
        }

        // Skip panel-specific shortcuts when cluster is stopped
        if self.is_cluster_stopped() {
            // In stopped screen, only handle keybinding actions (up/down/enter/help/etc.)
            match action {
                KeyAction::Quit => {
                    self.should_quit = true;
                }
                KeyAction::Help => {
                    self.mode = AppMode::Help;
                }
                KeyAction::CommandPalette => {
                    self.command_palette.reset();
                    self.mode = AppMode::CommandPalette;
                }
                KeyAction::SwitchCluster => {
                    self.open_cluster_switcher();
                }
                // Past recordings read and compare without a cluster
                KeyAction::Recordings => {
                    self.open_recordings();
                }
                KeyAction::MoveUp => {
                    self.handle_up();
                }
                KeyAction::MoveDown => {
                    self.handle_down();
                }
                KeyAction::Execute => {
                    self.handle_enter();
                }
                KeyAction::Refresh => {
                    self.spawn_status_check();
                }
                _ => {}
            }
            return;
        }

        // Handle panel resize shortcuts (+/- keys)
        if let KeyCode::Char(c) = code {
            match c {
                '+' | '=' => {
                    // Increase menu width (clamp to reasonable range)
                    self.menu_width_offset = (self.menu_width_offset + 2).min(40);
                    return;
                }
                '-' | '_' => {
                    // Decrease menu width (clamp to reasonable range)
                    self.menu_width_offset = (self.menu_width_offset - 2).max(-20);
                    return;
                }
                _ => {}
            }
        }

        // Handle quick focus keys (1/2/3) - only if not building a count prefix
        if let KeyCode::Char(c) = code {
            if self.pending_count.is_empty() {
                match c {
                    '1' => {
                        self.focus = FocusArea::Content;
                        self.update_pod_highlights();
                        return;
                    }
                    '2' => {
                        self.focus = FocusArea::PodStats;
                        self.ensure_detail_panel_synced();
                        self.update_pod_highlights();
                        return;
                    }
                    '3' => {
                        self.focus = FocusArea::ActionBar;
                        self.update_pod_highlights();
                        return;
                    }
                    _ => {}
                }
            }
        }

        // Handle digit keys for vim-style count prefix (4-9, 0)
        // 1-3 are handled above as quick focus when not in count mode
        if let KeyCode::Char(c) = code {
            if c.is_ascii_digit() {
                // If we already have digits, allow any digit
                // Otherwise, only allow 4-9, 0 (1-3 are quick focus)
                if !self.pending_count.is_empty() || !matches!(c, '1' | '2' | '3') {
                    self.pending_count.push(c);
                    return;
                }
            }
        }

        // Get the movement count (default to 1)
        let count = self.pending_count.parse::<usize>().unwrap_or(1).max(1);
        self.pending_count.clear();

        // Handle pod detail panel shortcuts when PodStats is focused
        if self.focus == FocusArea::PodStats {
            // Capture-tab–specific actions take priority over the
            // open-tab keys when the Capture tab is the active one.
            if self.pod_detail_panel.is_open()
                && self.pod_detail_panel.active_tab() == DetailTab::Capture
            {
                if let KeyCode::Char(c) = code {
                    match c {
                        's' => {
                            self.start_pod_capture();
                            return;
                        }
                        'x' => {
                            self.stop_pod_capture();
                            return;
                        }
                        'o' => {
                            self.open_capture_in_wireshark();
                            return;
                        }
                        _ => {}
                    }
                }
            }

            if let KeyCode::Char(c) = code {
                match c {
                    'l' | 'd' | 't' | 'v' | 'e' | 'c' => {
                        let tab = match c {
                            'l' => DetailTab::Logs,
                            'd' => DetailTab::Describe,
                            't' => DetailTab::Timeline,
                            'v' => DetailTab::Volumes,
                            'e' => DetailTab::Shell,
                            _ => DetailTab::Capture,
                        };
                        self.open_or_switch_detail_tab(tab);
                        return;
                    }
                    _ => {}
                }
            }
            // Detail panel open: PageUp/PageDown scroll
            if self.pod_detail_panel.is_open() {
                match code {
                    KeyCode::PageUp => {
                        self.pod_detail_panel.scroll_up();
                        return;
                    }
                    KeyCode::PageDown => {
                        let h = self.detail_visible_height();
                        self.pod_detail_panel.scroll_down(h);
                        return;
                    }
                    _ => {}
                }
            }
            // Enter shell mode when Shell tab is active with connected session
            if self.pod_detail_panel.is_open()
                && self.pod_detail_panel.active_tab() == DetailTab::Shell
                && self.shell_session.is_some()
                && code == KeyCode::Enter
            {
                self.mode = AppMode::Shell;
                self.pod_detail_panel.set_shell_interactive(true);
                return;
            }
        }

        // Handle actions via keybinding resolver
        match action {
            KeyAction::Quit => {
                self.should_quit = true;
            }
            KeyAction::Help => {
                self.mode = AppMode::Help;
            }
            KeyAction::Refresh => {
                self.spawn_status_check();
                self.spawn_ingress_refresh();
                self.spawn_missing_hosts_check();
                self.spawn_port_forwards_check();
                // Reset scheduler timers for tasks we just triggered
                self.scheduler
                    .mark_run_multiple(&[RefreshTask::IngressRefresh, RefreshTask::HostsCheck]);
            }
            KeyAction::CommandPalette => {
                self.command_palette.reset();
                self.mode = AppMode::CommandPalette;
            }
            KeyAction::UpdateHosts => {
                self.trigger_manual_hosts_update();
            }
            KeyAction::SwitchCluster => {
                self.open_cluster_switcher();
            }
            KeyAction::ServiceMap => {
                self.open_service_map();
            }
            KeyAction::Recordings => {
                self.open_recordings();
            }
            KeyAction::MoveUp => {
                for _ in 0..count {
                    self.handle_up();
                }
            }
            KeyAction::MoveDown => {
                for _ in 0..count {
                    self.handle_down();
                }
            }
            KeyAction::MoveLeft => {
                self.handle_left();
            }
            KeyAction::MoveRight => {
                self.handle_right();
            }
            KeyAction::ToggleFocus => {
                self.cycle_focus();
            }
            KeyAction::Execute => {
                self.handle_enter();
            }
            KeyAction::CustomCommand(path) => {
                self.execute_custom_command(&path);
            }
            KeyAction::Cancel | KeyAction::None => {}
        }

        // Handle '/' to enter search mode in menu (after action handling to avoid conflicts)
        if let KeyCode::Char('/') = code {
            if self.focus == FocusArea::Content {
                self.menu.enter_search_mode();
            }
        }
    }

    pub(super) fn handle_mouse(&mut self, mouse: MouseEvent) {
        // Only handle clicks in normal mode
        if self.mode != AppMode::Normal || self.is_executing {
            return;
        }

        let layout = match &self.current_layout {
            Some(l) => l.clone(),
            None => return,
        };

        // Only handle left mouse button down
        if !matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
            return;
        }

        let (x, y) = (mouse.column, mouse.row);

        // Check if click is in action bar
        if y >= layout.action_bar.y && y < layout.action_bar.y + layout.action_bar.height {
            let bar_x = x.saturating_sub(layout.action_bar.x) as usize;
            if self.action_bar.badge_hit(bar_x) {
                self.open_cluster_switcher();
                return;
            }
            self.focus = FocusArea::ActionBar;
            if let Some(action_index) = self.action_bar.get_action_at_x(bar_x) {
                self.action_bar.select_index(action_index);
                if let Some(action) = self.action_bar.selected_action() {
                    self.execute_cluster_action(action);
                }
            }
        }
        // Check if click is in menu
        else if x >= layout.menu.x
            && x < layout.menu.x + layout.menu.width
            && y >= layout.menu.y
            && y < layout.menu.y + layout.menu.height
        {
            self.focus = FocusArea::Content;
            let menu_y = (y - layout.menu.y).saturating_sub(1) as usize;
            if self.menu.select_at_row(menu_y) {
                if let Some(item) = self.menu.selected_item() {
                    if item.has_children {
                        self.menu.toggle();
                    } else if item.is_command {
                        let path = item.item_path.clone();
                        if let Some(cmd) = self.menu.command_at_path(&path).cloned() {
                            self.execute_command(cmd);
                        }
                    }
                }
            }
        }
    }

    /// Bracketed paste: deliver the text where typing would go.
    pub(super) fn handle_paste(&mut self, text: String) {
        match self.mode {
            AppMode::Shell => {
                if let Some(session) = &self.shell_session {
                    session.write(text.as_bytes());
                }
            }
            AppMode::OutputPopup => {
                if let Some(input) = &self.tty_input {
                    let _ = input.try_send(text.into_bytes());
                }
            }
            // Pasting into the menu would fire a keybinding per character
            AppMode::Normal => {}
            AppMode::Recordings => self.recordings.paste(&text),
            _ => {
                for c in text.chars() {
                    let code = match c {
                        '\n' | '\r' => KeyCode::Enter,
                        '\t' => KeyCode::Tab,
                        c => KeyCode::Char(c),
                    };
                    self.handle_key(code, KeyModifiers::NONE);
                }
            }
        }
    }

    fn handle_input_key(&mut self, code: KeyCode, _modifiers: KeyModifiers) {
        match code {
            KeyCode::Esc => {
                self.mode = AppMode::Normal;
                self.input_form.clear();
                self.pending_command = None;
                self.output.add_info("Input cancelled");
            }
            KeyCode::Tab => self.input_form.focus_next(),
            KeyCode::BackTab => self.input_form.focus_prev(),
            KeyCode::Up => {
                if self.input_form.focused_field_uses_vertical_keys() {
                    self.input_form.move_option_up();
                } else {
                    self.input_form.focus_prev();
                }
            }
            KeyCode::Down => {
                if self.input_form.focused_field_uses_vertical_keys() {
                    self.input_form.move_option_down();
                } else {
                    self.input_form.focus_next();
                }
            }
            KeyCode::Left => self.input_form.move_cursor_left(),
            KeyCode::Right => self.input_form.move_cursor_right(),
            KeyCode::Backspace => self.input_form.handle_backspace(),
            KeyCode::Char(' ') if self.input_form.focused_field_is_multi_select() => {
                self.input_form.toggle_multi_select();
            }
            KeyCode::Enter => {
                if self.input_form.is_submit_focused() {
                    if self.input_form.validate() {
                        self.submit_input();
                    } else {
                        self.output.add_warning("Please fill required fields");
                    }
                } else {
                    self.input_form.focus_next();
                }
            }
            KeyCode::Char(c) => self.input_form.handle_char(c),
            _ => {}
        }
    }

    fn cycle_focus(&mut self) {
        if self.is_cluster_stopped() {
            // In stopped screen, just toggle between ActionBar and Content (both control action list)
            return;
        }
        self.focus = match self.focus {
            FocusArea::ActionBar => FocusArea::Content,
            FocusArea::Content => FocusArea::PodStats,
            FocusArea::PodStats => FocusArea::ActionBar,
        };
        if self.focus == FocusArea::PodStats {
            self.ensure_detail_panel_synced();
        }
        self.update_pod_highlights();
    }

    fn handle_up(&mut self) {
        // When cluster is stopped, up/down navigate the action list
        if self.is_cluster_stopped() {
            self.action_bar.move_up();
            return;
        }
        match self.focus {
            FocusArea::Content => {
                self.menu.move_up();
                self.update_pod_highlights();
            }
            FocusArea::PodStats => {
                let old_pod = self.pod_stats.selected_pod().map(|p| p.name.clone());
                self.pod_stats.scroll_up();
                self.refresh_detail_on_pod_change(old_pod);
            }
            FocusArea::ActionBar => {}
        }
    }

    fn handle_down(&mut self) {
        if self.is_cluster_stopped() {
            self.action_bar.move_down();
            return;
        }
        match self.focus {
            FocusArea::Content => {
                self.menu.move_down();
                self.update_pod_highlights();
            }
            FocusArea::PodStats => {
                let old_pod = self.pod_stats.selected_pod().map(|p| p.name.clone());
                // Halve visible height when detail panel is open
                let full_height = self
                    .current_layout
                    .as_ref()
                    .map(|l| l.pod_stats.height.saturating_sub(2) as usize)
                    .unwrap_or(20);
                let visible = if self.pod_detail_panel.is_open() {
                    full_height / 2
                } else {
                    full_height
                };
                self.pod_stats.scroll_down(visible);
                self.refresh_detail_on_pod_change(old_pod);
            }
            FocusArea::ActionBar => {}
        }
    }

    fn handle_left(&mut self) {
        match self.focus {
            FocusArea::ActionBar => self.action_bar.move_left(),
            FocusArea::Content => {
                self.menu.collapse();
                self.update_pod_highlights();
            }
            FocusArea::PodStats => {
                if self.pod_detail_panel.is_open() {
                    self.pod_detail_panel.prev_tab();
                    self.load_active_tab();
                }
            }
        }
    }

    fn handle_right(&mut self) {
        match self.focus {
            FocusArea::ActionBar => self.action_bar.move_right(),
            FocusArea::Content => {
                self.menu.expand();
                self.update_pod_highlights();
            }
            FocusArea::PodStats => {
                if self.pod_detail_panel.is_open() {
                    self.pod_detail_panel.next_tab();
                    self.load_active_tab();
                }
            }
        }
    }

    fn handle_enter(&mut self) {
        // When cluster is stopped, enter executes the selected action from the list
        if self.is_cluster_stopped() {
            if let Some(action) = self.action_bar.selected_action() {
                self.execute_cluster_action(action);
            }
            return;
        }
        match self.focus {
            FocusArea::ActionBar => {
                if let Some(action) = self.action_bar.selected_action() {
                    self.execute_cluster_action(action);
                }
            }
            FocusArea::Content => {
                // Check if ingress path is selected
                if let Some(url) = self.menu.selected_ingress_url() {
                    // Open URL in browser
                    self.open_url(&url);
                    return;
                }

                if let Some(item) = self.menu.selected_item() {
                    if item.has_children {
                        self.menu.toggle();
                        self.update_pod_highlights();
                    } else if item.is_command {
                        let path = item.item_path.clone();
                        if let Some(cmd) = self.menu.command_at_path(&path).cloned() {
                            self.execute_command(cmd);
                        }
                    }
                }
            }
            FocusArea::PodStats => {
                // Ensure the detail panel is open for the selected pod.
                // Tab switching is handled by l/d/t/v/e and Left/Right keys.
                self.ensure_detail_panel_synced();
            }
        }
    }

    /// If detail panel is open and pod selection changed, reload content
    fn refresh_detail_on_pod_change(&mut self, old_pod: Option<String>) {
        if self.pod_detail_panel.is_open() {
            let new_pod = self.pod_stats.selected_pod();
            if new_pod.map(|p| &p.name) != old_pod.as_ref() {
                if let Some(pod) = new_pod {
                    let name = pod.name.clone();
                    let ns = pod.namespace.clone();
                    let tab = self.pod_detail_panel.active_tab();
                    self.pod_detail_panel.open(name, ns, tab);
                    self.load_active_tab();
                }
            }
        }
    }

    /// Compute visible height for detail panel content area
    fn detail_visible_height(&self) -> usize {
        self.current_layout
            .as_ref()
            .map(|l| {
                // Detail panel takes 50% of pod_stats area, minus tab bar (1) and borders (2)
                let half = l.pod_stats.height / 2;
                half.saturating_sub(3) as usize
            })
            .unwrap_or(10)
    }

    /// Check if the cluster is in a stopped state (not running or starting)
    fn is_cluster_stopped(&self) -> bool {
        !matches!(
            self.cluster_status,
            ClusterStatus::Running | ClusterStatus::Starting
        )
    }
}
