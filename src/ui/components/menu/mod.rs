//! Hierarchical command menu component
//!
//! This module provides the Menu component for displaying commands,
//! ingress entries, and forwarded ports in a hierarchical tree structure.

mod render;

use std::collections::{HashMap, HashSet};

use crate::app::{InfoBlockResult, InfoBlockStatus};
use crate::cluster::docker::PublishedPort;
use crate::cluster::{IngressEntry, IngressHealthStatus};
use crate::config::{CommandEntry, CommandGroup, Config};
use crate::ui::styles::Styles;
use crate::ui::theme::Theme;

/// A flattened menu item for display
#[derive(Debug, Clone)]
pub struct FlatMenuItem {
    pub name: String,
    pub icon: String,
    pub level: usize,
    pub is_group: bool,
    pub is_expanded: bool,
    pub has_children: bool,
    /// True for an executable leaf (has an `exec`). The actual `CommandEntry`
    /// is looked up on demand from `Menu::items` via [`Menu::command_at_path`]
    /// rather than deep-cloned into every flat item.
    pub is_command: bool,
    pub group_index: usize,
    pub item_path: Vec<usize>,
}

/// Active port forward from kubectl port-forward or similar
#[derive(Debug, Clone)]
pub struct ActivePortForward {
    pub local_port: u16,
    pub remote_port: u16,
    pub target: String, // e.g., "pod/my-pod", "svc/my-service"
}

/// Display row for a sidebar info block.
#[derive(Debug, Clone)]
pub struct InfoBlockView {
    pub name: String,
    pub icon: String,
    pub output: String,
    pub status: InfoBlockStatus,
    /// Whether this block is currently hidden by a `visible` gate.
    pub hidden: bool,
}

/// Hierarchical command menu component
pub struct Menu {
    pub(super) items: Vec<CommandGroup>,
    pub(super) flat_items: Vec<FlatMenuItem>,
    expanded: Vec<bool>, // Track expanded state for groups
    pub(super) selected_index: usize,
    pub(super) scroll_offset: usize,
    pub(super) styles: Styles,
    // Ingress entries with paths and health status
    pub(super) ingress_entries: Vec<IngressEntry>,
    pub(super) ingress_health: HashMap<String, IngressHealthStatus>, // Key: "host|path"
    pub(super) ingress_expanded: bool,
    // Hosts that are missing from /etc/hosts (should blink)
    pub(super) missing_hosts: HashSet<String>,
    // Manual blink state (toggled by app loop)
    pub(super) blink_visible: bool,
    // Host ports Docker publishes from the cluster's containers
    pub(super) forwarded_ports: Vec<PublishedPort>,
    // Active port forwards from kubectl port-forward
    pub(super) active_port_forwards: Vec<ActivePortForward>,
    // Search/filter state
    pub(super) search_mode: bool,
    pub(super) search_query: String,
    pub(super) filtered_indices: Vec<usize>, // Indices into flat_items that match filter
    // Ingress selection state
    pub(super) ingress_selected: bool,
    pub(super) selected_ingress_entry: usize, // Index into ingress_entries
    pub(super) selected_ingress_path: usize,  // Index into paths within the entry
    // Sidebar info blocks (user-configured script outputs)
    pub(super) info_blocks: Vec<InfoBlockView>,
    // Command entry paths currently hidden by `visible` gates.
    pub(super) hidden_command_paths: HashSet<Vec<usize>>,
    // Bumped on every `rebuild_flat_items` so callers can detect structural
    // changes (used to invalidate the pod-highlight cache).
    revision: u64,
}

impl Menu {
    pub fn new() -> Self {
        Self::with_theme(Theme::default())
    }

    pub fn with_theme(theme: Theme) -> Self {
        Self {
            items: Vec::new(),
            flat_items: Vec::new(),
            expanded: Vec::new(),
            selected_index: 0,
            scroll_offset: 0,
            styles: Styles::from_theme(theme),
            ingress_entries: Vec::new(),
            ingress_health: HashMap::new(),
            ingress_expanded: true,
            missing_hosts: HashSet::new(),
            blink_visible: true,
            forwarded_ports: Vec::new(),
            active_port_forwards: Vec::new(),
            search_mode: false,
            search_query: String::new(),
            filtered_indices: Vec::new(),
            ingress_selected: false,
            selected_ingress_entry: 0,
            selected_ingress_path: 0,
            info_blocks: Vec::new(),
            hidden_command_paths: HashSet::new(),
            revision: 0,
        }
    }

    // === State Setters ===

