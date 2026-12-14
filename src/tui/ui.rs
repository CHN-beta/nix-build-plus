//! Ratatui multi-tab renderer with clickable tabs, active/failed log inspection, and add modal.

use std::sync::{Arc, RwLock};

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, Gauge, List, ListItem, Paragraph, Scrollbar, ScrollbarOrientation,
    ScrollbarState, Tabs, Wrap,
};

use crate::config::ProfileKind;
use crate::engine::{EngineSnapshot, LogStore};
use crate::graph::TargetStatus;
use crate::tui::state::{ActiveTab, LogSource, UiState};

/// Draws the entire multi-tab TUI frame and updates `state.layout` for mouse hit-testing.
pub(crate) fn render(
    frame: &mut Frame<'_>,
    snap: &EngineSnapshot,
    state: &mut UiState,
    logs: &Arc<RwLock<LogStore>>,
) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(1),
        ])
        .split(frame.area());

    render_header(frame, root[0], snap);
    render_tab_bar(frame, root[1], snap, state);

    let body_area = root[2];
    state.layout.list_inner = Rect {
        x: body_area.x.saturating_add(1),
        y: body_area.y.saturating_add(1),
        width: body_area.width.saturating_sub(2),
        height: body_area.height.saturating_sub(2),
    };

    match state.tab {
        ActiveTab::Targets => render_targets_tab(frame, body_area, snap, state),
        ActiveTab::Active => render_active_tab(frame, body_area, snap, state),
        ActiveTab::Pending => render_pending_tab(frame, body_area, snap, state),
        ActiveTab::Failed => render_failed_tab(frame, body_area, snap, state),
        ActiveTab::Logs => render_logs_tab(frame, body_area, state, logs),
    }

    render_footer(frame, root[3], state);

    if state.add_modal_open {
        render_add_modal(frame, state);
    }
}

