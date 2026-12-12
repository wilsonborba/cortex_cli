//! Inline terminal rendering. No alternate screen and no mouse capture.

use super::highlight::{Language, detect_language, render_diff_code};
use super::markdown::{MarkdownRenderOptions, MarkdownStream, render_document};
use super::slash::CommandSuggestion;
use crate::{core::terminal_text::clean, domain::services::chat::ChatState};
use crossterm::{
    cursor::{MoveTo, MoveToColumn, MoveUp, Show},
    event::{
        DisableBracketedPaste, EnableBracketedPaste, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute, queue,
    style::{Attribute, Color, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor},
    terminal::{Clear, ClearType, disable_raw_mode, enable_raw_mode},
};
use std::collections::hash_map::DefaultHasher;
use std::env;
use std::hash::{Hash, Hasher};
use std::{
    io::{self, Write},
    time::Duration,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[allow(dead_code)]
#[derive(Default)]
pub(crate) struct ModalFrame {
    rows: Vec<String>,
    geometry: (u16, u16),
}
#[allow(dead_code)]
impl ModalFrame {
    pub(crate) fn paint(
        &mut self,
        out: &mut impl Write,
        lines: Vec<String>,
        width: u16,
        height: u16,
    ) -> io::Result<()> {
        use unicode_width::UnicodeWidthChar;
        let rows = lines
            .into_iter()
            .take(height as usize)
            .map(|line| {
                let mut result = String::new();
                let mut used = 0;
                for c in clean(&line).chars() {
                    let n = c.width().unwrap_or(0);
                    if used + n >= width as usize {
                        break;
                    }
                    used += n;
                    result.push(c);
                }
                result
            })
            .collect::<Vec<_>>();
        let changed_geometry = self.geometry != (width, height);
        let mut frame = Vec::new();
        if changed_geometry {
            queue!(frame, Clear(ClearType::All), MoveTo(0, 0))?;
        }
        for index in 0..rows.len().max(self.rows.len()).min(height as usize) {
            if changed_geometry || rows.get(index) != self.rows.get(index) {
                crossterm::queue!(
                    frame,
                    MoveTo(0, index as u16),
                    Clear(ClearType::CurrentLine)
                )?;
                if let Some(line) = rows.get(index) {
                    write!(frame, "{line}")?;
                }
            }
        }
        if !frame.is_empty() {
            out.write_all(b"\x1b[?2026h")?;
            out.write_all(&frame)?;
            out.write_all(b"\x1b[?2026l")?;
            out.flush()?;
        }
        self.rows = rows;
        self.geometry = (width, height);
        Ok(())
    }
}

/// A short keyboard modal restores the underlying inline conversation on exit.
pub(crate) fn modal<W: Write, T>(
    out: &mut W,
    body: impl FnOnce(&mut W) -> io::Result<T>,
) -> io::Result<T> {
    execute!(
        out,
        crossterm::terminal::EnterAlternateScreen,
        Clear(ClearType::All),
        crossterm::cursor::MoveTo(0, 0)
    )?;
    let result = body(out);
    let restored = execute!(out, crossterm::terminal::LeaveAlternateScreen);
    match result {
        Ok(value) => {
            restored?;
            Ok(value)
        }
        Err(error) => {
            let _ = restored;
            Err(error)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatsBarColor {
    Input,
    Output,
    Success,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatsDisplayLine {
    Text(String),
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    Bar {
        label: String,
        value: String,
        current: u64,
        total: u64,
        color: StatsBarColor,
    },
}

pub fn recording_meter(
    elapsed: Duration,
    levels: Option<crate::dal::local::voice::RecordingLevels>,
    compact: bool,
    hold_mode: bool,
) -> String {
    let (filled, state) = match levels {
        None => (0, "No input"),
        Some(level) if level.rms < 0.003 => (0, "Quiet/silent"),
        Some(level) => {
            let db = 20.0 * level.rms.max(0.000001).log10();
            (
                (((db + 60.0) / 60.0 * 8.0).ceil() as usize).clamp(1, 8),
                if level.peak >= 0.98 { "Loud" } else { "Input" },
            )
        }
    };
    let bars = if compact { 3 } else { 8 };
    let fill = filled * bars / 8;
    let bar = format!("[{}{}]", "#".repeat(fill), "-".repeat(bars - fill));
    if compact {
        let state = if state == "Quiet/silent" {
            "Quiet"
        } else {
            state
        };
        format!(
            "Recording Esc {state} {} {bar}",
            crate::core::duration::elapsed(elapsed)
        )
    } else {
        format!(
            "Recording {} {bar} {state} · {} · Esc cancels",
            crate::core::duration::elapsed(elapsed),
            if hold_mode {
                "release Space to transcribe"
            } else {
                "pause after Space to transcribe"
            }
        )
    }
}

pub struct RawTerminal {
    keyboard_enhancement: bool,
    reset_color: bool,
}
impl RawTerminal {
    pub fn enter(output: &mut impl Write) -> io::Result<Self> {
        enable_raw_mode()?;
        let keyboard_enhancement =
            crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
        let guard = Self {
            keyboard_enhancement,
            reset_color: env::var_os("NO_COLOR").is_none(),
        };
        execute!(output, EnableBracketedPaste)?;
        if keyboard_enhancement {
            execute!(
                output,
                PushKeyboardEnhancementFlags(
                    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                )
            )?;
        }
        Ok(guard)
    }

    pub fn reports_key_releases(&self) -> bool {
        self.keyboard_enhancement
    }
}
impl Drop for RawTerminal {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        if self.keyboard_enhancement {
            let _ = execute!(
                io::stdout(),
                PopKeyboardEnhancementFlags,
                DisableBracketedPaste,
                Show
            );
        } else {
            let _ = execute!(io::stdout(), DisableBracketedPaste, Show);
        }
        if self.reset_color {
            let _ = execute!(io::stdout(), ResetColor);
        }
    }
}

#[derive(Default)]
pub struct Editor {
    pub text: String,
    pub cursor: usize,
    preferred_column: Option<usize>,
}
impl Editor {
    pub fn insert(&mut self, text: &str) {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let text = clean(&normalized);
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
        self.preferred_column = None;
    }
    pub fn left(&mut self) {
        self.cursor = self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0);
        self.preferred_column = None;
    }
    pub fn right(&mut self) {
        if let Some(grapheme) = self.text[self.cursor..].graphemes(true).next() {
            self.cursor += grapheme.len();
        }
        self.preferred_column = None;
    }
    pub fn backspace(&mut self) {
        let end = self.cursor;
        self.left();
        self.text.drain(self.cursor..end);
        self.preferred_column = None;
    }
    pub fn delete(&mut self) {
        if let Some(grapheme) = self.text[self.cursor..].graphemes(true).next() {
            self.text.drain(self.cursor..self.cursor + grapheme.len());
        }
        self.preferred_column = None;
    }
    pub fn up(&mut self, width: usize) {
        self.move_vertical(width, -1);
    }
    pub fn down(&mut self, width: usize) {
        self.move_vertical(width, 1);
    }
    pub fn home(&mut self) {
        self.cursor = 0;
        self.preferred_column = None;
    }
    pub fn end(&mut self) {
        self.cursor = self.text.len();
        self.preferred_column = None;
    }
    fn move_vertical(&mut self, width: usize, direction: isize) {
        let positions = visual_positions(&self.text, width.max(1));
        let Some((_, row, column)) = positions
            .iter()
            .find(|(offset, _, _)| *offset == self.cursor)
        else {
            return;
        };
        let desired = *self.preferred_column.get_or_insert(*column);
        let target = if direction < 0 {
            row.saturating_sub(1)
        } else {
            row + 1
        };
        if target == *row {
            return;
        }
        if let Some((offset, _, _)) = positions
            .iter()
            .filter(|(_, candidate_row, _)| *candidate_row == target)
            .min_by_key(|(_, _, candidate_column)| candidate_column.abs_diff(desired))
        {
            self.cursor = *offset;
        }
    }
    pub fn take(&mut self) -> String {
        self.cursor = 0;
        self.preferred_column = None;
        std::mem::take(&mut self.text)
    }
}

pub fn clipped(text: &str, cells: usize) -> String {
    let text = clean(text).replace('\n', " ");
    let mut out = String::new();
    for c in text.chars() {
        let mut next = out.clone();
        next.push(c);
        if next.width() > cells {
            break;
        }
        out = next;
    }
    out
}

pub fn wrapped(text: &str, cells: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut row = String::new();
    for character in clean(text).replace('\t', "    ").chars() {
        if character == '\n' {
            rows.push(std::mem::take(&mut row));
            continue;
        }
        let mut next = row.clone();
        next.push(character);
        if next.width() > cells && !row.is_empty() {
            rows.push(row);
            row = character.to_string();
        } else {
            row = next;
        }
    }
    if !row.is_empty() {
        rows.push(row);
    }
    rows
}

pub fn editor_view(editor: &Editor, columns: usize, max_rows: usize) -> (String, u16, u16) {
    // Keep 2 cells for the "› " / "  " prefix and 1 spare cell so every line
    // fits strictly under `columns` without terminal auto-wrap.
    let width = columns.saturating_sub(3).max(1);
    let (rows, cursor_row, cursor_column) = editor_rows(editor, width);
    let max_rows = max_rows.max(1);
    if max_rows == 1 {
        let start = cursor_row.min(rows.len().saturating_sub(1));
        let row = format!("› {}", rows[start]);
        return (
            row,
            (2 + cursor_column).min(columns.saturating_sub(1)) as u16,
            0,
        );
    }
    let start = cursor_row.saturating_sub(max_rows - 1);
    let end = (start + max_rows).min(rows.len());
    let mut rendered = Vec::with_capacity(max_rows);
    if start > 0 {
        rendered.push("  ↑ more above".to_owned());
    }
    rendered.extend(
        rows[start..end]
            .iter()
            .enumerate()
            .map(|(index, row)| format!("{}{}", if index == 0 { "› " } else { "  " }, row)),
    );
    if end < rows.len() {
        rendered.push("  ↓ more below".to_owned());
    }
    let cursor_screen_row = usize::from(start > 0) + cursor_row.saturating_sub(start);
    let cursor_x = 2 + cursor_column;
    (
        rendered.join("\n"),
        cursor_x.min(columns.saturating_sub(1)) as u16,
        cursor_screen_row as u16,
    )
}

fn editor_rows(editor: &Editor, width: usize) -> (Vec<String>, usize, usize) {
    let mut rows = vec![String::new()];
    let mut column = 0usize;
    let mut cursor = (0usize, 0usize);
    for (offset, grapheme) in editor.text.grapheme_indices(true) {
        if offset == editor.cursor {
            cursor = (rows.len() - 1, column);
        }
        if grapheme == "\n" {
            rows.push(String::new());
            column = 0;
            continue;
        }
        if column >= width {
            rows.push(String::new());
            column = 0;
        }
        if grapheme == "\t" {
            let spaces = 4 - column % 4;
            for _ in 0..spaces {
                if column >= width {
                    rows.push(String::new());
                    column = 0;
                }
                rows.last_mut().unwrap().push(' ');
                column += 1;
            }
            continue;
        }
        let cells = grapheme.width();
        if column + cells > width && column > 0 {
            rows.push(String::new());
            column = 0;
        }
        rows.last_mut().unwrap().push_str(grapheme);
        column += cells;
    }
    if editor.cursor == editor.text.len() {
        if column >= width {
            rows.push(String::new());
            column = 0;
        }
        cursor = (rows.len() - 1, column);
    }
    (rows, cursor.0, cursor.1)
}

fn visual_positions(text: &str, width: usize) -> Vec<(usize, usize, usize)> {
    let mut positions = Vec::new();
    let mut row = 0usize;
    let mut column = 0usize;
    for (offset, grapheme) in text.grapheme_indices(true) {
        if grapheme == "\n" {
            positions.push((offset, row, column));
            row += 1;
            column = 0;
            continue;
        }
        if column >= width {
            row += 1;
            column = 0;
        }
        positions.push((offset, row, column));
        if grapheme == "\t" {
            for _ in 0..(4 - column % 4) {
                if column >= width {
                    row += 1;
                    column = 0;
                }
                column += 1;
            }
        } else {
            let cells = grapheme.width();
            if column + cells > width && column > 0 {
                row += 1;
                column = 0;
            }
            column += cells;
        }
    }
    if column >= width {
        row += 1;
        column = 0;
    }
    positions.push((text.len(), row, column));
    positions
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ThemeColors {
    pub(crate) prompt: Color,
    pub(crate) command: Color,
    pub(crate) chrome: Color,
    pub(crate) placeholder: Color,
    pub(crate) text: Color,
    pub(crate) path: Color,
    pub(crate) success: Color,
    pub(crate) pending: Color,
    pub(crate) failure: Color,
    pub(crate) composer: Color,
    pub(crate) user_turn: Color,
    pub(crate) added: Color,
    pub(crate) removed: Color,
}

fn display_pad(value: &str, width: usize) -> String {
    let padding = width.saturating_sub(value.width());
    format!("{value}{}", " ".repeat(padding))
}

fn display_wrap(value: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    for grapheme in UnicodeSegmentation::graphemes(value, true) {
        if !current.is_empty() && current.width() + grapheme.width() > width {
            lines.push(std::mem::take(&mut current));
        }
        current.push_str(grapheme);
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

pub(crate) fn display_wrap_words(value: &str, width: usize) -> Vec<String> {
    display_wrap_words_with_first_width(value, width, width)
}

pub(crate) fn display_wrap_words_with_first_width(
    value: &str,
    first_width: usize,
    rest_width: usize,
) -> Vec<String> {
    let first_width = first_width.max(1);
    let rest_width = rest_width.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in value.split_whitespace() {
        let active_width = if lines.is_empty() {
            first_width
        } else {
            rest_width
        };
        if word.width() > active_width {
            if !current.is_empty() {
                lines.push(std::mem::take(&mut current));
                let next_width = if lines.is_empty() {
                    first_width
                } else {
                    rest_width
                };
                if word.width() > next_width {
                    lines.extend(display_wrap(word, next_width));
                } else {
                    current.push_str(word);
                }
            } else {
                lines.extend(display_wrap(word, active_width));
            }
            continue;
        }
        let required = word.width() + usize::from(!current.is_empty());
        if current.width() + required > active_width {
            lines.push(std::mem::take(&mut current));
            let next_width = if lines.is_empty() {
                first_width
            } else {
                rest_width
            };
            if word.width() > next_width {
                lines.extend(display_wrap(word, next_width));
                continue;
            }
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

pub(crate) fn supports_truecolor_env(colorterm: &str) -> bool {
    let trimmed = colorterm.trim();
    trimmed.eq_ignore_ascii_case("truecolor") || trimmed.eq_ignore_ascii_case("24bit")
}

pub(crate) fn supports_truecolor() -> bool {
    env::var("COLORTERM").is_ok_and(|value| supports_truecolor_env(&value))
}

const fn neutral_grey(truecolor: bool, rgb: u8, ansi: u8) -> Color {
    if truecolor {
        Color::Rgb {
            r: rgb,
            g: rgb,
            b: rgb,
        }
    } else {
        Color::AnsiValue(ansi)
    }
}

pub(crate) fn dark_theme_colors(truecolor: bool) -> ThemeColors {
    ThemeColors {
        prompt: neutral_grey(truecolor, 168, 248),
        command: if truecolor {
            Color::Rgb {
                r: 147,
                g: 184,
                b: 245,
            }
        } else {
            Color::AnsiValue(111)
        },
        chrome: neutral_grey(truecolor, 118, 242),
        placeholder: neutral_grey(truecolor, 136, 244),
        text: neutral_grey(truecolor, 224, 253),
        path: if truecolor {
            Color::Rgb {
                r: 137,
                g: 180,
                b: 250,
            }
        } else {
            Color::AnsiValue(110)
        },
        success: if truecolor {
            Color::Rgb {
                r: 180,
                g: 189,
                b: 104,
            }
        } else {
            Color::AnsiValue(114)
        },
        pending: if truecolor {
            Color::Rgb {
                r: 217,
                g: 189,
                b: 122,
            }
        } else {
            Color::AnsiValue(180)
        },
        failure: if truecolor {
            Color::Rgb {
                r: 231,
                g: 150,
                b: 145,
            }
        } else {
            Color::AnsiValue(174)
        },
        composer: neutral_grey(truecolor, 38, 235),
        user_turn: neutral_grey(truecolor, 48, 236),
        added: if truecolor {
            Color::Rgb {
                r: 34,
                g: 58,
                b: 43,
            }
        } else {
            Color::AnsiValue(22)
        },
        removed: if truecolor {
            Color::Rgb {
                r: 74,
                g: 34,
                b: 29,
            }
        } else {
            Color::AnsiValue(52)
        },
    }
}

pub(crate) fn light_theme_colors(truecolor: bool) -> ThemeColors {
    ThemeColors {
        prompt: neutral_grey(truecolor, 96, 241),
        command: if truecolor {
            Color::Rgb {
                r: 44,
                g: 92,
                b: 162,
            }
        } else {
            Color::AnsiValue(25)
        },
        chrome: neutral_grey(truecolor, 110, 243),
        placeholder: neutral_grey(truecolor, 122, 244),
        text: neutral_grey(truecolor, 36, 235),
        path: if truecolor {
            Color::Rgb {
                r: 40,
                g: 94,
                b: 134,
            }
        } else {
            Color::AnsiValue(24)
        },
        success: if truecolor {
            Color::Rgb {
                r: 98,
                g: 111,
                b: 34,
            }
        } else {
            Color::AnsiValue(28)
        },
        pending: if truecolor {
            Color::Rgb {
                r: 121,
                g: 85,
                b: 14,
            }
        } else {
            Color::AnsiValue(130)
        },
        failure: if truecolor {
            Color::Rgb {
                r: 153,
                g: 63,
                b: 69,
            }
        } else {
            Color::AnsiValue(124)
        },
        composer: neutral_grey(truecolor, 238, 255),
        user_turn: neutral_grey(truecolor, 228, 254),
        added: if truecolor {
            Color::Rgb {
                r: 216,
                g: 236,
                b: 220,
            }
        } else {
            Color::AnsiValue(194)
        },
        removed: if truecolor {
            Color::Rgb {
                r: 245,
                g: 221,
                b: 221,
            }
        } else {
            Color::AnsiValue(224)
        },
    }
}

pub(crate) fn terminal_theme_for(colorfgbg: Option<&str>, truecolor: bool) -> Option<ThemeColors> {
    let background = colorfgbg?
        .rsplit(';')
        .next()?
        .parse::<u8>()
        .ok()?;
    let dark = background == 0;
    let light = matches!(background, 7 | 15);
    if !dark && !light {
        return None;
    }
    Some(if dark {
        dark_theme_colors(truecolor)
    } else {
        light_theme_colors(truecolor)
    })
}

fn user_band_style_for(
    colour: bool,
    theme: Option<ThemeColors>,
    truecolor: bool,
) -> Option<(Color, Option<Color>)> {
    if !colour {
        return None;
    }
    let palette = theme.unwrap_or_else(|| dark_theme_colors(truecolor));
    Some((palette.user_turn, Some(palette.text)))
}

#[cfg(test)]
fn user_band_style(colour: bool, theme: Option<ThemeColors>) -> Option<(Color, Option<Color>)> {
    user_band_style_for(colour, theme, supports_truecolor())
}

fn composer_band_style_for(
    colour: bool,
    theme: Option<ThemeColors>,
    truecolor: bool,
) -> Option<(Color, Option<Color>)> {
    if !colour {
        return None;
    }
    let palette = theme.unwrap_or_else(|| dark_theme_colors(truecolor));
    Some((palette.composer, Some(palette.text)))
}

pub(crate) fn semantic_color(
    theme: Option<ThemeColors>,
    color: fn(ThemeColors) -> Color,
    fallback: Color,
) -> Color {
    theme.map(color).unwrap_or(fallback)
}

pub(super) fn visible_literal(text: &str) -> String {
    let mut visible = String::new();
    for character in text.chars() {
        match character {
            '\n' => visible.push_str("\\n"),
            '\r' => visible.push_str("\\r"),
            '\t' => visible.push_str("\\t"),
            character
                if character.is_control()
                    || matches!(
                        character,
                        '\u{200e}'
                            | '\u{200f}'
                            | '\u{202a}'..='\u{202e}'
                            | '\u{2066}'..='\u{2069}'
                    ) =>
            {
                visible.push_str(&format!("\\u{{{:x}}}", u32::from(character)));
            }
            character => visible.push(character),
        }
    }
    visible
}

pub(crate) fn wrapped_indented(text: &str, cells: usize) -> Vec<String> {
    let indent_len = text.chars().take_while(|c| *c == ' ').count();
    let indent = &text[..indent_len];
    let body = &text[indent_len..];
    // For numbered diff lines like `  12 + code` or `  12 - code`, align
    // wrapped continuation rows cleanly under the code column.
    let continuation_indent = if let Some((num, rest)) = body.split_once(' ')
        && !num.is_empty()
        && num.bytes().all(|b| b.is_ascii_digit())
        && (rest.starts_with("+ ") || rest.starts_with("- ") || rest.starts_with("  "))
    {
        format!("{indent}{}   ", " ".repeat(num.len()))
    } else {
        indent.to_owned()
    };

    let first_width = cells.saturating_sub(indent_len).max(1);
    let cont_width = cells.saturating_sub(continuation_indent.width()).max(1);
    if body.is_empty() {
        return vec![indent.to_owned()];
    }
    if !body.contains(' ') {
        return wrapped(body, first_width)
            .into_iter()
            .enumerate()
            .map(|(i, line)| {
                if i == 0 {
                    format!("{indent}{line}")
                } else {
                    format!("{continuation_indent}{line}")
                }
            })
            .collect();
    }

    let mut rows = Vec::new();
    let mut current = String::new();
    let mut limit = first_width;
    let mut active_indent = indent;
    for token in body.split_inclusive(' ') {
        let trimmed = token.trim_end_matches(' ');
        if trimmed.width() > limit {
            if !current.is_empty() {
                rows.push(format!("{active_indent}{}", current.trim_end()));
                current.clear();
                limit = cont_width;
                active_indent = &continuation_indent;
            }
            for part in wrapped(trimmed, limit) {
                if part.width() >= limit {
                    rows.push(format!("{active_indent}{part}"));
                    limit = cont_width;
                    active_indent = &continuation_indent;
                } else {
                    current = part;
                }
            }
            if token.ends_with(' ') && current.width() < limit {
                current.push(' ');
            }
            continue;
        }
        if !current.is_empty() && current.width() + trimmed.width() > limit {
            rows.push(format!("{active_indent}{}", current.trim_end()));
            current.clear();
            limit = cont_width;
            active_indent = &continuation_indent;
        }
        current.push_str(token);
    }
    if !current.is_empty() || rows.is_empty() {
        rows.push(format!("{active_indent}{}", current.trim_end()));
    }
    rows
}

/// POSIX argument quoting for printable argv. Controls retain the
/// explicit JSON preview instead of pretending an escaped string is literal.
pub(crate) fn command_preview(argv: &[serde_json::Value]) -> Option<String> {
    if argv.is_empty() {
        return None;
    }
    argv.iter()
        .enumerate()
        .map(|(index, argument)| {
            let value = argument.as_str()?;
            if visible_literal(value) != value {
                return None;
            }
            Some(
                if !value.is_empty()
                    && !(index == 0
                        && (value.contains('=')
                            || matches!(
                                value,
                                "if" | "then"
                                    | "else"
                                    | "elif"
                                    | "fi"
                                    | "for"
                                    | "while"
                                    | "until"
                                    | "do"
                                    | "done"
                                    | "case"
                                    | "esac"
                                    | "in"
                                    | "time"
                                    | "function"
                                    | "select"
                                    | "coproc"
                            )))
                    && value
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "_-./:@%=+,".contains(c))
                {
                    value.to_owned()
                } else {
                    format!("'{}'", value.replace('\'', "'\\''"))
                },
            )
        })
        .collect::<Option<Vec<_>>>()
        .map(|parts| parts.join(" "))
}

fn operation_outcome(entry: &crate::domain::services::chat::OperationTranscriptEntry) -> String {
    let first = entry
        .output
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(str::trim)
        .unwrap_or("No output");
    if matches!(
        entry.status.as_str(),
        "Failed"
            | "Denied"
            | "Not executed"
            | "Not run"
            | "Outcome unknown"
            | "Stopped at time limit"
    ) {
        return format!("{} · {}", entry.status, clipped(first, 64));
    }
    match entry.kind.as_str() {
        "Read" => {
            if first == "No lines in the requested range." {
                return "No lines in the requested range".to_owned();
            }
            let count = entry
                .output
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count();
            let unit = if count == 1 { "line" } else { "lines" };
            format!("{count} {unit}")
        }
        "Search" => {
            if first == "No matches found." {
                return first.to_owned();
            }
            let count = entry
                .output
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count();
            let unit = if count == 1 { "match" } else { "matches" };
            format!("{count} {unit} · {}", clipped(first, 48))
        }
        "Command" => {
            if let Some(msg) = super::transcript::is_no_matches_output(entry) {
                return msg.to_owned();
            }
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(entry.output.trim()) {
                if val["status"] == "running"
                    && let Some(pid) = val["pid"].as_u64()
                {
                    let cwd = val["cwd"].as_str().unwrap_or(".");
                    return format!("running (PID {pid}) in {}", visible_literal(cwd));
                }
                if val.get("exit_code").is_some()
                    || val.get("outcome_kind").is_some()
                    || val.get("status").is_some()
                {
                    let mut outcome = if let Some(code) = val["exit_code"].as_i64() {
                        format!("exit {code}")
                    } else if let Some(sig) = val["signal"].as_i64() {
                        format!("signal {sig}")
                    } else if let Some(status) = val["status"].as_str() {
                        clean(status)
                    } else {
                        clean(&entry.status)
                    };
                    if let Some(stdout) = val["stdout"]
                        .as_str()
                        .and_then(|s| s.lines().find(|line| !line.trim().is_empty()))
                    {
                        outcome.push_str(&format!(" · stdout: {}", clipped(&clean(stdout), 48)));
                    }
                    if let Some(stderr) = val["stderr"]
                        .as_str()
                        .and_then(|s| s.lines().find(|line| !line.trim().is_empty()))
                    {
                        outcome.push_str(&format!(" · {}", clipped(&clean(stderr), 48)));
                    }
                    return outcome;
                }
            }
            let exit = entry
                .output
                .strip_prefix("exit code: ")
                .and_then(|rest| rest.lines().next())
                .unwrap_or("unknown");
            let stdout = entry
                .output
                .split_once("stdout:\n")
                .map(|(_, rest)| rest.split_once("\nstderr:\n").map_or(rest, |x| x.0))
                .unwrap_or("")
                .lines()
                .find(|line| !line.trim().is_empty());
            let stderr = entry
                .output
                .split_once("stderr:\n")
                .and_then(|(_, rest)| rest.lines().find(|line| !line.trim().is_empty()));
            let mut outcome = if entry.status.starts_with("signal ") {
                entry.status.clone()
            } else {
                format!("exit {exit}")
            };
            if let Some(line) = stdout {
                outcome.push_str(&format!(" · stdout: {}", clipped(line, 48)));
            }
            if let Some(line) = stderr {
                outcome.push_str(&format!(" · stderr: {}", clipped(line, 40)));
            }
            outcome
        }
        "File change" => {
            let summary = entry
                .output
                .lines()
                .find(|line| line.starts_with("Updated "))
                .and_then(|line| line.rsplit_once(" +"))
                .map(|(_, counts)| format!("+{counts}"))
                .unwrap_or_else(|| clipped(first, 48));
            format!("{} · {}", entry.status, summary)
        }
        _ => format!("{} · {}", entry.status, clipped(first, 48)),
    }
}

fn operation_outcome_color(
    entry: &crate::domain::services::chat::OperationTranscriptEntry,
    theme: Option<ThemeColors>,
) -> Color {
    if super::transcript::is_no_matches_output(entry).is_some() {
        return theme.map_or(Color::Reset, |theme| theme.chrome);
    }
    if entry.kind == "Command"
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(entry.output.trim())
    {
        if val["status"] == "running" {
            return theme.map_or(Color::Green, |theme| theme.success);
        }
        if val["outcome_kind"] == "failed"
            || val["exit_code"].as_i64().is_some_and(|code| code != 0)
            || val["signal"].as_i64().is_some_and(|sig| sig > 0)
        {
            return theme.map_or(Color::Red, |theme| theme.failure);
        }
        if val["exit_code"].as_i64() == Some(0) {
            return theme.map_or(Color::Green, |theme| theme.success);
        }
    }
    if entry.status.starts_with("signal ")
        || entry.status == "Denied"
        || entry.status == "Failed"
        || entry.status == "Not executed"
        || entry.status == "Not run"
        || entry.status == "Outcome unknown"
        || entry.status == "Stopped at time limit"
        || entry
            .status
            .strip_prefix("exit code ")
            .and_then(|code| code.parse::<i32>().ok())
            .is_some_and(|code| code != 0)
    {
        theme.map_or(Color::Red, |theme| theme.failure)
    } else if entry.status == "Applied"
        || entry
            .status
            .strip_prefix("exit code ")
            .and_then(|code| code.parse::<i32>().ok())
            .is_some_and(|code| code == 0)
    {
        theme.map_or(Color::Green, |theme| theme.success)
    } else {
        theme.map_or(Color::Reset, |theme| theme.chrome)
    }
}

pub fn activity_lines(
    state: &ChatState,
    expanded: bool,
    elapsed: Option<Duration>,
    height: usize,
) -> Vec<String> {
    let mut log = WorkLog::default();
    log.snapshot(state);
    let mut lines = if expanded {
        log.page(0, height.saturating_sub(4).max(1), usize::MAX, false)
    } else {
        vec![]
    };
    lines.extend(active_status(state, elapsed, expanded));
    lines
}

fn action_task_description(
    request: &crate::domain::models::tools::ToolRequest,
) -> (String, String) {
    use crate::domain::models::tools::ToolName;
    match request.name {
        ToolName::ViewFile => (
            "Read".into(),
            visible_literal(request.arguments["path"].as_str().unwrap_or("file")),
        ),
        ToolName::GrepSearch => {
            let paths = request.arguments["paths"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(visible_literal)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let query = visible_literal(request.arguments["query"].as_str().unwrap_or(""));
            ("Search".into(), format!("{query:?} in {paths}"))
        }
        ToolName::RunCommand => {
            if let Some(root) = inspection_root(request) {
                return ("Inspect directory metadata".into(), visible_literal(root));
            }
            let cwd = visible_literal(request.arguments["cwd"].as_str().unwrap_or("."));
            let argv = request.arguments["argv"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let command = command_preview(&argv)
                .unwrap_or_else(|| serde_json::to_string(&argv).unwrap_or_else(|_| "[]".into()));
            (
                "Run".into(),
                crate::core::terminal_text::tool_display(&format!("{command} · {cwd}")),
            )
        }
        ToolName::ReplaceFileContent => (
            "Change".into(),
            visible_literal(request.arguments["path"].as_str().unwrap_or("file")),
        ),
        ToolName::InvokeSubagent => (
            "Delegate".into(),
            visible_literal(request.arguments["role"].as_str().unwrap_or("task")),
        ),
        ToolName::RequestDecision => (
            "Decision".into(),
            visible_literal(request.arguments["question"].as_str().unwrap_or("")),
        ),
        ToolName::ProcessStatus => (
            "Check process".into(),
            visible_literal(
                request
                    .arguments
                    .get("process_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
                    .or_else(|| {
                        request
                            .arguments
                            .get("pid")
                            .and_then(|v| v.as_u64())
                            .map(|n| n.to_string())
                    })
                    .as_deref()
                    .unwrap_or("unknown"),
            ),
        ),
        ToolName::ProcessStop => (
            "Stop process".into(),
            visible_literal(
                request
                    .arguments
                    .get("process_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
                    .or_else(|| {
                        request
                            .arguments
                            .get("pid")
                            .and_then(|v| v.as_u64())
                            .map(|n| n.to_string())
                    })
                    .as_deref()
                    .unwrap_or("unknown"),
            ),
        ),
    }
}

pub fn saved_tool_proposal(request: &crate::domain::models::tools::ToolRequest) -> Vec<String> {
    let (verb, target) = action_task_description(request);
    let mut lines = vec![format!("Saved proposal · {verb} {target}")];
    if request.name == crate::domain::models::tools::ToolName::RunCommand {
        let argv = request.arguments["argv"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if let Some(command) = command_preview(&argv) {
            lines.push(format!("Exact command: {command}"));
        }
        lines.push(format!(
            "Working directory: {}",
            visible_literal(request.arguments["cwd"].as_str().unwrap_or("."))
        ));
    }
    lines
        .into_iter()
        .map(|line| crate::core::terminal_text::tool_display(&line))
        .collect()
}

fn spinner_glyph(elapsed: Duration) -> &'static str {
    if env::var_os("CORTEX_SCREEN_READER").as_deref() == Some(std::ffi::OsStr::new("1")) {
        return "•";
    }
    let step = (elapsed.as_millis() / 125) as usize;
    if env::var("TERM").is_ok_and(|term| term == "dumb") {
        const ASCII: [&str; 4] = ["-", "\\", "|", "/"];
        return ASCII[step % ASCII.len()];
    }
    const BRAILLE: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    BRAILLE[step % BRAILLE.len()]
}

fn format_spinner_elapsed(duration: Duration) -> String {
    if duration < Duration::from_secs(10) && duration.subsec_millis() > 0 {
        format!("{:.1}s", duration.as_secs_f64())
    } else {
        crate::core::duration::elapsed(duration)
    }
}

fn active_status(state: &ChatState, elapsed: Option<Duration>, expanded: bool) -> Vec<String> {
    if elapsed.is_none() || state.complete {
        return Vec::new();
    }
    let spinner = elapsed.map(spinner_glyph).unwrap_or("•");
    if let Some(action) = state.pending_action.as_ref() {
        let (verb, target) = action_task_description(&action.request);
        let status = if action
            .assessment
            .as_ref()
            .is_some_and(|gate| gate.pending())
        {
            "Assessing command; nothing dispatched"
        } else {
            match action.receipt.status.as_str() {
                "pending" => "Waiting for approval",
                "claimed" | "running" => "Running",
                other => other,
            }
        };
        let elapsed = elapsed
            .map(|duration| format!(" · {}", format_spinner_elapsed(duration)))
            .unwrap_or_default();
        vec![format!("  {spinner} {status} · {verb} {target}{elapsed}")]
    } else if state.complete {
        Vec::new()
    } else if let Some(time) = elapsed {
        let fallback_activity = expanded
            .then(|| {
                state
                    .activity
                    .iter()
                    .rev()
                    .find(|entry| !activity_is_diagnostic(entry))
                    .map(|entry| activity_summary(entry))
            })
            .flatten();
        let task_owned;
        let task = if state.pending_decision.is_some() {
            "Waiting for your decision"
        } else if state.execution_waiting {
            "Waiting for previous operation"
        } else if state.child_id.is_some() {
            "Waiting for child task"
        } else if state.active_tool.is_some() {
            "Returning tool result"
        } else if let Some(task) = state.task {
            task
        } else if let Some(summary) = fallback_activity {
            task_owned = summary;
            &task_owned
        } else {
            match state.stage.as_str() {
                "answer" => "Generating response",
                "gather" | "assemble" => "Loading context",
                "model_load" | "loading_model" => "Loading model",
                "think" => "Reasoning",
                "save" => "Saving conversation",
                _ => "Contacting Cortex",
            }
        };
        let mut line = format!("  {spinner} {task} · {}", format_spinner_elapsed(time));
        if expanded && let Some(expected) = state.expected_ms.filter(|n| *n > 0) {
            line.push_str(&format!(
                "  recent average {}",
                crate::core::duration::milliseconds(expected)
            ));
        }
        vec![line]
    } else {
        Vec::new()
    }
}

/// Only the work view owns these lines. Redrawing or closing it never commits
/// them to terminal scrollback. Keep memory bounded for long-running sessions.
#[derive(Default)]
pub(crate) struct WorkLog {
    lines: std::collections::VecDeque<(String, bool, u64)>,
    sequence: u64,
    bytes: usize,
    truncated: bool,
}

impl WorkLog {
    fn push(&mut self, text: &str) {
        self.add(text, false);
    }

    fn add(&mut self, text: &str, diagnostic: bool) {
        for row in clean(text).lines() {
            let line = row.to_owned();
            self.bytes += line.len();
            self.sequence = self.sequence.saturating_add(1);
            self.lines.push_back((line, diagnostic, self.sequence));
            while self.lines.len() > 16384 || self.bytes > 4 * 1024 * 1024 {
                if let Some(removed) = self.lines.pop_front() {
                    self.bytes -= removed.0.len();
                    self.truncated = true;
                }
            }
        }
    }

    fn result(&mut self, entry: &crate::domain::services::chat::OperationTranscriptEntry) {
        if super::transcript::directory_measurement(entry).is_some() {
            self.add(&format!("Exact command: {}", entry.target), true);
        }
        self.push(&operation_header(entry));
        self.push(&format!("  ⎿ {}", operation_outcome(entry)));
        for line in operation_output_lines(entry) {
            self.push(&format!("    {line}"));
        }
    }

    fn snapshot(&mut self, state: &ChatState) {
        for entry in &state.activity {
            self.activity(entry);
        }
        for notice in &state.notices {
            self.push(&format!("  ! Notice {notice}"));
        }
        for operation in &state.operations {
            self.result(operation);
        }
    }

    fn activity(&mut self, text: &str) {
        self.add(&activity_summary(text), activity_is_diagnostic(text));
        if let Some(details) = context_coverage_details(text) {
            if let Some(values) = details.as_object() {
                for (key, value) in values {
                    self.add(
                        &format!("Context · {}: {}", key.replace('_', " "), value),
                        true,
                    );
                }
            }
        }
    }

    #[cfg(test)]
    fn rows(&self, width: usize, diagnostics: bool) -> Vec<(u64, usize, String)> {
        self.lines
            .iter()
            .filter(|(_, diagnostic, _)| diagnostics || !*diagnostic)
            .flat_map(|(line, _, id)| {
                wrapped_indented(line, width)
                    .into_iter()
                    .enumerate()
                    .map(move |(part, row)| (*id, part, row))
            })
            .collect()
    }
    #[cfg(test)]
    fn anchored_page(
        &self,
        anchor: Option<(u64, usize)>,
        capacity: usize,
        width: usize,
        diagnostics: bool,
    ) -> Vec<String> {
        let rows = self.rows(width, diagnostics);
        let end = Self::anchor_end(&rows, anchor);
        rows[end.saturating_sub(capacity)..end]
            .iter()
            .map(|(_, _, row)| row.clone())
            .collect()
    }
    #[cfg(test)]
    fn anchor_end(rows: &[(u64, usize, String)], anchor: Option<(u64, usize)>) -> usize {
        match anchor {
            None => rows.len(),
            Some((id, part)) => rows
                .iter()
                .rposition(|(line, row, _)| *line < id || (*line == id && *row <= part))
                .map_or(0, |index| index + 1),
        }
    }
    #[cfg(test)]
    fn move_anchor(
        &self,
        anchor: Option<(u64, usize)>,
        pages: isize,
        capacity: usize,
        width: usize,
        diagnostics: bool,
    ) -> Option<(u64, usize)> {
        let rows = self.rows(width, diagnostics);
        if rows.is_empty() {
            return None;
        }
        let end = Self::anchor_end(&rows, anchor);
        let distance = pages.unsigned_abs().saturating_mul(capacity.max(1));
        let target = if pages > 0 {
            end.saturating_sub(distance).max(capacity.min(rows.len()))
        } else {
            end.saturating_add(distance).min(rows.len())
        };
        if target >= rows.len() {
            None
        } else {
            rows.get(target.saturating_sub(1))
                .map(|(id, part, _)| (*id, *part))
        }
    }
    pub(crate) fn page(
        &self,
        offset: usize,
        capacity: usize,
        width: usize,
        diagnostics: bool,
    ) -> Vec<String> {
        if capacity == 0 {
            return vec![];
        }
        let older = self
            .truncated
            .then_some("Earlier work is outside the retained history.");
        let rows = self
            .lines
            .iter()
            .rev()
            .filter(|(_, diagnostic, _)| diagnostics || !diagnostic)
            .map(|(line, _, _)| line.as_str())
            .chain(older)
            .flat_map(|line| wrapped_indented(line, width).into_iter().rev());
        // If resizing leaves the offset beyond the oldest line, keep the first page visible.
        let mut page = std::collections::VecDeque::with_capacity(capacity);
        for (index, row) in rows.enumerate() {
            if index >= offset.saturating_add(capacity) {
                break;
            }
            if page.len() == capacity {
                page.pop_back();
            }
            page.push_front(row);
        }
        page.into_iter().collect()
    }
}

fn activity_is_diagnostic(text: &str) -> bool {
    ![
        "(file.read.page)",
        "(file.ocr.page)",
        "(file.transcribe)",
        "(web.search)",
        "(web.page.read)",
        "(grep.search)",
        "(context.reduced)",
        "(history.compacting)",
    ]
    .iter()
    .any(|step| text.contains(step))
}

fn activity_summary(text: &str) -> String {
    if text == "accept: started" {
        return "Accepted".to_owned();
    }
    let Some(open) = text.rfind(" {") else {
        return clean(text);
    };
    let Ok(params) = serde_json::from_str::<serde_json::Value>(&text[open + 1..]) else {
        return clean(text);
    };
    let prefix = &text[..open];
    let progress_start = prefix.rfind(' ').filter(|index| {
        prefix[*index + 1..]
            .split_once('/')
            .is_some_and(|(left, right)| {
                left.parse::<u64>().is_ok() && right.parse::<u64>().is_ok()
            })
    });
    let progress = progress_start
        .map(|index| prefix[index..].trim())
        .unwrap_or("");
    let step = prefix
        .split_once(" (")
        .and_then(|(_, rest)| rest.split_once(')'))
        .map(|(step, _)| step)
        .unwrap_or("");
    if step == "context.reduced" {
        let mut parts = vec!["Context reduced".to_owned()];
        if let Some(included) = params["history_included"].as_u64() {
            let total = if params["history_total_known"].as_bool() == Some(true) {
                params["history_total"]
                    .as_u64()
                    .map(|total| format!("{total} turns"))
            } else {
                params["history_fetched"]
                    .as_u64()
                    .map(|total| format!("{total} fetched turns"))
            };
            if let Some(total) = total {
                parts.push(format!("history {included}/{total}"));
            }
        }
        if let Some(summarized) = params["history_summarized"]
            .as_u64()
            .filter(|count| *count > 0)
        {
            parts.push(format!("{summarized} turns summarized (lossy)"));
        } else if params["history_summary_available"]
            .as_u64()
            .is_some_and(|count| count > 0)
        {
            parts.push("earlier summary incomplete or omitted".into());
        }
        for (included, available, label) in [
            (
                "history_bytes_included",
                "history_bytes_fetched",
                "fetched history text",
            ),
            (
                "source_records_included",
                "source_records_available",
                "source excerpts",
            ),
            (
                "source_bytes_included",
                "source_bytes_available",
                "source text bytes",
            ),
        ] {
            if let Some((used, total)) = params[included].as_u64().zip(params[available].as_u64())
                && used < total
            {
                parts.push(format!("{label} {used}/{total}"));
            }
        }
        return parts.join(" · ");
    }
    let file = params
        .get("file")
        .or_else(|| params.get("path"))
        .and_then(serde_json::Value::as_str);
    match (
        step,
        file,
        params.get("query").and_then(serde_json::Value::as_str),
    ) {
        ("file.read.page", Some(file), _) if !progress.is_empty() => {
            format!("Attachment {file} · pages {progress}")
        }
        ("file.read.page", Some(file), _) => format!("Reading attachment {file}"),
        ("grep.search", Some(path), Some(query)) => {
            format!("Search {path} for {query:?} · {progress}")
        }
        _ => {
            let label = prefix
                .split_once(" (")
                .map(|(head, _)| head)
                .unwrap_or(prefix);
            if progress.is_empty() {
                clean(label)
            } else {
                format!("{} · {progress}", clean(label))
            }
        }
    }
}

fn context_coverage_details(text: &str) -> Option<serde_json::Value> {
    if !text.contains("(context.budget)") && !text.contains("(context.reduced)") {
        return None;
    }
    let open = text.rfind(" {")?;
    let params: serde_json::Value = serde_json::from_str(&text[open + 1..]).ok()?;
    let mut details = serde_json::Map::new();
    // Only the declared coverage scalars may enter diagnostics. Unknown fields
    // could contain text or credentials and are deliberately not copied.
    for key in [
        "history_fetched",
        "history_total",
        "history_total_known",
        "history_older_omitted",
        "history_continuation_boundary",
        "history_included",
        "history_budget_omitted",
        "history_bytes_fetched",
        "history_bytes_included",
        "history_summary_available",
        "history_summarized",
        "history_summary_partial",
        "source_records_available",
        "source_records_included",
        "source_bytes_available",
        "source_bytes_included",
        "question_bytes",
        "workspace_bytes",
        "estimated_input_tokens",
        "model_context_tokens",
        "reserved_output_tokens",
    ] {
        if let Some(value) = params
            .get(key)
            .filter(|value| value.is_u64() || value.is_boolean())
        {
            details.insert(key.to_owned(), value.clone());
        }
    }
    (!details.is_empty()).then_some(serde_json::Value::Object(details))
}

fn operation_verb(entry: &crate::domain::services::chat::OperationTranscriptEntry) -> String {
    match (entry.kind.as_str(), entry.status.as_str()) {
        ("Command", "Denied" | "Not executed" | "Not run" | "Cancelled") => "Skipped command".to_owned(),
        ("Command", "Outcome unknown") => "Command outcome unknown".to_owned(),
        ("Command", "Stopped at time limit") => "Stopped command".to_owned(),
        ("Command", _) => {
            if serde_json::from_str::<serde_json::Value>(entry.output.trim())
                .ok()
                .is_some_and(|val| val["status"] == "running" && val["pid"].is_u64())
            {
                "Started background process".to_owned()
            } else {
                "Ran".to_owned()
            }
        }
        ("File change", "Applied") => {
            if entry.output.contains("@@ -0,0") {
                "Created".to_owned()
            } else {
                "Updated".to_owned()
            }
        }
        ("File change", _) => "Proposed".to_owned(),
        ("Process status", _) => "Checked process".to_owned(),
        ("Process stop", _) => "Stopped process".to_owned(),
        ("Web search", _) => "Searched web".to_owned(),
        ("Memory search", _) => "Searched memory".to_owned(),
        ("Account query", _) => "Queried account".to_owned(),
        ("Search", _) => "Searched".to_owned(),
        ("Read", _) => "Read".to_owned(),
        _ => clean(&entry.kind),
    }
}

fn inspection_root(request: &crate::domain::models::tools::ToolRequest) -> Option<&str> {
    let argv = request.arguments["argv"].as_array()?;
    (argv.len() == 4
        && argv[1] == "inspect-directory"
        && argv[2] == "--json"
        && std::path::Path::new(argv[0].as_str()?)
            .file_name()?
            .to_str()
            == Some("cortex"))
    .then(|| argv[3].as_str())
    .flatten()
}

fn operation_output_lines(
    entry: &crate::domain::services::chat::OperationTranscriptEntry,
) -> Vec<String> {
    super::transcript::operation_output_lines(entry)
}

fn operation_branch_prefix(entry: &crate::domain::services::chat::OperationTranscriptEntry) -> &'static str {
    if entry.depth == 0 {
        "  • "
    } else if entry.is_last_child {
        "  └─ "
    } else {
        "  ├─ "
    }
}

fn operation_header(entry: &crate::domain::services::chat::OperationTranscriptEntry) -> String {
    let prefix = operation_branch_prefix(entry);
    if let Some(data) = super::transcript::directory_measurement(entry) {
        return format!(
            "{prefix}Inspected directory {} · {}",
            visible_literal(data["requested_path"].as_str().unwrap_or("")),
            crate::core::duration::milliseconds(entry.elapsed_ms)
        );
    }
    let elapsed = if entry.elapsed_ms > 0 {
        format!(
            " · {}",
            crate::core::duration::milliseconds(entry.elapsed_ms)
        )
    } else {
        String::new()
    };
    format!(
        "{prefix}{} {}{elapsed}",
        operation_verb(entry),
        clean(&entry.target)
    )
}

fn parse_diff_line(trimmed: &str) -> Option<(Option<&str>, bool, &str)> {
    let (gutter, rest) = trimmed
        .split_once(' ')
        .filter(|(number, _)| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
        .map(|(number, rest)| (Some(number), rest))
        .unwrap_or((None, trimmed));
    if let Some(code) = rest.strip_prefix("+ ") {
        Some((gutter, true, code))
    } else if let Some(code) = rest.strip_prefix("- ") {
        Some((gutter, false, code))
    } else {
        None
    }
}

fn is_spinner_activity_line(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.strip_prefix("  ")?;
    let first = trimmed.chars().next()?;
    let rest = &trimmed[first.len_utf8()..];
    let is_spinner = matches!(
        first,
        '•' | '⠋' | '⠙' | '⠹' | '⠸' | '⠼' | '⠴' | '⠦' | '⠧' | '⠇' | '⠏' | '-' | '\\' | '|' | '/'
    );
    if !is_spinner || !rest.starts_with(' ') {
        return None;
    }
    let matches_stage = [
        " Answering",
        " Working",
        " Generating response",
        " Loading context",
        " Loading model",
        " Reasoning",
        " Saving conversation",
        " Returning tool result",
        " Contacting Cortex",
        " Waiting for",
        " Running",
        " Assessing",
    ]
    .iter()
    .any(|prefix| rest.starts_with(prefix));
    matches_stage.then_some((&trimmed[..first.len_utf8()], rest))
}

fn render_activity_line(
    out: &mut impl Write,
    line: &str,
    state: &ChatState,
    theme: Option<ThemeColors>,
    colour: bool,
) -> io::Result<()> {
    let fg = |pick: fn(ThemeColors) -> Color, fallback: Color| {
        if colour {
            Some(semantic_color(theme, pick, fallback))
        } else {
            None
        }
    };
    if let Some(entry) = state
        .operations
        .iter()
        .find(|entry| operation_header(entry) == line)
    {
        let marker_color = match entry.status.as_str() {
            "Failed"
            | "Denied"
            | "Not executed"
            | "Not run"
            | "Outcome unknown"
            | "Stopped at time limit" => fg(|theme| theme.failure, Color::Red),
            "pending" | "running" => fg(|theme| theme.pending, Color::Yellow),
            _ => None,
        };
        let branch = operation_branch_prefix(entry);
        if entry.depth == 0 {
            write!(out, "  ")?;
            if let Some(color) = marker_color.or_else(|| fg(|theme| theme.chrome, Color::DarkGrey)) {
                queue!(out, SetForegroundColor(color))?;
            }
            write!(out, "•")?;
            if colour {
                queue!(out, ResetColor)?;
                queue!(out, SetAttribute(Attribute::Bold))?;
            }
            write!(out, " {}", operation_verb(entry))?;
        } else {
            if let Some(color) = fg(|theme| theme.chrome, Color::Reset) {
                queue!(out, SetForegroundColor(color))?;
            }
            write!(out, "{branch}")?;
            if colour {
                queue!(out, ResetColor)?;
                queue!(out, SetAttribute(Attribute::Bold))?;
            }
            write!(out, "{}", operation_verb(entry))?;
        }
        if colour {
            queue!(out, SetAttribute(Attribute::Reset))?;
        }
        let target = clean(&entry.target);
        if let Some(color) = fg(|theme| theme.path, Color::Cyan) {
            queue!(out, SetForegroundColor(color))?;
        }
        write!(out, " {target}")?;
        if colour {
            queue!(out, ResetColor)?;
        }
        if entry.elapsed_ms > 0 {
            if let Some(color) = fg(|theme| theme.chrome, Color::Reset) {
                queue!(out, SetForegroundColor(color))?;
            }
            write!(
                out,
                " · {}",
                crate::core::duration::milliseconds(entry.elapsed_ms)
            )?;
            if colour {
                queue!(out, ResetColor)?;
            }
        }
        return Ok(());
    }
    if let Some((prefix, _outcome)) = line
        .strip_prefix("  ⎿ ")
        .map(|o| ("  ⎿ ", o))
        .or_else(|| line.strip_prefix("  │  ⎿ ").map(|o| ("  │  ⎿ ", o)))
        .or_else(|| line.strip_prefix("     ⎿ ").map(|o| ("     ⎿ ", o)))
    {
        if let Some(color) = fg(|theme| theme.chrome, Color::Reset) {
            queue!(out, SetForegroundColor(color))?;
        }
        write!(out, "{prefix}")?;
        if colour {
            queue!(out, ResetColor)?;
        }
        let outcome = line
            .strip_prefix("  ⎿ ")
            .or_else(|| line.strip_prefix("  │  ⎿ "))
            .or_else(|| line.strip_prefix("     ⎿ "))
            .unwrap_or(line);
        let matching_entry = state
            .operations
            .iter()
            .rev()
            .find(|entry| operation_outcome(entry) == outcome);
        let color = matching_entry.map(|entry| {
            if outcome.starts_with("No matches")
                || outcome.starts_with("No matching")
                || outcome.starts_with("No lines")
            {
                semantic_color(theme, |theme| theme.chrome, Color::Reset)
            } else {
                operation_outcome_color(entry, theme)
            }
        });
        if let Some(color) = color.filter(|_| colour) {
            queue!(out, SetForegroundColor(color))?;
        }
        write!(out, "{outcome}")?;
        if colour {
            queue!(out, ResetColor)?;
        }
        return Ok(());
    }
    let trimmed = line.trim_start();
    if trimmed.starts_with("@@ -") {
        if let Some(color) = fg(|theme| theme.chrome, Color::DarkGrey) {
            queue!(out, SetForegroundColor(color))?;
        }
        write!(out, "{line}")?;
        if colour {
            queue!(out, ResetColor)?;
        }
        return Ok(());
    }
    if let Some((_gutter, added, _code)) = parse_diff_line(trimmed) {
        let lang = state
            .operations
            .iter()
            .rev()
            .find(|op| op.kind == "File change")
            .map(|op| detect_language(&op.target))
            .unwrap_or(Language::Plain);
        let leading_len = line.len() - trimmed.len();
        let leading = &line[..leading_len];
        let gutter_part = trimmed
            .split_once(' ')
            .filter(|(number, _)| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
            .map(|(number, _)| format!("{leading}{number} "))
            .unwrap_or_else(|| leading.to_string());
        let sign = if added { "+ " } else { "- " };
        let code = parse_diff_line(trimmed).map_or("", |(_, _, c)| c);
        if colour {
            if let Some(muted) = fg(|theme| theme.chrome, Color::DarkGrey) {
                queue!(out, SetForegroundColor(muted))?;
            }
            write!(out, "{gutter_part}")?;
            let (fg_color, bg_color) = if let Some(theme) = theme {
                (
                    if added { theme.success } else { theme.failure },
                    Some(if added { theme.added } else { theme.removed }),
                )
            } else {
                (if added { Color::Green } else { Color::Red }, None)
            };
            if let Some(bg) = bg_color {
                queue!(out, SetBackgroundColor(bg))?;
            }
            queue!(out, SetForegroundColor(fg_color))?;
            write!(out, "{sign}")?;
            render_diff_code(out, code, lang, true, Some(fg_color), bg_color)?;
        } else {
            write!(out, "{line}")?;
        }
        return Ok(());
    }
    if line.starts_with("  ! Notice") {
        if let Some(color) = fg(|theme| theme.pending, Color::Yellow) {
            queue!(out, SetForegroundColor(color))?;
        }
        write!(out, "  !")?;
        if colour {
            queue!(out, ResetColor)?;
        }
        let remainder = line.strip_prefix("  !").unwrap_or(line);
        write!(out, "{remainder}")?;
        return Ok(());
    }
    if let Some((glyph, remainder)) = is_spinner_activity_line(line) {
        if let Some(color) = fg(|theme| theme.pending, Color::Yellow) {
            queue!(out, SetForegroundColor(color))?;
        }
        write!(out, "  {glyph}")?;
        if colour {
            queue!(out, ResetColor, SetAttribute(Attribute::Bold))?;
        }
        write!(out, "{remainder}")?;
        if colour {
            queue!(out, SetAttribute(Attribute::Reset))?;
        }
        return Ok(());
    }
    if line.starts_with("  ✓ Completed") || line.starts_with("    ✓ ") {
        if let Some(color) = fg(|theme| theme.success, Color::Green) {
            queue!(out, SetForegroundColor(color))?;
        }
        if line.starts_with("  ✓ Completed") {
            write!(out, "  ✓")?;
            if colour {
                queue!(out, ResetColor, SetAttribute(Attribute::Bold))?;
            }
            write!(out, "{}", line.strip_prefix("  ✓").unwrap_or(line))?;
            if colour {
                queue!(out, SetAttribute(Attribute::Reset))?;
            }
        } else {
            write!(out, "{line}")?;
            if colour {
                queue!(out, ResetColor)?;
            }
        }
        return Ok(());
    }
    if line.starts_with("  ⊘ Cancelled") || line.starts_with("  ◐ Partial") || line.starts_with("  ✗ Failed") {
        let color = if line.starts_with("  ✗ Failed") {
            fg(|theme| theme.failure, Color::Red)
        } else if line.starts_with("  ◐ Partial") {
            fg(|theme| theme.pending, Color::Yellow)
        } else {
            fg(|theme| theme.chrome, Color::DarkGrey)
        };
        let prefix = if line.starts_with("  ✗ Failed") {
            "  ✗"
        } else if line.starts_with("  ◐ Partial") {
            "  ◐"
        } else {
            "  ⊘"
        };
        if let Some(color) = color {
            queue!(out, SetForegroundColor(color))?;
        }
        write!(out, "{prefix}")?;
        if colour {
            queue!(out, ResetColor, SetAttribute(Attribute::Bold))?;
        }
        write!(out, "{}", line.strip_prefix(prefix).unwrap_or(line))?;
        if colour {
            queue!(out, SetAttribute(Attribute::Reset))?;
        }
        return Ok(());
    }
    if line.starts_with("  Task progress") || line == "  • Explored" {
        if colour {
            queue!(out, SetAttribute(Attribute::Bold))?;
        }
        write!(out, "{line}")?;
        if colour {
            queue!(out, SetAttribute(Attribute::Reset))?;
        }
        return Ok(());
    }
    if line.starts_with("    ├─ ") || line.starts_with("    └─ ") || line.starts_with("    ○ ") {
        if let Some(color) = fg(|theme| theme.chrome, Color::DarkGrey) {
            queue!(out, SetForegroundColor(color))?;
        }
        write!(out, "{line}")?;
        if colour {
            queue!(out, ResetColor)?;
        }
        return Ok(());
    }
    if line.starts_with("    ◐ ") {
        if let Some(color) = fg(|theme| theme.pending, Color::Yellow) {
            queue!(out, SetForegroundColor(color))?;
        }
        write!(out, "{line}")?;
        if colour {
            queue!(out, ResetColor)?;
        }
        return Ok(());
    }
    if let Some(thinking) = line.strip_prefix("  ◦ Thinking  ") {
        let muted = fg(|theme| theme.chrome, Color::DarkGrey);
        if let Some(color) = muted {
            queue!(out, SetForegroundColor(color))?;
        }
        write!(out, "  ◦ Thinking  {thinking}")?;
        if colour {
            queue!(out, ResetColor)?;
        }
        return Ok(());
    }
    // The selected row of a choice list (Cortex 1.7).
    if line.starts_with("    ❯ ") {
        if colour {
            queue!(out, SetAttribute(Attribute::Bold))?;
        }
        if let Some(color) = fg(|theme| theme.pending, Color::Yellow) {
            queue!(out, SetForegroundColor(color))?;
        }
        write!(out, "{line}")?;
        if colour {
            queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        }
        return Ok(());
    }
    if line.starts_with("    ↑↓ ") {
        if let Some(color) = fg(|theme| theme.chrome, Color::Reset) {
            queue!(out, SetForegroundColor(color))?;
        }
        write!(out, "{line}")?;
        if colour {
            queue!(out, ResetColor)?;
        }
        return Ok(());
    }
    if line.trim_start().starts_with("Ctrl+")
        || line.trim_start().starts_with("Enter send")
        || line.trim_start().starts_with("Hold Space")
    {
        let mut is_key = true;
        for (index, token) in line.split_inclusive(' ').enumerate() {
            let word = token.trim();
            if word.is_empty() {
                write!(out, "{token}")?;
                continue;
            }
            is_key = matches!(
                word,
                "Ctrl+O"
                    | "Ctrl+C"
                    | "Ctrl+D"
                    | "Enter"
                    | "Ctrl+J"
                    | "Alt+Enter"
                    | "Hold"
                    | "Space"
            );
            if is_key && colour {
                queue!(out, SetAttribute(Attribute::Bold))?;
            } else if let Some(color) = fg(|theme| theme.chrome, Color::Reset) {
                queue!(out, SetForegroundColor(color))?;
            }
            write!(out, "{token}")?;
            if colour {
                queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
            }
            let _ = index;
        }
        let _ = is_key;
        return Ok(());
    }
    if line.starts_with("  ─") {
        if colour {
            queue!(out, SetAttribute(Attribute::Dim))?;
        }
        write!(out, "{line}")?;
        if colour {
            queue!(out, SetAttribute(Attribute::Reset))?;
        }
        return Ok(());
    }
    write!(out, "{line}")
}

/// Keep the actual physical footer visible. Transcript rows are never erased by
/// this selection; full tool details remain in the existing details pager.
fn panel_window(rows: usize, footer: usize, budget: usize, cursor: Option<usize>) -> Vec<usize> {
    if rows <= budget {
        return (0..rows).collect();
    }
    let footer_rows = rows - footer;
    if footer_rows >= budget {
        let start = cursor
            .map_or(rows - budget, |row| {
                row.saturating_sub(budget - 1).max(footer)
            })
            .min(rows - budget);
        return (start..start + budget).collect();
    }
    let spare = budget - footer_rows;
    if spare == 0 {
        return (footer..rows).collect();
    }
    let mut keep = vec![0];
    keep.extend(footer.saturating_sub(spare - 1).max(1)..rows);
    keep
}

fn stats_rows(lines: &[StatsDisplayLine], width: usize) -> Vec<(String, Option<Color>)> {
    let mut out = Vec::new();
    for line in lines {
        match line {
            StatsDisplayLine::Text(text) => out.extend(
                display_wrap_words(&clean(text), width)
                    .into_iter()
                    .map(|s| (s, Some(Color::Cyan))),
            ),
            StatsDisplayLine::Bar {
                label,
                value,
                current,
                total,
                color,
            } => {
                let label = clipped(&format!("{label}  {value}"), width);
                let n = width.saturating_sub(label.width() + 1).clamp(1, 20);
                let filled = if *total == 0 {
                    0
                } else {
                    (((*current).min(*total) as f64 / *total as f64) * n as f64).round() as usize
                };
                let bar = format!("{}{}", "█".repeat(filled), "░".repeat(n - filled));
                let tint = Some(match color {
                    StatsBarColor::Input => Color::Cyan,
                    StatsBarColor::Output => Color::Magenta,
                    StatsBarColor::Success => Color::Green,
                });
                if label.width() + 1 + n <= width {
                    out.push((format!("{label} {bar}"), tint));
                } else {
                    out.push((label, None));
                    out.push((bar, tint));
                }
            }
            StatsDisplayLine::Table { headers, rows } if !headers.is_empty() => {
                let mut sizes = headers.iter().map(|s| s.width()).collect::<Vec<_>>();
                for row in rows {
                    for (n, v) in sizes.iter_mut().zip(row) {
                        *n = (*n).max(v.width());
                    }
                }
                if sizes.len() > 2 && sizes.iter().sum::<usize>() + 3 * sizes.len() + 1 > width {
                    for row in rows {
                        let fields = headers
                            .iter()
                            .cloned()
                            .zip(row.iter().cloned())
                            .map(|(k, v)| vec![k, v])
                            .collect::<Vec<_>>();
                        out.extend(stats_rows(
                            &[StatsDisplayLine::Table {
                                headers: vec!["Metric".into(), "Value".into()],
                                rows: fields,
                            }],
                            width,
                        ));
                    }
                    continue;
                }
                let budget = width.saturating_sub(3 * sizes.len() + 1).max(sizes.len());
                while sizes.iter().sum::<usize>() > budget {
                    let Some(n) = sizes.iter_mut().max() else {
                        break;
                    };
                    *n = n.saturating_sub(1);
                }
                let rule = |a: &str, b: &str, c: &str| {
                    format!(
                        "{a}{}{c}",
                        sizes
                            .iter()
                            .map(|n| "─".repeat(n + 2))
                            .collect::<Vec<_>>()
                            .join(b)
                    )
                };
                out.push((rule("┌", "┬", "┐"), None));
                for (index, row) in std::iter::once(headers).chain(rows.iter()).enumerate() {
                    let cells: Vec<_> = sizes
                        .iter()
                        .enumerate()
                        .map(|(i, n)| {
                            display_wrap_words(
                                &clean(row.get(i).map_or("", String::as_str)),
                                (*n).max(1),
                            )
                        })
                        .collect();
                    for part in 0..cells.iter().map(Vec::len).max().unwrap_or(1).max(1) {
                        let text = cells
                            .iter()
                            .zip(&sizes)
                            .map(|(v, n)| display_pad(v.get(part).map_or("", String::as_str), *n))
                            .collect::<Vec<_>>()
                            .join(" │ ");
                        out.push((format!("│ {text} │"), (index == 0).then_some(Color::Cyan)));
                    }
                    if index < rows.len() {
                        out.push((rule("├", "┼", "┤"), None));
                    }
                }
                out.push((rule("└", "┴", "┘"), None));
            }
            _ => {}
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RenderStamp {
    hash: u64,
    layout_hash: u64,
    status_row: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LayoutMetrics {
    pub(crate) columns: usize,
    pub(crate) height: usize,
    pub(crate) margin: &'static str,
    pub(crate) margin_width: usize,
    pub(crate) right_guard: usize,
    pub(crate) content_width: usize,
    pub(crate) available_width: usize,
    pub(crate) rule_width: usize,
    pub(crate) composer_width: usize,
    pub(crate) user_band_width: usize,
    pub(crate) prose_width: usize,
    pub(crate) code_width: usize,
    pub(crate) footer_width: usize,
}

impl LayoutMetrics {
    pub(crate) fn from_terminal(columns: usize, height: usize) -> Self {
        let columns = columns.max(8);
        let height = height.max(5);
        let (margin, margin_width, right_guard) = if columns >= 24 {
            ("  ", 2, 2)
        } else {
            ("", 0, 1)
        };
        let content_width = columns.saturating_sub(margin_width + right_guard).max(1);
        let available_width = margin_width + content_width;
        Self {
            columns,
            height,
            margin,
            margin_width,
            right_guard,
            content_width,
            available_width,
            rule_width: content_width,
            composer_width: content_width,
            user_band_width: content_width,
            prose_width: available_width,
            code_width: content_width,
            footer_width: available_width,
        }
    }

    pub(crate) fn prose_limit_for_indent(&self, _indent_width: usize) -> usize {
        self.available_width.max(1)
    }
}

pub struct Surface {
    columns: usize,
    height: usize,
    line: String,
    panel_rows: u16,
    panel_cursor_row: u16,
    panel_cursor_column: u16,
    panel_line_widths: Vec<usize>,
    message_indent: String,
    has_transcript_block: bool,
    message_band: bool,
    prose_wrap: bool,
    word_buffer: String,
    colour: bool,
    truecolor: bool,
    tty_size_sync: bool,
    live_turn_finalized: bool,
    pending_user_source: Option<String>,
    detail_anchor: Option<(u64, usize)>,
    last_panel_stamp: Option<RenderStamp>,
    last_voice_layout: Option<String>,
    last_voice_row: Option<usize>,
    #[cfg_attr(not(test), allow(dead_code))]
    detail_capacity: usize,
    stats_view: Option<Vec<StatsDisplayLine>>,
    stats_offset: usize,
    pub(crate) work: WorkLog,
    pub(crate) transcript: super::transcript::TranscriptStore,
    diagnostics: bool,
    title: String,
    directory: String,
    runtime_metadata: Option<String>,
    permission_badge: Option<&'static str>,
    link: Option<bool>,
    executor_degraded: bool,
    awaiting_approval: bool,
    approval_choice: super::choice::ChoicePrompt,
    execution_paused: bool,
    queued_steers: Vec<String>,
    /// The tool call of the decision the choice list shows (Cortex 1.8).
    decision_call: Option<String>,
    response_stream: MarkdownStream,
    child_stream: MarkdownStream,
}
impl Surface {
    pub fn new(columns: u16, height: u16, colour: bool) -> Self {
        Self {
            columns: usize::from(columns).max(8),
            height: usize::from(height).max(5),
            line: String::new(),
            panel_rows: 0,
            panel_cursor_row: 0,
            panel_cursor_column: 0,
            panel_line_widths: Vec::new(),
            message_indent: String::new(),
            has_transcript_block: false,
            message_band: false,
            prose_wrap: false,
            word_buffer: String::new(),
            colour,
            truecolor: supports_truecolor(),
            tty_size_sync: false,
            live_turn_finalized: false,
            pending_user_source: None,
            detail_anchor: None,
            last_panel_stamp: None,
            last_voice_layout: None,
            last_voice_row: None,
            detail_capacity: 1,
            stats_view: None,
            stats_offset: 0,
            work: WorkLog::default(),
            transcript: super::transcript::TranscriptStore::default(),
            diagnostics: false,
            title: String::new(),
            directory: std::env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            runtime_metadata: None,
            permission_badge: None,
            link: None,
            executor_degraded: false,
            awaiting_approval: false,
            approval_choice: super::choice::ChoicePrompt::approval(),
            execution_paused: false,
            queued_steers: Vec::new(),
            decision_call: None,
            response_stream: MarkdownStream::default(),
            child_stream: MarkdownStream::default(),
        }
    }

    /// Forget view-only details from the previous conversation while leaving
    /// already printed scrollback intact.
    pub fn reset_conversation_state(&mut self) {
        self.awaiting_approval = false;
        self.approval_choice = super::choice::ChoicePrompt::approval();
        self.execution_paused = false;
        self.queued_steers.clear();
        self.decision_call = None;
        self.response_stream.reset();
        self.child_stream.reset();
        self.word_buffer.clear();
        self.prose_wrap = false;
        self.work = WorkLog::default();
        self.transcript.clear();
        self.title.clear();
        self.diagnostics = false;
        self.live_turn_finalized = false;
        self.pending_user_source = None;
        self.has_transcript_block = false;
    }

    pub fn detail_mode(&self) -> super::transcript::DetailMode {
        self.transcript.detail_mode()
    }

    pub fn toggle_detail_in_place(
        &mut self,
        out: &mut impl Write,
    ) -> io::Result<super::transcript::DetailMode> {
        let next = match self.transcript.detail_mode() {
            super::transcript::DetailMode::Collapsed => super::transcript::DetailMode::Expanded,
            super::transcript::DetailMode::Expanded => super::transcript::DetailMode::Collapsed,
        };
        self.set_detail_mode_in_place(out, next)?;
        Ok(next)
    }

    pub fn set_detail_mode_in_place(
        &mut self,
        out: &mut impl Write,
        mode: super::transcript::DetailMode,
    ) -> io::Result<()> {
        self.flush_responses(out)?;
        self.transcript.flush_explored();
        self.clear(out)?;
        self.transcript.set_detail_mode(mode);
        self.reset_streaming_cursors();
        out.write_all(b"\x1b[?2026h")?;
        queue!(
            out,
            Clear(ClearType::All),
            Clear(ClearType::Purge),
            crossterm::cursor::MoveTo(0, 0)
        )?;
        self.render_transcript_inner(out)?;
        out.write_all(b"\x1b[?2026l")?;
        out.flush()
    }

    fn reset_streaming_cursors(&mut self) {
        self.response_stream.reset();
        self.child_stream.reset();
        self.word_buffer.clear();
        self.prose_wrap = false;
        self.message_indent.clear();
        self.message_band = false;
        self.line.clear();
        self.has_transcript_block = false;
    }

    pub fn render_transcript(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.clear(out)?;
        self.reset_streaming_cursors();
        self.render_transcript_inner(out)?;
        out.flush()
    }

    fn render_transcript_inner(&mut self, out: &mut impl Write) -> io::Result<()> {
        let turns = self.transcript.turns.clone();
        let mode = self.transcript.detail_mode();
        for turn in &turns {
            let source = if turn.source.is_empty() {
                "CLI"
            } else {
                turn.source.as_str()
            };
            let marker = match source {
                "CLI" => "›".to_owned(),
                other => format!("{other} ›"),
            };
            self.begin_turn_rendered(out, &marker, true, false)?;
            self.user_prompt_rendered(out, &turn.user_text)?;
            for label in &turn.attachments {
                write!(out, "  ↳ {label}\r\n")?;
                self.has_transcript_block = true;
            }
            if mode == super::transcript::DetailMode::Expanded {
                let width = self.layout().available_width;
                let theme = self.surface_theme();
                for link in &turn.attachment_links {
                    for row in wrapped_indented(&format!("    {}", clean(link)), width) {
                        if self.colour {
                            queue!(
                                out,
                                SetForegroundColor(semantic_color(
                                    theme,
                                    |t| t.chrome,
                                    Color::DarkGrey
                                ))
                            )?;
                        }
                        write!(out, "{row}\r\n")?;
                        if self.colour {
                            queue!(out, ResetColor)?;
                        }
                        self.has_transcript_block = true;
                    }
                }
            }
            for item in &turn.items {
                self.render_turn_item_inner(out, item, mode)?;
            }
            if let Some(open) = &turn.open_explored {
                self.render_explored_group_inner(out, open, mode)?;
            }
            if let Some((outcome, elapsed_ms)) = turn.completion {
                let summary = super::transcript::format_turn_outcome_line(outcome, elapsed_ms);
                let theme = self.surface_theme();
                let render_state = ChatState::default();
                write!(out, "\r\n")?;
                render_activity_line(out, &summary, &render_state, theme, self.colour)?;
                write!(out, "\r\n")?;
                self.has_transcript_block = true;
            }
        }
        Ok(())
    }

    fn render_turn_item_inner(
        &mut self,
        out: &mut impl Write,
        item: &super::transcript::TurnItem,
        mode: super::transcript::DetailMode,
    ) -> io::Result<()> {
        use super::transcript::TurnItem;
        match item {
            TurnItem::Commentary { text } => {
                let theme = self.surface_theme();
                super::transcript::render_commentary_bold(
                    out,
                    text,
                    self.layout().available_width,
                    self.colour,
                    theme,
                )?;
                self.has_transcript_block = true;
            }
            TurnItem::ExploredGroup { items } => {
                self.render_explored_group_inner(out, items, mode)?;
            }
            TurnItem::Action(action) => {
                self.render_action_item_inner(out, action, mode)?;
            }
            TurnItem::AssistantResponse { text } => {
                self.response_stream.reset();
                self.begin_turn_rendered(out, "●", false, false)?;
                let first_w = self.line.width().min(self.available_width().saturating_sub(1));
                let opts = self.markdown_render_options(first_w);
                let rendered = render_document(&clean(text), opts);
                self.write_markdown_lines(out, &rendered, true)?;
                self.has_transcript_block = true;
            }
            TurnItem::Notice { text } => {
                self.message_indent.clear();
                self.message_band = false;
                self.raw_text(out, &format!("\n  {}\n", clean(text)))?;
                self.has_transcript_block = true;
            }
            TurnItem::Error { message } => {
                self.error_inner(out, message)?;
            }
        }
        Ok(())
    }

    fn render_explored_group_inner(
        &mut self,
        out: &mut impl Write,
        items: &[super::transcript::ExploredEntry],
        mode: super::transcript::DetailMode,
    ) -> io::Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let theme = self.surface_theme();
        let render_state = ChatState::default();
        let rows = super::transcript::format_explored_group_lines_mode(
            items,
            self.layout().available_width,
            mode,
        );
        if self.has_transcript_block {
            write!(out, "\r\n")?;
        }
        for row in rows {
            write!(out, "\r\n")?;
            render_activity_line(out, &row, &render_state, theme, self.colour)?;
        }
        write!(out, "\r\n")?;
        self.has_transcript_block = true;
        Ok(())
    }

    fn render_action_item_inner(
        &mut self,
        out: &mut impl Write,
        item: &super::transcript::ActionItem,
        mode: super::transcript::DetailMode,
    ) -> io::Result<()> {
        let theme = self.surface_theme();
        let max_width = self.layout().code_width;
        write!(out, "\r\n")?;
        self.render_action_item_recursive(out, item, mode, theme, max_width, "  ")?;
        write!(out, "\r\n")?;
        self.has_transcript_block = true;
        Ok(())
    }

    fn render_action_item_recursive(
        &self,
        out: &mut impl Write,
        item: &super::transcript::ActionItem,
        mode: super::transcript::DetailMode,
        theme: Option<ThemeColors>,
        max_width: usize,
        indent: &str,
    ) -> io::Result<()> {
        use super::transcript::{DetailMode, ToolBlockStatus};
        let fg = |pick: fn(ThemeColors) -> Color, fallback: Color| {
            self.colour.then(|| semantic_color(theme, pick, fallback))
        };
        let bullet = if item.depth == 0 {
            format!("{indent}• ")
        } else if item.is_last_child {
            format!("{indent}└─ ")
        } else {
            format!("{indent}├─ ")
        };
        let sub_indent = if item.depth == 0 {
            format!("{indent}  ")
        } else if item.is_last_child {
            format!("{indent}   ")
        } else {
            format!("{indent}│  ")
        };

        let bullet_color = match item.status {
            ToolBlockStatus::Failure => fg(|t| t.failure, Color::Red),
            ToolBlockStatus::BackgroundRunning => fg(|t| t.success, Color::Green),
            _ => fg(|t| t.chrome, Color::DarkGrey),
        };
        let dur = item
            .duration_ms
            .filter(|ms| *ms > 0)
            .map(|ms| format!(" · {}", crate::core::duration::milliseconds(ms)))
            .unwrap_or_default();
        let title_str = clipped(&format!("{}{dur}", item.title), max_width.saturating_sub(bullet.width()).max(1));

        write!(out, "\r\n")?;
        if let Some(c) = bullet_color {
            queue!(out, SetForegroundColor(c))?;
        }
        write!(out, "{bullet}")?;
        if self.colour {
            queue!(out, ResetColor, SetAttribute(Attribute::Bold))?;
        }
        write!(out, "{title_str}")?;
        if self.colour {
            queue!(out, SetAttribute(Attribute::Reset))?;
        }

        let muted = fg(|t| t.chrome, Color::DarkGrey);
        if mode == DetailMode::Expanded {
            if let Some(dir) = item.working_dir.as_deref() {
                write!(out, "\r\n")?;
                if let Some(c) = muted {
                    queue!(out, SetForegroundColor(c))?;
                }
                write!(
                    out,
                    "{}",
                    clipped(&format!("{sub_indent}│ Working directory: {dir}"), max_width)
                )?;
                if self.colour {
                    queue!(out, ResetColor)?;
                }
            }
            if let Some(ms) = item.duration_ms.filter(|ms| *ms > 0) {
                write!(out, "\r\n")?;
                if let Some(c) = muted {
                    queue!(out, SetForegroundColor(c))?;
                }
                write!(
                    out,
                    "{}",
                    clipped(
                        &format!(
                            "{sub_indent}│ Duration: {}",
                            crate::core::duration::milliseconds(ms)
                        ),
                        max_width
                    )
                )?;
                if self.colour {
                    queue!(out, ResetColor)?;
                }
            }
            if let Some(code) = item.exit_code {
                write!(out, "\r\n")?;
                if let Some(c) = muted {
                    queue!(out, SetForegroundColor(c))?;
                }
                write!(
                    out,
                    "{}",
                    clipped(&format!("{sub_indent}│ Exit code: {code}"), max_width)
                )?;
                if self.colour {
                    queue!(out, ResetColor)?;
                }
            }
        }

        if !item.outcome.is_empty() {
            let conn = if mode == DetailMode::Collapsed
                || (item.detail_lines.is_empty() && item.children.is_empty())
            {
                "└"
            } else {
                "│"
            };
            let outcome_color = match item.status {
                ToolBlockStatus::Failure => fg(|t| t.failure, Color::Red),
                ToolBlockStatus::BackgroundRunning | ToolBlockStatus::Success => {
                    fg(|t| t.success, Color::Green)
                }
                ToolBlockStatus::NoMatches | ToolBlockStatus::Neutral => muted,
            };
            let prefix = format!("{sub_indent}{conn} ");
            for (idx, row) in wrapped_indented(&format!("{prefix}{}", item.outcome), max_width)
                .into_iter()
                .enumerate()
            {
                write!(out, "\r\n")?;
                if idx == 0
                    && let Some(rest) = row.strip_prefix(&prefix)
                {
                    if let Some(c) = muted {
                        queue!(out, SetForegroundColor(c))?;
                    }
                    write!(out, "{prefix}")?;
                    if self.colour {
                        queue!(out, ResetColor)?;
                    }
                    if let Some(c) = outcome_color {
                        queue!(out, SetForegroundColor(c))?;
                    }
                    write!(out, "{rest}")?;
                    if self.colour {
                        queue!(out, ResetColor)?;
                    }
                } else {
                    if let Some(c) = outcome_color {
                        queue!(out, SetForegroundColor(c))?;
                    }
                    write!(out, "{row}")?;
                    if self.colour {
                        queue!(out, ResetColor)?;
                    }
                }
            }
        }

        let visible_count = match mode {
            DetailMode::Collapsed => {
                let limit = if item.is_diff { 7 } else { 3 };
                item.detail_lines.len().min(limit)
            }
            DetailMode::Expanded => item.detail_lines.len(),
        };
        let lang = if item.is_diff {
            detect_language(&item.target)
        } else {
            Language::Plain
        };
        for (idx, line) in item.detail_lines.iter().take(visible_count).enumerate() {
            let conn = if mode == DetailMode::Expanded
                && idx + 1 == item.detail_lines.len()
                && item.children.is_empty()
            {
                "└"
            } else {
                "│"
            };
            let line_prefix = format!("{sub_indent}{conn} ");
            if item.is_diff
                && let Some((gutter, added, code)) = parse_diff_line(line.trim_start())
            {
                write!(out, "\r\n")?;
                if let Some(c) = muted {
                    queue!(out, SetForegroundColor(c))?;
                }
                write!(out, "{line_prefix}")?;
                if let Some(num) = gutter {
                    write!(out, "{num:>4} ")?;
                }
                if self.colour {
                    let (fg_color, bg_color) = if let Some(theme) = theme {
                        (
                            if added { theme.success } else { theme.failure },
                            Some(if added { theme.added } else { theme.removed }),
                        )
                    } else {
                        (if added { Color::Green } else { Color::Red }, None)
                    };
                    if let Some(bg) = bg_color {
                        queue!(out, SetBackgroundColor(bg))?;
                    }
                    queue!(out, SetForegroundColor(fg_color))?;
                    write!(out, "{}", if added { "+ " } else { "- " })?;
                    render_diff_code(out, code, lang, true, Some(fg_color), bg_color)?;
                } else {
                    write!(out, "{}{code}", if added { "+ " } else { "- " })?;
                }
                continue;
            }
            for row in wrapped_indented(&format!("{line_prefix}{}", clean(line)), max_width) {
                write!(out, "\r\n")?;
                if let Some(c) = muted {
                    queue!(out, SetForegroundColor(c))?;
                }
                write!(out, "{row}")?;
                if self.colour {
                    queue!(out, ResetColor)?;
                }
            }
        }
        if mode == DetailMode::Collapsed && item.detail_lines.len() > visible_count {
            let remaining = item.detail_lines.len() - visible_count;
            write!(out, "\r\n")?;
            if let Some(c) = muted {
                queue!(out, SetForegroundColor(c))?;
            }
            write!(
                out,
                "{}",
                clipped(
                    &format!("{sub_indent}└ … +{remaining} lines · Ctrl+O to expand"),
                    max_width
                )
            )?;
            if self.colour {
                queue!(out, ResetColor)?;
            }
        }

        for (idx, child) in item.children.iter().enumerate() {
            let mut child_clone = child.clone();
            child_clone.depth = item.depth.saturating_add(1).max(1);
            child_clone.is_last_child = idx + 1 == item.children.len();
            self.render_action_item_recursive(
                out,
                &child_clone,
                mode,
                theme,
                max_width,
                &sub_indent,
            )?;
        }
        Ok(())
    }

    pub fn push_attachment_label(&mut self, display: &str, links: Vec<String>) {
        self.transcript.push_attachment_label(display, links);
    }

    pub fn show_diagnostics(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.flush_responses(out)?;
        self.clear(out)?;
        let width = self.layout().available_width;
        let theme = self.surface_theme();
        let rows = self.work.page(0, 40, width, true);
        write!(out, "\r\n")?;
        if self.colour {
            queue!(
                out,
                SetForegroundColor(semantic_color(theme, |t| t.path, Color::Cyan)),
                SetAttribute(Attribute::Bold)
            )?;
        }
        write!(out, "  Session logs")?;
        if self.colour {
            queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        }
        if rows.is_empty() {
            write!(out, "\r\n  No diagnostics recorded yet.\r\n")?;
        } else {
            for row in rows {
                write!(out, "\r\n{}", clipped(&row, width))?;
            }
            write!(out, "\r\n")?;
        }
        self.has_transcript_block = true;
        out.flush()
    }

    pub fn resume_list(&mut self, out: &mut impl Write, menu: &str) -> io::Result<()> {
        self.resume_list_inner(out, menu)
    }

    fn resume_list_inner(&mut self, out: &mut impl Write, menu: &str) -> io::Result<()> {
        self.flush_responses_inner(out)?;
        self.clear(out)?;
        self.message_indent.clear();
        self.raw_text(out, "\n")?;
        for line in menu.lines() {
            if self.colour && (line.starts_with("Saved") || line.trim_start().starts_with('[')) {
                queue!(
                    out,
                    SetForegroundColor(Color::Cyan),
                    SetAttribute(Attribute::Bold)
                )?;
            }
            self.raw_text(out, line)?;
            if self.colour {
                queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
            }
            self.raw_text(out, "\n")?;
        }
        self.raw_text(out, "\nChoose a number, ID, or title.\n")
    }

    pub fn stats(&mut self, out: &mut impl Write, lines: &[StatsDisplayLine]) -> io::Result<()> {
        self.flush_responses(out)?;
        self.stats_view = Some(lines.to_vec());
        self.stats_offset = 0;
        self.paint_stats(out)
    }

    pub fn stats_open(&self) -> bool {
        self.stats_view.is_some()
    }
    pub fn close_stats(&mut self) {
        self.stats_view = None;
    }
    pub fn stats_page(&mut self, down: bool) {
        let n = self.height.saturating_sub(5).max(1);
        self.stats_offset = if down {
            self.stats_offset.saturating_add(n)
        } else {
            self.stats_offset.saturating_sub(n)
        };
    }
    fn paint_stats(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.clear(out)?;
        let margin = self.panel_margin();
        let width = self.panel_content_width();
        let rows = stats_rows(self.stats_view.as_deref().unwrap_or_default(), width);
        let cap = self.height.saturating_sub(5).max(1);
        self.stats_offset = self.stats_offset.min(rows.len().saturating_sub(cap));
        let mut shown = vec![(format!("{margin}Statistics"), Some(Color::Cyan))];
        shown.extend(
            rows.iter()
                .skip(self.stats_offset)
                .take(cap)
                .map(|(text, color)| (format!("{margin}{text}"), *color)),
        );
        shown.push((
            format!("{margin}{}", clipped("/stats session · usage · runs · timing", width)),
            None,
        ));
        let help = if rows.len() > cap {
            "PgUp/PgDn browse · Esc close"
        } else {
            "Esc close"
        };
        shown.push((format!("{margin}{}", clipped(help, width)), None));
        for (text, color) in shown {
            write!(out, "\r\n")?;
            if self.colour
                && let Some(color) = color
            {
                queue!(out, SetForegroundColor(color))?;
            }
            write!(out, "{text}")?;
            if self.colour {
                queue!(out, ResetColor)?;
            }
            self.panel_line_widths.push(text.width());
        }
        self.panel_rows = self.panel_line_widths.len() as u16;
        self.panel_cursor_row = self.panel_rows.saturating_sub(1);
        self.panel_cursor_column = self.panel_line_widths.last().copied().unwrap_or(0) as u16;
        out.flush()
    }

    pub fn enable_tty_size_sync(&mut self) {
        self.tty_size_sync = true;
    }

    fn surface_theme(&self) -> Option<ThemeColors> {
        if !self.colour {
            return None;
        }
        let colorfgbg = env::var("COLORFGBG").ok();
        terminal_theme_for(colorfgbg.as_deref(), self.truecolor)
    }

    #[cfg(test)]
    pub(crate) fn set_truecolor(&mut self, truecolor: bool) {
        self.truecolor = truecolor;
    }

    pub fn clear(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.last_panel_stamp = None;
        self.last_voice_layout = None;
        self.last_voice_row = None;
        if self.panel_rows > 0 {
            out.write_all(b"\x1b[?2026h")?;
            let below = self
                .panel_rows
                .saturating_sub(self.panel_cursor_row.saturating_add(1));
            if below > 0 {
                queue!(out, crossterm::cursor::MoveDown(below))?;
            }
            if self.line.is_empty() {
                queue!(
                    out,
                    MoveUp(self.panel_rows),
                    MoveToColumn(0),
                    Clear(ClearType::CurrentLine),
                    Clear(ClearType::FromCursorDown)
                )?;
            } else {
                queue!(
                    out,
                    MoveUp(self.panel_rows),
                    MoveToColumn(self.line.width().min(self.columns - 1) as u16),
                    Clear(ClearType::FromCursorDown)
                )?;
            }
            out.write_all(b"\x1b[?2026l")?;
            self.panel_rows = 0;
            self.panel_cursor_row = 0;
            self.panel_cursor_column = 0;
            self.panel_line_widths.clear();
        }
        Ok(())
    }
    pub(crate) fn layout(&self) -> LayoutMetrics {
        LayoutMetrics::from_terminal(self.columns, self.height)
    }

    fn panel_margin(&self) -> &'static str {
        self.layout().margin
    }

    fn available_width(&self) -> usize {
        self.layout().available_width
    }

    fn panel_content_width(&self) -> usize {
        self.layout().content_width
    }

    pub fn editor_wrap_width(&self) -> usize {
        self.panel_content_width().saturating_sub(3).max(1)
    }

    fn user_band_width(&self) -> usize {
        self.layout().user_band_width
    }

    fn prose_column_limit(&self) -> usize {
        self.layout().prose_limit_for_indent(self.message_indent.width())
    }

    /// Word-wrap human settings/help prose only. Tool argv, paths, code and
    /// diffs keep their existing literal renderers and underlying payloads.
    pub fn prose(&mut self, out: &mut impl Write, text: &str) -> io::Result<()> {
        self.prose_inner(out, text)
    }

    fn prose_inner(&mut self, out: &mut impl Write, text: &str) -> io::Result<()> {
        self.flush_responses_inner(out)?;
        let width = self.prose_column_limit();
        let mut rows = Vec::new();
        for line in clean(text).split('\n') {
            let indent = line
                .chars()
                .take_while(|c| *c == ' ')
                .count()
                .min(width.saturating_sub(1));
            let prefix = " ".repeat(indent);
            rows.extend(
                display_wrap_words(line.trim_start_matches(' '), width.saturating_sub(indent))
                    .into_iter()
                    .map(|line| format!("{prefix}{line}")),
            );
        }
        self.raw_text(out, &rows.join("\n"))
    }

    pub fn text(&mut self, out: &mut impl Write, text: &str) -> io::Result<()> {
        self.text_inner(out, text)
    }

    fn text_inner(&mut self, out: &mut impl Write, text: &str) -> io::Result<()> {
        self.flush_responses_inner(out)?;
        self.flush_word_buffer(out)?;
        self.prose_wrap = false;
        self.raw_text(out, text)
    }

    pub fn user_prompt_text(&mut self, out: &mut impl Write, text: &str) -> io::Result<()> {
        let source = self
            .pending_user_source
            .take()
            .unwrap_or_else(|| "CLI".to_owned());
        if !text.starts_with("[Steer] ") {
            self.transcript
                .push_user_message(source, text, Vec::new());
        }
        self.user_prompt_rendered(out, text)
    }

    fn user_prompt_rendered(
        &mut self,
        out: &mut impl Write,
        text: &str,
    ) -> io::Result<()> {
        self.flush_responses_inner(out)?;
        self.flush_word_buffer(out)?;
        let theme = self.surface_theme();
        let user_style = user_band_style_for(self.colour && self.message_band, theme, self.truecolor);
        let margin = self.panel_margin();
        let margin_w = margin.width();
        let band_width = self.user_band_width();
        let first_prefix_w = if self.line.width() > margin_w {
            self.line.width().saturating_sub(margin_w)
        } else {
            2
        };
        let first_text_width = band_width.saturating_sub(first_prefix_w).max(1);
        let cont_text_width = band_width.saturating_sub(2).max(1);
        let cleaned = clean(text);
        let paragraphs = cleaned.split('\n').collect::<Vec<_>>();
        let mut first_line = true;
        let mut band_open_on_current_line =
            self.message_band && user_style.is_some() && self.line.width() > margin_w;
        for (para_idx, paragraph) in paragraphs.into_iter().enumerate() {
            let line1_width = if para_idx == 0 && first_line {
                first_text_width
            } else {
                cont_text_width
            };
            let wrapped_rows = if paragraph.trim().is_empty() {
                vec![String::new()]
            } else {
                display_wrap_words_with_first_width(paragraph.trim(), line1_width, cont_text_width)
            };
            for (row_idx, row) in wrapped_rows.into_iter().enumerate() {
                let row_limit = if first_line && row_idx == 0 && self.line.width() > margin_w {
                    first_text_width
                } else {
                    cont_text_width
                };
                let row = clipped(&row, row_limit);
                if first_line && self.line.width() > margin_w {
                    write!(out, "{row}")?;
                    self.line.push_str(&row);
                    if let Some((bg, fg)) = user_style {
                        self.finish_user_band_row(out, margin_w + band_width, bg, fg)?;
                        band_open_on_current_line = false;
                    }
                    first_line = false;
                } else {
                    if let Some((bg, fg)) = user_style {
                        self.begin_user_band_row(out, bg, fg, true)?;
                        write!(out, "  {row}")?;
                        self.line = format!("{margin}  {row}");
                        self.finish_user_band_row(out, margin_w + band_width, bg, fg)?;
                        band_open_on_current_line = false;
                    } else {
                        write!(out, "\r\n{margin}  {row}")?;
                        self.line = format!("{margin}  {row}");
                    }
                    first_line = false;
                }
            }
        }
        if self.message_band {
            if band_open_on_current_line
                && let Some((bg, fg)) = user_style
            {
                self.finish_user_band_row(out, margin_w + band_width, bg, fg)?;
            } else if band_open_on_current_line && self.colour {
                queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
            }
            self.message_band = false;
        }
        self.message_indent.clear();
        self.line.clear();
        write!(out, "\r\n")?;
        out.flush()
    }

    fn markdown_render_options(&self, first_line_prefix_width: usize) -> MarkdownRenderOptions {
        let layout = self.layout();
        MarkdownRenderOptions {
            available_width: layout.available_width,
            code_width: layout.code_width.saturating_add(layout.margin_width),
            first_line_prefix_width,
            indent: "    ",
            colour: self.colour,
            osc8: self.colour,
            theme: self.surface_theme(),
        }
    }

    fn write_markdown_lines(
        &mut self,
        out: &mut impl Write,
        lines: &[String],
        trailing_newline: bool,
    ) -> io::Result<()> {
        if lines.is_empty() {
            return Ok(());
        }
        self.clear(out)?;
        for (idx, row) in lines.iter().enumerate() {
            if idx == 0 {
                write!(out, "{row}")?;
            } else {
                write!(out, "\r\n{row}")?;
            }
            if idx + 1 < lines.len() || trailing_newline {
                write!(out, "\r\n")?;
                self.line.clear();
            } else {
                self.line = clean(row);
            }
        }
        if trailing_newline {
            self.line.clear();
        }
        out.flush()
    }

    pub fn assistant_text(&mut self, out: &mut impl Write, text: &str) -> io::Result<()> {
        self.transcript.append_assistant_chunk(text);
        let first_w = if self.response_stream.emitted_any_line() {
            0
        } else {
            self.line.width().min(self.available_width().saturating_sub(1))
        };
        let opts = self.markdown_render_options(first_w);
        let lines = self.response_stream.push_chunk(text, opts);
        self.write_markdown_lines(out, &lines, true)
    }

    pub fn child_text(&mut self, out: &mut impl Write, text: &str) -> io::Result<()> {
        let first_w = if self.child_stream.emitted_any_line() {
            0
        } else {
            self.line.width().min(self.available_width().saturating_sub(1))
        };
        let opts = self.markdown_render_options(first_w);
        let lines = self.child_stream.push_chunk(text, opts);
        self.write_markdown_lines(out, &lines, true)
    }

    pub fn flush_for_menu(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.flush_responses(out)?;
        self.flush_word_buffer(out)?;
        self.clear(out)
    }

    fn flush_responses(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.flush_responses_inner(out)
    }

    fn flush_responses_inner(&mut self, out: &mut impl Write) -> io::Result<()> {
        let first_w = if self.response_stream.emitted_any_line() {
            0
        } else {
            self.line.width().min(self.available_width().saturating_sub(1))
        };
        let opts = self.markdown_render_options(first_w);
        let lines = self.response_stream.flush(opts);
        self.write_markdown_lines(out, &lines, false)?;

        let child_first_w = if self.child_stream.emitted_any_line() {
            0
        } else {
            self.line.width().min(self.available_width().saturating_sub(1))
        };
        let child_opts = self.markdown_render_options(child_first_w);
        let child_lines = self.child_stream.flush(child_opts);
        self.write_markdown_lines(out, &child_lines, false)?;

        self.flush_word_buffer(out)?;
        self.prose_wrap = false;
        Ok(())
    }

    pub fn error(&mut self, out: &mut impl Write, message: &str) -> io::Result<()> {
        self.diagnostic(message);
        self.transcript.push_error(message);
        self.error_inner(out, message)
    }

    fn error_inner(&mut self, out: &mut impl Write, message: &str) -> io::Result<()> {
        self.flush_responses_inner(out)?;
        self.clear(out)?;
        self.message_indent.clear();
        self.message_band = false;
        if self.colour {
            queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        }
        self.raw_text(out, "\n\n  ! ")?;
        if self.colour {
            queue!(
                out,
                SetForegroundColor(semantic_color(
                    self.surface_theme(),
                    |theme| theme.failure,
                    Color::Red
                )),
                SetAttribute(Attribute::Bold)
            )?;
        }
        self.raw_text(out, "Error")?;
        if self.colour {
            queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        }
        self.message_indent = "    ".into();
        let result = self.raw_text(out, &format!("\n{}\n", clean(message).trim()));
        self.message_indent.clear();
        self.has_transcript_block = true;
        result
    }

    fn finish_user_band_row(
        &self,
        out: &mut impl Write,
        target_total_width: usize,
        _background: Color,
        _foreground: Option<Color>,
    ) -> io::Result<()> {
        let pad = target_total_width.saturating_sub(self.line.width());
        if pad > 0 {
            write!(out, "{}", " ".repeat(pad))?;
        }
        queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        Ok(())
    }

    fn write_newline(&mut self, out: &mut impl Write, is_end: bool) -> io::Result<()> {
        if self.message_band
            && let Some((background, foreground)) =
                user_band_style_for(self.colour, self.surface_theme(), self.truecolor)
        {
            let target = self.panel_margin().width() + self.user_band_width();
            self.finish_user_band_row(out, target, background, foreground)?;
            if is_end {
                write!(out, "\r\n")?;
                self.line.clear();
            } else {
                self.begin_user_band_row(out, background, foreground, true)?;
                write!(out, "  ")?;
                self.line.clone_from(&self.message_indent);
            }
        } else {
            write!(out, "\r\n")?;
            self.line.clear();
        }
        Ok(())
    }

    fn write_literal_char(&mut self, out: &mut impl Write, c: char) -> io::Result<()> {
        if self.line.is_empty() && !self.message_indent.is_empty() {
            write!(out, "{}", self.message_indent)?;
            self.line.clone_from(&self.message_indent);
        }
        let mut next = self.line.clone();
        next.push(c);
        let limit = if self.message_band {
            (self.panel_margin().width() + self.user_band_width()).min(self.available_width())
        } else {
            self.columns
        };
        if next.width() >= limit {
            if self.message_band
                && let Some((background, foreground)) =
                    user_band_style_for(self.colour, self.surface_theme(), self.truecolor)
            {
                let target = self.panel_margin().width() + self.user_band_width();
                self.finish_user_band_row(out, target, background, foreground)?;
                self.begin_user_band_row(out, background, foreground, true)?;
                write!(out, "  ")?;
                self.line.clone_from(&self.message_indent);
            } else {
                write!(out, "\r\n{}", self.message_indent)?;
                self.line.clone_from(&self.message_indent);
            }
            next = c.to_string();
            if !self.message_indent.is_empty() {
                next.insert_str(0, &self.message_indent);
            }
        }
        write!(out, "{c}")?;
        self.line = next;
        Ok(())
    }

    fn flush_word_buffer(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.word_buffer.is_empty() {
            return Ok(());
        }
        let word = std::mem::take(&mut self.word_buffer);
        let limit = self.prose_column_limit();
        if self.line.is_empty() && !self.message_indent.is_empty() {
            write!(out, "{}", self.message_indent)?;
            self.line.clone_from(&self.message_indent);
        }
        let content_width = limit.saturating_sub(self.message_indent.width()).max(1);
        if word.width() <= content_width {
            if self.line.width() + word.width() > limit
                && self.line.width() > self.message_indent.width()
            {
                if self.message_band
                    && let Some((background, foreground)) = user_band_style_for(
                        self.colour,
                        self.surface_theme(),
                        self.truecolor,
                    )
                {
                    let target = self.panel_margin().width() + self.user_band_width();
                    self.finish_user_band_row(out, target, background, foreground)?;
                    self.begin_user_band_row(out, background, foreground, true)?;
                    write!(out, "  ")?;
                } else {
                    write!(out, "\r\n{}", self.message_indent)?;
                }
                self.line.clone_from(&self.message_indent);
            }
            write!(out, "{word}")?;
            self.line.push_str(&word);
        } else {
            for c in word.chars() {
                self.write_literal_char(out, c)?;
            }
        }
        Ok(())
    }

    fn raw_text(&mut self, out: &mut impl Write, text: &str) -> io::Result<()> {
        self.clear(out)?;
        for (offset, c) in text.char_indices() {
            if self.prose_wrap && !matches!(c, ' ' | '\t' | '\n') {
                self.word_buffer.push(c);
                let content_limit = self
                    .prose_column_limit()
                    .saturating_sub(self.message_indent.width())
                    .max(1);
                if self.word_buffer.width() >= content_limit {
                    self.flush_word_buffer(out)?;
                }
                continue;
            }
            if self.prose_wrap {
                self.flush_word_buffer(out)?;
            }
            if c == '\t' {
                let spaces = 8 - self.line.width() % 8;
                for _ in 0..spaces {
                    if self.line.is_empty() && !self.message_indent.is_empty() {
                        write!(out, "{}", self.message_indent)?;
                        self.line.clone_from(&self.message_indent);
                    }
                    write!(out, " ")?;
                    self.line.push(' ');
                }
                continue;
            }
            if c == '\n' {
                self.write_newline(out, offset + c.len_utf8() == text.len())?;
                continue;
            }
            if self.prose_wrap && c == ' ' {
                let limit = self.prose_column_limit();
                if self.line.is_empty() && !self.message_indent.is_empty() {
                    write!(out, "{}", self.message_indent)?;
                    self.line.clone_from(&self.message_indent);
                }
                if self.line.width() >= limit {
                    if self.message_band
                        && let Some((background, foreground)) = user_band_style_for(
                            self.colour,
                            self.surface_theme(),
                            self.truecolor,
                        )
                    {
                        let target = self.panel_margin().width() + self.user_band_width();
                        self.finish_user_band_row(out, target, background, foreground)?;
                        self.begin_user_band_row(out, background, foreground, true)?;
                        write!(out, "  ")?;
                    } else {
                        write!(out, "\r\n{}", self.message_indent)?;
                    }
                    self.line.clone_from(&self.message_indent);
                } else if self.line.width() > self.message_indent.width() {
                    write!(out, " ")?;
                    self.line.push(' ');
                }
                continue;
            }
            self.write_literal_char(out, c)?;
        }
        if self.message_band && text.ends_with('\n') {
            self.message_indent.clear();
            if self.colour {
                queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
            }
            self.message_band = false;
        }
        out.flush()
    }

    pub fn begin_user_turn(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.begin_input_turn(out, "CLI")
    }

    pub fn record_event(&mut self, state: &ChatState, event: &str) {
        match event {
            "stage" | "step" | "sources" | "memories" | "tool_context_accepted" => {
                if let Some(line) = state.activity.last() {
                    // Pipeline phases are diagnostics; the live status already
                    // represents model availability without repeating history rows.
                    if !line.contains("(model.ready)")
                        && !line.contains("(model.load)")
                        && !line.contains("(queue.wait)")
                    {
                        self.work.activity(line);
                    }
                }
            }
            "notice" => {
                if let Some(notice) = state.notices.last() {
                    self.work.push(&format!("  ! Notice {notice}"));
                }
            }
            _ => {}
        }
    }

    pub fn context_notice(&mut self, out: &mut impl Write, activity: &str) -> io::Result<()> {
        let summary = context_coverage_details(activity)
            .map(|details| {
                activity_summary(&format!("Context reduced (context.reduced) {details}"))
            })
            .unwrap_or_else(|| "Context reduced; detailed coverage is unavailable.".into());
        self.text(out, &format!("\n  • {summary}\n"))
    }

    pub fn title(&mut self, title: &str) {
        self.title = clipped(title.trim(), 120);
    }

    pub fn set_executor_degraded(&mut self, degraded: bool) {
        self.executor_degraded = degraded;
    }
    pub fn set_link(&mut self, link: Option<bool>) {
        self.link = link;
    }

    pub fn diagnostic(&mut self, text: &str) {
        self.work.add(text, true);
    }

    pub fn set_permission_mode(
        &mut self,
        mode: crate::domain::models::execution::ExecutionMode,
    ) {
        use crate::domain::models::execution::ExecutionMode;
        self.permission_badge = match mode {
            ExecutionMode::Supervised => None,
            other => Some(other.label()),
        };
    }

    pub fn set_runtime_metadata(&mut self, model: &str, effort: &str, context: Option<(u64, u64)>) {
        self.set_runtime_metadata_full(model, effort, context, false, None, false);
    }

    pub fn set_runtime_metadata_full(
        &mut self,
        model: &str,
        effort: &str,
        context: Option<(u64, u64)>,
        needs_web: bool,
        memory_scope: Option<&str>,
        child_active: bool,
    ) {
        let context = context
            .filter(|(_, limit)| *limit > 0)
            .map(|(used, limit)| {
                let pct = (used.saturating_mul(100) / limit).min(100);
                format!(" · Context {pct}%")
            })
            .unwrap_or_default();
        let mode = self
            .permission_badge
            .map(|label| format!(" · {label}"))
            .unwrap_or_default();
        let web = if needs_web { " · Web" } else { "" };
        let memory = memory_scope
            .map(clean)
            .filter(|scope| !scope.is_empty())
            .map(|scope| format!(" · Mem {scope}"))
            .unwrap_or_default();
        let subagent = if child_active { " · Subagent" } else { "" };
        self.runtime_metadata = Some(format!(
            "{} · {}{}{}{}{}{}",
            clean(model),
            clean(effort),
            context,
            mode,
            web,
            memory,
            subagent,
        ));
    }

    fn footer(&self) -> (String, String, String) {
        let metrics = self.layout();
        let margin = metrics.margin;
        let width = metrics.footer_width;
        let compact = width < 38;
        let status = match (self.link, compact) {
            (Some(true), true) => "● Phone",
            (Some(false), true) => "● Offline",
            (None, true) => "",
            (Some(true), false) => "● Phone connected",
            (Some(false), false) => "● Phone disconnected",
            (None, false) => "",
        };
        let status = if self.executor_degraded {
            if status.is_empty() {
                "Local actions paused".to_owned()
            } else {
                format!("Local actions paused · {status}")
            }
        } else {
            status.to_owned()
        };

        let status = clipped(&status, width.saturating_sub(margin.len()));
        let gap = usize::from(!status.is_empty());
        let left_width = width.saturating_sub(margin.len() + status.width() + gap);
        let title = if let Some(metadata) = self.runtime_metadata.as_deref() {
            metadata
        } else if self.title.is_empty() {
            "New conversation"
        } else {
            &self.title
        };
        let title = clipped(title, left_width);
        let pad = width.saturating_sub(margin.len() + title.width() + status.width());
        let left = format!("{margin}{title}{}", " ".repeat(pad));
        let path_budget = width.saturating_sub(margin.len());
        let path = clean(&self.directory);
        let path = if path.width() > path_budget {
            let mut tail = String::new();
            for g in path.graphemes(true).rev() {
                if tail.width() + g.width() + 1 > path_budget {
                    break;
                }
                tail.insert_str(0, g);
            }
            format!("{margin}…{tail}")
        } else {
            format!("{margin}{path}")
        };
        (left, status, path)
    }

    pub fn work_turn(&mut self, prompt: &str) {
        self.close_stats();
        self.live_turn_finalized = false;
        if self.title.is_empty() {
            self.title(prompt.lines().next().unwrap_or_default());
        }
        self.work
            .push(&format!("  › {}", clipped(&visible_literal(prompt), 160)));
    }

    pub fn work(&mut self, text: &str) {
        self.work.push(text);
    }

    pub fn operation_start(
        &mut self,
        out: &mut impl Write,
        verb: &str,
        target: &str,
    ) -> io::Result<()> {
        let label = format!(
            "  ● {verb} {}",
            visible_literal(&crate::core::terminal_text::tool_display(target))
        );
        // A synchronous local read may finish before the next event-loop paint.
        self.clear(out)?;
        let row = clipped(&label, self.columns.saturating_sub(1));
        write!(out, "\r\n{row}")?;
        self.panel_rows = 1;
        self.panel_cursor_row = 0;
        self.panel_cursor_column = row.width() as u16;
        self.panel_line_widths = vec![row.width()];
        out.flush()
    }

    pub fn flush_explored(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.flush_explored_inner(out)
    }

    fn flush_explored_inner(&mut self, out: &mut impl Write) -> io::Result<()> {
        let Some(items) = self.transcript.flush_explored() else {
            return Ok(());
        };
        self.clear(out)?;
        let mode = self.transcript.detail_mode();
        self.render_explored_group_inner(out, &items, mode)
    }

    pub fn complete_turn(&mut self, out: &mut impl Write, elapsed_ms: u64) -> io::Result<()> {
        self.finish_turn(out, super::transcript::TurnOutcome::Completed, elapsed_ms)
    }

    pub fn finish_live_turn(
        &mut self,
        out: &mut impl Write,
        outcome: super::transcript::TurnOutcome,
        elapsed_ms: u64,
    ) -> io::Result<()> {
        if self.live_turn_finalized {
            return Ok(());
        }
        self.live_turn_finalized = true;
        self.finish_turn(out, outcome, elapsed_ms)
    }

    pub fn finish_turn(
        &mut self,
        out: &mut impl Write,
        outcome: super::transcript::TurnOutcome,
        elapsed_ms: u64,
    ) -> io::Result<()> {
        self.finish_turn_inner(out, outcome, elapsed_ms)
    }

    fn finish_turn_inner(
        &mut self,
        out: &mut impl Write,
        outcome: super::transcript::TurnOutcome,
        elapsed_ms: u64,
    ) -> io::Result<()> {
        self.clear(out)?;
        self.flush_responses_inner(out)?;
        self.flush_explored_inner(out)?;
        self.clear(out)?;
        self.line.clear();
        self.transcript
            .push_completion_with_outcome(outcome, elapsed_ms);
        let summary = super::transcript::format_turn_outcome_line(outcome, elapsed_ms);
        if self
            .work
            .lines
            .back()
            .is_none_or(|(line, _, _)| line != &summary)
        {
            self.work.push(&summary);
        }
        let theme = self.surface_theme();
        let render_state = ChatState::default();
        write!(out, "\r\n")?;
        render_activity_line(out, &summary, &render_state, theme, self.colour)?;
        write!(out, "\r\n")?;
        self.has_transcript_block = true;
        out.flush()
    }

    pub fn operation_result(
        &mut self,
        out: &mut impl Write,
        entry: &crate::domain::services::chat::OperationTranscriptEntry,
    ) -> io::Result<()> {
        self.operation_result_inner(out, entry)
    }

    fn operation_result_inner(
        &mut self,
        out: &mut impl Write,
        entry: &crate::domain::services::chat::OperationTranscriptEntry,
    ) -> io::Result<()> {
        let entry = crate::domain::services::chat::OperationTranscriptEntry {
            target: crate::core::terminal_text::tool_display(&entry.target),
            output: crate::core::terminal_text::tool_display(&entry.output),
            ..entry.clone()
        };
        let entry = &entry;
        self.work.result(entry);
        self.flush_responses_inner(out)?;
        if !matches!(entry.kind.as_str(), "Read" | "Search") || entry.depth > 0 {
            self.flush_explored_inner(out)?;
        }
        let Some(item) = self.transcript.push_operation(entry) else {
            // Consecutive depth-0 Read/Search operations group into one live `• Explored` block.
            return Ok(());
        };
        self.clear(out)?;
        self.message_indent.clear();
        self.line.clear();
        let mode = self.transcript.detail_mode();
        self.render_action_item_inner(out, &item, mode)?;
        out.flush()
    }

    pub fn set_execution_paused(&mut self, paused: bool) {
        self.execution_paused = paused;
    }

    pub fn push_steer(&mut self, text: String) {
        let cleaned = clean(&text);
        if !cleaned.is_empty() {
            self.queued_steers.push(cleaned);
        }
    }

    pub fn clear_steers(&mut self) {
        self.queued_steers.clear();
    }

    pub fn commentary(&mut self, out: &mut impl Write, text: &str) -> io::Result<()> {
        self.commentary_inner(out, text)
    }

    fn commentary_inner(&mut self, out: &mut impl Write, text: &str) -> io::Result<()> {
        if !self.transcript.would_accept_commentary(text) {
            return Ok(());
        }
        let cleaned = clean(text).trim().to_owned();
        self.work.activity(&format!("● {cleaned}"));
        self.flush_responses_inner(out)?;
        self.flush_explored_inner(out)?;
        self.transcript.push_commentary(&cleaned);
        self.clear(out)?;
        self.message_indent.clear();
        self.line.clear();
        let theme = self.surface_theme();
        super::transcript::render_commentary_bold(
            out,
            &cleaned,
            self.layout().available_width,
            self.colour,
            theme,
        )?;
        out.flush()?;
        self.has_transcript_block = true;
        Ok(())
    }

    #[cfg(test)]
    pub fn scroll_details(&mut self, pages: isize) {
        self.detail_anchor = self.work.move_anchor(
            self.detail_anchor,
            pages,
            self.detail_capacity,
            self.layout().available_width,
            self.diagnostics,
        );
    }

    /// Older pages are inserted before existing rows. Shift stable row IDs so
    /// the currently visible anchor continues to identify the same text.
    #[cfg(test)]
    pub fn prepend_work(&mut self, text: &[String]) {
        let rows = text
            .iter()
            .flat_map(|line| clean(line).lines().map(str::to_owned).collect::<Vec<_>>())
            .collect::<Vec<_>>();
        let count = rows.len() as u64;
        if count == 0 {
            return;
        }
        let anchor = self
            .detail_anchor
            .or_else(|| self.work.lines.back().map(|(_, _, id)| (*id, usize::MAX)));
        for (_, _, id) in &mut self.work.lines {
            *id += count;
        }
        for (index, row) in rows.into_iter().enumerate().rev() {
            self.work.bytes += row.len();
            self.work.lines.push_front((row, false, index as u64 + 1));
        }
        self.work.sequence += count;
        self.detail_anchor = anchor.map(|(id, part)| (id + count, part));
        // Existing scrolling keeps its bounded text buffer. A later read can
        // retrieve old server pages again rather than dispatching any action.
        while self.work.lines.len() > 16384 || self.work.bytes > 4 * 1024 * 1024 {
            if let Some((row, _, _)) = self.work.lines.pop_back() {
                self.work.bytes -= row.len();
                self.work.truncated = true;
            }
        }
    }

    pub fn latest_work(&mut self, diagnostics: bool) {
        self.diagnostics = diagnostics;
        self.detail_anchor = None;
    }

    /// Show the exact validated action proposal; this method has no authority effects.
    pub fn approval(
        &mut self,
        out: &mut impl Write,
        action: &crate::domain::services::chat::PendingOutputAction,
        child: bool,
    ) -> io::Result<()> {
        self.approval_inner(out, action, child)
    }

    fn approval_inner(
        &mut self,
        out: &mut impl Write,
        action: &crate::domain::services::chat::PendingOutputAction,
        child: bool,
    ) -> io::Result<()> {
        if action
            .assessment
            .as_ref()
            .is_some_and(|gate| gate.pending())
        {
            self.set_awaiting_approval(false);
            let first_party = action
                .assessment
                .as_ref()
                .is_some_and(|gate| gate.first_party_allowed);
            self.work(if first_party { "Assessing command · local first; authenticated Cortex fallback if unavailable · nothing dispatched · Ctrl+C cancels" } else { "Assessing command · local-only; no fallback request · nothing dispatched · Ctrl+C cancels" });
            return Ok(());
        }

        use crate::domain::models::tools::ToolName;

        if !action.receipt.matches(&action.request) || action.receipt.status != "pending" {
            self.text_inner(out, "\n  • Approval details unavailable\n")?;
            return Ok(());
        }
        self.flush_explored_inner(out)?;
        if self.message_band {
            queue!(out, ResetColor)?;
            self.message_band = false;
        }
        self.message_indent.clear();
        let question = match action.request.name {
            ToolName::RunCommand if inspection_root(&action.request).is_some() => {
                "Inspect this directory's metadata?"
            }
            ToolName::RunCommand => "Run this command?",
            ToolName::ReplaceFileContent => "Apply this file change?",
            _ => "Allow this action?",
        };
        let action_label = match action.request.name {
            ToolName::RunCommand if inspection_root(&action.request).is_some() => {
                "Inspect directory metadata"
            }
            ToolName::RunCommand => "Run command",
            ToolName::ReplaceFileContent => "Edit file",
            _ => "Execute action",
        };
        self.text_inner(
            out,
            if self.has_transcript_block {
                "\n\n  ? "
            } else {
                "\n  ? "
            },
        )?;
        if self.colour {
            queue!(out, SetAttribute(Attribute::Bold))?;
            queue!(
                out,
                SetForegroundColor(self.surface_theme().map_or(Color::Yellow, |theme| theme.pending))
            )?;
        }
        if child {
            self.text_inner(out, "Child · ")?;
        }
        self.text_inner(out, question)?;
        if self.colour {
            queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        }
        self.approval_line(out, 4, &format!("Action: {action_label}"))?;
        match action.request.name {
            ToolName::RunCommand => {
                let cwd = action.request.arguments["cwd"].as_str().unwrap_or(".");
                let argv = action.request.arguments["argv"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let mode_label = if action.request.arguments["background"].as_bool() == Some(true)
                {
                    "Background"
                } else {
                    "Foreground"
                };
                self.approval_line(out, 4, &format!("Directory: {}", visible_literal(cwd)))?;
                self.approval_line(out, 4, &format!("Mode: {mode_label}"))?;
                if let Some(root) = inspection_root(&action.request) {
                    self.approval_line(out, 4, &format!("Inspect: {}", visible_literal(root)))?;
                    self.approval_line(out,4,"Reads filesystem metadata for counts and sizes; no file contents. Coverage can be incomplete.")?;
                }
                if let Some(command) = command_preview(&argv) {
                    self.approval_line(out, 6, &format!("$ {command}"))?;
                } else {
                    self.approval_line(out, 4, "Command arguments (exact JSON):")?;
                    let argv = serde_json::to_string(&argv).unwrap_or_else(|_| "[]".to_owned());
                    self.approval_line(out, 6, &visible_literal(&argv))?;
                }
            }
            ToolName::ReplaceFileContent => {
                let path = action.request.arguments["path"].as_str().unwrap_or("file");
                if self.colour {
                    queue!(
                        out,
                        SetForegroundColor(
                            self.surface_theme().map_or(Color::Cyan, |theme| theme.path)
                        )
                    )?;
                }
                self.approval_line(out, 4, &visible_literal(path))?;
                if self.colour {
                    queue!(out, ResetColor)?;
                }
                self.approval_line(out, 4, "Proposed exact replacement:")?;
                let before = action.request.arguments["find"].as_str().unwrap_or("");
                let after = action.request.arguments["replace"].as_str().unwrap_or("");
                self.approval_fragment(out, '-', before, false)?;
                self.approval_fragment(out, '+', after, true)?;
            }
            _ => self.text_inner(out, "\n    Unsupported action details")?,
        }
        if let Some(badge) = action.safety_badge() {
            self.approval_line(out, 4, &format!("Safety: {}", visible_literal(&badge)))?;
        }
        // Grounded purpose comes from the model reason when present or
        // deterministically from the command, directory, and active context.
        let purpose = action
            .reason()
            .map(visible_literal)
            .unwrap_or_else(|| super::transcript::synthesize_approval_purpose(&action.request, None));
        self.approval_line(out, 4, &format!("Purpose: {purpose}"))?;
        let (level, explanation) = action.decision.risk();
        if self.colour {
            let color = match level {
                crate::domain::models::execution::RiskLevel::High => {
                    self.surface_theme().map_or(Color::Red, |theme| theme.failure)
                }
                crate::domain::models::execution::RiskLevel::Medium => {
                    self.surface_theme().map_or(Color::Yellow, |theme| theme.pending)
                }
                crate::domain::models::execution::RiskLevel::Low => {
                    self.surface_theme().map_or(Color::Green, |theme| theme.success)
                }
            };
            queue!(out, SetForegroundColor(color))?;
        }
        self.approval_line(out, 4, &format!("Risk: {} · {explanation}", level.label()))?;
        if self.colour {
            queue!(out, ResetColor)?;
        }
        self.text_inner(out, "\n")?;
        self.awaiting_approval = true;
        self.approval_choice = super::choice::ChoicePrompt::approval();
        self.decision_call = None;
        self.has_transcript_block = true;
        out.flush()
    }

    /// Shows a decision the model asks the user to make (Cortex 1.8). All
    /// text is model text, so it is shown as visible literals.
    pub fn decision(
        &mut self,
        out: &mut impl Write,
        pending: &crate::domain::services::chat::PendingDecision,
    ) -> io::Result<()> {
        self.decision_inner(out, pending)
    }

    fn decision_inner(
        &mut self,
        out: &mut impl Write,
        pending: &crate::domain::services::chat::PendingDecision,
    ) -> io::Result<()> {
        if self.message_band {
            queue!(out, ResetColor)?;
            self.message_band = false;
        }
        self.message_indent.clear();
        self.text_inner(
            out,
            if self.has_transcript_block {
                "\n\n  ? "
            } else {
                "\n  ? "
            },
        )?;
        if self.colour {
            queue!(out, SetAttribute(Attribute::Bold))?;
            queue!(
                out,
                SetForegroundColor(self.surface_theme().map_or(Color::Yellow, |theme| theme.pending))
            )?;
        }
        self.text_inner(out, "Cortex needs your decision")?;
        if self.colour {
            queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        }
        let decision = &pending.decision;
        for line in decision.question.trim().split('\n') {
            self.approval_line(out, 4, &visible_literal(line))?;
        }
        self.approval_line(
            out,
            4,
            &format!(
                "Recommended: {}",
                visible_literal(decision.recommended.trim())
            ),
        )?;
        self.approval_line(
            out,
            6,
            &format!(
                "Why: {}",
                visible_literal(decision.recommended_reason.trim())
            ),
        )?;
        self.approval_line(
            out,
            4,
            &format!(
                "Alternative: {}",
                visible_literal(decision.alternative.trim())
            ),
        )?;
        self.text_inner(out, "\n")?;
        self.show_decision_choice(pending);
        self.has_transcript_block = true;
        out.flush()
    }

    fn show_decision_choice(&mut self, pending: &crate::domain::services::chat::PendingDecision) {
        let one_line = |text: &str| visible_literal(text.trim());
        self.approval_choice = super::choice::ChoicePrompt::decision(
            &one_line(&pending.decision.recommended),
            &one_line(&pending.decision.alternative),
        );
        self.decision_call = Some(pending.request.call_id.clone());
        self.awaiting_approval = true;
    }

    /// A view hint only. The controller still owns the actual decision.
    pub fn set_awaiting_approval(&mut self, pending: bool) {
        if pending && (!self.awaiting_approval || self.decision_call.is_some()) {
            self.approval_choice = super::choice::ChoicePrompt::approval();
        }
        self.decision_call = None;
        self.awaiting_approval = pending;
    }

    /// A view hint only, like `set_awaiting_approval`, for a decision.
    pub fn set_awaiting_decision(
        &mut self,
        pending: &crate::domain::services::chat::PendingDecision,
    ) {
        if self.decision_call.as_deref() != Some(pending.request.call_id.as_str()) {
            self.show_decision_choice(pending);
        }
    }

    /// Gives one key to the approval choice list (Cortex 1.7).
    pub fn approval_key(
        &mut self,
        key: crossterm::event::KeyEvent,
    ) -> Option<super::choice::ChoiceOutcome> {
        self.approval_choice.key(key)
    }

    fn approval_line(
        &mut self,
        out: &mut impl Write,
        indent: usize,
        text: &str,
    ) -> io::Result<()> {
        self.text_inner(out, "\n")?;
        self.message_indent = " ".repeat(indent.min(self.columns.saturating_sub(2)));
        let result = self.text_inner(out, text);
        self.message_indent.clear();
        result
    }

    fn approval_fragment(
        &mut self,
        out: &mut impl Write,
        marker: char,
        fragment: &str,
        added: bool,
    ) -> io::Result<()> {
        let color = if added {
            self.surface_theme().map_or(Color::Green, |theme| theme.success)
        } else {
            self.surface_theme().map_or(Color::Red, |theme| theme.failure)
        };
        let lines = fragment.split('\n').collect::<Vec<_>>();
        for (index, line) in lines.iter().enumerate() {
            if self.colour {
                queue!(out, SetForegroundColor(color))?;
            }
            self.approval_line(out, 6, &format!("{marker} {}", visible_literal(line)))?;
            if self.colour {
                queue!(out, ResetColor)?;
            }
            if index + 1 < lines.len() {
                if self.colour {
                    queue!(
                        out,
                        SetForegroundColor(semantic_color(
                            self.surface_theme(),
                            |theme| theme.chrome,
                            Color::Reset
                        ))
                    )?;
                }
                self.message_indent = " ".repeat(8.min(self.columns.saturating_sub(2)));
                let result = self.text_inner(out, "  \\n");
                self.message_indent.clear();
                result?;
                if self.colour {
                    queue!(out, ResetColor)?;
                }
            }
        }
        if fragment.is_empty() {
            self.text_inner(out, "\n      (empty fragment)")?;
        }
        Ok(())
    }

    pub fn begin_assistant_turn(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.flush_responses(out)?;
        self.response_stream.reset();
        self.begin_turn(out, "●", false, false)
    }

    pub fn begin_input_turn(&mut self, out: &mut impl Write, source: &str) -> io::Result<()> {
        self.live_turn_finalized = false;
        self.pending_user_source = Some(source.to_owned());
        let marker = match source {
            "CLI" => "›".to_owned(),
            other => format!("{other} ›"),
        };
        self.begin_turn(out, &marker, true, false)
    }

    pub fn begin_child_turn(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.flush_responses(out)?;
        self.child_stream.reset();
        self.begin_turn(out, "● Child", false, true)
    }

    fn begin_turn(
        &mut self,
        out: &mut impl Write,
        marker: &str,
        user_band: bool,
        labelled: bool,
    ) -> io::Result<()> {
        self.begin_turn_rendered(out, marker, user_band, labelled)
    }

    fn begin_turn_rendered(
        &mut self,
        out: &mut impl Write,
        marker: &str,
        user_band: bool,
        labelled: bool,
    ) -> io::Result<()> {
        if self.message_band {
            queue!(out, ResetColor)?;
            self.message_band = false;
        }
        self.clear(out)?;
        self.flush_responses_inner(out)?;
        self.flush_explored_inner(out)?;
        if self.has_transcript_block {
            write!(out, "\r\n\r\n")?;
        } else {
            write!(out, "\r\n")?;
        }
        let theme = self.surface_theme();
        let user_style = user_band_style_for(self.colour && user_band, theme, self.truecolor);
        let margin = self.panel_margin();
        if let Some((background, foreground)) = user_style {
            self.begin_user_band_row(out, background, foreground, false)?;
            self.message_band = true;
        } else {
            write!(out, "{margin}")?;
        }
        if user_band && self.colour {
            queue!(out, SetAttribute(Attribute::Bold))?;
            let prompt_color = theme
                .unwrap_or_else(|| dark_theme_colors(self.truecolor))
                .prompt;
            queue!(out, SetForegroundColor(prompt_color))?;
        } else if self.colour && (marker.starts_with('•') || marker.starts_with('●')) {
            queue!(out, SetAttribute(Attribute::Bold))?;
        }
        write!(out, "{marker}")?;
        if self.colour {
            queue!(
                out,
                SetForegroundColor(Color::Reset),
                SetAttribute(Attribute::Reset)
            )?;
            if let Some((background, foreground)) = user_style {
                queue!(out, SetBackgroundColor(background))?;
                if let Some(foreground) = foreground {
                    queue!(out, SetForegroundColor(foreground))?;
                }
            }
        }
        self.message_indent = format!("{margin}  ");
        if labelled {
            if let Some((background, foreground)) = user_style {
                self.line = format!("{margin}{marker}");
                let target = margin.width() + self.user_band_width();
                self.finish_user_band_row(out, target, background, foreground)?;
                self.begin_user_band_row(out, background, foreground, true)?;
                write!(out, "  ")?;
            } else {
                write!(out, "\r\n{margin}  ")?;
            }
            self.line = self.message_indent.clone();
        } else {
            write!(out, " ")?;
            self.line = format!("{margin}{marker} ");
        }
        self.has_transcript_block = true;
        out.flush()
    }

    fn begin_user_band_row(
        &self,
        out: &mut impl Write,
        background: Color,
        foreground: Option<Color>,
        new_line: bool,
    ) -> io::Result<()> {
        let margin = self.panel_margin();
        queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        if new_line {
            write!(out, "\r\n")?;
        }
        queue!(out, MoveToColumn(0))?;
        write!(out, "{margin}")?;
        queue!(out, SetBackgroundColor(background))?;
        if let Some(foreground) = foreground {
            queue!(out, SetForegroundColor(foreground))?;
        }
        Ok(())
    }
    pub fn paint(
        &mut self,
        out: &mut impl Write,
        state: &ChatState,
        expanded: bool,
        elapsed: Option<Duration>,
        editor: Option<&Editor>,
        voice_status: Option<&str>,
    ) -> io::Result<()> {
        self.paint_with_commands(
            out,
            state,
            expanded,
            elapsed,
            editor,
            voice_status,
            &[],
            0,
            None,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn paint_with_commands(
        &mut self,
        out: &mut impl Write,
        state: &ChatState,
        expanded: bool,
        elapsed: Option<Duration>,
        editor: Option<&Editor>,
        voice_status: Option<&str>,
        suggestions: &[&CommandSuggestion],
        selected_suggestion: usize,
        command_token: Option<&str>,
        _thinking_visible: bool,
    ) -> io::Result<()> {
        if self.tty_size_sync
            && let Ok((w, h)) = crossterm::terminal::size()
        {
            self.sync_size(out, w, h)?;
        }
        let mut frame = Vec::new();
        self.paint_commands_frame(
            &mut frame,
            state,
            expanded,
            elapsed,
            editor,
            voice_status,
            suggestions,
            selected_suggestion,
            command_token,
            _thinking_visible,
        )?;
        if !frame.is_empty() {
            out.write_all(b"\x1b[?2026h")?;
            out.write_all(&frame)?;
            out.write_all(b"\x1b[?2026l")?;
            out.flush()?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_commands_frame(
        &mut self,
        out: &mut impl Write,
        state: &ChatState,
        expanded: bool,
        elapsed: Option<Duration>,
        editor: Option<&Editor>,
        voice_status: Option<&str>,
        suggestions: &[&CommandSuggestion],
        selected_suggestion: usize,
        command_token: Option<&str>,
        _thinking_visible: bool,
    ) -> io::Result<()> {
        if self.stats_open() && editor.is_some() && elapsed.is_none() {
            return self.paint_stats(out);
        }
        let metrics = self.layout();
        let theme = self.surface_theme();
        if state.complete || (editor.is_some() && elapsed.is_none()) {
            self.flush_responses(out)?;
        }
        let mut lines = Vec::new();
        for steer in &self.queued_steers {
            lines.push(clipped(
                &format!("  › [Steer] {steer}"),
                metrics.available_width,
            ));
        }
        if self.execution_paused {
            lines.push(clipped(
                "  Paused - Enter steer note, R to resume, Esc to cancel",
                metrics.available_width,
            ));
        }
        lines.extend(active_status(state, elapsed, expanded));
        if elapsed.is_some() && !state.complete {
            let preview_opts = MarkdownRenderOptions {
                colour: false,
                osc8: false,
                theme: None,
                ..self.markdown_render_options(0)
            };
            let preview = self.response_stream.preview_lines(preview_opts);
            if !preview.is_empty() {
                let keep = preview.len().saturating_sub(6);
                lines.extend(preview.into_iter().skip(keep));
            }
            if let Some(progress) = state.task_progress.as_ref() {
                lines.extend(super::transcript::format_task_progress_lines(
                    progress,
                    metrics.available_width,
                ));
            }
            if let Some(explored) = self.transcript.open_explored() {
                lines.extend(super::transcript::format_explored_group_lines(
                    explored,
                    metrics.available_width,
                ));
            }
        }
        let has_active_status = !lines.is_empty();
        if !expanded {
            for line in &mut lines {
                *line = clipped(line, metrics.available_width);
            }
        }
        let suggestion_limit = if self.height < 8 {
            0
        } else if self.height < 12 {
            1
        } else if self.height < 18 {
            3
        } else {
            6
        };
        let suggestion_count = suggestions.len().min(suggestion_limit);
        let suggestion_start_index = selected_suggestion
            .saturating_sub(suggestion_count.saturating_sub(1))
            .min(suggestions.len().saturating_sub(suggestion_count));
        let suggestion_end_index = suggestion_start_index + suggestion_count;
        let visible_suggestions = &suggestions[suggestion_start_index..suggestion_end_index];
        let selected_visible = selected_suggestion.saturating_sub(suggestion_start_index);
        let suggestion_start = lines.len();
        lines.extend(visible_suggestions.iter().enumerate().map(|(index, item)| {
            clipped(
                &format!(
                    "{}{} {}  {}",
                    metrics.margin,
                    if index == selected_visible {
                        '›'
                    } else {
                        ' '
                    },
                    item.command,
                    item.description
                ),
                metrics.available_width,
            )
        }));
        let suggestion_range = suggestion_start..lines.len();
        let footer_start = lines.len();
        let ctrl_o_hint = if expanded {
            "Ctrl+O collapse"
        } else {
            "Ctrl+O expand"
        };
        if editor.is_none() && elapsed.is_some() {
            lines.push(clipped(
                &format!("    {ctrl_o_hint} · Ctrl+C stop"),
                metrics.available_width,
            ));
        }
        if self.awaiting_approval {
            if self.height >= 8 {
                lines.push(String::new());
            }
            for row in self.approval_choice.lines(metrics.available_width, metrics.height) {
                lines.push(clipped(&row, metrics.available_width));
            }
            lines.push(String::new());
        }
        let mut cursor: Option<(u16, u16)> = None;
        let mut composer_band: Option<std::ops::Range<usize>> = None;
        let mut composer_draft: Option<std::ops::Range<usize>> = None;
        let available_width = metrics.available_width;
        let margin = metrics.margin;
        let margin_w = metrics.margin_width;
        let inner_width = metrics.content_width;
        let composer_style = composer_band_style_for(self.colour, theme, self.truecolor);
        let is_placeholder = editor.is_some_and(|editor| editor.text.is_empty());
        let voice_logical_row = voice_status.map(|_| lines.len());
        if let Some(status) = voice_status {
            lines.push(clipped(&format!("{margin}{status}"), available_width));
        }
        if let Some(editor) = editor {
            let editor_cols = metrics.composer_width;
            let tinted = composer_style.is_some();
            let rule_width = metrics.rule_width.max(1);
            lines.push(format!("{margin}{}", "─".repeat(rule_width)));
            let max_rows = if self.height >= 18 {
                6
            } else if self.height >= 12 {
                3
            } else {
                1
            };
            let placeholder = if self.execution_paused {
                "› Steer Cortex (R to resume, Esc to cancel)"
            } else if elapsed.is_some() {
                "› Steer active turn (Ctrl+P pause, Ctrl+C stop)"
            } else {
                "› Message Cortex"
            };
            let (draft, column, row) = if editor.text.is_empty() {
                (
                    clipped(placeholder, inner_width),
                    2u16,
                    0,
                )
            } else {
                editor_view(editor, editor_cols, max_rows)
            };
            let draft_lines = draft
                .lines()
                .map(|line| clipped(line, inner_width))
                .collect::<Vec<_>>();
            let draft_start = lines.len();
            lines.extend(draft_lines.iter().map(|line| format!("{margin}{line}")));
            composer_draft = Some(draft_start..lines.len());
            if tinted {
                composer_band = Some(draft_start..lines.len());
            }
            let cursor_col = (usize::from(column) + margin_w).min(available_width) as u16;
            cursor = Some((cursor_col, row + draft_start as u16));
            lines.push(format!("{margin}{}", "─".repeat(rule_width)));
            let hint_indent = if margin_w > 0 { "    " } else { "  " };
            let hint = if suggestion_count > 0 {
                if self.columns >= 64 {
                    format!("{hint_indent}↑↓ choose · Enter run · Tab complete · Esc close")
                } else if self.columns >= 36 {
                    format!("{hint_indent}↑↓ run · Tab complete · Esc close")
                } else {
                    format!("{hint_indent}↑↓ run · Tab · Esc")
                }
            } else if self.awaiting_approval {
                format!("{hint_indent}Waiting for approval · ↑↓ choose · Enter confirm · Y yes · N no")
            } else if self.execution_paused {
                format!("{hint_indent}Paused · Enter steer · R resume · Esc cancel · {ctrl_o_hint}")
            } else if elapsed.is_some() {
                format!("{hint_indent}Working · Enter steer · Ctrl+P pause · Ctrl+C stop · {ctrl_o_hint}")
            } else if editor.text.contains('\n')
                || self.columns < 64
                || cfg!(target_os = "android")
                || voice_status
                    .is_some_and(|status| status.starts_with("Recording") && status.contains('['))
            {
                format!("{hint_indent}Enter send   Ctrl+J newline")
            } else {
                format!("{hint_indent}Enter send   Ctrl+J newline   Hold Space dictate")
            };
            let hint = if suggestion_count == 0
                && elapsed.is_none()
                && !self.awaiting_approval
            {
                if self.columns < 64 {
                    format!("{margin}Ready · Enter send · Ctrl+J · {ctrl_o_hint}")
                } else {
                    format!("{hint_indent}Ready · {ctrl_o_hint} · {}", hint.trim_start())
                }
            } else {
                hint
            };
            lines.push(clipped(&hint, available_width));
        }
        let (footer_left, footer_status, footer_path) = self.footer();
        let status_row = lines.len();
        lines.push(clipped(&format!("{footer_left}{footer_status}"), available_width));
        if self.height >= 8 && self.runtime_metadata.is_none() {
            lines.push(clipped(&footer_path, available_width));
        }
        let cursor_logical_row = cursor.map(|(_, row)| usize::from(row));
        let mut physical_widths = Vec::new();
        let mut rendered_rows = Vec::with_capacity(lines.len());
        let mut physical = Vec::new();
        for (index, line) in lines.iter().enumerate() {
            let is_draft = composer_draft
                .as_ref()
                .is_some_and(|range| range.contains(&index));
            let banded = composer_band
                .as_ref()
                .is_some_and(|range| range.contains(&index))
                && composer_style.is_some();
            let chunks = if is_draft {
                vec![clipped(line, available_width)]
            } else {
                let chunks = wrapped_indented(line, available_width)
                    .into_iter()
                    .map(|chunk| clipped(&chunk, available_width))
                    .collect::<Vec<_>>();
                if chunks.is_empty() {
                    vec![String::new()]
                } else {
                    chunks
                }
            };
            rendered_rows.push(chunks.len());
            for chunk in chunks {
                physical.push((chunk, banded, index));
            }
        }
        let cursor_physical_row =
            cursor_logical_row.map(|row| rendered_rows.iter().take(row).sum::<usize>());
        let footer_physical = physical
            .iter()
            .position(|(_, _, logical)| *logical >= footer_start)
            .unwrap_or(physical.len());
        let keep = panel_window(
            physical.len(),
            footer_physical,
            self.height.saturating_sub(1).max(1),
            cursor_physical_row,
        );
        let spinner_row = has_active_status
            .then(|| keep.iter().position(|index| physical[*index].2 == 0))
            .flatten();
        let voice_row = voice_logical_row
            .and_then(|row| keep.iter().position(|index| physical[*index].2 == row));
        let shown: Vec<String> = keep.iter().map(|index| physical[*index].0.clone()).collect();
        let mut layout_hasher = DefaultHasher::new();
        self.columns.hash(&mut layout_hasher);
        self.height.hash(&mut layout_hasher);
        expanded.hash(&mut layout_hasher);
        self.diagnostics.hash(&mut layout_hasher);
        self.link.hash(&mut layout_hasher);
        self.executor_degraded.hash(&mut layout_hasher);
        self.line.hash(&mut layout_hasher);
        cursor.hash(&mut layout_hasher);
        spinner_row.hash(&mut layout_hasher);
        for (idx, item_idx) in keep.iter().enumerate() {
            let item = &physical[*item_idx];
            if spinner_row == Some(idx) {
                "".hash(&mut layout_hasher);
            } else {
                item.0.hash(&mut layout_hasher);
            }
            item.1.hash(&mut layout_hasher);
            item.2.hash(&mut layout_hasher);
        }
        let layout_hash = layout_hasher.finish();
        let mut full_hasher = DefaultHasher::new();
        layout_hash.hash(&mut full_hasher);
        if let Some(row) = spinner_row {
            shown[row].hash(&mut full_hasher);
        }
        let stamp = RenderStamp {
            hash: full_hasher.finish(),
            layout_hash,
            status_row: spinner_row,
        };
        if self.last_panel_stamp == Some(stamp) {
            return Ok(());
        }
        if let Some(prev) = self.last_panel_stamp
            && prev.layout_hash == stamp.layout_hash
            && prev.status_row == stamp.status_row
            && let Some(row) = stamp.status_row
            && self.panel_rows > 0
        {
            let old = self.panel_cursor_row as usize;
            if row < old {
                queue!(out, MoveUp((old - row) as u16))?;
            } else if row > old {
                queue!(out, crossterm::cursor::MoveDown((row - old) as u16))?;
            }
            queue!(out, MoveToColumn(0), Clear(ClearType::CurrentLine))?;
            render_activity_line(out, &shown[row], state, theme, self.colour)?;
            if row < old {
                queue!(out, crossterm::cursor::MoveDown((old - row) as u16))?;
            } else if row > old {
                queue!(out, MoveUp((row - old) as u16))?;
            }
            queue!(out, MoveToColumn(self.panel_cursor_column))?;
            if let Some(width) = self.panel_line_widths.get_mut(row) {
                *width = shown[row].width();
            }
            self.last_panel_stamp = Some(stamp);
            return out.flush();
        }
        let voice_layout = voice_row.map(|row| {
            let mut base = shown.clone();
            base[row] = "<live recording meter>".into();
            format!(
                "{:?}",
                (
                    self.columns,
                    self.height,
                    &base,
                    cursor,
                    self.link,
                    &self.line
                )
            )
        });
        if voice_row.is_some()
            && voice_row == self.last_voice_row
            && voice_layout == self.last_voice_layout
            && self.panel_rows > 0
        {
            let row = voice_row.unwrap();
            let old = self.panel_cursor_row as usize;
            if row < old {
                queue!(out, MoveUp((old - row) as u16))?;
            } else if row > old {
                queue!(out, crossterm::cursor::MoveDown((row - old) as u16))?;
            }
            queue!(out, MoveToColumn(0), Clear(ClearType::CurrentLine))?;
            render_activity_line(out, &shown[row], state, theme, self.colour)?;
            if row < old {
                queue!(out, crossterm::cursor::MoveDown((old - row) as u16))?;
            } else if row > old {
                queue!(out, MoveUp((row - old) as u16))?;
            }
            queue!(out, MoveToColumn(self.panel_cursor_column))?;
            if let Some(width) = self.panel_line_widths.get_mut(row) {
                *width = shown[row].width();
            }
            self.last_panel_stamp = Some(stamp);
            return out.flush();
        }
        self.clear(out)?;
        for index in &keep {
            let (chunk, banded, _) = &physical[*index];
            let logical = physical[*index].2;
            if logical == status_row {
                write!(out, "\r\n{footer_left}")?;
                if self.colour {
                    let color = if self.executor_degraded {
                        Color::Yellow
                    } else {
                        match self.link {
                            Some(true) => Color::Green,
                            Some(false) => Color::Red,
                            None => Color::DarkGrey,
                        }
                    };
                    queue!(out, SetForegroundColor(color))?;
                }
                write!(out, "{footer_status}")?;
                if self.colour {
                    queue!(out, ResetColor)?;
                }
                physical_widths.push(chunk.width());
            } else if suggestion_range.contains(&logical) {
                self.paint_command_suggestion(
                    out,
                    chunk,
                    theme,
                    logical - suggestion_start == selected_visible,
                )?;
                physical_widths.push(chunk.width());
            } else if *banded {
                self.paint_composer_line_kind(
                    out,
                    chunk,
                    theme,
                    composer_style,
                    command_token,
                    is_placeholder,
                )?;
                physical_widths.push(available_width);
            } else if composer_draft
                .as_ref()
                .is_some_and(|range| range.contains(&logical))
                && command_token.is_some()
            {
                self.paint_composer_line_kind(
                    out,
                    chunk,
                    None,
                    None,
                    command_token,
                    is_placeholder,
                )?;
                physical_widths.push(chunk.width());
            } else {
                write!(out, "\r\n")?;
                render_activity_line(out, chunk, state, theme, self.colour)?;
                physical_widths.push(chunk.width());
            }
        }
        let cursor_physical_row = cursor_physical_row
            .and_then(|row| keep.iter().position(|index| *index == row));
        if let Some((column, _row)) = cursor
            && let Some(last_row) = cursor_physical_row
        {
            let below = physical_widths.len().saturating_sub(1 + last_row);
            if below > 0 {
                queue!(out, MoveUp(below as u16))?;
            }
            queue!(out, MoveToColumn(column))?;
            self.panel_cursor_row = last_row as u16;
            self.panel_cursor_column = column;
        }
        self.panel_rows = physical_widths.len() as u16;
        if cursor.is_none() {
            self.panel_cursor_row = self.panel_rows.saturating_sub(1);
            self.panel_cursor_column = physical_widths.last().copied().unwrap_or(0) as u16;
        }
        self.panel_line_widths = physical_widths;
        self.last_panel_stamp = Some(stamp);
        self.last_voice_layout = voice_layout;
        self.last_voice_row = voice_row;
        out.flush()
    }

    fn is_composer_placeholder(body: &str) -> bool {
        let Some(rest) = body.strip_prefix("› ") else {
            return false;
        };
        rest == "Message Cortex"
            || rest.starts_with("Steer active turn")
            || rest.starts_with("Steer Cortex")
    }

    #[cfg(test)]
    fn paint_composer_line(
        &self,
        out: &mut impl Write,
        line: &str,
        theme: Option<ThemeColors>,
        band_style: Option<(Color, Option<Color>)>,
        command_token: Option<&str>,
    ) -> io::Result<()> {
        self.paint_composer_line_kind(out, line, theme, band_style, command_token, false)
    }

    fn paint_composer_line_kind(
        &self,
        out: &mut impl Write,
        line: &str,
        theme: Option<ThemeColors>,
        band_style: Option<(Color, Option<Color>)>,
        command_token: Option<&str>,
        is_placeholder: bool,
    ) -> io::Result<()> {
        let available_width = self.available_width();
        let margin = self.panel_margin();
        let width = available_width.saturating_sub(margin.width()).max(1);
        let body = line.strip_prefix(margin).unwrap_or(line);
        let body = clipped(body, width);
        let palette = theme.unwrap_or_else(|| dark_theme_colors(self.truecolor));
        let placeholder_line = is_placeholder || Self::is_composer_placeholder(&body);
        write!(out, "\r\n{margin}")?;
        if let Some((bg, fg)) = band_style {
            queue!(out, SetBackgroundColor(bg))?;
            if let Some(fg) = fg {
                queue!(out, SetForegroundColor(fg))?;
            }
        }
        if let Some(draft) = body.strip_prefix("› ") {
            if self.colour {
                queue!(out, SetForegroundColor(palette.prompt))?;
            }
            write!(out, "› ")?;
            if placeholder_line {
                if self.colour {
                    queue!(out, SetForegroundColor(palette.placeholder))?;
                }
                write!(out, "{draft}")?;
            } else if let Some(token) = command_token.filter(|token| {
                draft.strip_prefix(token).is_some_and(|rest| {
                    rest.is_empty() || rest.chars().next().is_some_and(char::is_whitespace)
                })
            }) {
                if self.colour {
                    queue!(out, SetForegroundColor(palette.command))?;
                }
                write!(out, "{token}")?;
                if self.colour {
                    let text_fg = band_style.and_then(|(_, fg)| fg).unwrap_or(palette.text);
                    queue!(out, SetForegroundColor(text_fg))?;
                }
                write!(out, "{}", &draft[token.len()..])?;
            } else {
                if self.colour {
                    let text_fg = band_style.and_then(|(_, fg)| fg).unwrap_or(palette.text);
                    queue!(out, SetForegroundColor(text_fg))?;
                }
                write!(out, "{draft}")?;
            }
        } else {
            if self.colour {
                let text_fg = if placeholder_line {
                    palette.placeholder
                } else {
                    band_style.and_then(|(_, fg)| fg).unwrap_or(palette.text)
                };
                queue!(out, SetForegroundColor(text_fg))?;
            }
            write!(out, "{body}")?;
        }
        let remaining = width.saturating_sub(body.width());
        if band_style.is_some() {
            write!(out, "{}", " ".repeat(remaining))?;
            queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        } else if self.colour {
            queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        }
        Ok(())
    }

    fn paint_command_suggestion(
        &self,
        out: &mut impl Write,
        line: &str,
        theme: Option<ThemeColors>,
        selected: bool,
    ) -> io::Result<()> {
        write!(out, "\r\n")?;
        if self.colour {
            let palette = theme.unwrap_or_else(|| dark_theme_colors(self.truecolor));
            let color = if selected {
                palette.command
            } else {
                palette.chrome
            };
            queue!(out, SetForegroundColor(color))?;
            if selected {
                queue!(out, SetAttribute(Attribute::Bold))?;
            }
        }
        write!(out, "{line}")?;
        if self.colour {
            queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        }
        Ok(())
    }
    /// A modal can consume Resize events before the main loop sees them.
    /// Reconcile actual terminal geometry without redrawing unchanged frames.
    pub fn sync_size(
        &mut self,
        out: &mut impl Write,
        columns: u16,
        height: u16,
    ) -> io::Result<bool> {
        if self.columns == usize::from(columns).max(8) && self.height == usize::from(height).max(5)
        {
            return Ok(false);
        }
        self.resize(out, columns, height)?;
        Ok(true)
    }

    pub fn resize(&mut self, out: &mut impl Write, columns: u16, height: u16) -> io::Result<()> {
        let new_columns = usize::from(columns).max(8);
        if !self.panel_line_widths.is_empty() {
            // The terminal reflows the existing inline transcript on resize. Clear only
            // from the first transient row down so estimates cannot erase committed rows.
            let prefix_rows = self.panel_line_widths[..usize::from(self.panel_cursor_row)]
                .iter()
                .map(|width| width.div_ceil(new_columns).max(1))
                .sum::<usize>()
                + usize::from(self.panel_cursor_column) / new_columns;
            if prefix_rows > 0 {
                queue!(out, MoveUp(prefix_rows.min(u16::MAX as usize) as u16))?;
            }
            // Return to the transcript anchor so the repaint does not add a blank line.
            if self.panel_rows > 0 || !self.line.is_empty() {
                queue!(out, MoveUp(1))?;
            }
            queue!(
                out,
                MoveToColumn(self.line.width().min(new_columns - 1) as u16),
                Clear(ClearType::FromCursorDown)
            )?;
        }
        // Repaint only the reflowed transient area; transcript remains above it.
        self.panel_rows = 0;
        self.panel_cursor_row = 0;
        self.panel_cursor_column = 0;
        self.panel_line_widths.clear();

        self.last_panel_stamp = None;
        self.last_voice_layout = None;
        self.last_voice_row = None;
        if let Some((_, part)) = self.detail_anchor.as_mut() {
            *part = usize::MAX;
        }
        self.columns = new_columns;
        self.height = usize::from(height).max(5);
        Ok(())
    }
}

pub fn logo(out: &mut impl Write, colour: bool) -> io::Result<()> {
    logo_with_metadata(out, colour, None)
}

pub fn logo_with_metadata(
    out: &mut impl Write,
    colour: bool,
    permissions: Option<&str>,
) -> io::Result<()> {
    let (columns, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    crate::presentation::cli::brand::welcome_with_metadata(
        out,
        columns,
        rows,
        colour,
        permissions,
    )?;
    queue!(out, MoveUp(1), MoveToColumn(0))?;
    out.flush()
}

#[cfg(test)]
mod editor_tests {
    use super::*;

    #[test]
    fn prepend_earlier_work_preserves_existing_scrolled_page_and_can_return() {
        let mut surface = Surface::new(60, 16, false);
        surface.detail_capacity = 5;
        for index in 0..30 {
            surface.work(&format!("Existing row {index}"));
        }
        surface.scroll_details(2);
        let visible = surface
            .work
            .anchored_page(surface.detail_anchor, 5, 59, false);
        surface.prepend_work(
            &(0..10)
                .map(|i| format!("Older row {i}"))
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            surface
                .work
                .anchored_page(surface.detail_anchor, 5, 59, false),
            visible
        );
        let stable = surface.detail_anchor;
        surface.scroll_details(20);
        assert!(
            surface
                .work
                .anchored_page(surface.detail_anchor, 5, 59, false)
                .join("\n")
                .contains("Older row")
        );
        surface.detail_anchor = stable;
        assert_eq!(
            surface
                .work
                .anchored_page(surface.detail_anchor, 5, 59, false),
            visible
        );
    }

    #[test]
    fn stats_tables_align_unicode_and_bars_fit_plain_short_terminals() {
        let lines = [
            StatsDisplayLine::Table {
                headers: vec!["Mode".into(), "入力".into(), "Average".into()],
                rows: vec![vec!["web".into(), "12".into(), "3.5 ms".into()]],
            },
            StatsDisplayLine::Table {
                headers: vec!["Metric".into(), "Tokens".into()],
                rows: vec![vec!["Output".into(), "123456789 tokens".into()]],
            },
            StatsDisplayLine::Bar {
                label: "Input share".into(),
                value: "12 / 20".into(),
                current: 12,
                total: 20,
                color: StatsBarColor::Input,
            },
        ];
        let rows = stats_rows(&lines, 23);
        assert!(rows.iter().any(|(r, _)| r.contains('┼')));
        assert!(rows.iter().all(|(r, _)| r.width() <= 23));
        assert!(rows.iter().any(|(_, c)| *c == Some(Color::Cyan)));
        let mut s = Surface::new(24, 5, false);
        let mut buf = Vec::new();
        s.stats(&mut buf, &lines).unwrap();
        assert!(s.stats_open() && s.panel_rows < 5);
        s.stats_page(true);
        s.paint_stats(&mut buf).unwrap();
        assert!(s.stats_offset > 0);
        s.close_stats();
        assert!(!s.stats_open());
    }

    #[test]
    fn command_accent_requires_a_registered_exact_token_and_respects_no_color() {
        let colored = Surface::new(42, 8, true);
        let theme = colored.surface_theme();
        let band = composer_band_style_for(colored.colour, theme, colored.truecolor);
        let mut valid = Vec::new();
        colored
            .paint_composer_line(&mut valid, "› /settings now", theme, band, Some("/settings"))
            .unwrap();
        let mut unknown = Vec::new();
        colored
            .paint_composer_line(&mut unknown, "› /settingsx", theme, band, Some("/settings"))
            .unwrap();
        assert_ne!(valid, unknown);

        let plain = Surface::new(42, 8, false);
        let mut no_color = Vec::new();
        plain
            .paint_composer_line(&mut no_color, "› /settings now", theme, None, Some("/settings"))
            .unwrap();
        let plain_output = String::from_utf8_lossy(&no_color);
        assert!(!plain_output.contains("38;"));
        assert!(plain_output.contains("/settings now"));
    }

    #[test]
    fn command_suggestions_keep_a_selected_window_on_compact_terminals() {
        let suggestions = super::super::slash::suggestions("/");
        let mut editor = Editor::default();
        editor.insert("/");

        let mut very_short = Surface::new(24, 5, false);
        let mut short_output = Vec::new();
        very_short
            .paint_with_commands(
                &mut short_output,
                &ChatState::default(),
                false,
                None,
                Some(&editor),
                None,
                &suggestions,
                0,
                None,
                true,
            )
            .unwrap();
        assert!(!String::from_utf8_lossy(&short_output).contains("show available commands"));

        let mut compact = Surface::new(42, 8, false);
        let mut compact_output = Vec::new();
        compact
            .paint_with_commands(
                &mut compact_output,
                &ChatState::default(),
                false,
                None,
                Some(&editor),
                None,
                &suggestions,
                suggestions.len() - 1,
                None,
                true,
            )
            .unwrap();
        let compact_output = String::from_utf8_lossy(&compact_output);
        assert!(compact_output.contains("/exit"));
        assert!(!compact_output.contains("/help"));
    }

    #[test]
    #[ignore = "interactive renderer fixture; synthetic response and errors only"]
    fn terminal_polish_review_fixture() {
        use std::io::IsTerminal;
        assert!(std::io::stdin().is_terminal());
        let kind = std::env::var("CORTEX_POLISH_FIXTURE_KIND").unwrap_or_default();
        let mut out = std::io::stdout().lock();
        let guard = RawTerminal::enter(&mut out).unwrap();
        write!(out, "\x1b[2J\x1b[H").unwrap();
        let (width, height) = crossterm::terminal::size().unwrap();
        let mut surface = Surface::new(width, height, std::env::var_os("NO_COLOR").is_none());
        if kind == "stats" {
            surface
                .stats(
                    &mut out,
                    &[
                        StatsDisplayLine::Text("Cortex metrics · fixture values".into()),
                        StatsDisplayLine::Table {
                            headers: vec![
                                "Current page".into(),
                                "Timed outputs".into(),
                                "Token coverage".into(),
                                "Time".into(),
                                "Input tokens".into(),
                                "Output tokens".into(),
                            ],
                            rows: vec![vec![
                                "CLI chat".into(),
                                "5".into(),
                                "2/5 outputs".into(),
                                "1240 ms".into(),
                                "120".into(),
                                "35".into(),
                            ]],
                        },
                        StatsDisplayLine::Text("Usage · rolling 24 h".into()),
                        StatsDisplayLine::Table {
                            headers: vec!["Metric".into(), "Tokens".into()],
                            rows: vec![
                                vec!["Input".into(), "120".into()],
                                vec!["Output".into(), "35".into()],
                                vec!["Total".into(), "155".into()],
                            ],
                        },
                        StatsDisplayLine::Bar {
                            label: "Input share".into(),
                            value: "120 / 155".into(),
                            current: 120,
                            total: 155,
                            color: StatsBarColor::Input,
                        },
                        StatsDisplayLine::Bar {
                            label: "Output share".into(),
                            value: "35 / 155".into(),
                            current: 35,
                            total: 155,
                            color: StatsBarColor::Output,
                        },
                        StatsDisplayLine::Text("Runs · showing 2 of 2 aggregate groups".into()),
                        StatsDisplayLine::Table {
                            headers: vec![
                                "Mode".into(),
                                "Runs".into(),
                                "Avg time".into(),
                                "Avg in tok".into(),
                                "Avg out tok".into(),
                                "Success".into(),
                            ],
                            rows: vec![
                                vec![
                                    "fast / thinking off".into(),
                                    "6".into(),
                                    "1240 ms".into(),
                                    "48.0".into(),
                                    "16.0".into(),
                                    "100%".into(),
                                ],
                                vec![
                                    "deep / thinking on".into(),
                                    "3".into(),
                                    "4800 ms".into(),
                                    "82.0".into(),
                                    "35.0".into(),
                                    "67%".into(),
                                ],
                            ],
                        },
                    ],
                )
                .unwrap();
        } else if kind == "error" {
            surface.begin_assistant_turn(&mut out).unwrap();
            surface
                .assistant_text(&mut out, "I will inspect the project files.\n")
                .unwrap();
            surface.error(&mut out, "The connection to Cortex was lost.\nYour completed local changes were retained; no command was run again.").unwrap();
            surface
                .paint(
                    &mut out,
                    &ChatState::default(),
                    false,
                    None,
                    Some(&Editor::default()),
                    None,
                )
                .unwrap();
        } else if kind == "transcript" {
            let (_, height) = crossterm::terminal::size().unwrap();
            surface.begin_user_turn(&mut out).unwrap();
            surface
                .text(&mut out, if height <= 8 { "Why?\n" } else { "Why did the renderer group these lines together?\nPlease compare the role and spacing.\n" })
                .unwrap();
            surface.begin_assistant_turn(&mut out).unwrap();
            surface
                .assistant_text(
                    &mut out,
                    if height <= 8 {
                        "Done.\n"
                    } else {
                        "The input has its own labeled band. This answer remains ordinary, unboxed text.\nA second answer line verifies wrapping without changing the role marker.\n"
                    },
                )
                .unwrap();
            if height > 8 {
                surface
                    .paint(
                        &mut out,
                        &ChatState {
                            complete: true,
                            ..Default::default()
                        },
                        false,
                        None,
                        Some(&Editor::default()),
                        None,
                    )
                    .unwrap();
            }
        } else if kind == "compact" {
            surface
                .text(
                    &mut out,
                    "Earlier transcript remains in normal scrollback.\n",
                )
                .unwrap();
            let state = ChatState {
                stage: "answer".into(),
                operations: vec![crate::domain::services::chat::OperationTranscriptEntry {
                    kind: "Read".into(), target: "src/features/conversation/very_long_context_file_name.rs".into(),
                    status: "Returned".into(), elapsed_ms: 140,
                    output: "1: This is a long line whose detail must not displace the input controls.\n2: สวัสดี olá".into(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            let mut editor = Editor::default();
            editor.insert("Explain this code\nสวัสดี olá");
            surface
                .paint(&mut out, &state, true, None, Some(&editor), None)
                .unwrap();
        } else {
            surface.begin_assistant_turn(&mut out).unwrap();
            let text = "## Result\nThe update keeps `file_id` attached to the message.\n\n### Rust example\n```rust\nfn attached(file_id: &str) -> bool {\n    !file_id.is_empty()\n}\n```\n\nสวัสดี · olá · no action was executed.\n";
            for character in text.chars() {
                surface
                    .assistant_text(&mut out, &character.to_string())
                    .unwrap();
            }
            surface
                .paint(
                    &mut out,
                    &ChatState {
                        complete: true,
                        ..Default::default()
                    },
                    false,
                    None,
                    Some(&Editor::default()),
                    None,
                )
                .unwrap();
        }
        let _ = crossterm::event::read().unwrap();
        drop(guard);
    }

    #[test]
    fn response_styles_retain_text_across_chunks_and_do_not_leak_into_errors() {
        let mut surface = Surface::new(100, 24, false);
        let mut out = Vec::new();
        surface.begin_assistant_turn(&mut out).unwrap();
        for chunk in ["#", "# Result\n```", "rust\nlet x = 1;\n```\n", "##"] {
            surface.assistant_text(&mut out, chunk).unwrap();
        }
        surface
            .error(&mut out, "Request failed.\nTry again.\u{1b}[31m")
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("  ● Result"));
        assert!(!text.contains("## Result"));
        assert!(text.contains("┌ rust"));
        assert!(text.contains("│ let x = 1;"));
        assert!(text.contains("└─"));
        assert!(text.contains("    ##\r\n\r\n  ! Error"));
        assert!(text.contains("    Request failed.\r\n    Try again."));
        assert!(!text.contains('\u{1b}'));
    }

    #[test]
    fn physical_panel_budget_keeps_both_decisions_and_editor_cursor_visible() {
        let state = ChatState {
            stage: "answer".into(),
            operations: vec![crate::domain::services::chat::OperationTranscriptEntry {
                kind: "Command".into(),
                target: "long/path/".repeat(30),
                status: "Denied".into(),
                elapsed_ms: 0,
                output: "many wrapped result words ".repeat(100),
                ..Default::default()
            }],
            ..Default::default()
        };
        for (width, height) in [(42, 8), (24, 5), (12, 5), (80, 12)] {
            let mut surface = Surface::new(width, height, false);
            surface.set_awaiting_approval(true);
            let mut out = Vec::new();
            surface
                .paint(
                    &mut out,
                    &state,
                    true,
                    Some(Duration::from_secs(1)),
                    None,
                    None,
                )
                .unwrap();
            assert!(surface.panel_rows < height, "{width}x{height}");
            let rendered = String::from_utf8(out).unwrap();
            assert!(
                (rendered.contains("1. Yes, allow once") && rendered.contains("2. No"))
                    || (rendered.contains("Y yes") && rendered.contains("N no")),
                "{width}x{height}"
            );
            let mut out = Vec::new();
            surface.set_awaiting_approval(false);
            let editor = Editor {
                text: "many lines\nof text\nสวัสดี".into(),
                cursor: 0,
                ..Default::default()
            };
            surface
                .paint(
                    &mut out,
                    &state,
                    true,
                    Some(Duration::from_secs(1)),
                    Some(&editor),
                    None,
                )
                .unwrap();
            assert!(surface.panel_rows < height);
            assert!(surface.panel_cursor_row < surface.panel_rows);
            surface.clear(&mut out).unwrap();
            assert_eq!(surface.panel_rows, 0);
        }
    }

    #[test]
    fn grapheme_edits_preserve_emoji_and_combining_sequences() {
        let mut editor = Editor::default();
        editor.insert("a👩‍👩‍👧‍👦e\u{301}中");
        editor.left();
        editor.backspace();
        assert_eq!(editor.text, "a👩‍👩‍👧‍👦中");
        editor.left();
        editor.delete();
        assert_eq!(editor.text, "a中");
    }

    #[test]
    fn multiline_view_keeps_hard_breaks_and_places_cursor_in_visible_window() {
        let mut editor = Editor::default();
        editor.insert("Look at this paragraph\nสวัสดี olá\nand keep this line.");
        let (view, column, row) = editor_view(&editor, 42, 3);
        assert!(view.contains("Look at this paragraph"));
        assert!(view.contains("สวัสดี olá"));
        assert!(view.contains("and keep this line."));
        assert!(column > 2);
        assert!(row < 3);
    }

    #[test]
    fn vertical_cursor_moves_between_multiline_rows_without_dropping_text() {
        let mut editor = Editor::default();
        editor.insert("one\ntwo\nthree");
        editor.home();
        editor.down(20);
        assert_eq!(&editor.text[editor.cursor..], "two\nthree");
        editor.down(20);
        assert_eq!(&editor.text[editor.cursor..], "three");
        editor.up(20);
        assert_eq!(&editor.text[editor.cursor..], "two\nthree");
        assert_eq!(editor.text, "one\ntwo\nthree");
    }

    #[test]
    fn ctrl_o_expands_actual_operation_output_but_collapsed_summary_stays_concise() {
        let state = ChatState {
            operations: vec![crate::domain::services::chat::OperationTranscriptEntry {
                kind: "Read".into(),
                target: "example.txt".into(),
                status: "Returned".into(),
                output: "1: first line\n2: second line".into(),
                elapsed_ms: 1200,
                ..Default::default()
            }],
            ..Default::default()
        };
        let collapsed = activity_lines(&state, false, Some(Duration::from_secs(2)), 24).join("\n");
        assert!(!collapsed.contains("● Read example.txt · 1s"));
        assert!(!collapsed.contains("⎿ 2 lines"));
        assert!(!collapsed.contains("2: second line"));
        let expanded = activity_lines(&state, true, Some(Duration::from_secs(2)), 24).join("\n");
        assert!(expanded.contains("• Read example.txt · 1s"));
        assert!(expanded.contains("⎿ 2 lines"));
        assert!(expanded.contains("1: first line"));
        assert!(expanded.contains("2: second line"));
        assert!(!expanded.contains("1: 1: first line"));
    }

    #[test]
    fn session_work_retains_turns_and_only_logs_include_link_changes() {
        let mut surface = Surface::new(40, 24, false);
        surface.work_turn("First turn");
        surface.work("Reading notes");
        surface.diagnostic("Connection restored");
        surface.work_turn("Second turn");
        surface.work("Generating response");
        let page = surface.work.page(0, 12, 39, false).join("\n");
        for text in [
            "First turn",
            "Second turn",
            "Reading notes",
            "Generating response",
        ] {
            assert!(page.contains(text));
        }
        assert!(!page.contains("Connection restored"));
        assert!(
            surface
                .work
                .page(0, 12, 39, true)
                .join("\n")
                .contains("Connection restored")
        );
        surface.set_link(Some(false));
        let (left, right, directory) = surface.footer();
        assert_eq!(left.width() + right.width(), 38);
        assert!(left.contains("First turn"));
        assert!(right.contains("disconnected"));
        assert!(directory.width() <= 38);
        surface.reset_conversation_state();
        assert!(surface.work.lines.is_empty());
    }

    #[test]
    fn explicit_turn_markers_keep_user_text_literal_and_stream_chunking_stable() {
        let mut user = Surface::new(42, 16, false);
        let mut user_output = Vec::new();
        user.begin_user_turn(&mut user_output).unwrap();
        user.text(&mut user_output, "\nCortex\n is literal user content\n")
            .unwrap();
        let user_output = String::from_utf8(user_output).unwrap();
        assert!(user_output.contains("› "));
        assert!(user_output.contains("Cortex"));
        assert_eq!(user_output.matches("  •").count(), 0);

        let mut whole = Surface::new(42, 16, false);
        let mut whole_output = Vec::new();
        whole.begin_assistant_turn(&mut whole_output).unwrap();
        whole.text(&mut whole_output, "one\nsecond").unwrap();

        let mut streamed = Surface::new(42, 16, false);
        let mut streamed_output = Vec::new();
        streamed.begin_assistant_turn(&mut streamed_output).unwrap();
        streamed.text(&mut streamed_output, "one\n").unwrap();
        streamed.text(&mut streamed_output, "second").unwrap();
        assert_eq!(streamed_output, whole_output);
    }

    #[test]
    fn transcript_role_marker_separates_user_prompt_from_plain_assistant_answer() {
        for (width, height) in [(24, 5), (42, 8), (100, 30)] {
            let mut surface = Surface::new(width, height, false);
            let mut output = Vec::new();
            surface.begin_user_turn(&mut output).unwrap();
            surface.text(&mut output, "What changed?\n").unwrap();
            surface.begin_assistant_turn(&mut output).unwrap();
            surface
                .assistant_text(&mut output, "The file was updated.\n")
                .unwrap();
            let rendered = String::from_utf8(output).unwrap();
            let user = rendered
                .find("› What changed?")
                .unwrap_or_else(|| panic!("{width}x{height}: {rendered:?}"));
            let answer = rendered
                .find("● The file was")
                .unwrap_or_else(|| panic!("{width}x{height}: {rendered:?}"));
            assert!(user < answer, "{width}x{height}: {rendered:?}");
            assert!(rendered[user..answer].contains("\r\n\r\n"));
            assert!(!rendered[answer..].contains("› You"));
        }
    }

    #[test]
    fn user_band_fallback_is_contrasting_and_no_color_stays_plain() {
        let (background, foreground) = user_band_style_for(true, None, true).unwrap();
        assert_eq!(
            background,
            Color::Rgb {
                r: 48,
                g: 48,
                b: 48
            }
        );
        assert_eq!(
            foreground,
            Some(Color::Rgb {
                r: 224,
                g: 224,
                b: 224
            })
        );
        let (ansi_bg, ansi_fg) = user_band_style_for(true, None, false).unwrap();
        assert_eq!(ansi_bg, Color::AnsiValue(236));
        assert_eq!(ansi_fg, Some(Color::AnsiValue(253)));
        assert_eq!(user_band_style(false, None), None);

        let mut no_color = Surface::new(24, 5, false);
        let mut output = Vec::new();
        no_color.begin_user_turn(&mut output).unwrap();
        no_color.text(&mut output, "Question\n").unwrap();
        no_color.begin_assistant_turn(&mut output).unwrap();
        no_color.assistant_text(&mut output, "Answer\n").unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("› Question"));
        assert!(output.contains("● Answer"));
        assert!(!output.contains('\u{1b}'));
    }

    #[test]
    fn operation_start_is_transient_and_result_is_committed_once() {
        let mut surface = Surface::new(80, 24, false);
        let mut output = Vec::new();
        let target = "workspace/path/with/a/long/filename.rs";
        surface
            .operation_start(&mut output, "Read", target)
            .unwrap();
        surface
            .paint(
                &mut output,
                &ChatState::default(),
                false,
                Some(Duration::from_millis(100)),
                Some(&Editor::default()),
                None,
            )
            .unwrap();
        surface.clear(&mut output).unwrap();
        assert_eq!(surface.panel_rows, 0);
        surface
            .operation_result(
                &mut output,
                &crate::domain::services::chat::OperationTranscriptEntry {
                    kind: "Read".into(),
                    target: target.into(),
                    status: "Returned".into(),
                    elapsed_ms: 140,
                    output: "1: first line\n2: second line".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        surface.flush_explored(&mut output).unwrap();
        let output = String::from_utf8(output).unwrap();
        // The raw stream contains the transient start and committed grouped Explored result.
        assert!(output.contains("• Explored"));
        assert!(output.contains("└─ Read"));
        assert!(output.contains("(2 lines)"));
        let work = surface.work.page(0, 20, 80, false).join("\n");
        assert!(work.contains(target));
        assert_eq!(work.matches("⎿ 2 lines").count(), 1);
        assert!(surface.line.is_empty());
    }

    #[test]
    fn decision_card_shows_the_question_and_both_options_as_literals() {
        let request = crate::domain::models::tools::ToolRequest::from_event(&serde_json::json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"request_decision",
            "arguments":{
                "question":"Which database?\nThe app has one user.",
                "recommended":"Keep SQLite",
                "recommended_reason":"One user needs no server.",
                "alternative":"Move to Postgres"
            }
        }))
        .unwrap();
        let pending = crate::domain::services::chat::PendingDecision {
            decision: crate::domain::models::tools::DecisionRequest::from_arguments(
                &request.arguments,
            )
            .unwrap(),
            request,
        };
        let mut surface = Surface::new(80, 24, false);
        let mut out = Vec::new();
        surface.decision(&mut out, &pending).unwrap();
        let text = String::from_utf8(out).unwrap();
        for expected in [
            "? Cortex needs your decision",
            "    Which database?",
            "    The app has one user.",
            "    Recommended: Keep SQLite",
            "      Why: One user needs no server.",
            "    Alternative: Move to Postgres",
        ] {
            assert!(text.contains(expected), "{expected:?} in {text:?}");
        }
        assert_eq!(
            surface.approval_choice.lines(80, 24)[0],
            "    ❯ 1. Keep SQLite (Recommended)"
        );
        // The paint loop keeps the decision list while the decision waits,
        // and an approval after it gets the approval list back.
        surface.approval_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Down,
            crossterm::event::KeyModifiers::NONE,
        ));
        surface.set_awaiting_decision(&pending);
        assert_eq!(surface.approval_choice.selected(), 1);
        surface.set_awaiting_approval(true);
        assert_eq!(
            surface.approval_choice.lines(80, 24)[0],
            "    ❯ 1. Yes, allow once"
        );
    }

    #[test]
    fn approval_card_shows_the_model_reason_and_the_policy_risk() {
        let request = crate::domain::models::tools::ToolRequest {
            call_id: "10000000-0000-4000-8000-000000000001".into(),
            name: crate::domain::models::tools::ToolName::RunCommand,
            arguments: serde_json::json!({"cwd": "/tmp", "argv": ["find", "/tmp", "-size", "+100M"]}),
        };
        let receipt = crate::domain::models::tools::OutputActionReceipt {
            action_id: "20000000-0000-4000-8000-000000000002".into(),
            call_id: request.call_id.clone(),
            name: request.name.as_str().into(),
            action_kind: "command".into(),
            action_digest: request.action_digest(),
            display:
                "cwd: \"/tmp\"\ncommand: [\"find\"]\nreason: Find big files\u{001b}[31m in /tmp."
                    .into(),
            expires_at: "2030-01-01T00:00:00Z".into(),
            status: "pending".into(),
        };
        let action = crate::domain::services::chat::PendingOutputAction {
            request,
            receipt,
            preimage: crate::domain::services::tools::ActionPreimage::Command {
                cwd: std::path::PathBuf::from("/tmp"),
            },
            completed_result: None,
            assessment: None,
            decision: crate::domain::models::execution::ExecutionDecision::Ask {
                notice: Some(crate::domain::models::execution::ExecutionNotice::OutsideProject),
            },
        };
        assert_eq!(action.reason(), Some("Find big files\u{001b}[31m in /tmp."));
        let mut surface = Surface::new(100, 24, false);
        let mut output = Vec::new();
        surface.approval(&mut output, &action, false).unwrap();
        let card = String::from_utf8(output).unwrap();
        assert!(card.contains("Run this command?"));
        assert!(card.contains("Action: Run command"));
        assert!(card.contains("Mode: Foreground"));
        assert!(card.contains("$ find /tmp -size +100M"), "{card}");
        assert!(
            card.contains("Purpose: Find big files\\u{1b}[31m in /tmp."),
            "model text must not reach the terminal as control codes: {card}"
        );
        assert!(!card.contains('\u{1b}'));
        assert!(card.contains("Risk: Medium · This operation targets a path outside the project."));
    }

    #[test]
    fn typed_approval_shows_exact_path_newlines_and_safe_controls() {
        let request = crate::domain::models::tools::ToolRequest {
            call_id: "10000000-0000-4000-8000-000000000001".into(),
            name: crate::domain::models::tools::ToolName::ReplaceFileContent,
            arguments: serde_json::json!({
                "path": "src/example.rs\u{001b}[31m",
                "find": "old\nsecond",
                "replace": "new\nlast\u{202e}"
            }),
        };
        let receipt = crate::domain::models::tools::OutputActionReceipt {
            action_id: "20000000-0000-4000-8000-000000000002".into(),
            call_id: request.call_id.clone(),
            name: request.name.as_str().into(),
            action_kind: "file_change".into(),
            action_digest: request.action_digest(),
            display: "Replace source fragment".into(),
            expires_at: "2030-01-01T00:00:00Z".into(),
            status: "pending".into(),
        };
        let mut action = crate::domain::services::chat::PendingOutputAction {
            request,
            receipt,
            preimage: crate::domain::services::tools::ActionPreimage::File {
                path: std::path::PathBuf::from("src/example.rs"),
                digest: "digest".into(),
            },
            completed_result: None,
            assessment: None,
            decision: crate::domain::models::execution::ExecutionDecision::Ask { notice: None },
        };
        let mut surface = Surface::new(80, 24, false);
        let mut output = Vec::new();
        surface.approval(&mut output, &action, false).unwrap();
        let preview = String::from_utf8(output.clone()).unwrap();
        assert!(preview.contains("Apply this file change?"));
        assert!(
            !preview.contains("[Y]"),
            "decisions belong to the live panel, not the diff"
        );
        surface
            .paint(&mut output, &ChatState::default(), false, None, None, None)
            .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("src/example.rs\\u{1b}[31m"));
        assert!(output.contains("- old"));
        assert!(output.contains("\\n"));
        assert!(output.contains("+ new"));
        assert!(output.contains("\\u{202e}"));
        // Cortex 1.7: grounded purpose, risk and an arrow choice list.
        assert!(!output.contains("Cortex gave no reason."));
        assert!(output.contains("Purpose: Update src/example.rs\\u{1b}[31m with the proposed replacement"));
        assert!(output.contains("Action: Edit file"));
        assert!(
            output
                .contains("Risk: Low · It stays inside the project folder and removes no content.")
        );
        assert!(output.contains("❯ 1. Yes, allow once"));
        assert!(output.contains("  2. No"));
        assert!(output.contains("  3. No, and tell Cortex what to do instead"));
        assert!(output.contains("↑↓ move · Enter choose · Y Yes · N No"));
        assert!(!output.contains("Enter approve"));

        let path = "src/features/conversation/approval_prompt_with_a_long_name.rs";
        action.request.arguments["path"] = serde_json::json!(path);
        action.receipt.action_digest = action.request.action_digest();
        let mut narrow = Surface::new(42, 16, false);
        let mut output = Vec::new();
        narrow.approval(&mut output, &action, true).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(!output.contains('\x1b'));
        assert!(output.contains("Child · Apply this file change?"));
        let path_rows = output
            .lines()
            .skip(3)
            .take_while(|line| !line.contains("Proposed exact replacement"));
        let reconstructed = path_rows.map(str::trim).collect::<String>();
        assert_eq!(reconstructed, path);
        assert!(
            output
                .lines()
                .skip(2)
                .filter(|line| !line.trim().is_empty())
                .all(|line| line.starts_with("    "))
        );
        assert!(narrow.message_indent.is_empty());
    }

    #[test]
    fn command_preview_preserves_literal_arguments_and_refuses_hidden_controls() {
        use serde_json::json;
        assert_eq!(
            command_preview(&[json!("cargo"), json!("test"), json!("--lib")]).unwrap(),
            "cargo test --lib"
        );
        assert_eq!(
            command_preview(&[
                json!("printf"),
                json!(""),
                json!("two words"),
                json!("$(touch marker)"),
                json!("it's literal")
            ])
            .unwrap(),
            "printf '' 'two words' '$(touch marker)' 'it'\\''s literal'"
        );
        for unsafe_argument in [
            "line\nbreak",
            "tab\tvalue",
            "hide\u{202e}value",
            "\u{001b}[31m",
        ] {
            assert!(command_preview(&[json!("printf"), json!(unsafe_argument)]).is_none());
        }
        for command_word in ["FOO=bar", "if", "for", "time"] {
            assert_eq!(
                command_preview(&[json!(command_word), json!("argument")]).unwrap(),
                format!("'{command_word}' argument")
            );
        }
    }

    #[test]
    fn no_color_operation_outcome_does_not_emit_terminal_styles() {
        let entry = crate::domain::services::chat::OperationTranscriptEntry {
            kind: "Command".into(),
            target: "cargo test".into(),
            status: "Denied".into(),
            elapsed_ms: 0,
            output: "Not executed: denied by owner".into(),
            ..Default::default()
        };
        let state = ChatState {
            operations: vec![entry.clone()],
            ..Default::default()
        };
        let line = format!("  ⎿ {}", operation_outcome(&entry));
        let mut output = Vec::new();
        render_activity_line(&mut output, &line, &state, None, false).unwrap();
        assert_eq!(String::from_utf8(output).unwrap(), line);
    }

    #[test]
    fn denied_unknown_and_stopped_commands_have_truthful_headers() {
        let mut entry = crate::domain::services::chat::OperationTranscriptEntry {
            kind: "Command".into(),
            target: "cargo test".into(),
            status: "Denied".into(),
            elapsed_ms: 0,
            output: String::new(),
            ..Default::default()
        };
        for status in [
            "Denied",
            "Not executed",
            "Not run",
            "Outcome unknown",
            "Stopped at time limit",
        ] {
            entry.status = status.into();
            assert!(!operation_header(&entry).contains("Ran"));
            assert_eq!(operation_outcome_color(&entry, None), Color::Red);
        }
    }

    #[test]
    fn committed_operations_leave_the_default_pane_but_remain_in_details() {
        let entry = crate::domain::services::chat::OperationTranscriptEntry {
            kind: "Read".into(),
            target: "src/main.rs".into(),
            status: "Returned".into(),
            elapsed_ms: 24,
            output: "1: actual line".into(),
            ..Default::default()
        };
        let state = ChatState {
            operations: vec![entry.clone()],
            activity: vec!["accept: started".into(), "answer: started".into()],
            ..Default::default()
        };
        let compact = activity_lines(&state, false, Some(Duration::from_secs(1)), 24);
        assert_eq!(compact.len(), 1);
        let expanded = activity_lines(&state, true, Some(Duration::from_secs(1)), 24).join("\n");
        for text in ["Read src/main.rs", "1: actual line"] {
            assert!(expanded.contains(text));
        }
    }

    #[test]
    fn completed_tool_output_is_committed_with_expandable_preview() {
        let mut surface = Surface::new(80, 24, false);
        let entry = crate::domain::services::chat::OperationTranscriptEntry {
            kind: "Command".into(),
            target: "ls /tmp · cwd /tmp".into(),
            status: "exit code 0".into(),
            elapsed_ms: 125,
            output: "exit code: 0\nstdout:\nfixture.txt\nsecond.txt\nthird.txt\nfourth.txt\nstderr:\n".into(),
            ..Default::default()
        };
        let mut output = Vec::new();
        surface.operation_result(&mut output, &entry).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("ls /tmp"));
        assert!(output.contains("exit 0"));
        assert!(output.contains("fixture.txt"));
        assert!(output.contains("Ctrl+O to expand"));
        assert!(
            surface
                .work
                .page(0, 20, 80, false)
                .join("\n")
                .contains("second.txt")
        );
        let state = ChatState {
            activity: vec!["answer: started".into()],
            ..Default::default()
        };
        surface.record_event(&state, "stage");
        assert!(
            !surface
                .work
                .page(0, 20, 80, false)
                .join("\n")
                .contains("answer: started")
        );
        assert!(
            surface
                .work
                .page(0, 20, 80, true)
                .join("\n")
                .contains("answer: started")
        );
    }

    #[test]
    fn tool_credentials_are_masked_in_default_preview_error_summary_and_work_details() {
        let mut surface = Surface::new(100, 24, false);
        let entry = crate::domain::services::chat::OperationTranscriptEntry {
            kind: "Command".into(), target: "curl -H Authorization: Bearer fixture-target-secret".into(),
            status: "exit code 1".into(), elapsed_ms: 5,
            output: "exit code: 1\nstdout:\nAuthorization: Bearer fixture-bearer-secret\nAPI_KEY=fixture-api-secret\nstderr:\nfailed password=fixture-error-secret".into(),
            ..Default::default()
        };
        let mut output = Vec::new();
        surface.operation_result(&mut output, &entry).unwrap();
        let visible = String::from_utf8(output).unwrap();
        let history = surface.work.page(0, 40, 100, true).join("\n");
        for secret in [
            "fixture-target-secret",
            "fixture-bearer-secret",
            "fixture-api-secret",
            "fixture-error-secret",
        ] {
            assert!(!visible.contains(secret));
            assert!(!history.contains(secret));
        }
        assert!(visible.contains("[redacted]"));
        assert!(visible.contains("exit 1"));
        assert!(history.contains("exit 1"));
        assert!(entry.output.contains("fixture-bearer-secret"));
    }

    #[test]
    fn private_provider_thinking_is_never_rendered_as_public_activity() {
        let state = ChatState {
            answer: "final answer".into(),
            thinking: "actual server reasoning delta".into(),
            ..Default::default()
        };
        let paint = |expanded, thinking| {
            let mut output = Vec::new();
            Surface::new(80, 24, false)
                .paint_with_commands(
                    &mut output,
                    &state,
                    expanded,
                    None,
                    None,
                    None,
                    &[],
                    0,
                    None,
                    thinking,
                )
                .unwrap();
            String::from_utf8(output).unwrap()
        };
        assert!(!paint(true, true).contains("actual server reasoning delta"));
        assert!(!paint(true, false).contains("actual server reasoning delta"));
        assert!(!paint(false, true).contains("actual server reasoning delta"));

        let mut output = Vec::new();
        render_activity_line(
            &mut output,
            "  ◦ Thinking  actual server text",
            &state,
            None,
            false,
        )
        .unwrap();
        let plain = String::from_utf8(output).unwrap();
        assert!(plain.contains("actual server text"));
        assert!(!plain.contains('\x1b'));
    }

    #[test]
    fn expanded_output_pages_keep_header_outcome_and_show_omission_ranges() {
        let entry = crate::domain::services::chat::OperationTranscriptEntry {
            kind: "Read".into(),
            target: "src/main.rs".into(),
            status: "Returned".into(),
            elapsed_ms: 24,
            output: (1..=8)
                .map(|line| format!("{line}: line {line}"))
                .collect::<Vec<_>>()
                .join("\n"),
            ..Default::default()
        };
        let state = ChatState {
            operations: vec![entry],
            ..Default::default()
        };
        let mut work = WorkLog::default();
        work.snapshot(&state);
        let newest = work.page(0, 3, 36, false).join("\n");
        assert!(newest.contains("8: line 8"));
        let oldest = work.page(99, 3, 36, false).join("\n");
        assert!(oldest.contains("Read src/main.rs"));
        assert!(oldest.contains("⎿ 8 lines"));
        assert!(!oldest.contains("8: line 8"));
    }

    #[test]
    fn signal_termination_has_its_known_status_and_failure_color() {
        let entry = crate::domain::services::chat::OperationTranscriptEntry {
            kind: "Command".into(),
            target: "test-command".into(),
            status: "signal 15".into(),
            elapsed_ms: 25,
            output: "terminated by signal: 15\nstdout:\nexit code: 0\nstderr:\nlast diagnostic"
                .into(),
            ..Default::default()
        };
        assert!(operation_outcome(&entry).starts_with("signal 15"));
        assert!(!operation_outcome(&entry).contains("exit unknown"));
        assert_eq!(operation_outcome_color(&entry, None), Color::Red);
    }

    #[test]
    fn attached_page_progress_is_not_a_duplicate_local_read() {
        let mut state = ChatState {
            task: Some("Reading attached file"),
            activity: vec![r#"Read (file.read.page) 3/10 {"file":"example.txt"}"#.into()],
            ..Default::default()
        };
        let current = activity_lines(&state, true, Some(Duration::from_secs(1)), 24).join("\n");
        assert!(current.contains("Reading attached file"));
        assert!(current.contains("3/10"));
        state.task = Some("Generating response");
        let history = activity_lines(&state, true, Some(Duration::from_secs(2)), 24).join("\n");
        assert!(history.contains("Attachment example.txt · pages 3/10"));
    }

    #[test]
    fn notices_and_backend_activity_are_in_work_history() {
        let state = ChatState {
            notices: vec!["1201 · Context was shortened".into()],
            activity: vec!["answer (provider.reasoning) thinking hard".into()],
            ..Default::default()
        };
        let collapsed = activity_lines(&state, false, None, 24).join("\n");
        assert!(!collapsed.contains("Notice 1201 · Context was shortened"));
        assert!(!collapsed.contains("provider.reasoning"));
        let expanded = activity_lines(&state, true, None, 24).join("\n");
        assert!(!expanded.contains("provider.reasoning"));
        assert!(expanded.contains("Notice 1201 · Context was shortened"));
    }

    #[test]
    fn modal_return_reconciles_consumed_resize_once_without_wide_composer_rows() {
        let mut surface = Surface::new(92, 35, false);
        let mut out = Vec::new();
        assert!(surface.sync_size(&mut out, 40, 16).unwrap());
        assert_eq!((surface.columns, surface.height), (40, 16));
        let marker = out.len();
        assert!(!surface.sync_size(&mut out, 40, 16).unwrap());
        assert_eq!(out.len(), marker, "unchanged size must not clear/repaint");
        let editor = Editor::default();
        surface
            .paint(
                &mut out,
                &ChatState::default(),
                false,
                None,
                Some(&editor),
                None,
            )
            .unwrap();
        assert!(surface.panel_line_widths.iter().all(|width| *width <= 40));
    }

    #[test]
    fn settings_prose_wraps_words_without_changing_literal_tool_rendering() {
        let mut surface = Surface::new(40, 24, false);
        let mut out = Vec::new();
        surface.prose(&mut out,"\n  Auto-update: off · Phone control: off\nChange defaults: /settings <field> <value>\n").unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Auto-update:"));
        assert!(text.contains("/settings"));
        assert!(!text.contains("auto-updat\r\ne"));
        assert!(!text.contains("/s\r\nettings"));
    }

    #[test]
    fn pending_action_status_names_real_target_and_failed_reads_keep_error() {
        let request = crate::domain::models::tools::ToolRequest {
            call_id: "10000000-0000-4000-8000-000000000001".into(),
            name: crate::domain::models::tools::ToolName::RunCommand,
            arguments: serde_json::json!({
                "cwd":"workspace",
                "argv":["python3", "-c", "print('ok')"]
            }),
        };
        let action = crate::domain::services::chat::PendingOutputAction {
            receipt: crate::domain::models::tools::OutputActionReceipt {
                action_id: "20000000-0000-4000-8000-000000000002".into(),
                call_id: request.call_id.clone(),
                name: "run_command".into(),
                action_kind: "command".into(),
                action_digest: request.action_digest(),
                display: "command".into(),
                expires_at: "2030-01-01T00:00:00Z".into(),
                status: "pending".into(),
            },
            request,
            preimage: crate::domain::services::tools::ActionPreimage::Command {
                cwd: std::path::PathBuf::from("workspace"),
            },
            completed_result: None,
            assessment: None,
            decision: crate::domain::models::execution::ExecutionDecision::Ask { notice: None },
        };
        let mut state = ChatState {
            pending_action: Some(action),
            stage: "gather".into(),
            ..Default::default()
        };
        let pending =
            activity_lines(&state, false, Some(Duration::from_millis(350)), 24).join("\n");
        assert!(pending.contains("Waiting for approval · Run"));
        assert!(pending.contains("python3"));
        assert!(!pending.contains("Working"));

        let (gate, _sender) = crate::domain::services::command_safety::Gate::controlled_fixture();
        state.pending_action.as_mut().unwrap().assessment = Some(gate);
        let assessing = activity_lines(&state, false, Some(Duration::from_secs(2)), 24).join("\n");
        assert!(assessing.contains("Assessing command; nothing dispatched"));
        assert!(!assessing.contains("Waiting for approval"));

        let failed = crate::domain::services::chat::OperationTranscriptEntry {
            kind: "Read".into(),
            target: "missing.txt".into(),
            status: "Failed".into(),
            elapsed_ms: 10,
            output: "File not found".into(),
            ..Default::default()
        };
        assert_eq!(operation_outcome(&failed), "Failed · File not found");
        assert_eq!(operation_outcome_color(&failed, None), Color::Red);
    }
}

#[cfg(test)]
mod context_coverage_tests {
    use super::*;

    fn event(known: bool) -> String {
        format!(
            "Some earlier context did not fit; see context details (context.reduced) {}",
            serde_json::json!({
                "history_total_known":known,"history_total":25,"history_fetched":20,"history_included":10,
                "history_older_omitted":5,"history_budget_omitted":10,"history_bytes_fetched":1000,"history_bytes_included":400,
                "source_records_available":4,"source_records_included":2,"source_bytes_available":900,"source_bytes_included":300,
                "model_context_tokens":8192,"estimated_input_tokens":4000,"reserved_output_tokens":1024,
                "unexpected_private_text":"synthetic-secret-must-not-render"
            })
        )
    }

    #[test]
    fn omitted_context_counts_remain_visible_and_scalar_details_are_available() {
        let mut work = WorkLog::default();
        work.activity(&event(true));
        let visible = work.page(0, 100, 200, false).join("\n");
        assert!(visible.contains("history 10/25 turns"));
        assert!(visible.contains("fetched history text 400/1000"));
        assert!(visible.contains("source excerpts 2/4"));
        assert!(visible.contains("source text bytes 300/900"));
        assert!(!visible.contains("see context details"));
        let diagnostic = work.page(0, 100, 2000, true).join("\n");
        assert!(diagnostic.contains("history older omitted: 5"));
        assert!(diagnostic.contains("reserved output tokens: 1024"));
        assert!(!diagnostic.contains("synthetic-secret"));
    }

    #[test]
    fn unknown_total_is_identified_as_only_fetched_history() {
        let visible = activity_summary(&event(false));
        assert!(visible.contains("history 10/20 fetched turns"));
        assert!(!visible.contains("25 turns"));
    }

    #[test]
    fn budget_detail_stays_diagnostic_and_does_not_invent_missing_counts() {
        let mut work = WorkLog::default();
        work.activity("Context fits the model budget (context.budget) {\"model_context_tokens\":32768,\"estimated_input_tokens\":4567}");
        assert!(work.page(0, 100, 200, false).is_empty());
        let details = work.page(0, 100, 200, true).join("\n");
        assert!(details.contains("model context tokens: 32768"));
        assert!(!details.contains("history_total"));
    }
}

#[cfg(test)]
mod compaction_activity_tests {
    use super::*;
    #[test]
    fn direct_summarized_and_missing_history_remain_distinct() {
        let prefix = "Some earlier context did not fit; see context details (context.reduced) ";
        let full = format!(
            "{prefix}{}",
            serde_json::json!({"history_total_known":true,"history_total":25,"history_fetched":4,"history_included":4,"history_summary_available":21,"history_summarized":21,"history_summary_partial":false})
        );
        let shown = activity_summary(&full);
        assert!(shown.contains("history 4/25 turns"));
        assert!(shown.contains("21 turns summarized (lossy)"));
        let partial = format!(
            "{prefix}{}",
            serde_json::json!({"history_total_known":true,"history_total":25,"history_fetched":4,"history_included":4,"history_summary_available":21,"history_summarized":0,"history_summary_partial":true})
        );
        let shown = activity_summary(&partial);
        assert!(shown.contains("summary incomplete or omitted"));
        assert!(!shown.contains("21 turns summarized"));
        let mut work = WorkLog::default();
        work.activity(&full);
        let diagnostics = work.page(0, 100, 2000, true).join("\n");
        assert!(diagnostics.contains("history summarized: 21"));
        assert!(!activity_is_diagnostic(
            "Summarizing earlier conversation (history.compacting)"
        ));
    }
}

#[cfg(test)]
mod stable_work_view_tests {
    use super::*;
    #[test]
    fn repeated_identical_work_frames_write_nothing_and_older_page_remains_anchored() {
        let mut surface = Surface::new(80, 20, false);
        let state = ChatState::default();
        let editor = Editor::default();
        for n in 0..50 {
            surface.work(&format!("work-{n}"));
        }
        let mut out = vec![];
        surface
            .paint(&mut out, &state, true, None, Some(&editor), None)
            .unwrap();
        let first = out.len();
        surface
            .paint(&mut out, &state, true, None, Some(&editor), None)
            .unwrap();
        assert_eq!(out.len(), first);
        surface.scroll_details(1);
        let anchor = surface.detail_anchor;
        let before = surface
            .work
            .anchored_page(anchor, surface.detail_capacity, 79, false);
        surface.work("NEW-EVENT-MUST-NOT-SHIFT-OLDER-PAGE");
        let after = surface
            .work
            .anchored_page(anchor, surface.detail_capacity, 79, false);
        assert_eq!(before, after);
        assert!(!after.join("\n").contains("NEW-EVENT"));
        surface.resize(&mut out, 42, 16).unwrap();
        surface
            .paint(&mut out, &state, true, None, Some(&editor), None)
            .unwrap();
        assert_eq!(surface.detail_anchor.map(|a| a.0), anchor.map(|a| a.0));
    }
    #[test]
    fn recording_meter_uses_only_real_levels_and_accessible_quiet_state() {
        let quiet = recording_meter(
            Duration::from_secs(61),
            Some(crate::dal::local::voice::RecordingLevels {
                peak: 0.0,
                rms: 0.0,
            }),
            true,
            true,
        );
        assert!(quiet.contains("1m 1s"));
        assert!(quiet.contains("Quiet"));
        assert!(quiet.chars().count() <= 40);
        assert!(quiet.contains("[---]"));
        let signal = recording_meter(
            Duration::from_secs(3661),
            Some(crate::dal::local::voice::RecordingLevels {
                peak: 0.5,
                rms: 0.25,
            }),
            false,
            true,
        );
        assert!(signal.contains("1h 1m 1s"));
        assert!(signal.contains('#'));
        assert!(signal.contains("Esc cancels"));
    }
}

#[cfg(test)]
mod recording_row_update_tests {
    use super::*;
    #[test]
    fn live_meter_patch_preserves_expanded_history_and_composer_cursor() {
        let mut surface = Surface::new(100, 24, false);
        surface.work("UNCHANGED-HISTORY-ANCHOR");
        let state = ChatState::default();
        let editor = Editor::default();
        let mut out = vec![];
        surface
            .paint(
                &mut out,
                &state,
                true,
                None,
                Some(&editor),
                Some("Recording · Esc · 1s [---] Quiet/silent"),
            )
            .unwrap();
        let start = out.len();
        let cursor = (surface.panel_cursor_row, surface.panel_cursor_column);
        surface
            .paint(
                &mut out,
                &state,
                true,
                None,
                Some(&editor),
                Some("Recording · Esc · 1s [###] Input"),
            )
            .unwrap();
        let update = String::from_utf8_lossy(&out[start..]);
        assert!(update.contains("[###] Input"));
        assert!(!update.contains("UNCHANGED-HISTORY-ANCHOR"));
        assert!(!update.contains("Message Cortex"));
        assert!(!update.contains("\x1b[J"));
        assert_eq!(
            (surface.panel_cursor_row, surface.panel_cursor_column),
            cursor
        );
    }

    #[test]
    fn streaming_prose_never_splits_mid_word_and_scales_to_terminal_width() {
        for (cols, rows) in [(40, 16), (80, 24), (120, 40), (200, 45), (240, 50)] {
            let mut surface = Surface::new(cols, rows, false);
            let mut out = Vec::new();
            surface.begin_assistant_turn(&mut out).unwrap();
            let text = "Cortex models evaluate independent subagents while streaming prose without splitting words mid-word across terminal boundaries.\n";
            for chunk in text.as_bytes().chunks(3) {
                surface
                    .assistant_text(&mut out, std::str::from_utf8(chunk).unwrap())
                    .unwrap();
            }
            surface.flush_responses(&mut out).unwrap();
            let rendered = String::from_utf8(out).unwrap();
            for word in ["models", "independent", "subagents", "while", "boundaries"] {
                assert!(rendered.contains(word), "{cols}x{rows} split {word}: {rendered:?}");
            }
            let max_width = LayoutMetrics::from_terminal(usize::from(cols), usize::from(rows)).available_width;
            for line in rendered.lines() {
                let trimmed = line.trim_end_matches('\r');
                assert!(
                    trimmed.width() <= max_width,
                    "prose exceeded {max_width} cols at {cols}x{rows} ({}): {trimmed:?}",
                    trimmed.width()
                );
            }
        }

        // At 200x45 (available_width = 198), a 180-char assistant paragraph stays on ONE line.
        let mut wide = Surface::new(200, 45, false);
        let mut wide_out = Vec::new();
        wide.begin_assistant_turn(&mut wide_out).unwrap();
        let long_para = format!("{} end.", "word ".repeat(35).trim_end());
        assert!(long_para.len() >= 175 && long_para.len() <= 185);
        wide.assistant_text(&mut wide_out, &format!("{long_para}\n")).unwrap();
        wide.flush_responses(&mut wide_out).unwrap();
        let wide_rendered = String::from_utf8(wide_out).unwrap();
        assert!(
            wide_rendered.contains(&format!("  ● {long_para}")),
            "expected single unwrapped 180-char line at 200 cols: {wide_rendered:?}"
        );
    }

    #[test]
    fn unified_diff_renders_line_numbers_and_no_color_is_clean() {
        let mut surface = Surface::new(80, 24, false);
        let entry = crate::domain::services::chat::OperationTranscriptEntry {
            kind: "File change".into(),
            target: "src/main.rs".into(),
            status: "Applied".into(),
            elapsed_ms: 42,
            output: "File change applied.\nUpdated src/main.rs +1 -1\n@@ -10,3 +10,3 @@\n  let a = 1;\n- let b = 2;\n+ let b = 3;\n  let c = 4;\n".into(),
            ..Default::default()
        };
        let mut out = Vec::new();
        surface.operation_result(&mut out, &entry).unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert!(!rendered.contains('\u{1b}'));
        assert!(rendered.contains("• Updated src/main.rs +1 -1"));
        assert!(rendered.contains("└ Applied · +1 -1"));
        assert!(!rendered.contains("File change applied."));
        assert_eq!(rendered.matches("Updated src/main.rs").count(), 1);
        assert!(rendered.contains("  11 - let b = 2;"));
        assert!(rendered.contains("  11 + let b = 3;"));
    }

    #[test]
    fn render_stamp_suppresses_noop_ticks_and_patches_spinner_single_line() {
        let mut surface = Surface::new(80, 24, false);
        let state = ChatState {
            stage: "think".into(),
            ..Default::default()
        };
        let mut out = Vec::new();
        surface
            .paint(&mut out, &state, false, Some(Duration::from_millis(125)), None, None)
            .unwrap();
        let after_first = out.len();
        surface
            .paint(&mut out, &state, false, Some(Duration::from_millis(125)), None, None)
            .unwrap();
        assert_eq!(out.len(), after_first);
        surface
            .paint(&mut out, &state, false, Some(Duration::from_millis(250)), None, None)
            .unwrap();
        let patch = String::from_utf8_lossy(&out[after_first..]);
        assert!(patch.contains("Reasoning"));
        assert!(!patch.contains("\x1b[J"));
    }

    #[test]
    fn compact_footer_omits_remote_off_and_none_context() {
        let mut surface = Surface::new(80, 24, false);
        surface.set_runtime_metadata("cortex-m0", "high", None);
        let (left, status, _) = surface.footer();
        assert!(left.contains("cortex-m0 · high"));
        assert!(!left.contains("Context"));
        assert!(status.is_empty());
        assert!(!status.contains("Remote off"));

        surface.set_runtime_metadata("cortex-m0", "high", Some((18, 100)));
        surface.set_link(Some(true));
        let (left, status, _) = surface.footer();
        assert!(left.starts_with("  cortex-m0 · high"));
        assert!(left.contains("Context 18%"));
        assert_eq!(status, "● Phone connected");
    }

    #[test]
    fn inline_code_never_splits_mid_word_across_boundaries() {
        let mut surface = Surface::new(80, 24, false);
        let mut out = Vec::new();
        surface.begin_assistant_turn(&mut out).unwrap();
        surface
            .assistant_text(
                &mut out,
                "sample.rs updated: the single line `let prefix = \"Hello\";` is now `let prefix = \"Hi\";` (1 line changed).\n",
            )
            .unwrap();
        surface.flush_responses(&mut out).unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert!(!rendered.contains("pref\r\n"), "inline code split mid-word: {rendered:?}");
        assert!(rendered.contains("prefix"));
    }

    #[test]
    fn wide_terminal_scales_composer_footer_and_caps_prose() {
        let mut surface = Surface::new(160, 45, false);
        let state = ChatState::default();
        let editor = Editor::default();
        surface.set_runtime_metadata("cortex-m0", "high", Some((7, 100)));
        surface.set_link(Some(true));
        let mut out = Vec::new();
        surface
            .paint(&mut out, &state, false, None, Some(&editor), None)
            .unwrap();
        let rendered = String::from_utf8(out).unwrap();
        let rule_row = rendered
            .lines()
            .find(|line| line.contains("────"))
            .expect("rule row present");
        let dashes = rule_row.chars().filter(|c| *c == '─').count();
        assert_eq!(dashes, 156);
        let (footer_left, footer_status, _) = surface.footer();
        assert_eq!(footer_left.width() + footer_status.width(), 158);
        assert!(rendered.contains("  cortex-m0 · high · Context 7%"));

        // Long fenced Rust code soft-wraps inside 160-col bound without clipping characters.
        let mut code_out = Vec::new();
        surface.begin_assistant_turn(&mut code_out).unwrap();
        let long_code = format!(
            "```rust\nlet long_var = \"{}\";\n```\n",
            "x".repeat(165)
        );
        surface.assistant_text(&mut code_out, &long_code).unwrap();
        surface.flush_responses(&mut code_out).unwrap();
        let code_text = String::from_utf8(code_out).unwrap();
        assert_eq!(code_text.matches('x').count(), 165);
        assert!(!code_text.contains('…'));

        let mut stats_out = Vec::new();
        surface
            .stats(
                &mut stats_out,
                &[StatsDisplayLine::Text("Total time: 39s".into())],
            )
            .unwrap();
        let stats_text = String::from_utf8(stats_out).unwrap();
        assert!(stats_text.contains("  Statistics"));
        assert!(stats_text.contains("  Total time: 39s"));
    }

    #[test]
    fn nested_child_operations_render_two_level_tree_connectors() {
        let mut surface = Surface::new(100, 30, false);
        let first = crate::domain::services::chat::OperationTranscriptEntry {
            kind: "Read".into(),
            target: "Cargo.toml".into(),
            status: "Returned".into(),
            elapsed_ms: 15,
            output: "1: [package]".into(),
            depth: 1,
            parent_call_id: Some("10000000-0000-4000-8000-000000000001".into()),
            is_last_child: false,
            ..Default::default()
        };
        let last = crate::domain::services::chat::OperationTranscriptEntry {
            kind: "Command".into(),
            target: "cargo test".into(),
            status: "exit code 0".into(),
            elapsed_ms: 40,
            output: "exit code: 0\nstdout:\nok".into(),
            depth: 1,
            parent_call_id: Some("10000000-0000-4000-8000-000000000001".into()),
            is_last_child: true,
            ..Default::default()
        };
        let mut out = Vec::new();
        surface.operation_result(&mut out, &first).unwrap();
        surface.operation_result(&mut out, &last).unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("  ├─ Read Cargo.toml"));
        assert!(rendered.contains("  │  └ 1 line"));
        assert!(rendered.contains("  └─ Ran cargo test"));
        assert!(rendered.contains("     └ exit 0"));
    }

    #[test]
    fn grounded_commentary_and_empty_frame_resize_behave_cleanly() {
        let mut surface = Surface::new(80, 24, false);
        let mut out = Vec::new();
        surface.commentary(&mut out, "Checking src/main.rs before editing.").unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("  ● Checking src/main.rs before editing."));

        // Empty surface resize must not emit cursor-up sequences into committed scrollback.
        let mut resize_out = Vec::new();
        surface.resize(&mut resize_out, 100, 30).unwrap();
        let resize_ansi = String::from_utf8(resize_out).unwrap();
        assert!(!resize_ansi.contains("\x1b[1A"), "unexpected MoveUp(1): {resize_ansi:?}");
    }

    #[test]
    fn colored_user_band_pads_band_width_and_resets_before_newline() {
        for (truecolor, expected_bg) in [(true, "\x1b[48;2;48;48;48m"), (false, "\x1b[48;5;236m")] {
            let mut surface = Surface::new(160, 45, true);
            surface.set_truecolor(truecolor);
            let mut out = Vec::new();
            surface.begin_user_turn(&mut out).unwrap();
            surface.user_prompt_text(&mut out, "[Steer] check tests").unwrap();
            let raw = String::from_utf8(out).unwrap();
            let plain = crate::core::terminal_text::clean(&raw);
            assert!(plain.contains("\n  › [Steer] check tests"));
            assert!(!raw.contains("\x1b[K"), "must pad explicitly instead of BCE clear: {raw:?}");
            assert!(raw.contains(expected_bg), "expected subtle neutral dark band {expected_bg}: {raw:?}");
            assert!(!raw.contains("54;54;64"), "blue-tinted band must not appear: {raw:?}");
            // ResetColor / Reset attribute must appear before the trailing \r\n of the band,
            // and the band row must be padded exactly once (never appended after reset).
            let band_line = plain.lines().find(|l| l.contains("› [Steer]")).unwrap();
            assert_eq!(band_line.width(), 2 + surface.user_band_width());
            let reset_pos = raw.rfind("\x1b[0m").or_else(|| raw.rfind("\x1b[39;49m")).expect("reset before newline");
            let end_nl = raw.rfind("\r\n").expect("trailing newline");
            assert!(reset_pos < end_nl, "reset must precede newline: {raw:?}");
            assert!(
                crate::core::terminal_text::clean(&raw[reset_pos..end_nl]).is_empty(),
                "no trailing spaces or text after reset: {raw:?}"
            );
        }
    }

    #[test]
    fn streamed_fenced_code_stays_unwrapped_at_160_and_wraps_at_80() {
        let comment = "// This is a long single-line Rust comment measuring 132 chars so it must remain one unbroken line at 160 columns without wrapping.";
        assert!(comment.len() >= 130);
        let chunks = [
            "```",
            "rust",
            "\n",
            "// This is a long single-line Rust comment ",
            "measuring 132 chars so it must remain one unbroken ",
            "line at 160 columns without wrapping.\n",
            "```",
            "\n",
        ];

        // 160-col wide terminal: comment stays on one unbroken line.
        let mut wide = Surface::new(160, 45, true);
        let mut wide_out = Vec::new();
        wide.begin_assistant_turn(&mut wide_out).unwrap();
        for chunk in chunks {
            wide.assistant_text(&mut wide_out, chunk).unwrap();
        }
        wide.flush_responses(&mut wide_out).unwrap();
        let wide_plain = crate::core::terminal_text::clean(&String::from_utf8(wide_out).unwrap());
        assert!(wide_plain.contains(comment), "unexpected wrap in 160 cols: {wide_plain:?}");

        // 80-col terminal: same chunked comment wraps cleanly inside 78 cols and stays Comment-colored.
        let mut narrow = Surface::new(80, 24, true);
        let mut narrow_out = Vec::new();
        narrow.begin_assistant_turn(&mut narrow_out).unwrap();
        for chunk in chunks {
            narrow.assistant_text(&mut narrow_out, chunk).unwrap();
        }
        narrow.flush_responses(&mut narrow_out).unwrap();
        let narrow_raw = String::from_utf8(narrow_out).unwrap();
        let narrow_plain = crate::core::terminal_text::clean(&narrow_raw);
        let code_rows: Vec<&str> = narrow_plain
            .lines()
            .filter(|l| l.contains("This is a long") || l.contains("measuring 132") || l.contains("unbroken") || l.contains("wrapping."))
            .collect();
        assert!(code_rows.len() >= 2, "expected wrap in 80 cols: {narrow_plain:?}");
        for row in code_rows {
            assert!(row.width() <= 80);
        }
    }

    #[test]
    fn no_matches_and_completion_summary_and_framed_composer_render_cleanly() {
        let mut surface = Surface::new(100, 30, false);
        let mut out = Vec::new();
        let entry = crate::domain::services::chat::OperationTranscriptEntry {
            kind: "Command".into(),
            target: "lsof -i :8080".into(),
            status: "exit code 1".into(),
            elapsed_ms: 15,
            output: "exit code: 1\noutcome_kind: no_matches\nstdout:\n\nstderr:\n\nNo matching process found.".into(),
            ..Default::default()
        };
        surface.operation_result(&mut out, &entry).unwrap();
        surface.complete_turn(&mut out, 1450).unwrap();
        let state = ChatState {
            task_progress: Some(crate::domain::services::chat::TaskProgressState {
                completed: 1,
                total: 2,
                steps: vec![
                    crate::domain::services::chat::TaskProgressItem {
                        id: "1".into(),
                        title: "Check port".into(),
                        status: crate::domain::services::chat::TaskProgressStatus::Completed,
                    },
                    crate::domain::services::chat::TaskProgressItem {
                        id: "2".into(),
                        title: "Start server".into(),
                        status: crate::domain::services::chat::TaskProgressStatus::InProgress,
                    },
                ],
            }),
            ..Default::default()
        };
        let editor = Editor::default();
        surface
            .paint(
                &mut out,
                &state,
                false,
                Some(Duration::from_secs(2)),
                Some(&editor),
                None,
            )
            .unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("• Ran lsof -i :8080"));
        assert!(rendered.contains("└ No matching process found."));
        assert!(!rendered.contains("exit code 1"));
        assert!(!rendered.contains("exit code: 1"));
        assert!(!rendered.contains("stdout:"));
        assert!(rendered.contains("✓ Completed · 1s"));
        assert!(rendered.contains("Task progress · 1 of 2"));
        assert!(rendered.contains("Working · Enter steer · Ctrl+P pause"));
    }

    #[test]
    fn complete_turn_clears_panel_before_flushing_trailing_response_words() {
        let mut surface = Surface::new(100, 30, false);
        let mut out = Vec::new();
        let state = ChatState::default();
        let editor = Editor::default();
        surface.text(&mut out, "  ● Running check").unwrap();
        surface
            .paint(
                &mut out,
                &state,
                false,
                Some(Duration::from_secs(1)),
                Some(&editor),
                None,
            )
            .unwrap();
        surface.assistant_text(&mut out, " (exit code 0)").unwrap();
        surface.complete_turn(&mut out, 1000).unwrap();
        let rendered = String::from_utf8(out).unwrap();
        let clear_pos = rendered
            .rfind("\x1b[J")
            .expect("panel clear before completion");
        let tail_pos = rendered
            .rfind("(exit code 0)")
            .expect("trailing words flushed");
        assert!(clear_pos < tail_pos);
        assert!(rendered.contains("✓ Completed · 1s"));
    }

    #[test]
    fn composer_keystrokes_multiline_stream_and_resize_never_drift_or_wrap_rules() {
        for &(cols, rows) in &[
            (40u16, 16u16),
            (80, 24),
            (120, 36),
            (180, 45),
            (240, 50),
            (300, 50),
        ] {
            let mut surface = Surface::new(cols, rows, true);
            let mut out = Vec::new();
            let state = ChatState::default();
            let mut editor = Editor::default();
            let sample = "Typing more than sixty characters smoothly across composer lines without jumping!\nSecond line of prompt\nThird line";
            for ch in sample.chars() {
                editor.insert(&ch.to_string());
                let prev_rows = surface.panel_rows;
                let prev_start = out.len();
                surface
                    .paint(&mut out, &state, false, None, Some(&editor), None)
                    .unwrap();
                if prev_rows > 0 {
                    let frame = String::from_utf8_lossy(&out[prev_start..]);
                    let expected_up = format!("\x1b[{prev_rows}A");
                    assert!(
                        frame.contains(&expected_up),
                        "{cols}x{rows}: expected MoveUp({prev_rows}) in {frame:?}"
                    );
                }
                assert_eq!(usize::from(surface.panel_rows), surface.panel_line_widths.len());
                assert!(
                    surface.panel_line_widths.iter().all(|w| *w < usize::from(cols)),
                    "{cols}x{rows}: line exceeded available width: {:?}",
                    surface.panel_line_widths
                );
                assert!(surface.panel_cursor_column < cols);
                assert!(surface.panel_cursor_row < surface.panel_rows);
            }
            let rendered = crate::core::terminal_text::clean(&String::from_utf8(out).unwrap());
            let expected_rule_len = LayoutMetrics::from_terminal(usize::from(cols), usize::from(rows)).rule_width;
            assert!(
                rendered.contains(&"─".repeat(expected_rule_len)),
                "{cols}x{rows}: expected unbroken rule of {expected_rule_len} dashes"
            );
        }

        // Verify live resize sequence (120x36 -> 80x24 -> 180x45) + streaming text keeps invariants.
        let mut surface = Surface::new(120, 36, true);
        let mut out = Vec::new();
        let state = ChatState::default();
        let mut editor = Editor::default();
        editor.insert(&"word ".repeat(20));
        surface
            .paint(&mut out, &state, false, Some(Duration::from_secs(1)), Some(&editor), None)
            .unwrap();
        surface.assistant_text(&mut out, "Streaming token ").unwrap();
        for (w, h) in [(80, 24), (180, 45)] {
            assert!(surface.sync_size(&mut out, w, h).unwrap());
            surface
                .paint(&mut out, &state, false, Some(Duration::from_secs(2)), Some(&editor), None)
                .unwrap();
            assert_eq!(usize::from(surface.panel_rows), surface.panel_line_widths.len());
            assert!(surface.panel_line_widths.iter().all(|width| *width < usize::from(w)));
            assert!(surface.panel_cursor_column < w);
        }
    }

    #[test]
    fn user_message_sources_emit_subtle_band_and_reset_before_newline() {
        for (truecolor, prefix) in [(true, "\x1b[48;2;48;48;48m"), (false, "\x1b[48;5;236m")] {
            for source in ["CLI", "Phone", "Web", "Input"] {
                let mut surface = Surface::new(80, 24, true);
                surface.set_truecolor(truecolor);
                let mut out = Vec::new();
                surface.begin_input_turn(&mut out, source).unwrap();
                surface
                    .user_prompt_text(
                        &mut out,
                        "A long wrapped user message spanning multiple words across the conversation width.",
                    )
                    .unwrap();
                let raw = String::from_utf8(out).unwrap();
                let plain = crate::core::terminal_text::clean(&raw);
                if source != "CLI" {
                    assert!(plain.contains(&format!("{source} ›")));
                } else {
                    assert!(plain.contains("› A long wrapped"));
                }
                assert!(raw.contains(prefix), "expected {prefix} in {raw:?}");
                assert!(!raw.contains("\x1b[K"));
                let tag = if truecolor { "\x1b[48;2;" } else { "\x1b[48;5;" };
                for row in raw.split("\r\n").filter(|line| line.contains(tag)) {
                    let bg = row.rfind(tag).unwrap();
                    let reset = row.rfind("\x1b[0m").or_else(|| row.rfind("\x1b[39;49m")).unwrap();
                    assert!(bg < reset, "missing SGR reset on row: {row:?}");
                }
            }
        }
    }

    #[test]
    fn turn_outcomes_and_failed_background_json_render_cleanly() {
        let mut surface = Surface::new(100, 30, false);
        let mut out = Vec::new();
        let entry = crate::domain::services::chat::OperationTranscriptEntry {
            kind: "Command".into(),
            target: "python3 -m http.server 18923".into(),
            status: "exit code 1".into(),
            elapsed_ms: 810,
            output: r#"{"exit_code":1,"outcome_kind":"failed","pid":16483,"status":"exited","stderr":"OSError: [Errno 48] Address already in use"}"#.into(),
            ..Default::default()
        };
        surface.operation_result(&mut out, &entry).unwrap();
        surface.finish_turn(&mut out, super::super::transcript::TurnOutcome::Completed, 1000).unwrap();
        surface.finish_turn(&mut out, super::super::transcript::TurnOutcome::Cancelled, 2000).unwrap();
        surface.finish_turn(&mut out, super::super::transcript::TurnOutcome::Failed, 3000).unwrap();
        surface.finish_turn(&mut out, super::super::transcript::TurnOutcome::Partial, 4000).unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("exit 1 · OSError: [Errno 48] Address already in use"));
        assert!(!rendered.contains("exit unknown"));
        assert!(!rendered.contains("running (PID"));
        assert!(rendered.contains("✓ Completed · 1s"));
        assert!(rendered.contains("⊘ Cancelled · 2s"));
        assert!(rendered.contains("✗ Failed · 3s"));
        assert!(rendered.contains("◐ Partial · 4s"));
    }

    #[test]
    fn neutral_grey_palette_and_non_truecolor_fallback_avoid_purple() {
        assert!(supports_truecolor_env("truecolor"));
        assert!(supports_truecolor_env("24bit"));
        assert!(supports_truecolor_env(" TrueColor "));
        assert!(!supports_truecolor_env(""));
        assert!(!supports_truecolor_env("xterm-256color"));

        for colorfgbg in [Some("15;0"), Some("0;15")] {
            let tc = terminal_theme_for(colorfgbg, true).unwrap();
            for color in [tc.composer, tc.user_turn, tc.text, tc.prompt, tc.placeholder, tc.chrome] {
                match color {
                    Color::Rgb { r, g, b } => assert!(r == g && g == b, "expected neutral grey, got ({r},{g},{b})"),
                    other => panic!("expected Rgb neutral grey in truecolor, got {other:?}"),
                }
            }
            let c256 = terminal_theme_for(colorfgbg, false).unwrap();
            for color in [c256.composer, c256.user_turn, c256.text, c256.prompt, c256.placeholder, c256.chrome] {
                match color {
                    Color::AnsiValue(code) => assert!((232..=255).contains(&code), "expected grayscale ramp 232..=255, got {code}"),
                    other => panic!("expected AnsiValue grayscale in 256-color fallback, got {other:?}"),
                }
            }
        }

        let dark_tc = dark_theme_colors(true);
        assert_eq!(dark_tc.composer, Color::Rgb { r: 38, g: 38, b: 38 });
        assert_eq!(dark_tc.user_turn, Color::Rgb { r: 48, g: 48, b: 48 });
        assert_eq!(dark_tc.text, Color::Rgb { r: 224, g: 224, b: 224 });

        let dark_256 = dark_theme_colors(false);
        assert_eq!(dark_256.composer, Color::AnsiValue(235));
        assert_eq!(dark_256.user_turn, Color::AnsiValue(236));
        assert_eq!(dark_256.text, Color::AnsiValue(253));

        let light_tc = light_theme_colors(true);
        assert_eq!(light_tc.composer, Color::Rgb { r: 238, g: 238, b: 238 });
        assert_eq!(light_tc.user_turn, Color::Rgb { r: 228, g: 228, b: 228 });
        assert_eq!(light_tc.text, Color::Rgb { r: 36, g: 36, b: 36 });

        let light_256 = light_theme_colors(false);
        assert_eq!(light_256.composer, Color::AnsiValue(255));
        assert_eq!(light_256.user_turn, Color::AnsiValue(254));
        assert_eq!(light_256.text, Color::AnsiValue(235));
    }

    #[test]
    fn composer_placeholder_and_typed_text_contrast_without_colorfgbg() {
        for (truecolor, bg, text_fg, prompt_fg, placeholder_fg) in [
            (
                true,
                "\x1b[48;2;38;38;38m",
                "\x1b[38;2;224;224;224m",
                "\x1b[38;2;168;168;168m",
                "\x1b[38;2;136;136;136m",
            ),
            (
                false,
                "\x1b[48;5;235m",
                "\x1b[38;5;253m",
                "\x1b[38;5;248m",
                "\x1b[38;5;244m",
            ),
        ] {
            let band = composer_band_style_for(true, None, truecolor);
            for placeholder in [
                "› Message Cortex",
                "› Steer active turn (Ctrl+P pause, Ctrl+C stop)",
                "› Steer Cortex (R to resume, Esc to cancel)",
            ] {
                let mut surface = Surface::new(80, 24, true);
                surface.set_truecolor(truecolor);
                let mut out = Vec::new();
                surface
                    .paint_composer_line_kind(&mut out, placeholder, None, band, None, true)
                    .unwrap();
                let raw = String::from_utf8(out).unwrap();
                assert!(raw.contains(bg), "{placeholder}: missing {bg} in {raw:?}");
                assert!(raw.contains(prompt_fg), "{placeholder}: missing {prompt_fg} in {raw:?}");
                assert!(raw.contains(placeholder_fg), "{placeholder}: missing {placeholder_fg} in {raw:?}");
                assert!(!raw.contains("44;44;55"), "purple composer tint leaked: {raw:?}");
            }

            let mut surface = Surface::new(80, 24, true);
            surface.set_truecolor(truecolor);
            let mut typed_out = Vec::new();
            surface
                .paint_composer_line_kind(&mut typed_out, "› check logs", None, band, None, false)
                .unwrap();
            let typed_raw = String::from_utf8(typed_out).unwrap();
            assert!(typed_raw.contains(bg), "typed missing {bg}: {typed_raw:?}");
            assert!(typed_raw.contains(prompt_fg), "typed missing {prompt_fg}: {typed_raw:?}");
            assert!(typed_raw.contains(text_fg), "typed missing {text_fg}: {typed_raw:?}");
        }
    }

    #[test]
    fn layout_metrics_enforces_right_guard_across_all_widths_and_components() {
        for cols in [16usize, 24, 40, 80, 100, 120, 160, 200, 240, 300] {
            let m = LayoutMetrics::from_terminal(cols, 30);
            assert!(
                m.margin_width + m.content_width <= cols.saturating_sub(1),
                "cols={cols}: margin {} + content {} exceeded cols-1",
                m.margin_width,
                m.content_width
            );
            assert_eq!(m.available_width, m.margin_width + m.content_width);
            assert_eq!(m.rule_width, m.content_width);
            assert_eq!(m.composer_width, m.content_width);
            assert_eq!(m.user_band_width, m.content_width);
            assert_eq!(m.prose_width, m.available_width);
            assert_eq!(m.code_width, m.content_width);
            assert_eq!(m.footer_width, m.available_width);
            assert_eq!(m.prose_limit_for_indent(m.margin_width), m.available_width);

            let mut surface = Surface::new(cols as u16, 30, false);
            surface.set_runtime_metadata_full(
                "very-long-model-identifier-for-width-testing",
                "high",
                Some((5000, 16384)),
                true,
                Some("global"),
                true,
            );
            surface.set_link(Some(true));
            surface.set_awaiting_approval(true);
            let suggestions = super::super::slash::suggestions("/");
            let state = ChatState {
                task_progress: Some(crate::domain::services::chat::TaskProgressState {
                    completed: 1,
                    total: 2,
                    steps: vec![
                        crate::domain::services::chat::TaskProgressItem {
                            id: "1".into(),
                            title: "A very long task step description spanning across columns cleanly".into(),
                            status: crate::domain::services::chat::TaskProgressStatus::Completed,
                        },
                        crate::domain::services::chat::TaskProgressItem {
                            id: "2".into(),
                            title: "Second long task step description".into(),
                            status: crate::domain::services::chat::TaskProgressStatus::InProgress,
                        },
                    ],
                }),
                ..Default::default()
            };
            let editor = Editor::default();
            let mut out = Vec::new();
            surface
                .paint_with_commands(
                    &mut out,
                    &state,
                    false,
                    Some(Duration::from_secs(1)),
                    Some(&editor),
                    None,
                    &suggestions,
                    0,
                    None,
                    true,
                )
                .unwrap();
            assert!(
                surface.panel_line_widths.iter().all(|w| *w <= m.available_width && *w < cols),
                "cols={cols}: panel line exceeded guard: widths={:?}, available={}",
                surface.panel_line_widths,
                m.available_width
            );
        }
    }

    #[test]
    fn in_place_ctrl_o_expands_and_collapses_same_chronological_transcript() {
        use super::super::transcript::DetailMode;
        let mut surface = Surface::new(100, 30, false);
        let mut out = Vec::new();
        let state = ChatState::default();
        let editor = Editor::default();

        surface.begin_user_turn(&mut out).unwrap();
        surface.user_prompt_text(&mut out, "First question").unwrap();
        surface.commentary(&mut out, "Inspecting project config").unwrap();
        surface
            .operation_result(
                &mut out,
                &crate::domain::services::chat::OperationTranscriptEntry {
                    kind: "Read".into(),
                    target: "Cargo.toml".into(),
                    status: "Returned".into(),
                    elapsed_ms: 5,
                    output: "1: [package]\n2: name = \"cortex\"".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        surface
            .operation_result(
                &mut out,
                &crate::domain::services::chat::OperationTranscriptEntry {
                    kind: "Command".into(),
                    target: "ls -la".into(),
                    status: "exit code 0".into(),
                    elapsed_ms: 18,
                    output: "exit code: 0\nstdout:\na\nb\nc\nd\ne\nstderr:\n".into(),
                    working_dir: Some("/tmp/demo".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        surface.begin_assistant_turn(&mut out).unwrap();
        surface.assistant_text(&mut out, "First answer.\n").unwrap();
        surface
            .finish_live_turn(&mut out, super::super::transcript::TurnOutcome::Completed, 1200)
            .unwrap();
        surface.paint(&mut out, &state, false, None, Some(&editor), None).unwrap();

        let collapsed_live = String::from_utf8(out.clone()).unwrap();
        assert!(collapsed_live.contains("• Explored"));
        assert!(collapsed_live.contains("• Ran ls -la"));
        assert!(collapsed_live.contains("Ctrl+O to expand"));
        assert!(collapsed_live.contains("Ctrl+O expand"));
        assert!(!collapsed_live.contains("Working directory: /tmp/demo"));

        // Expand IN PLACE with Ctrl+O (no ?1049h alternate screen, clears in-place with 2J/3J/H).
        let before_expand = out.len();
        assert_eq!(
            surface.toggle_detail_in_place(&mut out).unwrap(),
            DetailMode::Expanded
        );
        surface.paint(&mut out, &state, true, None, Some(&editor), None).unwrap();
        let expanded_slice = String::from_utf8(out[before_expand..].to_vec()).unwrap();
        assert!(!expanded_slice.contains("\x1b[?1049h"));
        assert!(!expanded_slice.contains("Work · PgUp/PgDn"));
        assert!(expanded_slice.contains("\x1b[2J\x1b[3J"));
        assert!(expanded_slice.contains("First question"));
        assert!(expanded_slice.contains("● Inspecting project config"));
        assert!(expanded_slice.contains("└ Read: Cargo.toml (2 lines)"));
        assert!(expanded_slice.contains("name = \"cortex\""));
        assert!(expanded_slice.contains("│ Working directory: /tmp/demo"));
        assert!(expanded_slice.contains("│ Exit code: 0"));
        assert!(expanded_slice.contains("First answer."));
        assert!(expanded_slice.contains("✓ Completed · 1s"));
        assert!(expanded_slice.contains("Ctrl+O collapse"));
        let p_q = expanded_slice.find("First question").unwrap();
        let p_cmd = expanded_slice.find("• Ran ls -la").unwrap();
        let p_ans = expanded_slice.find("First answer.").unwrap();
        let p_done = expanded_slice.find("✓ Completed · 1s").unwrap();
        assert!(p_q < p_cmd && p_cmd < p_ans && p_ans < p_done);

        // Collapse back IN PLACE with Ctrl+O.
        let before_collapse = out.len();
        assert_eq!(
            surface.toggle_detail_in_place(&mut out).unwrap(),
            DetailMode::Collapsed
        );
        surface.paint(&mut out, &state, false, None, Some(&editor), None).unwrap();
        let collapsed_again = String::from_utf8(out[before_collapse..].to_vec()).unwrap();
        assert!(!collapsed_again.contains("Working directory: /tmp/demo"));
        assert!(collapsed_again.contains("• Ran ls -la"));
        assert!(collapsed_again.contains("First answer."));
        assert!(collapsed_again.contains("Ctrl+O expand"));
    }

    #[test]
    fn single_turn_finalizer_and_completed_task_progress_avoid_duplicates() {
        let mut surface = Surface::new(100, 30, false);
        let mut out = Vec::new();
        let mut state = ChatState {
            total_ms: Some(19_000),
            ..Default::default()
        };
        surface.work_turn("Run check");
        surface.record_event(&state, "done");
        assert!(
            !surface.work.lines.iter().any(|(line, _, _)| line.contains("✓ Completed")),
            "record_event(done) must not duplicate completion line in WorkLog"
        );
        surface
            .finish_live_turn(&mut out, super::super::transcript::TurnOutcome::Completed, 19_000)
            .unwrap();
        surface
            .finish_live_turn(&mut out, super::super::transcript::TurnOutcome::Completed, 19_000)
            .unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert_eq!(rendered.matches("✓ Completed · 19s").count(), 1);
        assert_eq!(
            surface
                .work
                .lines
                .iter()
                .filter(|(line, _, _)| line.contains("✓ Completed"))
                .count(),
            1
        );

        // Completed N-of-N TaskProgress must not render in the active live spinner area.
        state.task_progress = Some(crate::domain::services::chat::TaskProgressState {
            completed: 2,
            total: 2,
            steps: vec![
                crate::domain::services::chat::TaskProgressItem {
                    id: "1".into(),
                    title: "Step 1".into(),
                    status: crate::domain::services::chat::TaskProgressStatus::Completed,
                },
                crate::domain::services::chat::TaskProgressItem {
                    id: "2".into(),
                    title: "Step 2".into(),
                    status: crate::domain::services::chat::TaskProgressStatus::Completed,
                },
            ],
        });
        let mut active_out = Vec::new();
        surface
            .paint(&mut active_out, &state, false, Some(Duration::from_secs(2)), None, None)
            .unwrap();
        let active_text = String::from_utf8(active_out).unwrap();
        assert!(!active_text.contains("Task progress · 2 of 2"));
    }

    #[test]
    fn wide_200_and_240_terminals_align_user_band_prose_code_and_composer_full_width() {
        for (cols, expected_content, expected_avail) in [(200usize, 196usize, 198usize), (240, 236, 238)] {
            let m = LayoutMetrics::from_terminal(cols, 45);
            assert_eq!(m.content_width, expected_content);
            assert_eq!(m.available_width, expected_avail);
            assert_eq!(m.user_band_width, expected_content);
            assert_eq!(m.composer_width, expected_content);
            assert_eq!(m.rule_width, expected_content);
            assert_eq!(m.code_width, expected_content);
            assert_eq!(m.prose_width, expected_avail);

            let mut surface = Surface::new(cols as u16, 45, true);
            surface.set_truecolor(true);
            let mut out = Vec::new();
            surface.begin_user_turn(&mut out).unwrap();
            surface.user_prompt_text(&mut out, "Full-width user band check").unwrap();
            let user_plain = crate::core::terminal_text::clean(&String::from_utf8(out).unwrap());
            let band_row = user_plain
                .lines()
                .find(|l| l.contains("› Full-width user band check"))
                .unwrap();
            assert_eq!(band_row.width(), 2 + expected_content);

            let mut comp_out = Vec::new();
            let state = ChatState::default();
            let editor = Editor::default();
            surface.paint(&mut comp_out, &state, false, None, Some(&editor), None).unwrap();
            let comp_plain = crate::core::terminal_text::clean(&String::from_utf8(comp_out).unwrap());
            let rule_row = comp_plain.lines().find(|l| l.contains("────")).unwrap();
            assert_eq!(rule_row.chars().filter(|c| *c == '─').count(), expected_content);
            assert_eq!(rule_row.width(), 2 + expected_content);

            // 180-char code comment stays unbroken at 200/240 cols (no 160-col clamp).
            let mut code_out = Vec::new();
            surface.begin_assistant_turn(&mut code_out).unwrap();
            let comment_180 = format!("// {}", "c".repeat(177));
            surface
                .assistant_text(&mut code_out, &format!("```rust\n{comment_180}\n```\n"))
                .unwrap();
            surface.flush_responses(&mut code_out).unwrap();
            let code_plain = crate::core::terminal_text::clean(&String::from_utf8(code_out).unwrap());
            assert!(code_plain.contains(&comment_180), "code clipped at {cols}: {code_plain:?}");
        }
    }

    #[test]
    fn input_prefix_wraps_first_line_on_word_boundary_without_exceeding_band_width() {
        let mut surface = Surface::new(160, 45, true);
        surface.set_truecolor(true);
        let mut out = Vec::new();
        surface.begin_turn_rendered(&mut out, "Input ›", true, false).unwrap();
        let prompt = "Read notes.txt and config.toml in this directory, append 'gamma = 30' to config.toml, and run python3 -c \"print(10+20+30)\" to verify the sum. Summarize concisely.";
        surface.user_prompt_text(&mut out, prompt).unwrap();
        let plain = crate::core::terminal_text::clean(&String::from_utf8(out).unwrap());
        let rows: Vec<&str> = plain.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(rows.len(), 2, "expected 2 wrapped rows, got: {rows:?}");
        assert!(!rows[0].contains("Summariz"), "broken word on row 0: {:?}", rows[0]);
        assert!(rows[1].trim_start().starts_with("Summarize concisely."));
        let expected_row_w = 2 + LayoutMetrics::from_terminal(160, 45).user_band_width;
        for row in rows {
            assert_eq!(row.width(), expected_row_w, "row width mismatch at 160 cols: {:?}", row);
        }
    }

    #[test]
    fn surface_renders_rich_markdown_across_streaming_ctrl_o_and_resize() {
        let mut surface = Surface::new(100, 35, true);
        let mut out = Vec::new();
        surface.begin_input_turn(&mut out, "CLI").unwrap();
        surface.user_prompt_text(&mut out, "Show summary table").unwrap();
        surface.begin_assistant_turn(&mut out).unwrap();
        let md = "## Summary\n\nUse **bold**, *italic*, [https://asodya.com](https://asodya.com), `snake_case`:\n\n| Item | Status |\n| :--- | ---: |\n| Build | PASS |\n";
        for chunk in md.as_bytes().chunks(17) {
            surface
                .assistant_text(&mut out, std::str::from_utf8(chunk).unwrap())
                .unwrap();
        }
        surface
            .finish_live_turn(&mut out, super::super::transcript::TurnOutcome::Completed, 900)
            .unwrap();
        let live_raw = String::from_utf8(out).unwrap();
        let live_plain = crate::core::terminal_text::clean(&live_raw);
        assert!(!live_plain.contains("## Summary"));
        assert!(!live_plain.contains("**bold**"));
        assert_eq!(live_plain.matches("https://asodya.com").count(), 1);
        assert!(live_plain.contains("┌"));
        assert!(live_plain.contains("│ Build"));
        assert!(live_raw.contains("\x1b[4m"), "link underline missing");

        // Ctrl+O in-place expand keeps rich Markdown formatting intact.
        let mut exp_out = Vec::new();
        surface.toggle_detail_in_place(&mut exp_out).unwrap();
        let exp_plain = crate::core::terminal_text::clean(&String::from_utf8(exp_out).unwrap());
        assert!(!exp_plain.contains("## Summary"));
        assert!(!exp_plain.contains("**bold**"));
        assert!(exp_plain.contains("│ Build"));

        // Narrow resize + re-render collapses box table cleanly within 60 cols.
        let mut narrow_out = Vec::new();
        surface.resize(&mut narrow_out, 60, 24).unwrap();
        surface.render_transcript(&mut narrow_out).unwrap();
        let narrow_plain = crate::core::terminal_text::clean(&String::from_utf8(narrow_out).unwrap());
        assert!(narrow_plain.contains("│ Build"));
        for line in narrow_plain.lines() {
            assert!(line.width() <= 60, "table/markdown overflowed 60 cols: {line:?}");
        }
    }
}