    /// Toggle blink state (call from app loop ~every 500ms)
    pub fn toggle_blink(&mut self) {
        self.blink_visible = !self.blink_visible;
    }

    /// Update ingress entries list
    pub fn set_ingress_entries(&mut self, entries: Vec<IngressEntry>) {
        self.ingress_entries = entries;
    }

    /// Update ingress health status (key format: "host|path")
    pub fn set_ingress_health(&mut self, health: HashMap<String, IngressHealthStatus>) {
        self.ingress_health = health;
    }

    /// Update missing hosts (hosts not in /etc/hosts)
    pub fn set_missing_hosts(&mut self, missing: HashSet<String>) {
        self.missing_hosts = missing;
    }

    /// Update forwarded ports list
    pub fn set_forwarded_ports(&mut self, ports: Vec<PublishedPort>) {
        self.forwarded_ports = ports;
    }

    /// Update active port forwards (from kubectl port-forward, etc.)
    pub fn set_active_port_forwards(&mut self, forwards: Vec<ActivePortForward>) {
        self.active_port_forwards = forwards;
    }

    /// Seed the info blocks with initial placeholder rows so headers render
    /// before the first refresh completes.
    pub fn set_info_blocks(&mut self, blocks: Vec<InfoBlockView>) {
        self.info_blocks = blocks;
    }

    /// Update a single info block's cached output + status.
    pub fn update_info_block(&mut self, index: usize, result: InfoBlockResult) {
        if let Some(view) = self.info_blocks.get_mut(index) {
            view.output = result.output;
            view.status = result.status;
        }
    }

    /// Mark a single info block as hidden or visible.
    pub fn set_info_block_hidden(&mut self, index: usize, hidden: bool) {
        if let Some(view) = self.info_blocks.get_mut(index) {
            view.hidden = hidden;
        }
    }

    /// Replace the set of command paths hidden by `visible` gates and rebuild
    /// the flat item list so the sidebar reflects the new filter immediately.
    pub fn set_hidden_command_paths(&mut self, hidden: HashSet<Vec<usize>>) {
        if self.hidden_command_paths == hidden {
            return;
        }
        self.hidden_command_paths = hidden;
        self.rebuild_flat_items();
    }

    // === Getters ===

    /// Get ingress entries (for health checking)
    pub fn get_ingress_entries(&self) -> &[IngressEntry] {
        &self.ingress_entries
    }

    /// Get all flat menu items
    pub fn flat_items(&self) -> &[FlatMenuItem] {
        &self.flat_items
    }

    /// Get the currently selected index into flat_items
    pub fn selected_index(&self) -> usize {
        self.selected_index
    }

    /// Get the original commands for a group by index
    pub fn group_commands(&self, group_index: usize) -> &[CommandEntry] {
        self.items
            .get(group_index)
            .map(|g| g.commands.as_slice())
            .unwrap_or(&[])
    }

    /// Resolve the original `CommandEntry` for an item path
    /// (`[group_idx, entry_idx, sub_idx, ...]`). Returns `None` for group
    /// headers (path length 1) or invalid paths.
    pub fn command_at_path(&self, path: &[usize]) -> Option<&CommandEntry> {
        let (group_idx, rest) = path.split_first()?;
        let group = self.items.get(*group_idx)?;
        let (first, rest) = rest.split_first()?;
        let mut entry = group.commands.get(*first)?;
        for &idx in rest {
            entry = entry.commands.get(idx)?;
        }
        Some(entry)
    }

    /// Monotonic counter bumped whenever the flat item list is rebuilt.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    // === Search Mode ===

    /// Check if in search mode
    pub fn is_search_mode(&self) -> bool {
        self.search_mode
    }

    /// Get search query
    pub fn search_query(&self) -> &str {
        &self.search_query
    }

    /// Enter search mode
    pub fn enter_search_mode(&mut self) {
        self.search_mode = true;
        self.search_query.clear();
        self.update_filter();
    }

    /// Exit search mode and clear filter
    pub fn exit_search_mode(&mut self) {
        self.search_mode = false;
        self.search_query.clear();
        self.filtered_indices.clear();
    }

    /// Handle character input in search mode
    pub fn search_handle_char(&mut self, c: char) {
        self.search_query.push(c);
        self.update_filter();
    }

    /// Handle backspace in search mode
    pub fn search_handle_backspace(&mut self) {
        self.search_query.pop();
        self.update_filter();
    }

