//! TUI tab navigation, list selection state, mouse hit-test geometry, and add-target input.

use ratatui::layout::Rect;
use ratatui::widgets::ListState;

use crate::engine::EngineSnapshot;

/// Top-level tabs in the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActiveTab {
    Targets,
    Active,
    Pending,
    Failed,
    Logs,
}

impl ActiveTab {
    /// Ordered slice of all tabs matching the tab bar display order.
    pub(crate) const ALL: [Self; 5] = [
        Self::Targets,
        Self::Active,
        Self::Pending,
        Self::Failed,
        Self::Logs,
    ];

    /// Zero-based index of this tab in `ActiveTab::ALL`.
    pub(crate) fn index(self) -> usize {
        match self {
            Self::Targets => 0,
            Self::Active => 1,
            Self::Pending => 2,
            Self::Failed => 3,
            Self::Logs => 4,
        }
    }

    /// Cycles to the next tab clockwise.
    pub(crate) fn next(self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    /// Cycles to the previous tab counter-clockwise.
    pub(crate) fn prev(self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// Which log stream is displayed in the Logs tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LogSource {
    /// Global engine lifecycle events.
    System,
    /// Output stream of a specific derivation or download path.
    Job(String),
}

/// Screen regions recorded during the last draw pass for accurate mouse hit-testing.
#[derive(Debug, Default, Clone)]
pub(crate) struct LayoutCache {
    /// Bounding box of the tab bar.
    pub(crate) tab_bar: Rect,
    /// Horizontal `[x_start, x_end)` bounds of each tab label inside `tab_bar`.
    pub(crate) tab_spans: Vec<(u16, u16, ActiveTab)>,
    /// Inner content area (excluding borders) of the main tab body.
    pub(crate) list_inner: Rect,
}

/// Mutable UI state owned exclusively by the TUI render/input loop.
pub(crate) struct UiState {
    pub(crate) tab: ActiveTab,
    pub(crate) prev_tab: ActiveTab,
    pub(crate) target_list: ListState,
    pub(crate) active_list: ListState,
    pub(crate) pending_list: ListState,
    pub(crate) failed_list: ListState,
    pub(crate) log_source: LogSource,
    pub(crate) log_scroll_from_bottom: usize,
    pub(crate) add_modal_open: bool,
    pub(crate) add_input: String,
    pub(crate) status_flash: Option<String>,
    pub(crate) layout: LayoutCache,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            tab: ActiveTab::Active,
            prev_tab: ActiveTab::Targets,
            target_list: ListState::default(),
            active_list: ListState::default(),
            pending_list: ListState::default(),
            failed_list: ListState::default(),
            log_source: LogSource::System,
            log_scroll_from_bottom: 0,
            add_modal_open: false,
            add_input: String::new(),
            status_flash: None,
            layout: LayoutCache::default(),
        }
    }
}

impl UiState {
    /// Switches to `next_tab`, recording `prev_tab` when entering `Logs`.
    pub(crate) fn switch_tab(&mut self, next_tab: ActiveTab) {
        if self.tab != next_tab {
            if next_tab == ActiveTab::Logs {
                self.prev_tab = self.tab;
            }
            self.tab = next_tab;
        }
    }

    /// Opens the Logs tab for a specific job key and resets scroll to the bottom.
    pub(crate) fn open_job_log(&mut self, key: String) {
        self.log_source = LogSource::Job(key);
        self.log_scroll_from_bottom = 0;
        self.switch_tab(ActiveTab::Logs);
    }

    /// Clamps every tab's `ListState` selection so indices remain valid after snapshot updates.
    pub(crate) fn clamp_selections(&mut self, snap: &EngineSnapshot) {
        clamp_list(&mut self.target_list, snap.targets.len());
        clamp_list(
            &mut self.active_list,
            snap.active_builds.len() + snap.active_downloads.len(),
        );
        clamp_list(&mut self.pending_list, snap.pending_builds.len());
        clamp_list(&mut self.failed_list, snap.failed_jobs.len());
    }

    /// Moves selection down (or scrolls logs toward the bottom) by `steps` rows in the active tab.
    pub(crate) fn move_down_by(&mut self, steps: usize, snap: &EngineSnapshot) {
        match self.tab {
            ActiveTab::Targets => move_list_down(&mut self.target_list, snap.targets.len(), steps),
            ActiveTab::Active => move_list_down(
                &mut self.active_list,
                snap.active_builds.len() + snap.active_downloads.len(),
                steps,
            ),
            ActiveTab::Pending => {
                move_list_down(&mut self.pending_list, snap.pending_builds.len(), steps)
            }
            ActiveTab::Failed => {
                move_list_down(&mut self.failed_list, snap.failed_jobs.len(), steps)
            }
            ActiveTab::Logs => {
                self.log_scroll_from_bottom = self.log_scroll_from_bottom.saturating_sub(steps);
            }
        }
    }

    /// Moves selection up (or scrolls logs upward) by `steps` rows in the active tab.
    pub(crate) fn move_up_by(&mut self, steps: usize) {
        match self.tab {
            ActiveTab::Targets => move_list_up(&mut self.target_list, steps),
            ActiveTab::Active => move_list_up(&mut self.active_list, steps),
            ActiveTab::Pending => move_list_up(&mut self.pending_list, steps),
            ActiveTab::Failed => move_list_up(&mut self.failed_list, steps),
            ActiveTab::Logs => {
                self.log_scroll_from_bottom = self.log_scroll_from_bottom.saturating_add(steps);
            }
        }
    }

