use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use ratatui::layout::{Alignment, Constraint, Direction, Flex, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Padding, Paragraph};
use ratatui::Frame;

use crate::logging::{current_log_file, filtered_entries, LogEntry, LogLevel};
use crate::theme::ThemeColors;

#[derive(Debug, Clone)]
pub struct LogsDialogState {
    visible: bool,
    pub show_error: bool,
    pub show_warning: bool,
    pub show_info: bool,
    pub show_debug: bool,
    /// `usize::MAX` means stick to the newest entries at the bottom.
    pub scroll: usize,
    area: Option<Rect>,
}

impl Default for LogsDialogState {
    fn default() -> Self {
        Self {
            visible: false,
            show_error: true,
            show_warning: true,
            show_info: true,
            // Debug is noisy; off until asked for.
            show_debug: false,
            scroll: usize::MAX,
            area: None,
        }
    }
}

impl LogsDialogState {
    pub fn show(&mut self) {
        self.visible = true;
        // Jump to the newest entries each time the viewer opens.
        self.scroll = usize::MAX;
        self.area = None;
    }

    pub fn hide(&mut self) {
        self.visible = false;
        self.area = None;
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn contains(&self, position: ratatui::layout::Position) -> bool {
        self.area.is_some_and(|area| area.contains(position))
    }

    pub fn active_levels(&self) -> Vec<LogLevel> {
        let mut levels = Vec::with_capacity(4);
        if self.show_error {
            levels.push(LogLevel::Error);
        }
        if self.show_warning {
            levels.push(LogLevel::Warning);
        }
        if self.show_info {
            levels.push(LogLevel::Info);
        }
        if self.show_debug {
            levels.push(LogLevel::Debug);
        }
        levels
    }

    pub fn refresh(&mut self) {
        // Keep the view pinned to the bottom while new entries arrive.
        if self.scroll == usize::MAX {
            return;
        }
        let total = filtered_entries(&self.active_levels()).len();
        let max = total.saturating_sub(1);
        if self.scroll > max {
            self.scroll = usize::MAX;
        }
    }

    fn toggle_all(&mut self) {
        let all_on = self.show_error && self.show_warning && self.show_info && self.show_debug;
        let next = !all_on;
        self.show_error = next;
        self.show_warning = next;
        self.show_info = next;
        self.show_debug = next;
        self.scroll = usize::MAX;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogsDialogAction {
    Close,
    Handled,
    NotHandled,
}

pub fn handle_logs_dialog_key_event(
    state: &mut LogsDialogState,
    key: KeyEvent,
) -> LogsDialogAction {
    if !state.is_visible() {
        return LogsDialogAction::NotHandled;
    }
    if key.kind == KeyEventKind::Release {
        return LogsDialogAction::Handled;
    }
    match key.code {
        KeyCode::Esc => {
            state.hide();
            LogsDialogAction::Close
        }
        KeyCode::Char('e') => {
            state.show_error = !state.show_error;
            state.scroll = usize::MAX;
            LogsDialogAction::Handled
        }
        KeyCode::Char('w') => {
            state.show_warning = !state.show_warning;
            state.scroll = usize::MAX;
            LogsDialogAction::Handled
        }
        KeyCode::Char('i') => {
            state.show_info = !state.show_info;
            state.scroll = usize::MAX;
            LogsDialogAction::Handled
        }
        KeyCode::Char('d') => {
            state.show_debug = !state.show_debug;
            state.scroll = usize::MAX;
            LogsDialogAction::Handled
        }
        KeyCode::Char('a') => {
            state.toggle_all();
            LogsDialogAction::Handled
        }
        KeyCode::Up | KeyCode::Char('k') => {
            move_scroll(state, -1);
            LogsDialogAction::Handled
        }
        KeyCode::Down | KeyCode::Char('j') => {
            move_scroll(state, 1);
            LogsDialogAction::Handled
        }
        KeyCode::PageUp => {
            move_scroll(state, -10);
            LogsDialogAction::Handled
        }
        KeyCode::PageDown => {
            move_scroll(state, 10);
            LogsDialogAction::Handled
        }
        KeyCode::Home => {
            state.scroll = 0;
            LogsDialogAction::Handled
        }
        KeyCode::End => {
            state.scroll = usize::MAX;
            LogsDialogAction::Handled
        }
        _ => LogsDialogAction::Handled,
    }
}

fn move_scroll(state: &mut LogsDialogState, delta: isize) {
    let total = filtered_entries(&state.active_levels()).len();
    if total == 0 {
        state.scroll = usize::MAX;
        return;
    }
    let current = if state.scroll == usize::MAX {
        total.saturating_sub(1) as isize
    } else {
        state.scroll as isize
    };
    let next = (current + delta).clamp(0, total.saturating_sub(1) as isize) as usize;
    // Scrolling back to the newest entry re-pins the view to the bottom.
    if next == total.saturating_sub(1) {
        state.scroll = usize::MAX;
    } else {
        state.scroll = next;
    }
}

fn level_style(level: LogLevel, colors: &ThemeColors) -> Style {
    match level {
        LogLevel::Error => Style::default()
            .fg(colors.error)
            .add_modifier(Modifier::BOLD),
        LogLevel::Warning => Style::default()
            .fg(colors.warning)
            .add_modifier(Modifier::BOLD),
        LogLevel::Info => Style::default().fg(colors.info),
        LogLevel::Debug => Style::default()
            .fg(colors.text_weak)
            .add_modifier(Modifier::DIM),
    }
}

fn entry_line(entry: &LogEntry, colors: &ThemeColors) -> Line<'static> {
    let prefix = format!("[{}] [{}] ", entry.timestamp, entry.level.as_str());
    Line::from(vec![
        Span::styled(prefix, level_style(entry.level, colors)),
        Span::styled(entry.message.clone(), Style::default().fg(colors.text)),
    ])
}

pub fn render_logs_dialog(
    frame: &mut Frame<'_>,
    state: &mut LogsDialogState,
    area: Rect,
    colors: &ThemeColors,
) {
    if !state.visible {
        return;
    }

    let width = area.width.saturating_sub(4).min(120).max(40);
    let height = area.height.saturating_sub(4).min(40).max(12);
    let [dialog_area] = Layout::horizontal([Constraint::Length(width)])
        .flex(Flex::Center)
        .areas(area);
    let [dialog_area] = Layout::vertical([Constraint::Length(height)])
        .flex(Flex::Center)
        .areas(dialog_area);
    state.area = Some(dialog_area);

    frame.render_widget(Clear, dialog_area);
    let block = Block::default()
        .borders(Borders::NONE)
        .padding(Padding::new(2, 2, 1, 1))
        .style(Style::default().bg(colors.dialog_background));
    let content_area = block.inner(dialog_area);
    frame.render_widget(block, dialog_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // title
            Constraint::Length(1), // filters
            Constraint::Min(1),    // entries
            Constraint::Length(1), // file path
            Constraint::Length(1), // footer
        ])
        .split(content_area);

    let header_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(0), Constraint::Length(4)])
        .split(chunks[0]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "Logs",
            Style::default()
                .fg(colors.text)
                .add_modifier(Modifier::BOLD),
        )))
        .alignment(Alignment::Left),
        header_chunks[0],
    );
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "esc",
            Style::default()
                .fg(colors.primary)
                .add_modifier(Modifier::BOLD),
        )))
        .alignment(Alignment::Right),
        header_chunks[1],
    );

    let filter_span = |key: &str, label: &str, on: bool, on_color: ratatui::style::Color| {
        if on {
            Span::styled(
                format!("[{}:{}] ", key, label),
                Style::default().fg(on_color).add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(
                format!(" {}:{}  ", key, label),
                Style::default()
                    .fg(colors.text_weak)
                    .add_modifier(Modifier::DIM),
            )
        }
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            filter_span("e", "Error", state.show_error, colors.error),
            filter_span("w", "Warn", state.show_warning, colors.warning),
            filter_span("i", "Info", state.show_info, colors.info),
            filter_span("d", "Debug", state.show_debug, colors.text_weak),
            Span::styled(
                " a:all",
                Style::default()
                    .fg(colors.text_weak)
                    .add_modifier(Modifier::DIM),
            ),
        ])),
        chunks[1],
    );

    let entries = filtered_entries(&state.active_levels());
    let list_height = chunks[2].height as usize;
    let start = if state.scroll == usize::MAX {
        entries.len().saturating_sub(list_height)
    } else {
        state.scroll.min(entries.len().saturating_sub(1))
    };
    let visible: Vec<Line> = entries
        .iter()
        .skip(start)
        .take(list_height.max(1))
        .map(|e| entry_line(e, colors))
        .collect();
    let lines: Vec<Line> = if visible.is_empty() {
        vec![Line::from(Span::styled(
            "No entries for the selected levels yet.",
            Style::default()
                .fg(colors.text_weak)
                .add_modifier(Modifier::DIM),
        ))]
    } else {
        visible
    };
    frame.render_widget(Paragraph::new(lines), chunks[2]);

    let file_text = format!("file: {}", current_log_file().display());
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            file_text,
            Style::default()
                .fg(colors.text_weak)
                .add_modifier(Modifier::DIM),
        ))),
        chunks[3],
    );
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "↑↓/j/k scroll · pgup/pgdn · home/end · e/w/i/d filter · a all · esc close",
            Style::default()
                .fg(colors.text_weak)
                .add_modifier(Modifier::DIM),
        ))),
        chunks[4],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_levels_reflect_toggles() {
        let mut state = LogsDialogState::default();
        assert!(state.active_levels().contains(&LogLevel::Error));
        assert!(!state.active_levels().contains(&LogLevel::Debug));
        state.show_debug = true;
        state.show_info = false;
        let levels = state.active_levels();
        assert!(levels.contains(&LogLevel::Debug));
        assert!(!levels.contains(&LogLevel::Info));
    }

    #[test]
    fn toggle_all_turns_everything_on_then_off() {
        let mut state = LogsDialogState::default();
        state.toggle_all();
        assert_eq!(state.active_levels().len(), 4);
        state.toggle_all();
        assert!(state.active_levels().is_empty());
    }
}
