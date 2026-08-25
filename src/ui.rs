use std::time::Duration;

use anyhow::Result;
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode, KeyEventKind},
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Cell, Paragraph, Row, Table, TableState},
};

use crate::model::Node;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UiAction {
    Quit,
    Refresh,
}

#[derive(Clone, Copy)]
pub struct UiConfig {
    pub title: &'static str,
    pub item_label: &'static str,
}

struct App {
    root: Node,
    trail: Vec<usize>,
    selections: Vec<usize>,
}

impl App {
    fn new(root: Node) -> Self {
        Self {
            root,
            trail: vec![],
            selections: vec![0],
        }
    }

    fn current(&self) -> &Node {
        let mut node = &self.root;
        for &index in &self.trail {
            node = &node.children[index];
        }
        node
    }

    fn selected(&self) -> usize {
        *self.selections.last().unwrap_or(&0)
    }

    fn select_next(&mut self) {
        let child_count = self.current().children.len();
        if child_count > 0 {
            *self.selections.last_mut().unwrap() = (self.selected() + 1).min(child_count - 1);
        }
    }

    fn select_previous(&mut self) {
        *self.selections.last_mut().unwrap() = self.selected().saturating_sub(1);
    }

    fn select_first(&mut self) {
        *self.selections.last_mut().unwrap() = 0;
    }

    fn select_last(&mut self) {
        *self.selections.last_mut().unwrap() = self.current().children.len().saturating_sub(1);
    }

    fn enter(&mut self) {
        if self.current().children.get(self.selected()).is_some() {
            self.trail.push(self.selected());
            self.selections.push(0);
        }
    }

    fn leave(&mut self) {
        if self.trail.pop().is_some() {
            self.selections.pop();
        }
    }
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        ratatui::restore();
    }
}

pub fn run(root: Node, config: UiConfig) -> Result<UiAction> {
    let mut terminal = ratatui::init();
    let _guard = TerminalGuard;
    run_loop(&mut terminal, App::new(root), config)
}

fn run_loop(terminal: &mut DefaultTerminal, mut app: App, config: UiConfig) -> Result<UiAction> {
    loop {
        terminal.draw(|frame| render(frame, &app, config))?;
        if !event::poll(Duration::from_millis(250))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(UiAction::Quit),
            KeyCode::Char('r') => return Ok(UiAction::Refresh),
            KeyCode::Char('j') | KeyCode::Down => app.select_next(),
            KeyCode::Char('k') | KeyCode::Up => app.select_previous(),
            KeyCode::Char('g') | KeyCode::Home => app.select_first(),
            KeyCode::Char('G') | KeyCode::End => app.select_last(),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => app.enter(),
            KeyCode::Left | KeyCode::Backspace | KeyCode::Char('h') => app.leave(),
            _ => {}
        }
    }
}

fn render(frame: &mut Frame, app: &App, config: UiConfig) {
    let [summary_area, table_area, help_area] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    let current = app.current();

    let warning = if current.unreadable_items > 0 {
        format!(" | unreadable: {}", current.unreadable_items)
    } else {
        String::new()
    };
    let summary = Paragraph::new(Line::from(vec![
        Span::styled(
            current.path.as_str(),
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            " | {} | {} {}{}",
            format_bytes(current.total_bytes),
            current.total_items,
            config.item_label,
            warning
        )),
    ]))
    .block(Block::bordered().title(format!(" {} ", config.title)));
    frame.render_widget(summary, summary_area);

    let rows = current.children.iter().map(|child| {
        let percent = if current.total_bytes == 0 {
            0.0
        } else {
            child.total_bytes as f64 * 100.0 / current.total_bytes as f64
        };
        let bar_width = ((percent / 100.0) * 12.0).round() as usize;
        let bar = format!("{:<12}", "#".repeat(bar_width.min(12)));
        let marker = if child.unreadable_items > 0 { "!" } else { " " };
        Row::new([
            Cell::from(format!("{marker} {}/", child.name)),
            Cell::from(format_bytes(child.total_bytes)),
            Cell::from(format!("{percent:5.1}% {bar}")),
            Cell::from(child.total_items.to_string()),
            Cell::from(format_bytes(child.own_bytes)),
        ])
    });
    let header = Row::new(["Name", "Size", "Usage", "Items", "Own"])
        .style(Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD))
        .bottom_margin(1);
    let table = Table::new(
        rows,
        [
            Constraint::Fill(1),
            Constraint::Length(10),
            Constraint::Length(20),
            Constraint::Length(9),
            Constraint::Length(10),
        ],
    )
    .header(header)
    .block(Block::bordered().title(" Children by total size "))
    .column_spacing(1)
    .row_highlight_style(
        Style::new()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )
    .highlight_symbol("> ");
    let mut state = TableState::default()
        .with_selected((!current.children.is_empty()).then_some(app.selected()));
    frame.render_stateful_widget(table, table_area, &mut state);

    let help =
        Paragraph::new("j/k move  Enter open  h/Left parent  g/G first/last  r rescan  q quit")
            .style(Style::new().fg(Color::DarkGray));
    frame.render_widget(help, help_area);
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }

    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_byte_sizes() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1_572_864), "1.5 MiB");
    }
}
