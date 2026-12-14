//! Ratatui terminal lifecycle management, keyboard navigation, and mouse click/scroll handling.

mod state;
mod ui;

use anyhow::Context as _;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};

use crate::engine::{EngineCommand, EngineHandle, EngineSnapshot};
use crate::tui::state::{ActiveTab, LogSource, UiState};

/// Guard restoring terminal mode, alternate screen, and mouse capture on drop.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
        let mut stdout = std::io::stdout();
        let _ = crossterm::execute!(
            stdout,
            crossterm::event::DisableMouseCapture,
            crossterm::terminal::LeaveAlternateScreen
        );
    }
}

/// Enters alternate-screen raw mode with mouse capture and runs the TUI event loop.
pub(crate) async fn run_tui(mut handle: EngineHandle) -> anyhow::Result<()> {
    crossterm::terminal::enable_raw_mode().context("failed to enable terminal raw mode")?;
    let mut stdout = std::io::stdout();
    crossterm::execute!(
        stdout,
        crossterm::terminal::EnterAlternateScreen,
        crossterm::event::EnableMouseCapture
    )
    .context("failed to enter alternate screen and enable mouse capture")?;
    let _guard = TerminalGuard;

    let backend = ratatui::backend::CrosstermBackend::new(stdout);
    let mut terminal =
        ratatui::Terminal::new(backend).context("failed to create ratatui terminal")?;
    terminal.clear()?;

    let mut ui_state = UiState::default();
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(80));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let snap = handle.snapshot_rx.borrow_and_update().clone();
        ui_state.clamp_selections(&snap);

        terminal.draw(|frame| ui::render(frame, &snap, &mut ui_state, &handle.logs))?;

        let mut should_quit = false;
        while crossterm::event::poll(std::time::Duration::from_millis(0))? {
            match crossterm::event::read()? {
                Event::Key(key) => {
                    if handle_key_event(key, &snap, &mut ui_state, &handle.cmd_tx) {
                        should_quit = true;
                        break;
                    }
                }
                Event::Mouse(mouse) => {
                    handle_mouse_event(mouse, &snap, &mut ui_state);
                }
                _ => {}
            }
        }
        if should_quit {
            let _ = handle.cmd_tx.send(EngineCommand::Shutdown);
            break;
        }

        tokio::select! {
            _ = tick.tick() => {}
            res = handle.snapshot_rx.changed() => {
                if res.is_err() {
                    break;
                }
            }
        }
    }

    Ok(())
}

/// Processes a single mouse event (tab clicks, row click-to-view-log, and wheel scrolling).
fn handle_mouse_event(mouse: MouseEvent, snap: &EngineSnapshot, state: &mut UiState) {
    if state.add_modal_open {
        return;
    }

    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            let col = mouse.column;
            let row = mouse.row;

            // 1. Click inside the top tab bar switches tabs.
            let tb = state.layout.tab_bar;
            if row >= tb.y && row < tb.y.saturating_add(tb.height) {
                for &(x0, x1, tab) in &state.layout.tab_spans {
                    if col >= x0 && col < x1 {
                        state.switch_tab(tab);
                        return;
                    }
                }
            }

            // 2. Click inside the main list area selects row and opens log for Active/Failed.
            let inner = state.layout.list_inner;
            if col >= inner.x
                && col < inner.x.saturating_add(inner.width)
                && row >= inner.y
                && row < inner.y.saturating_add(inner.height)
            {
                let rel_row = (row - inner.y) as usize;
                if let Some(job_key) = state.click_list_row(rel_row, snap) {
                    state.open_job_log(job_key);
                }
            }
        }
        MouseEventKind::ScrollUp => {
            state.move_up_by(3);
        }
        MouseEventKind::ScrollDown => {
            state.move_down_by(3, snap);
        }
        _ => {}
    }
}