    /// Jumps to the first entry in the active list tab.
    pub(crate) fn jump_top(&mut self, snap: &EngineSnapshot) {
        match self.tab {
            ActiveTab::Targets => select_index(&mut self.target_list, snap.targets.len(), 0),
            ActiveTab::Active => select_index(
                &mut self.active_list,
                snap.active_builds.len() + snap.active_downloads.len(),
                0,
            ),
            ActiveTab::Pending => {
                select_index(&mut self.pending_list, snap.pending_builds.len(), 0)
            }
            ActiveTab::Failed => select_index(&mut self.failed_list, snap.failed_jobs.len(), 0),
            ActiveTab::Logs => {
                self.log_scroll_from_bottom = usize::MAX;
            }
        }
    }

    /// Jumps to the last entry in the active list tab (or bottom of logs).
    pub(crate) fn jump_bottom(&mut self, snap: &EngineSnapshot) {
        match self.tab {
            ActiveTab::Targets => select_index(
                &mut self.target_list,
                snap.targets.len(),
                snap.targets.len().saturating_sub(1),
            ),
            ActiveTab::Active => {
                let total = snap.active_builds.len() + snap.active_downloads.len();
                select_index(&mut self.active_list, total, total.saturating_sub(1));
            }
            ActiveTab::Pending => select_index(
                &mut self.pending_list,
                snap.pending_builds.len(),
                snap.pending_builds.len().saturating_sub(1),
            ),
            ActiveTab::Failed => select_index(
                &mut self.failed_list,
                snap.failed_jobs.len(),
                snap.failed_jobs.len().saturating_sub(1),
            ),
            ActiveTab::Logs => {
                self.log_scroll_from_bottom = 0;
            }
        }
    }

    /// Returns the currently selected target `.drv` path, if any.
    pub(crate) fn selected_target_drv(&self, snap: &EngineSnapshot) -> Option<String> {
        let idx = self.target_list.selected()?;
        snap.targets.get(idx).map(|t| t.drv_path.clone())
    }

    /// Returns the currently selected active job key (`.drv` or store path), if any.
    pub(crate) fn selected_active_key(&self, snap: &EngineSnapshot) -> Option<String> {
        let idx = self.active_list.selected()?;
        if idx < snap.active_builds.len() {
            return Some(snap.active_builds[idx].drv_path.clone());
        }
        let dl_idx = idx - snap.active_builds.len();
        snap.active_downloads
            .get(dl_idx)
            .map(|d| d.store_path.clone())
    }

    /// Returns the currently selected failed job key (`.drv` or store path), if any.
    pub(crate) fn selected_failed_key(&self, snap: &EngineSnapshot) -> Option<String> {
        let idx = self.failed_list.selected()?;
        snap.failed_jobs.get(idx).map(|f| f.key.clone())
    }

    /// Selects the item at visible row offset `rel_row` in the current tab's list.
    ///
    /// Returns `Some(job_key)` when the clicked row belongs to `Active` or `Failed` so the
    /// caller can immediately open its build log.
    pub(crate) fn click_list_row(
        &mut self,
        rel_row: usize,
        snap: &EngineSnapshot,
    ) -> Option<String> {
        match self.tab {
            ActiveTab::Targets => {
                let idx = self.target_list.offset() + rel_row;
                if idx < snap.targets.len() {
                    self.target_list.select(Some(idx));
                }
                None
            }
            ActiveTab::Active => {
                let total = snap.active_builds.len() + snap.active_downloads.len();
                let idx = self.active_list.offset() + rel_row;
                if idx < total {
                    self.active_list.select(Some(idx));
                    return self.selected_active_key(snap);
                }
                None
            }
            ActiveTab::Pending => {
                let idx = self.pending_list.offset() + rel_row;
                if idx < snap.pending_builds.len() {
                    self.pending_list.select(Some(idx));
                }
                None
            }
            ActiveTab::Failed => {
                let idx = self.failed_list.offset() + rel_row;
                if idx < snap.failed_jobs.len() {
                    self.failed_list.select(Some(idx));
                    return self.selected_failed_key(snap);
                }
                None
            }
            ActiveTab::Logs => None,
        }
    }
}

/// Ensures a `ListState` points to a valid index when `len > 0` or `None` when empty.
fn clamp_list(list: &mut ListState, len: usize) {
    if len == 0 {
        list.select(None);
    } else {
        let cur = list.selected().unwrap_or(0);
        list.select(Some(cur.min(len - 1)));
    }
}

/// Moves a `ListState` selection down by `steps` within `0..len`.
fn move_list_down(list: &mut ListState, len: usize, steps: usize) {
    if len == 0 {
        list.select(None);
        return;
    }
    let next = match list.selected() {
        Some(i) => i.saturating_add(steps).min(len - 1),
        None => 0,
    };
    list.select(Some(next));
}

/// Moves a `ListState` selection up by `steps`.
fn move_list_up(list: &mut ListState, steps: usize) {
    if let Some(i) = list.selected() {
        list.select(Some(i.saturating_sub(steps)));
    }
}

/// Selects `idx` in `list` if `len > 0`, otherwise clears selection.
fn select_index(list: &mut ListState, len: usize, idx: usize) {
    if len == 0 {
        list.select(None);
    } else {
        list.select(Some(idx.min(len - 1)));
    }
}
