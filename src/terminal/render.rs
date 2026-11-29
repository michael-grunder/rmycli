//! Terminal screen control, overlay popups, and Unicode-safe layout helpers.
use std::borrow::Cow;
use std::io::{self, Write};
use std::ops::Range;

use crossterm::{
    cursor, event, execute, queue,
    style::{
        Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor,
        SetForegroundColor,
    },
    terminal::{self, Clear, ClearType},
};
use unicode_width::UnicodeWidthChar;

use super::editor::Editor;
use crate::{input, prompt::Rendered};

pub(super) struct Screen {
    pub(super) row: u16,
}

impl Screen {
    pub(super) fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let (column, row) = match cursor::position() {
            Ok(position) => position,
            Err(error) => {
                let _ = terminal::disable_raw_mode();
                return Err(error);
            }
        };
        let mut screen = Self { row };
        // Preserve any unterminated shell output before starting our prompt.
        if column != 0 {
            execute!(io::stdout(), Print("\r\n"))?;
            screen.row = (row + 1).min(terminal::size()?.1.saturating_sub(1));
        }
        execute!(
            io::stdout(),
            event::EnableBracketedPaste,
            event::EnableFocusChange,
            event::PushKeyboardEnhancementFlags(
                event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | event::KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                    // All-keys mode reports base keys; without alternates,
                    // Shift+a would arrive as `a` and Shift+2 as `2`.
                    | event::KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
                    | event::KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
            )
        )?;
        Ok(screen)
    }

    pub(super) fn clear_input(&self, out: &mut impl Write) -> io::Result<()> {
        queue!(
            out,
            ResetColor,
            cursor::MoveTo(0, self.row),
            Clear(ClearType::FromCursorDown)
        )
    }

    pub(super) fn write_output(
        &mut self,
        out: &mut impl Write,
        lines: impl IntoIterator<Item = (String, bool)>,
        width: usize,
        height: u16,
    ) -> io::Result<()> {
        self.clear_input(out)?;
        for (text, bold) in lines {
            if bold {
                queue!(out, SetAttribute(Attribute::Bold))?;
            }
            for line in wrap(&text, width) {
                queue!(out, Print(fit(&line, width)), Print("\r\n"))?;
                self.row = (self.row + 1).min(height.saturating_sub(1));
            }
            if bold {
                queue!(out, SetAttribute(Attribute::NormalIntensity))?;
            }
        }
        Ok(())
    }

    /// Make room below the prompt only when assistance is visible. Newlines
    /// scroll real output into terminal scrollback without overwriting it.
    pub(super) fn reserve(
        &mut self,
        out: &mut impl Write,
        rows: usize,
        height: u16,
    ) -> io::Result<()> {
        let rows = u16::try_from(rows).unwrap_or(height).min(height);
        let scroll = (self.row + rows).saturating_sub(height);
        if scroll > 0 {
            queue!(out, cursor::MoveTo(0, height.saturating_sub(1)))?;
            for _ in 0..scroll {
                queue!(out, Print("\r\n"))?;
            }
            self.row -= scroll;
        }
        Ok(())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            ResetColor,
            cursor::MoveTo(0, self.row),
            Clear(ClearType::FromCursorDown),
            cursor::Show,
            event::PopKeyboardEnhancementFlags,
            event::DisableFocusChange,
            event::DisableBracketedPaste
        );
        let _ = terminal::disable_raw_mode();
    }
}

pub(super) struct Popup {
    pub(super) candidates: Vec<String>,
    pub(super) selected: usize,
    pub(super) span: Range<usize>,
}

impl Popup {
    pub(super) const fn cycle(&mut self, reverse: bool) {
        let len = self.candidates.len();
        self.selected = if reverse {
            (self.selected + len - 1) % len
        } else {
            (self.selected + 1) % len
        };
    }

    pub(super) fn accept(self, editor: &mut Editor) {
        editor.replace(self.span, &self.candidates[self.selected]);
    }

    pub(super) fn layout(
        &self,
        anchor: usize,
        row: usize,
        screen_width: usize,
        available: usize,
    ) -> PopupLayout {
        let rows = self
            .candidates
            .len()
            .min(8)
            .min(available.saturating_sub(2));
        let longest = self
            .candidates
            .iter()
            .map(|s| safe_display_width(s))
            .max()
            .unwrap_or(0);
        let width = (longest + 4).max(14).min(screen_width);
        PopupLayout {
            x: anchor.min(screen_width.saturating_sub(width)),
            y: row,
            width,
            rows,
            first: self
                .selected
                .saturating_sub(rows / 2)
                .min(self.candidates.len().saturating_sub(rows)),
        }
    }

    pub(super) fn draw(
        &self,
        out: &mut impl Write,
        anchor: usize,
        row: usize,
        screen_width: usize,
        available: usize,
    ) -> io::Result<()> {
        let area = self.layout(anchor, row, screen_width, available);
        if area.rows == 0 || area.width < 4 {
            return Ok(());
        }
        let title =
            format!(" {}/{} ", self.selected + 1, self.candidates.len());
        let title = fit(&title, area.width - 2);
        let border = format!(
            "┌{title}{}┐",
            "─".repeat(area.width - 2 - display_width(&title))
        );
        popup_line(out, area.x, area.y, &border, false)?;
        for offset in 0..area.rows {
            let index = area.first + offset;
            let label = fit(&safe(&self.candidates[index]), area.width - 4);
            let padding = " ".repeat(area.width - 4 - display_width(&label));
            popup_line(
                out,
                area.x,
                area.y + offset + 1,
                &format!("│ {label}{padding} │"),
                index == self.selected,
            )?;
        }
        popup_line(
            out,
            area.x,
            area.y + area.rows + 1,
            &format!("└{}┘", "─".repeat(area.width - 2)),
            false,
        )?;
        queue!(out, ResetColor)
    }
}