/// Processes a single key event; returns `true` when the user requested exit.
fn handle_key_event(
    key: KeyEvent,
    snap: &EngineSnapshot,
    state: &mut UiState,
    cmd_tx: &tokio::sync::mpsc::UnboundedSender<EngineCommand>,
) -> bool {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return true;
    }

    if state.add_modal_open {
        match key.code {
            KeyCode::Esc => {
                state.add_modal_open = false;
                state.add_input.clear();
            }
            KeyCode::Enter => {
                let raw = std::mem::take(&mut state.add_input);
                state.add_modal_open = false;
                let mut count = 0usize;
                for token in raw.split_whitespace() {
                    let _ = cmd_tx.send(EngineCommand::AddTarget(token.to_owned()));
                    count += 1;
                }
                if count > 0 {
                    state.status_flash = Some(format!("Queued {count} target(s) for probing"));
                }
            }
            KeyCode::Backspace => {
                state.add_input.pop();
            }
            KeyCode::Char(c) => {
                state.add_input.push(c);
            }
            _ => {}
        }
        return false;
    }

    state.status_flash = None;
    match key.code {
        KeyCode::Char('q') => return true,
        KeyCode::Char('a') => {
            state.add_modal_open = true;
            state.add_input.clear();
        }
        KeyCode::Char('d') | KeyCode::Delete => {
            if state.tab == ActiveTab::Targets
                && let Some(drv_path) = state.selected_target_drv(snap)
            {
                let name = crate::nix::short_store_name(&drv_path).to_owned();
                let _ = cmd_tx.send(EngineCommand::RemoveTarget(drv_path));
                state.status_flash = Some(format!("Removed target {name}"));
            }
        }
        KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
            state.switch_tab(state.tab.next());
        }
        KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
            state.switch_tab(state.tab.prev());
        }
        KeyCode::Char('1') => state.switch_tab(ActiveTab::Targets),
        KeyCode::Char('2') => state.switch_tab(ActiveTab::Active),
        KeyCode::Char('3') => state.switch_tab(ActiveTab::Pending),
        KeyCode::Char('4') => state.switch_tab(ActiveTab::Failed),
        KeyCode::Char('5') => state.switch_tab(ActiveTab::Logs),
        KeyCode::Char('j') | KeyCode::Down => state.move_down_by(1, snap),
        KeyCode::Char('k') | KeyCode::Up => state.move_up_by(1),
        KeyCode::Esc | KeyCode::Backspace => {
            if state.tab == ActiveTab::Logs {
                let back = state.prev_tab;
                state.switch_tab(back);
            }
        }
        KeyCode::Home | KeyCode::Char('g') => state.jump_top(snap),
        KeyCode::End | KeyCode::Char('G') => state.jump_bottom(snap),
        KeyCode::PageUp => {
            let page = (state.layout.list_inner.height as usize)
                .saturating_sub(1)
                .max(10);
            state.move_up_by(page);
        }
        KeyCode::PageDown => {
            let page = (state.layout.list_inner.height as usize)
                .saturating_sub(1)
                .max(10);
            state.move_down_by(page, snap);
        }
        KeyCode::Enter => match state.tab {
            ActiveTab::Active => {
                if let Some(key) = state.selected_active_key(snap) {
                    state.open_job_log(key);
                }
            }
            ActiveTab::Failed => {
                if let Some(key) = state.selected_failed_key(snap) {
                    state.open_job_log(key);
                }
            }
            _ => {}
        },
        KeyCode::Char('s') => {
            state.log_source = LogSource::System;
            state.log_scroll_from_bottom = 0;
            state.switch_tab(ActiveTab::Logs);
        }
        KeyCode::Char('p') => {
            if state.tab == ActiveTab::Active
                && let Some(idx) = state.active_list.selected()
                && let Some(build) = snap.active_builds.get(idx)
            {
                let _ = cmd_tx.send(EngineCommand::TogglePauseBuild(build.drv_path.clone()));
                state.status_flash = Some(if build.paused {
                    format!("Resuming {}", build.name)
                } else {
                    format!("Pausing {}", build.name)
                });
            } else {
                let _ = cmd_tx.send(EngineCommand::TogglePauseAll);
                state.status_flash = Some(if snap.paused {
                    "Resuming all builds".to_owned()
                } else {
                    "Pausing all builds".to_owned()
                });
            }
        }
        KeyCode::Char('P') | KeyCode::Char(' ') => {
            let _ = cmd_tx.send(EngineCommand::TogglePauseAll);
            state.status_flash = Some(if snap.paused {
                "Resuming all builds".to_owned()
            } else {
                "Pausing all builds".to_owned()
            });
        }
        _ => {}
    }

    false
}
