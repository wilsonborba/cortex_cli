//! Inline terminal rendering. No alternate screen and no mouse capture.

use crate::{core::terminal_text::clean, domain::services::chat::ChatState};
use crossterm::{
    cursor::{MoveToColumn, MoveUp, Show},
    event::{
        DisableBracketedPaste, EnableBracketedPaste, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute, queue,
    style::{Color, ResetColor, SetForegroundColor},
    terminal::{Clear, ClearType, disable_raw_mode, enable_raw_mode},
};
use std::{
    io::{self, Write},
    time::Duration,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub struct RawTerminal {
    keyboard_enhancement: bool,
}
impl RawTerminal {
    pub fn enter(output: &mut impl Write) -> io::Result<Self> {
        enable_raw_mode()?;
        let keyboard_enhancement =
            crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
        let guard = Self {
            keyboard_enhancement,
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
                Show,
                ResetColor
            );
        } else {
            let _ = execute!(io::stdout(), DisableBracketedPaste, Show, ResetColor);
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
            .last()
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
    let width = columns.saturating_sub(5).max(1);
    let (rows, cursor_row, cursor_column) = editor_rows(editor, width);
    let max_rows = max_rows.max(1);
    if max_rows == 1 {
        let start = cursor_row.min(rows.len().saturating_sub(1));
        let row = format!("› {}", rows[start]);
        return (
            row,
            (4 + cursor_column).min(columns.saturating_sub(1)) as u16,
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
    let cursor_x = 4 + cursor_column;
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

pub fn activity_lines(
    state: &ChatState,
    expanded: bool,
    elapsed: Option<Duration>,
    height: usize,
) -> Vec<String> {
    let mut lines = if state.complete {
        let mut line = "Complete".to_owned();
        if let Some(total_ms) = state.total_ms {
            line.push_str(&format!(" · {:.1}s", total_ms as f64 / 1000.0));
        }
        vec![line]
    } else if let Some(time) = elapsed {
        let mut line = format!(
            "Working · {} · {:.1}s",
            if state.stage.is_empty() {
                "processing"
            } else {
                &state.stage
            },
            time.as_secs_f64()
        );
        if let Some(expected) = state.expected_ms.filter(|n| *n > 0) {
            line.push_str(&format!(
                "  recent average {:.1}s",
                expected as f64 / 1000.0
            ));
        }
        vec![line]
    } else {
        Vec::new()
    };
    let count = height
        .saturating_sub(if lines.is_empty() { 4 } else { 5 })
        .min(8);
    lines.extend(
        state
            .operations
            .iter()
            .rev()
            .take(count.min(4))
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .flat_map(|entry| operation_rows(entry, expanded)),
    );
    lines.extend(
        state
            .activity
            .iter()
            .rev()
            .take(count.saturating_sub(state.operations.len().min(4)))
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .flat_map(|entry| activity_rows(entry)),
    );
    if !lines.is_empty() {
        lines.push(if elapsed.is_some() && !state.complete {
            let control = if state.output_id.is_some() {
                "Ctrl+C stop"
            } else {
                "Ctrl+C disconnect"
            };
            format!(
                "Ctrl+O {}   {control}",
                if expanded { "hide details" } else { "details" }
            )
        } else {
            format!(
                "Ctrl+O {}",
                if expanded { "hide details" } else { "details" }
            )
        });
    }
    lines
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
    let file = params
        .get("file")
        .or_else(|| params.get("path"))
        .and_then(serde_json::Value::as_str);
    match (
        step,
        file,
        params.get("query").and_then(serde_json::Value::as_str),
    ) {
        ("file.read.page", Some(file), _) => format!("Read {file} · {progress}"),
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

fn operation_rows(
    entry: &crate::domain::services::chat::OperationTranscriptEntry,
    expanded: bool,
) -> Vec<String> {
    let elapsed = (entry.elapsed_ms > 0)
        .then(|| format!(" · {:.1}s", entry.elapsed_ms as f64 / 1000.0))
        .unwrap_or_default();
    let preview = entry
        .output
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(|line| clipped(line, 46))
        .unwrap_or_else(|| "No output".to_owned());
    let mut rows = vec![format!(
        "  {} {} · {}{} · {}",
        clean(&entry.kind),
        clean(&entry.target),
        clean(&entry.status),
        elapsed,
        preview
    )];
    if expanded {
        const MAX_LINES: usize = 80;
        let output = entry.output.lines().collect::<Vec<_>>();
        if output.is_empty() {
            rows.push("    No output".to_owned());
        } else {
            rows.extend(
                output
                    .iter()
                    .take(MAX_LINES)
                    .map(|line| format!("    {}", clean(line))),
            );
            if output.len() > MAX_LINES {
                rows.push("    … output truncated".to_owned());
            }
        }
    }
    rows
}

fn activity_rows(text: &str) -> Vec<String> {
    vec![format!("  {}", activity_summary(text))]
}

pub struct Surface {
    columns: usize,
    height: usize,
    line: String,
    panel_rows: u16,
    panel_cursor_row: u16,
    panel_cursor_column: u16,
    panel_line_widths: Vec<usize>,
    panel_composer_start: Option<usize>,
    colour: bool,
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
            panel_composer_start: None,
            colour,
        }
    }
    pub fn clear(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.panel_rows > 0 {
            let below = self
                .panel_rows
                .saturating_sub(self.panel_cursor_row.saturating_add(1));
            if below > 0 {
                queue!(out, crossterm::cursor::MoveDown(below))?;
            }
            queue!(
                out,
                MoveUp(self.panel_rows),
                MoveToColumn(self.line.width().min(self.columns - 1) as u16),
                Clear(ClearType::FromCursorDown)
            )?;
            self.panel_rows = 0;
            self.panel_cursor_row = 0;
            self.panel_cursor_column = 0;
            self.panel_line_widths.clear();
        }
        Ok(())
    }
    pub fn text(&mut self, out: &mut impl Write, text: &str) -> io::Result<()> {
        self.clear(out)?;
        for c in text.chars() {
            if c == '\t' {
                self.text(out, &" ".repeat(8 - self.line.width() % 8))?;
                continue;
            }
            if c == '\n' {
                write!(out, "\r\n")?;
                self.line.clear();
                continue;
            }
            let mut next = self.line.clone();
            next.push(c);
            if next.width() >= self.columns {
                write!(out, "\r\n")?;
                self.line.clear();
                next = c.to_string();
            }
            write!(out, "{c}")?;
            self.line = next;
        }
        out.flush()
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
        self.clear(out)?;
        let mut lines = activity_lines(state, expanded, elapsed, self.height);
        if expanded && lines.len() > 2 {
            let mut details = lines[1..lines.len() - 1]
                .iter()
                .flat_map(|line| wrapped(line.strip_prefix("  ").unwrap_or(line), self.columns - 3))
                .map(|line| format!("  {line}"))
                .collect::<Vec<_>>();
            let maximum = self.height.saturating_sub(5).min(12);
            if details.len() > maximum {
                details.drain(..details.len() - maximum);
            }
            let footer = lines.pop().unwrap();
            let heading = lines.remove(0);
            lines = vec![heading];
            lines.extend(details);
            lines.push(footer);
        }
        let mut cursor: Option<(u16, u16)> = None;
        if let Some(status) = voice_status {
            lines.push(status.to_owned());
        }
        if let Some(editor) = editor {
            self.panel_composer_start = Some(lines.len());
            let rule_width = self.columns.saturating_sub(4).min(96).max(1);
            lines.push(format!("  {}", "─".repeat(rule_width)));
            let max_rows = if self.height >= 18 {
                6
            } else if self.height >= 12 {
                3
            } else {
                1
            };
            let (draft, column, row) = if editor.text.is_empty() {
                ("› Message Cortex".to_owned(), 4, 0)
            } else {
                editor_view(editor, self.columns, max_rows)
            };
            let draft_lines = draft.lines().collect::<Vec<_>>();
            lines.extend(draft_lines.iter().map(|line| format!("  {line}")));
            cursor = Some((column, row + lines.len() as u16 - draft_lines.len() as u16));
            lines.push(format!("  {}", "─".repeat(rule_width)));
            let hint = if editor.text.contains('\n') {
                "  Enter send   Ctrl+J newline"
            } else if self.columns < 64 {
                "  Enter send   Ctrl+J newline"
            } else {
                "  Enter send   Ctrl+J newline   Hold Space dictate"
            };
            lines.push(hint.to_owned());
        }
        let cursor_panel_row = cursor.map(|(_, row)| row);
        for line in &lines {
            if self.colour && line.starts_with("  › ") {
                write!(out, "\r\n  ")?;
                queue!(out, SetForegroundColor(Color::Magenta))?;
                write!(out, "›")?;
                queue!(out, ResetColor)?;
                write!(
                    out,
                    "{}",
                    clipped(&line[5..], self.columns.saturating_sub(6))
                )?;
            } else {
                write!(out, "\r\n{}", clipped(line, self.columns - 1))?;
            }
        }
        if let Some((column, _row)) = cursor
            && let Some(last_row) = cursor_panel_row
        {
            let below = lines.len().saturating_sub(1 + usize::from(last_row));
            if below > 0 {
                queue!(out, MoveUp(below as u16))?;
            }
            queue!(out, MoveToColumn(column))?;
            self.panel_cursor_row = last_row;
            self.panel_cursor_column = column;
        }
        self.panel_rows = lines.len() as u16;
        if cursor.is_none() {
            self.panel_cursor_row = self.panel_rows.saturating_sub(1);
            self.panel_cursor_column = 0;
        }
        self.panel_line_widths = lines
            .iter()
            .map(|line| clipped(line, self.columns.saturating_sub(1)).width())
            .collect();
        out.flush()
    }
    pub fn resize(&mut self, out: &mut impl Write, columns: u16, height: u16) -> io::Result<()> {
        let new_columns = usize::from(columns).max(8);
        if let (Some(start), false) = (self.panel_composer_start, self.panel_line_widths.is_empty())
        {
            // The terminal reflows the existing inline transcript on resize. Clear only
            // from the composer anchor down so estimates cannot erase committed rows.
            let prefix_rows = self.panel_line_widths[start..usize::from(self.panel_cursor_row)]
                .iter()
                .map(|width| width.div_ceil(new_columns).max(1))
                .sum::<usize>()
                + usize::from(self.panel_cursor_column) / new_columns;
            if prefix_rows > 0 {
                queue!(out, MoveUp(prefix_rows.min(u16::MAX as usize) as u16))?;
            }
            queue!(out, MoveToColumn(0), Clear(ClearType::FromCursorDown))?;
        }
        // Repaint only the reflowed transient area; transcript remains above it.
        self.panel_rows = 0;
        self.panel_cursor_row = 0;
        self.panel_cursor_column = 0;
        self.panel_line_widths.clear();
        self.panel_composer_start = None;
        self.line.clear();
        self.columns = new_columns;
        self.height = usize::from(height).max(5);
        Ok(())
    }
}

pub fn logo(out: &mut impl Write, colour: bool) -> io::Result<()> {
    let (columns, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    crate::presentation::cli::brand::welcome(out, columns, rows, colour)
}

#[cfg(test)]
mod editor_tests {
    use super::*;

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
            }],
            ..Default::default()
        };
        let collapsed = activity_lines(&state, false, Some(Duration::from_secs(2)), 24).join("\n");
        assert!(collapsed.contains("Read example.txt · Returned · 1.2s · 1: first line"));
        assert!(!collapsed.contains("2: second line"));
        let expanded = activity_lines(&state, true, Some(Duration::from_secs(2)), 24).join("\n");
        assert!(expanded.contains("Read example.txt · Returned · 1.2s · 1: first line"));
        assert!(expanded.contains("1: first line"));
        assert!(expanded.contains("2: second line"));
    }
}
