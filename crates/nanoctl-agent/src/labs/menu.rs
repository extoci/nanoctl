use super::{Element, State, VERSION, set, status};
use anyhow::Result;
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute, queue,
    style::{Color, Print, ResetColor, SetForegroundColor},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::io::{self, Write};

struct Screen;
impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), ResetColor, Show, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

pub(super) fn select(state: &mut State, elements: &[Element]) -> Result<bool> {
    let running = crate::service_control::service_is_running_default()?;
    terminal::enable_raw_mode()?;
    let _screen = Screen;
    let mut out = io::stdout();
    execute!(out, EnterAlternateScreen, Hide)?;
    let color = crate::terminal::supports_styling();
    let mut cursor = 0usize;
    let mut message = String::new();
    loop {
        let (cols, rows) = terminal::size()?;
        let width = usize::from(cols.saturating_sub(4)).min(68);
        let left = cols.saturating_sub(width as u16) / 2;
        queue!(out, Clear(ClearType::All))?;
        let mut line = |row, text: &str, tint| -> io::Result<()> {
            queue!(out, MoveTo(left, row))?;
            if color {
                queue!(out, SetForegroundColor(tint))?;
            }
            queue!(out, Print(text), ResetColor)
        };
        let enabled = width >= 46 && rows >= 17;
        if !enabled {
            line(0, "Resize to 50 x 17 or press Esc.", Color::Yellow)?;
        } else {
            let rule = "─".repeat(width);
            line(
                1,
                &format!("nanoctl Labs{:>padding$}", VERSION, padding = width - 12),
                Color::Cyan,
            )?;
            line(2, &rule, Color::DarkGrey)?;
            line(
                3,
                &format!(
                    "    {:<padding$}{:>10}",
                    "Element",
                    "State",
                    padding = width - 14
                ),
                Color::DarkGrey,
            )?;
            let visible = elements.len().min(usize::from(rows - 14));
            let start = (cursor + 1).saturating_sub(visible);
            for (i, element) in elements.iter().enumerate().skip(start).take(visible) {
                let focus = cursor == i;
                let marker = if focus { "›" } else { " " };
                let checkbox = if state.pending.contains(element.id) {
                    "●"
                } else {
                    "○"
                };
                let badge = status(state, element.id).replace("->", "→");
                let tint = if focus {
                    Color::Cyan
                } else if badge.contains('→') {
                    Color::Yellow
                } else {
                    Color::Reset
                };
                line(
                    4 + (i - start) as u16,
                    &format!(
                        "{marker} {checkbox} {:<padding$}{badge:>10}",
                        element.title,
                        padding = width - 14
                    ),
                    tint,
                )?;
            }
            let row = 5 + visible as u16;
            let element = &elements[cursor];
            line(row, element.id, Color::Cyan)?;
            let mut description = element.description;
            for y in row + 1..=row + 2 {
                let end = description
                    .char_indices()
                    .nth(width)
                    .map_or(description.len(), |(limit, _)| {
                        description[..limit].rfind(' ').unwrap_or(limit)
                    });
                line(y, &description[..end], Color::Reset)?;
                description = description[end..].trim_start();
            }
            line(row + 3, element.tradeoff, Color::Reset)?;
            line(row + 4, &message, Color::Yellow)?;
            line(row + 5, &rule, Color::DarkGrey)?;
            line(
                row + 6,
                "↑↓ Move    Space Toggle    Esc Cancel",
                Color::Reset,
            )?;
            let count = state.applied.symmetric_difference(&state.pending).count();
            let action = if running {
                "Apply & restart agent"
            } else {
                "Apply"
            };
            let footer = if count == 0 {
                "No pending changes".to_owned()
            } else {
                format!("Enter {action}   ·   {count} pending")
            };
            line(
                row + 7,
                &footer,
                if count == 0 {
                    Color::DarkGrey
                } else {
                    Color::Cyan
                },
            )?;
        }
        out.flush()?;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        message.clear();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Ok(false),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Ok(false);
            }
            _ if !enabled => continue,
            KeyCode::Up => cursor = (cursor + elements.len() - 1) % elements.len(),
            KeyCode::Down => cursor = (cursor + 1) % elements.len(),
            KeyCode::Char(' ') if key.kind == KeyEventKind::Press => {
                let id = elements[cursor].id;
                let on = !state.pending.contains(id);
                if let Err(error) = set(&mut state.pending, id, on) {
                    message = error.to_string();
                }
            }
            KeyCode::Enter => return Ok(state.applied != state.pending),
            _ => {}
        }
    }
}