/// Renders the top CPU budget gauge and compact status counters.
fn render_header(frame: &mut Frame<'_>, area: Rect, snap: &EngineSnapshot) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(area);

    let ratio = if snap.total_cores == 0 {
        0.0
    } else {
        (snap.used_cores as f64 / snap.total_cores as f64).clamp(0.0, 1.0)
    };
    let gauge = Gauge::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" CPU Budget (cgroup v2) "),
        )
        .gauge_style(Style::default().fg(Color::Cyan))
        .ratio(ratio)
        .label(format!(
            "{}/{} cores  (big-parallel: {}c | default: {}c)",
            snap.used_cores, snap.total_cores, snap.big_parallel_cores, snap.default_cores
        ));
    frame.render_widget(gauge, cols[0]);

    let mut spans = vec![
        Span::styled(" Builds: ", Style::default().fg(Color::Yellow)),
        Span::raw(format!(
            "{} run / {} wait / {} done  ",
            snap.active_builds.len(),
            snap.pending_builds.len(),
            snap.completed_builds_count
        )),
        Span::styled("Downloads: ", Style::default().fg(Color::Green)),
        Span::raw(format!(
            "{}/{} run / {} wait / {} done  ",
            snap.active_downloads.len(),
            snap.max_downloads,
            snap.pending_downloads_count,
            snap.completed_downloads_count
        )),
        if snap.failed_count > 0 {
            Span::styled(
                format!("Failed: {}  ", snap.failed_count),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled("Failed: 0  ", Style::default().fg(Color::DarkGray))
        },
    ];
    if snap.paused {
        spans.push(Span::styled(
            "[PAUSED]",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let summary =
        Paragraph::new(Line::from(spans)).block(Block::default().borders(Borders::ALL).title(
            if snap.paused {
                " nix-build-plus [PAUSED] "
            } else {
                " nix-build-plus "
            },
        ));
    frame.render_widget(summary, cols[1]);
}

/// Renders the clickable top tab bar and records horizontal hit regions in `state.layout`.
fn render_tab_bar(frame: &mut Frame<'_>, area: Rect, snap: &EngineSnapshot, state: &mut UiState) {
    let labels = [
        (
            ActiveTab::Targets,
            format!(" [1] Targets ({}) ", snap.targets.len()),
        ),
        (
            ActiveTab::Active,
            format!(
                " [2] Active ({} build, {} fetch) ",
                snap.active_builds.len(),
                snap.active_downloads.len()
            ),
        ),
        (
            ActiveTab::Pending,
            format!(
                " [3] Pending ({} build, {} fetch) ",
                snap.pending_builds.len(),
                snap.pending_downloads_count
            ),
        ),
        (
            ActiveTab::Failed,
            format!(" [4] Failed ({}) ", snap.failed_jobs.len()),
        ),
        (ActiveTab::Logs, " [5] Logs ".to_owned()),
    ];

    // Record exact horizontal bounds for mouse clicks (accounting for left border + divider " │ ").
    state.layout.tab_bar = area;
    state.layout.tab_spans.clear();
    let mut cursor_x = area.x.saturating_add(1);
    for (i, (tab, text)) in labels.iter().enumerate() {
        // Tabs widget adds 1-char padding on each side by default (`padding_left = " "`, `padding_right = " "`).
        let width = (text.chars().count() as u16).saturating_add(2);
        let x_end = cursor_x.saturating_add(width);
        state.layout.tab_spans.push((cursor_x, x_end, *tab));
        cursor_x = x_end;
        if i + 1 < labels.len() {
            // Divider "│" is 1 column wide.
            cursor_x = cursor_x.saturating_add(1);
        }
    }

    let titles: Vec<Line<'_>> = labels
        .iter()
        .map(|(tab, text)| {
            let style = if *tab == ActiveTab::Failed && !snap.failed_jobs.is_empty() {
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };
            Line::from(Span::styled(text.clone(), style))
        })
        .collect();

    let tabs = Tabs::new(titles)
        .block(Block::default().borders(Borders::ALL))
        .select(state.tab.index())
        .divider("│")
        .highlight_style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD | Modifier::REVERSED),
        );
    frame.render_widget(tabs, area);
}

/// Renders Tab 1: root targets list (`a` to add, `d` to remove and prune).
fn render_targets_tab(
    frame: &mut Frame<'_>,
    area: Rect,
    snap: &EngineSnapshot,
    state: &mut UiState,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(" Targets — [a] Add .drv  [d/Del] Remove target & prune unneeded builds ");

    if snap.targets.is_empty() {
        let empty = Paragraph::new("  No targets yet. Press 'a' to add a /nix/store/...drv path.")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let items: Vec<ListItem<'_>> = snap
        .targets
        .iter()
        .map(|t| {
            let (badge, color) = match &t.status {
                TargetStatus::Probing => ("[PROBE]", Color::Yellow),
                TargetStatus::Active => ("[BUILD]", Color::Cyan),
                TargetStatus::Completed => ("[DONE] ", Color::Green),
                TargetStatus::Failed(_) => ("[FAIL] ", Color::Red),
            };
            let mut spans = vec![
                Span::styled(
                    badge,
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(&t.name, Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(
                    format!("  {}", t.drv_path),
                    Style::default().fg(Color::DarkGray),
                ),
            ];
            if let TargetStatus::Failed(err) = &t.status {
                spans.push(Span::styled(
                    format!("  ({err})"),
                    Style::default().fg(Color::Red),
                ));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    let list = List::new(items)
        .block(block)
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");
    let total = snap.targets.len();
    let pos = state.target_list.selected().unwrap_or(0);
    frame.render_stateful_widget(list, area, &mut state.target_list);
    render_vertical_scrollbar(frame, area, total, pos);
}

/// Renders Tab 2: active builds (ordered longest-running first) and active downloads.
fn render_active_tab(
    frame: &mut Frame<'_>,
    area: Rect,
    snap: &EngineSnapshot,
    state: &mut UiState,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if snap.paused {
            Color::Yellow
        } else {
            Color::Cyan
        }))
        .title(if snap.paused {
            " Active Jobs [PAUSED] — [p] Resume/Pause item  [P] Resume all  [Enter/Click] Log "
        } else {
            " Active Jobs (oldest first) — [p] Pause/Resume item  [P] Pause all  [Enter/Click] Log "
        });
    if snap.active_builds.is_empty() && snap.active_downloads.is_empty() {
        let empty = Paragraph::new("  Idle (no active builds or downloads).")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let mut items = Vec::with_capacity(snap.active_builds.len() + snap.active_downloads.len());

    for b in &snap.active_builds {
        let prof_color = match b.profile {
            ProfileKind::BigParallel => Color::Magenta,
            ProfileKind::Default => Color::Blue,
        };
        let mem_str = format_bytes(b.memory_current_bytes);
        let mem_cap = b
            .memory_max_bytes
            .map(|m| format!("/{}", format_bytes(m)))
            .unwrap_or_default();

        let mut spans = vec![Span::styled(
            format!("[{:<12}]", b.profile.label()),
            Style::default().fg(prof_color).add_modifier(Modifier::BOLD),
        )];
        if b.paused {
            spans.push(Span::styled(
                " [PAUSED]",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::raw(format!(
                " {:<25} | CPU PAUSED/{:<2}c | Mem {:>7}{} | {:>5}s",
                b.name, b.cores_limit, mem_str, mem_cap, b.elapsed_secs
            )));
        } else {
            spans.push(Span::raw(format!(
                " {:<34} | CPU {:>5.2}/{:<2}c | Mem {:>7}{} | {:>5}s",
                b.name, b.cpu_usage_cores, b.cores_limit, mem_str, mem_cap, b.elapsed_secs
            )));
        }
        items.push(ListItem::new(Line::from(spans)));
    }

    for d in &snap.active_downloads {
        let size_str = d
            .file_size
            .map(format_bytes)
            .unwrap_or_else(|| "?".to_owned());
        let line = Line::from(vec![
            Span::styled(
                format!("[{:<12}]", "fetch"),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(
                " {:<34} | {:>8} | {:>5}s | {}",
                d.name, size_str, d.elapsed_secs, d.substituter
            )),
        ]);
        items.push(ListItem::new(line));
    }

    let list = List::new(items)
        .block(block)
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");
    let total = snap.active_builds.len() + snap.active_downloads.len();
    let pos = state.active_list.selected().unwrap_or(0);
    frame.render_stateful_widget(list, area, &mut state.active_list);
    render_vertical_scrollbar(frame, area, total, pos);
}

/// Renders Tab 3: pending buildable derivations in the DAG.
fn render_pending_tab(
    frame: &mut Frame<'_>,
    area: Rect,
    snap: &EngineSnapshot,
    state: &mut UiState,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(format!(
            " Pending Builds ({}) | Pending Downloads ({}) ",
            snap.pending_builds.len(),
            snap.pending_downloads_count
        ));

    if snap.pending_builds.is_empty() {
        let empty = Paragraph::new("  No pending builds in DAG.")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let items: Vec<ListItem<'_>> = snap
        .pending_builds
        .iter()
        .map(|p| {
            let (state_tag, state_color) = if p.ready {
                ("[READY]", Color::Green)
            } else {
                ("[WAIT] ", Color::DarkGray)
            };
            let prof_color = match p.profile {
                ProfileKind::BigParallel => Color::Magenta,
                ProfileKind::Default => Color::Blue,
            };
            let line = Line::from(vec![
                Span::styled(state_tag, Style::default().fg(state_color)),
                Span::raw(" "),
                Span::styled(
                    format!("[{}:{}c]", p.profile.label(), p.cores_needed),
                    Style::default().fg(prof_color),
                ),
                Span::raw(" "),
                Span::raw(&p.name),
            ]);
            ListItem::new(line)
        })
        .collect();

    let list = List::new(items)
        .block(block)
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");
    let total = snap.pending_builds.len();
    let pos = state.pending_list.selected().unwrap_or(0);
    frame.render_stateful_widget(list, area, &mut state.pending_list);
    render_vertical_scrollbar(frame, area, total, pos);
}

/// Renders Tab 4: failed derivations / downloads with click-or-Enter log inspection.
fn render_failed_tab(
    frame: &mut Frame<'_>,
    area: Rect,
    snap: &EngineSnapshot,
    state: &mut UiState,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if snap.failed_jobs.is_empty() {
            Color::Cyan
        } else {
            Color::Red
        }))
        .title(" Failed Derivations — Click or press [Enter] to inspect build log ");

    if snap.failed_jobs.is_empty() {
        let empty = Paragraph::new("  No failed derivations.")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let items: Vec<ListItem<'_>> = snap
        .failed_jobs
        .iter()
        .map(|f| {
            let tag = match f.profile {
                Some(p) => format!("[FAIL:{}]", p.label()),
                None => "[FAIL:fetch]".to_owned(),
            };
            let line = Line::from(vec![
                Span::styled(
                    tag,
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(&f.name, Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(format!("  — {}", f.error), Style::default().fg(Color::Red)),
                Span::styled(
                    format!("  ({})", f.key),
                    Style::default().fg(Color::DarkGray),
                ),
            ]);
            ListItem::new(line)
        })
        .collect();

    let list = List::new(items)
        .block(block)
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");
    let total = snap.failed_jobs.len();
    let pos = state.failed_list.selected().unwrap_or(0);
    frame.render_stateful_widget(list, area, &mut state.failed_list);
    render_vertical_scrollbar(frame, area, total, pos);
}

/// Renders Tab 5: full-screen log viewer for either system events or a selected drv/download.
fn render_logs_tab(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &UiState,
    logs: &Arc<RwLock<LogStore>>,
) {
    let (title, raw_lines) = match &state.log_source {
        LogSource::System => {
            let lines = logs.read().map(|g| g.system_lines()).unwrap_or_default();
            (
                " Logs: System Events — [j/k/Wheel] Scroll  [G] Bottom  [Esc] Back ".to_owned(),
                lines,
            )
        }
        LogSource::Job(key) => {
            let lines = logs.read().map(|g| g.job_lines(key)).unwrap_or_default();
            (
                format!(
                    " Logs: {} ({}) — [s] System log  [G] Bottom  [Esc] Back ",
                    crate::nix::short_store_name(key),
                    key
                ),
                lines,
            )
        }
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(title);

    if raw_lines.is_empty() {
        let empty = Paragraph::new("  (no log output yet)")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let inner_height = area.height.saturating_sub(2) as usize;
    let total = raw_lines.len();
    let max_offset = total.saturating_sub(inner_height);
    let offset_from_bottom = state.log_scroll_from_bottom.min(max_offset);
    let start = total.saturating_sub(inner_height + offset_from_bottom);
    let end = total.saturating_sub(offset_from_bottom);

    let visible: Vec<Line<'_>> = raw_lines[start..end]
        .iter()
        .map(|s| Line::from(s.as_str()))
        .collect();

    let paragraph = Paragraph::new(visible)
        .block(block)
        .wrap(Wrap { trim: false });
    frame.render_widget(paragraph, area);
    render_vertical_scrollbar(frame, area, total, start);
}

/// Renders a right-edge vertical scrollbar inside `area` when `total` exceeds viewport height.
fn render_vertical_scrollbar(frame: &mut Frame<'_>, area: Rect, total: usize, position: usize) {
    let inner_height = area.height.saturating_sub(2) as usize;
    if total <= inner_height || inner_height == 0 {
        return;
    }
    let scroll_area = Rect {
        x: area.x,
        y: area.y.saturating_add(1),
        width: area.width,
        height: area.height.saturating_sub(2),
    };
    let mut sb_state = ScrollbarState::new(total)
        .position(position.min(total.saturating_sub(1)))
        .viewport_content_length(inner_height);
    let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(Some("▲"))
        .end_symbol(Some("▼"))
        .track_symbol(Some("│"))
        .thumb_symbol("█");
    frame.render_stateful_widget(scrollbar, scroll_area, &mut sb_state);
}

/// Renders the bottom keybinding help bar and transient status flash.
fn render_footer(frame: &mut Frame<'_>, area: Rect, state: &UiState) {
    let hint = "[1-5/Tab/Click] Tabs  [p] Pause item  [P/Space] Pause all  [a] Add  [d] Remove  [Enter/Click] Log  [q] Quit";
    let text = if let Some(flash) = &state.status_flash {
        Line::from(vec![
            Span::styled(format!(" {flash}  |  "), Style::default().fg(Color::Yellow)),
            Span::raw(hint),
        ])
    } else {
        Line::from(format!(" {hint}"))
    };
    let bar = Paragraph::new(text).style(Style::default().fg(Color::Gray));
    frame.render_widget(bar, area);
}

/// Renders the centered modal dialog for adding one or more `.drv` target paths.
fn render_add_modal(frame: &mut Frame<'_>, state: &UiState) {
    let area = centered_rect(76, 5, frame.area());
    frame.render_widget(Clear, area);

    let text = Line::from(vec![
        Span::raw(&state.add_input),
        Span::styled("█", Style::default().fg(Color::Cyan)),
    ]);
    let input = Paragraph::new(text).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
            .title(" Add Derivation Target (/nix/store/...drv, Enter to add, Esc to cancel) "),
    );
    frame.render_widget(input, area);
}

/// Computes a horizontally centered rectangle of percentage width and fixed row height.
fn centered_rect(percent_x: u16, height: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(0),
            Constraint::Length(height),
            Constraint::Min(0),
        ])
        .split(area);
    let pad = (100u16.saturating_sub(percent_x)) / 2;
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(pad),
            Constraint::Percentage(percent_x),
            Constraint::Percentage(pad),
        ])
        .split(vertical[1])[1]
}

/// Formats a byte count into a compact human-readable unit (`B`, `K`, `M`, `G`).
fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1}G", b / GIB)
    } else if b >= MIB {
        format!("{:.1}M", b / MIB)
    } else if b >= KIB {
        format!("{:.0}K", b / KIB)
    } else {
        format!("{bytes}B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{
        ActiveBuildView, ActiveDownloadView, FailedJobView, PendingBuildView, TargetView,
    };

    #[test]
    fn renders_all_tabs_and_click_opens_failed_log() {
        let backend = ratatui::backend::TestBackend::new(120, 36);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let failed_drv = "/nix/store/dddddddddddddddddddddddddddddddd-broken.drv";
        let snap = EngineSnapshot {
            total_cores: 16,
            used_cores: 1,
            big_parallel_cores: 1,
            default_cores: 16,
            max_downloads: 8,
            targets: vec![TargetView {
                drv_path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-app.drv".to_owned(),
                name: "app".to_owned(),
                status: TargetStatus::Active,
            }],
            active_builds: vec![ActiveBuildView {
                drv_path: "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-llvm.drv".to_owned(),
                name: "llvm".to_owned(),
                profile: ProfileKind::BigParallel,
                cores_limit: 1,
                memory_max_bytes: Some(16 * 1024 * 1024 * 1024),
                cpu_usage_cores: 0.98,
                memory_current_bytes: 512 * 1024 * 1024,
                elapsed_secs: 42,
                paused: false,
            }],
            active_downloads: vec![ActiveDownloadView {
                store_path: "/nix/store/cccccccccccccccccccccccccccccccc-glibc".to_owned(),
                name: "glibc".to_owned(),
                substituter: "https://cache.nixos.org".to_owned(),
                file_size: Some(4 * 1024 * 1024),
                elapsed_secs: 3,
            }],
            pending_builds: vec![PendingBuildView {
                name: "app".to_owned(),
                profile: ProfileKind::Default,
                cores_needed: 16,
                ready: false,
            }],
            failed_jobs: vec![FailedJobView {
                key: failed_drv.to_owned(),
                name: "broken".to_owned(),
                is_build: true,
                profile: Some(ProfileKind::Default),
                error: "exited with exit status: 1".to_owned(),
            }],
            pending_downloads_count: 2,
            completed_builds_count: 1,
            paused: false,
            completed_downloads_count: 5,
            failed_count: 1,
        };
        let logs = Arc::new(RwLock::new(LogStore::default()));
        logs.write()
            .unwrap()
            .push_job(failed_drv, "error: compilation failed".to_owned());

        let mut state = UiState::default();
        state.clamp_selections(&snap);

        for tab in ActiveTab::ALL {
            state.switch_tab(tab);
            terminal
                .draw(|f| render(f, &snap, &mut state, &logs))
                .unwrap();
        }

        // Simulate clicking row 0 in Failed tab -> opens its log.
        state.switch_tab(ActiveTab::Failed);
        terminal
            .draw(|f| render(f, &snap, &mut state, &logs))
            .unwrap();
        let clicked = state.click_list_row(0, &snap);
        assert_eq!(clicked.as_deref(), Some(failed_drv));
        state.open_job_log(clicked.unwrap());
        assert_eq!(state.tab, ActiveTab::Logs);
        assert_eq!(state.log_source, LogSource::Job(failed_drv.to_owned()));

        state.add_modal_open = true;
        state.add_input = "/nix/store/xxx.drv".to_owned();
        terminal
            .draw(|f| render(f, &snap, &mut state, &logs))
            .unwrap();
    }
}