    /// Update filtered indices based on search query
    fn update_filter(&mut self) {
        if self.search_query.is_empty() {
            self.filtered_indices.clear();
            return;
        }

        let query_lower = self.search_query.to_lowercase();
        self.filtered_indices = self
            .flat_items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.name.to_lowercase().contains(&query_lower))
            .map(|(i, _)| i)
            .collect();

        // Select first match if any
        if !self.filtered_indices.is_empty()
            && !self.filtered_indices.contains(&self.selected_index)
        {
            self.selected_index = self.filtered_indices[0];
        }
    }

    // === Ingress Selection ===

    /// Select the ingress section (called when scrolling past commands)
    pub fn select_ingress(&mut self) {
        if !self.ingress_entries.is_empty() {
            self.ingress_selected = true;
            self.selected_ingress_entry = 0;
            self.selected_ingress_path = 0;
        }
    }

    /// Move up in ingress selection
    pub fn ingress_move_up(&mut self) {
        if self.selected_ingress_path > 0 {
            self.selected_ingress_path -= 1;
        } else if self.selected_ingress_entry > 0 {
            self.selected_ingress_entry -= 1;
            let paths_count = self
                .ingress_entries
                .get(self.selected_ingress_entry)
                .map(|e| e.paths.len())
                .unwrap_or(0);
            self.selected_ingress_path = paths_count.saturating_sub(1);
        } else {
            // Move back to commands
            self.ingress_selected = false;
            self.selected_index = self.flat_items.len().saturating_sub(1);
        }
    }

    /// Move down in ingress selection
    pub fn ingress_move_down(&mut self) {
        let current_paths = self
            .ingress_entries
            .get(self.selected_ingress_entry)
            .map(|e| e.paths.len())
            .unwrap_or(0);

        if self.selected_ingress_path < current_paths.saturating_sub(1) {
            self.selected_ingress_path += 1;
        } else if self.selected_ingress_entry < self.ingress_entries.len().saturating_sub(1) {
            self.selected_ingress_entry += 1;
            self.selected_ingress_path = 0;
        }
        // At the end, stay at last item
    }

    /// Get the currently selected ingress URL (if any)
    pub fn selected_ingress_url(&self) -> Option<String> {
        if !self.ingress_selected {
            return None;
        }
        let entry = self.ingress_entries.get(self.selected_ingress_entry)?;
        let path = entry.paths.get(self.selected_ingress_path)?;
        Some(format!("http://{}{}", entry.host, path))
    }

    // === Config Building ===

    /// Build menu from config
    pub fn build_from_config(&mut self, config: &Config) {
        self.set_commands(config.commands.clone());
    }

    /// Replace the command tree. Groups start expanded, except those a group
    /// of the same name was collapsed in before.
    pub fn set_commands(&mut self, groups: Vec<CommandGroup>) {
        let collapsed: HashSet<&str> = self
            .items
            .iter()
            .zip(&self.expanded)
            .filter(|(_, expanded)| !**expanded)
            .map(|(group, _)| group.name.as_str())
            .collect();
        self.expanded = groups
            .iter()
            .map(|g| !collapsed.contains(g.name.as_str()))
            .collect();
        self.items = groups;

        self.rebuild_flat_items();
    }

    /// Rebuild the flattened item list based on current expansion state
    fn rebuild_flat_items(&mut self) {
        self.flat_items.clear();

        // Disjoint field borrows let us read the command tree while pushing into
        // flat_items, so no cloning of `CommandEntry` is needed (each flat item
        // keeps only its `item_path` and looks the entry up on demand).
        let items = &self.items;
        let expanded = &self.expanded;
        let hidden = &self.hidden_command_paths;
        let flat = &mut self.flat_items;

        for (group_idx, group) in items.iter().enumerate() {
            let is_expanded = expanded.get(group_idx).copied().unwrap_or(true);

            // Add group header
            flat.push(FlatMenuItem {
                name: group.name.clone(),
                icon: group.icon.clone(),
                level: 0,
                is_group: true,
                is_expanded,
                has_children: !group.commands.is_empty(),
                is_command: false,
                group_index: group_idx,
                item_path: vec![group_idx],
            });

            // If group is expanded, add its children
            if is_expanded {
                flatten_entries(&group.commands, 1, group_idx, &[group_idx], hidden, flat);
            }
        }

        // Ensure selected index is valid
        if self.selected_index >= self.flat_items.len() {
            self.selected_index = self.flat_items.len().saturating_sub(1);
        }

        // Rebuilt flat_items invalidate the old filtered indices; refresh them so
        // move_up/move_down don't write a stale out-of-range index.
        if self.search_mode {
            self.update_filter();
        }

        self.revision = self.revision.wrapping_add(1);
    }

    // === Navigation ===

    pub fn move_up(&mut self) {
        // If in ingress selection, handle separately
        if self.ingress_selected {
            self.ingress_move_up();
            return;
        }

        if self.search_mode && !self.filtered_indices.is_empty() {
            // Find current position in filtered list and move to previous
            if let Some(pos) = self
                .filtered_indices
                .iter()
                .position(|&i| i == self.selected_index)
            {
                if pos > 0 {
                    self.selected_index = self.filtered_indices[pos - 1];
                }
            } else if !self.filtered_indices.is_empty() {
                self.selected_index = self.filtered_indices[0];
            }
        } else if self.selected_index > 0 {
            self.selected_index -= 1;
        }
        self.adjust_scroll();
    }

    pub fn move_down(&mut self) {
        // If in ingress selection, handle separately
        if self.ingress_selected {
            self.ingress_move_down();
            return;
        }

        if self.search_mode && !self.filtered_indices.is_empty() {
            // Find current position in filtered list and move to next
            if let Some(pos) = self
                .filtered_indices
                .iter()
                .position(|&i| i == self.selected_index)
            {
                if pos < self.filtered_indices.len() - 1 {
                    self.selected_index = self.filtered_indices[pos + 1];
                }
            } else if !self.filtered_indices.is_empty() {
                self.selected_index = self.filtered_indices[0];
            }
        } else if self.selected_index < self.flat_items.len().saturating_sub(1) {
            self.selected_index += 1;
        } else if !self.ingress_entries.is_empty() && !self.search_mode {
            // At end of commands, transition to ingress
            self.select_ingress();
        }
        self.adjust_scroll();
    }

    fn adjust_scroll(&mut self) {
        // Will be called with visible height during render
    }

    /// Toggle expansion of current item
    pub fn toggle(&mut self) {
        if let Some(item) = self.flat_items.get(self.selected_index) {
            if item.is_group && item.has_children {
                let group_idx = item.group_index;
                if let Some(exp) = self.expanded.get_mut(group_idx) {
                    *exp = !*exp;
                }
                self.rebuild_flat_items();
            }
        }
    }

    /// Collapse current item or parent
    pub fn collapse(&mut self) {
        if let Some(item) = self.flat_items.get(self.selected_index) {
            if item.is_group && item.is_expanded {
                self.toggle();
            }
        }
    }

    /// Expand current item
    pub fn expand(&mut self) {
        if let Some(item) = self.flat_items.get(self.selected_index) {
            if item.is_group && !item.is_expanded {
                self.toggle();
            }
        }
    }

    // === Selection ===

    /// Get selected item
    pub fn selected_item(&self) -> Option<&FlatMenuItem> {
        self.flat_items.get(self.selected_index)
    }

    /// Select item at the given row (for mouse click handling)
    /// Returns true if a valid item was selected
    pub fn select_at_row(&mut self, row: usize) -> bool {
        // Account for breadcrumb line
        let adjusted_row = row.saturating_sub(1);
        let target_index = self.scroll_offset + adjusted_row;
        if target_index < self.flat_items.len() {
            self.selected_index = target_index;
            true
        } else {
            false
        }
    }
}