#[derive(Debug)]
pub(super) struct PopupLayout {
    pub(super) x: usize,
    pub(super) y: usize,
    pub(super) width: usize,
    pub(super) rows: usize,
    pub(super) first: usize,
}

pub(super) struct Help {
    pub(super) lines: Vec<String>,
    pub(super) offset: usize,
}

impl Help {
    pub(super) fn lines(&self, width: usize) -> Vec<String> {
        self.lines
            .iter()
            .flat_map(|line| wrap(line, width))
            .collect()
    }

    pub(super) fn draw(
        &self,
        out: &mut impl Write,
        row: usize,
        width: usize,
        available: usize,
    ) -> io::Result<()> {
        if width < 4 || available < 3 {
            return Ok(());
        }
        let lines = self.lines(width - 4);
        let rows = lines.len().min(12).min(available - 2);
        let first = self.offset.min(lines.len().saturating_sub(rows));
        let title = fit(
            &format!(
                " Help {}/{} • F1/Esc close • PgUp/PgDn ",
                first + 1,
                lines.len()
            ),
            width - 2,
        );
        popup_line(
            out,
            0,
            row,
            &format!(
                "┌{title}{}┐",
                "─".repeat(width - 2 - display_width(&title))
            ),
            false,
        )?;
        for (index, line) in lines[first..first + rows].iter().enumerate() {
            let line = fit(line, width - 4);
            popup_line(
                out,
                0,
                row + index + 1,
                &format!(
                    "│ {line}{} │",
                    " ".repeat(width - 4 - display_width(&line))
                ),
                false,
            )?;
        }
        popup_line(
            out,
            0,
            row + rows + 1,
            &format!("└{}┘", "─".repeat(width - 2)),
            false,
        )?;
        queue!(out, ResetColor)
    }
}

fn popup_line(
    out: &mut impl Write,
    x: usize,
    y: usize,
    text: &str,
    selected: bool,
) -> io::Result<()> {
    queue!(
        out,
        cursor::MoveTo(
            u16::try_from(x).unwrap_or(0),
            u16::try_from(y).unwrap_or(0)
        ),
        SetBackgroundColor(if selected {
            Color::DarkCyan
        } else {
            Color::DarkGrey
        }),
        SetForegroundColor(Color::White),
        Print(text)
    )
}

pub(super) fn draw_input(
    out: &mut impl Write,
    row: usize,
    line: &str,
    start: usize,
    prompt: &Rendered,
) -> io::Result<()> {
    queue!(out, cursor::MoveTo(0, u16::try_from(row).unwrap_or(0)))?;
    let mut printed = 0;
    for (range, color, italic) in &prompt.styles {
        let end = range.end.saturating_sub(start).min(line.len());
        if end > printed {
            queue!(out, SetForegroundColor(*color))?;
            if *italic {
                queue!(out, SetAttribute(Attribute::Italic))?;
            }
            queue!(out, Print(&line[printed..end]))?;
            if *italic {
                queue!(out, SetAttribute(Attribute::NoItalic))?;
            }
            printed = end;
        }
    }
    // Prompt styles must never leak into the command or its inline hint.
    queue!(
        out,
        SetForegroundColor(Color::White),
        Print(&line[printed..])
    )
}

pub(super) fn draw_line(
    out: &mut impl Write,
    row: usize,
    line: &str,
    color: Color,
) -> io::Result<()> {
    queue!(
        out,
        cursor::MoveTo(0, u16::try_from(row).unwrap_or(0)),
        SetForegroundColor(color),
        Print(line)
    )
}

fn char_display_width(c: char) -> usize {
    if c.is_control() {
        // escape_default emits printable ASCII sequences (\n, \u{1b}, etc.).
        c.escape_default().count()
    } else {
        c.width().unwrap_or(0)
    }
}

pub(super) fn display_width(text: &str) -> usize {
    text.chars().map(|c| c.width().unwrap_or(0)).sum()
}

pub(super) fn safe_display_width(text: &str) -> usize {
    text.chars().map(char_display_width).sum()
}

/// Clip without wrapping or splitting a Unicode character.
pub(super) fn fit(text: &str, width: usize) -> String {
    let mut used = 0;
    text.chars()
        .take_while(|c| {
            used += c.width().unwrap_or(0);
            used <= width
        })
        .collect()
}

pub(super) fn safe(text: &str) -> Cow<'_, str> {
    input::escape_controls(text)
}

pub(super) fn truncate(text: &str, width: usize) -> String {
    let mut line = String::new();
    let mut used = 0;
    for c in safe(text).chars() {
        let size = c.width().unwrap_or(0);
        if used + size > width && used > 0 {
            break;
        }
        line.push(c);
        used += size;
    }
    line
}

pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut result = vec![String::new()];
    let mut used = 0;
    for c in safe(text).chars() {
        let size = c.width().unwrap_or(0);
        if used + size > width && used > 0 {
            result.push(String::new());
            used = 0;
        }
        if let Some(line) = result.last_mut() {
            line.push(c);
        }
        used += size;
    }
    result
}

pub(super) fn viewport(
    line: &str,
    cursor: usize,
    width: usize,
) -> (String, usize, usize) {
    let mut start = 0;
    let mut column = safe_display_width(&line[..cursor]);
    for (index, c) in line[..cursor].char_indices() {
        if column < width {
            break;
        }
        column = column.saturating_sub(char_display_width(c));
        start = index + c.len_utf8();
    }
    (truncate(&line[start..], width), column, start)
}