/// Flatten a slice of command entries into display rows, skipping `visible`-gated
/// paths. Free function (rather than a `&mut self` method) so the caller can hold
/// disjoint borrows of `Menu`'s fields and avoid cloning the command tree.
fn flatten_entries(
    entries: &[CommandEntry],
    level: usize,
    group_idx: usize,
    parent_path: &[usize],
    hidden: &HashSet<Vec<usize>>,
    out: &mut Vec<FlatMenuItem>,
) {
    for (idx, entry) in entries.iter().enumerate() {
        let mut path = parent_path.to_vec();
        path.push(idx);

        // Skip entries gated by a `visible` probe that hasn't passed.
        // Descendants are skipped implicitly by not recursing.
        if hidden.contains(&path) {
            continue;
        }

        let has_children = !entry.commands.is_empty();
        let is_expanded = has_children; // Nested items always expanded for simplicity

        out.push(FlatMenuItem {
            name: entry.name.clone(),
            icon: String::new(),
            level,
            is_group: false,
            is_expanded,
            has_children,
            is_command: entry.exec.is_some(),
            group_index: group_idx,
            item_path: path.clone(),
        });

        // Recurse if has children
        if has_children && is_expanded {
            flatten_entries(&entry.commands, level + 1, group_idx, &path, hidden, out);
        }
    }
}

impl Default for Menu {
    fn default() -> Self {
        Self::new()
    }
}
