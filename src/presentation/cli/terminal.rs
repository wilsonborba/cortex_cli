//! Inline terminal rendering. No alternate screen and no mouse capture.

use super::markdown::{Markdown, Style as ResponseStyle};
use super::slash::CommandSuggestion;
use crate::{core::terminal_text::clean, domain::services::chat::ChatState};
use crossterm::{
    cursor::{MoveToColumn, MoveUp, Show},
    event::{
        DisableBracketedPaste, EnableBracketedPaste, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute, queue,
    style::{Attribute, Color, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor},
    terminal::{Clear, ClearType, disable_raw_mode, enable_raw_mode},
};
use std::env;
use std::{
    io::{self, Write},
    time::Duration,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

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

#[derive(Clone, Copy)]
struct ThemeColors {
    prompt: Color,
    command: Color,
    chrome: Color,
    placeholder: Color,
    path: Color,
    success: Color,
    pending: Color,
    failure: Color,
    composer: Color,
    user_turn: Color,
    added: Color,
    removed: Color,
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

fn display_wrap_words(value: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in value.split_whitespace() {
        if word.width() > width {
            if !current.is_empty() {
                lines.push(std::mem::take(&mut current));
            }
            lines.extend(display_wrap(word, width));
            continue;
        }
        let required = word.width() + usize::from(!current.is_empty());
        if current.width() + required > width {
            lines.push(std::mem::take(&mut current));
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

fn terminal_theme() -> Option<ThemeColors> {
    let background = env::var("COLORFGBG")
        .ok()?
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
        ThemeColors {
            prompt: Color::Rgb {
                r: 148,
                g: 148,
                b: 158,
            },
            command: Color::Rgb {
                r: 190,
                g: 159,
                b: 255,
            },
            chrome: Color::Rgb {
                r: 129,
                g: 129,
                b: 140,
            },
            placeholder: Color::Rgb {
                r: 143,
                g: 143,
                b: 153,
            },
            path: Color::Rgb {
                r: 137,
                g: 180,
                b: 250,
            },
            success: Color::Rgb {
                r: 180,
                g: 189,
                b: 104,
            },
            pending: Color::Rgb {
                r: 217,
                g: 189,
                b: 122,
            },
            failure: Color::Rgb {
                r: 231,
                g: 150,
                b: 145,
            },
            composer: Color::Rgb {
                r: 44,
                g: 44,
                b: 55,
            },
            user_turn: Color::Rgb {
                r: 54,
                g: 54,
                b: 64,
            },
            added: Color::Rgb {
                r: 34,
                g: 58,
                b: 43,
            },
            removed: Color::Rgb {
                r: 74,
                g: 34,
                b: 29,
            },
        }
    } else {
        ThemeColors {
            prompt: Color::Rgb {
                r: 91,
                g: 91,
                b: 105,
            },
            command: Color::Rgb {
                r: 105,
                g: 58,
                b: 181,
            },
            chrome: Color::Rgb {
                r: 96,
                g: 99,
                b: 112,
            },
            placeholder: Color::Rgb {
                r: 105,
                g: 108,
                b: 120,
            },
            path: Color::Rgb {
                r: 40,
                g: 94,
                b: 134,
            },
            success: Color::Rgb {
                r: 98,
                g: 111,
                b: 34,
            },
            pending: Color::Rgb {
                r: 121,
                g: 85,
                b: 14,
            },
            failure: Color::Rgb {
                r: 153,
                g: 63,
                b: 69,
            },
            composer: Color::Rgb {
                r: 233,
                g: 233,
                b: 239,
            },
            user_turn: Color::Rgb {
                r: 232,
                g: 232,
                b: 237,
            },
            added: Color::Rgb {
                r: 216,
                g: 236,
                b: 220,
            },
            removed: Color::Rgb {
                r: 245,
                g: 221,
                b: 221,
            },
        }
    })
}

fn user_band_style(colour: bool, theme: Option<ThemeColors>) -> Option<(Color, Option<Color>)> {
    if !colour {
        return None;
    }
    Some(match theme {
        Some(theme) => (theme.user_turn, None),
        None => (
            Color::Rgb {
                r: 54,
                g: 54,
                b: 64,
            },
            Some(Color::White),
        ),
    })
}

fn semantic_color(
    theme: Option<ThemeColors>,
    color: fn(ThemeColors) -> Color,
    fallback: Color,
) -> Color {
    theme.map(color).unwrap_or(fallback)
}

fn visible_literal(text: &str) -> String {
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

fn wrapped_indented(text: &str, cells: usize) -> Vec<String> {
    let indent_len = text.chars().take_while(|c| *c == ' ').count();
    let indent = &text[..indent_len];
    let width = cells.saturating_sub(indent_len).max(1);
    wrapped(&text[indent_len..], width)
        .into_iter()
        .map(|line| format!("{indent}{line}"))
        .collect()
}

/// POSIX argument quoting for printable argv. Controls retain the
/// explicit JSON preview instead of pretending an escaped string is literal.
fn command_preview(argv: &[serde_json::Value]) -> Option<String> {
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
        "File change" => format!("{} · {}", entry.status, clipped(first, 48)),
        _ => format!("{} · {}", entry.status, clipped(first, 48)),
    }
}

fn operation_outcome_color(
    entry: &crate::domain::services::chat::OperationTranscriptEntry,
    theme: Option<ThemeColors>,
) -> Color {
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
    activity_lines_scrolled(
        state,
        expanded,
        elapsed,
        height,
        usize::MAX / 4,
        0,
        &[],
        true,
    )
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
            let cwd = visible_literal(request.arguments["cwd"].as_str().unwrap_or("."));
            let argv = request.arguments["argv"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let argv = serde_json::to_string(&argv).unwrap_or_else(|_| "[]".into());
            ("Run".into(), format!("{argv} · {cwd}"))
        }
        ToolName::ReplaceFileContent => (
            "Change".into(),
            visible_literal(request.arguments["path"].as_str().unwrap_or("file")),
        ),
        ToolName::InvokeSubagent => (
            "Delegate".into(),
            visible_literal(request.arguments["role"].as_str().unwrap_or("task")),
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn activity_lines_scrolled(
    state: &ChatState,
    expanded: bool,
    elapsed: Option<Duration>,
    height: usize,
    columns: usize,
    detail_page: usize,
    committed_operations: &[crate::domain::services::chat::OperationTranscriptEntry],
    thinking_visible: bool,
) -> Vec<String> {
    let mut lines = if let Some(action) = state.pending_action.as_ref() {
        let (verb, target) = action_task_description(&action.request);
        let status = match action.receipt.status.as_str() {
            "pending" => "Waiting for approval",
            "claimed" | "running" => "Running",
            other => other,
        };
        let elapsed = elapsed
            .map(|duration| format!(" · {:.1}s", duration.as_secs_f64()))
            .unwrap_or_default();
        vec![format!("  • {status} · {verb} {target}{elapsed}")]
    } else if state.complete {
        let mut line = "  • Complete".to_owned();
        if let Some(total_ms) = state.total_ms {
            line.push_str(&format!(" · {:.1}s", total_ms as f64 / 1000.0));
        }
        vec![line]
    } else if let Some(time) = elapsed {
        let task = if state.execution_waiting {
            "Waiting for previous operation"
        } else if state.child_id.is_some() {
            "Waiting for child task"
        } else if state.active_tool.is_some() {
            "Returning tool result"
        } else if let Some(task) = state.task {
            task
        } else {
            match state.stage.as_str() {
                "answer" => "Generating response",
                "gather" | "assemble" => "Loading context",
                "think" => "Reasoning",
                "save" => "Saving conversation",
                _ => "Contacting Cortex",
            }
        };
        let mut line = format!("  • {task} · {:.1}s", time.as_secs_f64());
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
    let max_operations = if expanded && height < 20 {
        1
    } else {
        count.min(4)
    };
    let mut visible_operations = Vec::new();
    if expanded {
        visible_operations.extend(state.operations.iter().rev().take(max_operations).rev());
    } else {
        let mut uncommitted = committed_operations.to_vec();
        for entry in &state.operations {
            if let Some(index) = uncommitted.iter().position(|committed| committed == entry) {
                uncommitted.remove(index);
            } else {
                visible_operations.push(entry);
            }
        }
        if visible_operations.len() > max_operations {
            visible_operations.drain(..visible_operations.len() - max_operations);
        }
    }
    let detail_budget = height
        .saturating_sub(5 + lines.len() + visible_operations.len() * 2 + 1)
        .min(64);
    let operation_rows = visible_operations
        .iter()
        .enumerate()
        .flat_map(|(index, entry)| {
            let show_details = expanded && index + 1 == visible_operations.len();
            let mut rows = operation_rows(entry, show_details, detail_page, detail_budget, columns);
            if expanded && committed_operations.contains(entry) {
                // The permanent transcript already owns the operation header
                // and outcome. Details are an attachment to it, not a new job.
                if show_details {
                    rows.drain(..2);
                    rows.insert(0, format!("    Output · {}", clean(&entry.target)));
                } else {
                    rows.clear();
                }
            }
            rows
        })
        .collect::<Vec<_>>();
    lines.extend(operation_rows);
    lines.extend(
        state
            .notices
            .iter()
            .rev()
            .take(4)
            .rev()
            .map(|notice| format!("  ! Notice {notice}")),
    );
    let visible_activity = state
        .activity
        .iter()
        .filter(|entry| {
            expanded
                && entry.as_str() != "accept: started"
                && !(state.task == Some("Reading attached file")
                    && entry.contains(" (file.read.page)"))
        })
        .collect::<Vec<_>>();
    lines.extend(
        visible_activity
            .iter()
            .rev()
            .take(
                count.saturating_sub(visible_operations.len().min(4) + state.notices.len().min(4)),
            )
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .flat_map(|entry| activity_rows(entry)),
    );
    if thinking_visible && !state.thinking.is_empty() {
        let normalized = clean(&state.thinking).replace(['\n', '\r'], " ");
        let preview = normalized
            .graphemes(true)
            .rev()
            .take(180)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>();
        let prefix = if normalized.graphemes(true).count() > 180 {
            "…"
        } else {
            ""
        };
        lines.push(format!("  ◦ Thinking  {prefix}{preview}"));
    }
    if !lines.is_empty() || elapsed.is_some() || !state.thinking.is_empty() {
        lines.push(if elapsed.is_some() && !state.complete {
            let control = if state.output_id.is_some() {
                "Ctrl+C stop"
            } else {
                "Ctrl+C disconnect"
            };
            let thinking = if state.thinking.is_empty() {
                ""
            } else if thinking_visible {
                "   Ctrl+T hide thinking"
            } else {
                "   Ctrl+T show thinking"
            };
            format!(
                "    Ctrl+O {}   {control}{thinking}",
                if expanded { "hide details" } else { "details" }
            )
        } else {
            let thinking = if state.thinking.is_empty() {
                ""
            } else if thinking_visible {
                "   Ctrl+T hide thinking"
            } else {
                "   Ctrl+T show thinking"
            };
            format!(
                "    Ctrl+O {}{thinking}",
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

fn operation_rows(
    entry: &crate::domain::services::chat::OperationTranscriptEntry,
    expanded: bool,
    detail_page: usize,
    detail_budget: usize,
    columns: usize,
) -> Vec<String> {
    let elapsed = if entry.elapsed_ms > 0 {
        format!(" · {:.1}s", entry.elapsed_ms as f64 / 1000.0)
    } else {
        String::new()
    };
    let verb = operation_verb(entry);
    let mut rows = vec![format!("  • {verb} {}{elapsed}", clean(&entry.target))];
    rows.push(format!("    └ {}", operation_outcome(entry)));
    if expanded {
        let output = entry.output.lines().collect::<Vec<_>>();
        if output.is_empty() {
            rows.push("      No output".to_owned());
            return rows;
        }
        let wrap_width = columns.saturating_sub(1).max(1);
        let mut wrapped_output = Vec::new();
        for (line_index, line) in output.iter().enumerate() {
            let cleaned = clean(line);
            let display_line = if matches!(entry.kind.as_str(), "Read" | "Search") {
                cleaned
            } else {
                format!("{}: {cleaned}", line_index + 1)
            };
            let wrapped_line = wrapped_indented(&format!("      {display_line}"), wrap_width);
            for (fragment_index, fragment) in wrapped_line.into_iter().enumerate() {
                wrapped_output.push((line_index + 1, fragment_index > 0, fragment));
            }
        }
        let page_capacity = detail_budget.saturating_sub(3).max(1);
        let max_offset = wrapped_output.len().saturating_sub(1);
        let offset = detail_page.saturating_mul(page_capacity).min(max_offset);
        let end = wrapped_output.len().saturating_sub(offset);
        let start = end.saturating_sub(page_capacity);
        let first_source = wrapped_output[start].0;
        let last_source = wrapped_output[end.saturating_sub(1)].0;
        rows.push(format!(
            "      Output lines {first_source}–{last_source} of {}",
            output.len()
        ));
        if start > 0 {
            rows.push(format!(
                "      … {} earlier lines · PageUp",
                first_source - 1
            ));
        }
        for (line_number, continuation, fragment) in &wrapped_output[start..end] {
            if *continuation {
                rows.push(format!("         {}", fragment.trim_start()));
            } else {
                rows.push(fragment.clone());
            }
            let _ = line_number;
        }
        if end < wrapped_output.len() {
            let first_later = wrapped_output[end].0;
            rows.push(format!(
                "      … lines {first_later}–{} later · PageDown",
                output.len()
            ));
        }
    }
    rows
}

fn operation_verb(entry: &crate::domain::services::chat::OperationTranscriptEntry) -> String {
    match (entry.kind.as_str(), entry.status.as_str()) {
        ("Command", "Denied" | "Not executed" | "Not run") => "Skipped command".to_owned(),
        ("Command", "Outcome unknown") => "Command outcome unknown".to_owned(),
        ("Command", "Stopped at time limit") => "Stopped command".to_owned(),
        ("File change", "Applied") => "Updated".to_owned(),
        ("File change", _) => "Proposed".to_owned(),
        ("Command", _) => "Ran".to_owned(),
        ("Search", _) => "Searched".to_owned(),
        ("Read", _) => "Read".to_owned(),
        _ => clean(&entry.kind),
    }
}

fn operation_header(entry: &crate::domain::services::chat::OperationTranscriptEntry) -> String {
    let elapsed = if entry.elapsed_ms > 0 {
        format!(" · {:.1}s", entry.elapsed_ms as f64 / 1000.0)
    } else {
        String::new()
    };
    format!(
        "  • {} {}{elapsed}",
        operation_verb(entry),
        clean(&entry.target)
    )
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
        write!(out, "  ")?;
        if let Some(color) = marker_color {
            queue!(out, SetForegroundColor(color))?;
        }
        write!(out, "•")?;
        if colour {
            queue!(out, ResetColor)?;
            queue!(out, SetAttribute(Attribute::Bold))?;
        }
        write!(out, " {}", operation_verb(entry))?;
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
            write!(out, " · {:.1}s", entry.elapsed_ms as f64 / 1000.0)?;
            if colour {
                queue!(out, ResetColor)?;
            }
        }
        return Ok(());
    }
    if line.starts_with("    └ ") {
        if let Some(color) = fg(|theme| theme.chrome, Color::Reset) {
            queue!(out, SetForegroundColor(color))?;
        }
        write!(out, "    └ ")?;
        if colour {
            queue!(out, ResetColor)?;
        }
        let outcome = line.strip_prefix("    └ ").unwrap_or(line);
        let matching_entry = state
            .operations
            .iter()
            .rev()
            .find(|entry| operation_outcome(entry) == outcome);
        let color = matching_entry.map(|entry| {
            if outcome.starts_with("No matches") || outcome.starts_with("No lines") {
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
    if line.starts_with("      + ") || line.starts_with("      - ") {
        let added = line.starts_with("      + ");
        if let Some(theme) = theme.filter(|_| colour) {
            queue!(
                out,
                SetBackgroundColor(if added { theme.added } else { theme.removed })
            )?;
            queue!(
                out,
                SetForegroundColor(if added { theme.success } else { theme.failure })
            )?;
        } else if colour {
            queue!(
                out,
                SetForegroundColor(if added { Color::Green } else { Color::Red })
            )?;
        }
        write!(out, "{line}")?;
        if colour {
            queue!(out, ResetColor)?;
        }
        return Ok(());
    }
    if line.starts_with("  • Waiting for approval") || line.starts_with("  ! Notice") {
        let marker = if line.starts_with("  !") { "!" } else { "•" };
        if let Some(color) = fg(|theme| theme.pending, Color::Yellow) {
            queue!(out, SetForegroundColor(color))?;
        }
        write!(out, "  {marker}")?;
        if colour {
            queue!(out, ResetColor)?;
        }
        let remainder = line
            .strip_prefix("  !")
            .or_else(|| line.strip_prefix("  •"))
            .unwrap_or(line);
        write!(out, "{remainder}")?;
        return Ok(());
    }
    if [
        "  • Answering",
        "  • Working",
        "  • Generating response",
        "  • Loading context",
        "  • Reasoning",
        "  • Saving conversation",
        "  • Returning tool result",
        "  • Contacting Cortex",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
    {
        if let Some(color) = fg(|theme| theme.pending, Color::Yellow) {
            queue!(out, SetForegroundColor(color))?;
        }
        write!(out, "  •")?;
        if colour {
            queue!(out, ResetColor)?;
        }
        if colour {
            queue!(out, SetAttribute(Attribute::Bold))?;
        }
        write!(out, "{}", line.strip_prefix("  •").unwrap_or(line))?;
        if colour {
            queue!(out, SetAttribute(Attribute::Reset))?;
        }
        return Ok(());
    }
    if line.starts_with("  • Complete") {
        if let Some(color) = fg(|theme| theme.success, Color::Green) {
            queue!(out, SetForegroundColor(color))?;
        }
        write!(out, "  •")?;
        if colour {
            queue!(out, ResetColor)?;
            queue!(out, SetAttribute(Attribute::Bold))?;
        }
        write!(out, "{}", line.strip_prefix("  •").unwrap_or(line))?;
        if colour {
            queue!(out, SetAttribute(Attribute::Reset))?;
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
    if let Some(label) = line
        .strip_prefix("    [Y] ")
        .or_else(|| line.strip_prefix("    [N] "))
    {
        let key = &line[4..7];
        write!(out, "    ")?;
        if colour {
            queue!(out, SetAttribute(Attribute::Bold))?;
            if let Some(theme) = theme {
                queue!(out, SetBackgroundColor(theme.composer))?;
            }
        }
        write!(out, "{key}")?;
        if colour {
            queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        }
        write!(out, " {label}")?;
        return Ok(());
    }
    if line.trim_start() == "Your choice (Y or N)" {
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

fn activity_rows(text: &str) -> Vec<String> {
    vec![format!("  {}", activity_summary(text))]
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

pub struct Surface {
    columns: usize,
    height: usize,
    line: String,
    panel_rows: u16,
    panel_cursor_row: u16,
    panel_cursor_column: u16,
    panel_line_widths: Vec<usize>,
    panel_composer_start: Option<usize>,
    message_indent: String,
    has_transcript_block: bool,
    message_band: bool,
    colour: bool,
    detail_page: usize,
    awaiting_approval: bool,
    response: Markdown,
    child_response: Markdown,
    committed_operations: Vec<crate::domain::services::chat::OperationTranscriptEntry>,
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
            message_indent: String::new(),
            has_transcript_block: false,
            message_band: false,
            colour,
            detail_page: 0,
            awaiting_approval: false,
            response: Markdown::default(),
            child_response: Markdown::default(),
            committed_operations: Vec::new(),
        }
    }

    /// Forget view-only details from the previous conversation while leaving
    /// already printed scrollback intact.
    pub fn reset_conversation_state(&mut self) {
        self.detail_page = 0;
        self.awaiting_approval = false;
        self.response = Markdown::default();
        self.child_response = Markdown::default();
        self.committed_operations.clear();
    }

    /// Render server-reported statistics in normal scrollback, adapting each
    /// table row and character bar to the current terminal width.
    pub fn stats(&mut self, out: &mut impl Write, lines: &[StatsDisplayLine]) -> io::Result<()> {
        self.flush_responses(out)?;
        self.clear(out)?;
        self.message_indent.clear();
        self.message_band = false;
        if self.colour {
            queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        }
        for line in lines {
            match line {
                StatsDisplayLine::Text(text) => {
                    for part in display_wrap_words(&clean(text), self.columns.saturating_sub(1)) {
                        self.raw_text(out, &format!("\n{part}\n"))?;
                    }
                }
                StatsDisplayLine::Table { headers, rows } => {
                    self.stats_table(out, headers, rows)?;
                }
                StatsDisplayLine::Bar {
                    label,
                    value,
                    current,
                    total,
                    color,
                } => {
                    self.stats_bar(out, label, value, *current, *total, *color)?;
                }
            }
        }
        self.has_transcript_block = true;
        self.raw_text(out, "\n")?;
        out.flush()
    }

    fn stats_table(
        &mut self,
        out: &mut impl Write,
        headers: &[String],
        rows: &[Vec<String>],
    ) -> io::Result<()> {
        if headers.is_empty() {
            return Ok(());
        }
        let headers = headers.iter().map(|value| clean(value)).collect::<Vec<_>>();
        let rows = rows
            .iter()
            .map(|row| row.iter().map(|value| clean(value)).collect::<Vec<_>>())
            .collect::<Vec<_>>();
        let mut widths = headers
            .iter()
            .map(|value| value.width())
            .collect::<Vec<_>>();
        for row in &rows {
            for (index, value) in row.iter().enumerate().take(widths.len()) {
                widths[index] = widths[index].max(value.width());
            }
        }
        let table_width = widths.iter().sum::<usize>() + widths.len().saturating_sub(1) * 2 + 2;
        if table_width <= self.columns.saturating_sub(2) {
            self.raw_text(out, "\n  ")?;
            if self.colour {
                if let Some(theme) = terminal_theme() {
                    queue!(
                        out,
                        SetForegroundColor(theme.command),
                        SetAttribute(Attribute::Bold)
                    )?;
                } else {
                    queue!(
                        out,
                        SetForegroundColor(Color::Magenta),
                        SetAttribute(Attribute::Bold)
                    )?;
                }
            }
            self.raw_text(
                out,
                &headers
                    .iter()
                    .enumerate()
                    .map(|(index, header)| display_pad(header, widths[index]))
                    .collect::<Vec<_>>()
                    .join("  "),
            )?;
            if self.colour {
                queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
            }
            self.raw_text(out, "\n  ")?;
            self.raw_text(
                out,
                &widths
                    .iter()
                    .map(|width| "─".repeat(*width))
                    .collect::<Vec<_>>()
                    .join("  "),
            )?;
            self.raw_text(out, "\n")?;
            for row in &rows {
                self.raw_text(out, "  ")?;
                self.raw_text(
                    out,
                    &row.iter()
                        .enumerate()
                        .take(widths.len())
                        .map(|(index, value)| display_pad(value, widths[index]))
                        .collect::<Vec<_>>()
                        .join("  "),
                )?;
                self.raw_text(out, "\n")?;
            }
        } else {
            for row in &rows {
                if let Some((first_header, first_value)) = headers.first().zip(row.first()) {
                    self.raw_text(out, &format!("\n  {first_header}:\n"))?;
                    for part in display_wrap_words(first_value, self.columns.saturating_sub(6)) {
                        self.raw_text(out, &format!("      {part}\n"))?;
                    }
                }
                for (header, value) in headers.iter().skip(1).zip(row.iter().skip(1)) {
                    self.raw_text(out, &format!("    {header}:\n"))?;
                    for part in display_wrap_words(value, self.columns.saturating_sub(6)) {
                        self.raw_text(out, &format!("      {part}\n"))?;
                    }
                }
            }
        }
        Ok(())
    }

    fn stats_bar(
        &mut self,
        out: &mut impl Write,
        label: &str,
        value: &str,
        current: u64,
        total: u64,
        color: StatsBarColor,
    ) -> io::Result<()> {
        let line_width = self.columns.saturating_sub(1).max(1);
        if self.columns < 32 {
            for part in display_wrap_words(&format!("  {label}:"), line_width) {
                self.raw_text(out, &format!("\n{part}\n"))?;
            }
            for part in display_wrap_words(&format!("    {value}"), line_width) {
                self.raw_text(out, &format!("{part}\n"))?;
            }
        } else {
            let heading = format!("  {label}: {value}");
            for part in display_wrap_words(&heading, line_width) {
                self.raw_text(out, &format!("\n{part}\n"))?;
            }
        }
        self.raw_text(out, "  ")?;
        let width = self.columns.saturating_sub(6).clamp(1, 28);
        let filled = if total == 0 {
            0
        } else {
            ((current.min(total) as f64 / total as f64) * width as f64)
                .round()
                .clamp(0.0, width as f64) as usize
        };
        if self.colour && filled > 0 {
            let theme = terminal_theme();
            let color = match color {
                StatsBarColor::Input => theme.map_or(Color::Cyan, |theme| theme.path),
                StatsBarColor::Output => theme.map_or(Color::Magenta, |theme| theme.command),
                StatsBarColor::Success => theme.map_or(Color::Green, |theme| theme.success),
            };
            queue!(out, SetForegroundColor(color))?;
        }
        self.raw_text(out, &"█".repeat(filled))?;
        if self.colour && filled > 0 {
            queue!(out, ResetColor)?;
        }
        if self.colour && width > filled {
            let empty = terminal_theme().map_or(Color::DarkGrey, |theme| theme.placeholder);
            queue!(out, SetForegroundColor(empty))?;
        }
        self.raw_text(out, &"░".repeat(width - filled))?;
        if self.colour {
            queue!(out, ResetColor)?;
        }
        self.raw_text(out, "\n")?;
        Ok(())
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
        self.flush_responses(out)?;
        self.raw_text(out, text)
    }

    pub fn assistant_text(&mut self, out: &mut impl Write, text: &str) -> io::Result<()> {
        let chunks = self.response.push(text);
        self.response_chunks(out, chunks)
    }

    pub fn child_text(&mut self, out: &mut impl Write, text: &str) -> io::Result<()> {
        let chunks = self.child_response.push(text);
        self.response_chunks(out, chunks)
    }

    fn flush_responses(&mut self, out: &mut impl Write) -> io::Result<()> {
        let chunks = self.response.flush();
        self.response_chunks(out, chunks)?;
        let chunks = self.child_response.flush();
        self.response_chunks(out, chunks)
    }

    fn response_chunks(
        &mut self,
        out: &mut impl Write,
        chunks: Vec<(ResponseStyle, String)>,
    ) -> io::Result<()> {
        for (style, text) in chunks {
            self.clear(out)?;
            if self.colour {
                queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
                match style {
                    ResponseStyle::Heading => queue!(out, SetAttribute(Attribute::Bold))?,
                    ResponseStyle::Code => queue!(
                        out,
                        SetForegroundColor(semantic_color(
                            terminal_theme(),
                            |theme| theme.path,
                            Color::Cyan
                        ))
                    )?,
                    ResponseStyle::Fence => queue!(
                        out,
                        SetForegroundColor(semantic_color(
                            terminal_theme(),
                            |theme| theme.chrome,
                            Color::Reset
                        ))
                    )?,
                    ResponseStyle::Body => {}
                }
            }
            self.raw_text(out, &text)?;
            if self.colour {
                queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
            }
        }
        Ok(())
    }

    pub fn error(&mut self, out: &mut impl Write, message: &str) -> io::Result<()> {
        self.flush_responses(out)?;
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
                    terminal_theme(),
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

    fn raw_text(&mut self, out: &mut impl Write, text: &str) -> io::Result<()> {
        self.clear(out)?;
        for (offset, c) in text.char_indices() {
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
                if self.message_band
                    && let Some((background, foreground)) = user_band_style(true, terminal_theme())
                {
                    if offset + c.len_utf8() == text.len() {
                        write!(out, "\r\n")?;
                        self.line.clear();
                    } else {
                        self.begin_user_band_row(out, background, foreground, true)?;
                        self.line.clone_from(&self.message_indent);
                    }
                } else {
                    write!(out, "\r\n")?;
                    self.line.clear();
                }
                continue;
            }
            if self.line.is_empty() && !self.message_indent.is_empty() {
                write!(out, "{}", self.message_indent)?;
                self.line.clone_from(&self.message_indent);
            }
            let mut next = self.line.clone();
            next.push(c);
            if next.width() >= self.columns {
                if self.message_band
                    && let Some((background, foreground)) = user_band_style(true, terminal_theme())
                {
                    self.begin_user_band_row(out, background, foreground, true)?;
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
        }
        if self.message_band && text.ends_with('\n') {
            self.message_indent.clear();
            queue!(out, ResetColor)?;
            self.message_band = false;
        }
        out.flush()
    }

    pub fn begin_user_turn(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.begin_turn(out, "› You", true, false)
    }

    /// Print the durable start of a real local operation before it runs.
    pub fn operation_start(
        &mut self,
        out: &mut impl Write,
        verb: &str,
        target: &str,
    ) -> io::Result<()> {
        if self.message_band {
            queue!(out, ResetColor)?;
            self.message_band = false;
        }
        self.message_indent.clear();
        self.clear(out)?;
        self.text(
            out,
            if self.has_transcript_block {
                "\n\n  • "
            } else {
                "\n  • "
            },
        )?;
        if self.colour {
            queue!(out, SetAttribute(Attribute::Bold))?;
        }
        self.text(out, verb)?;
        if self.colour {
            queue!(out, SetAttribute(Attribute::Reset))?;
            if let Some(theme) = terminal_theme() {
                queue!(out, SetForegroundColor(theme.path))?;
            } else {
                queue!(out, SetForegroundColor(Color::Cyan))?;
            }
        }
        self.text(out, &format!(" {}", clean(target)))?;
        if self.colour {
            queue!(out, ResetColor)?;
        }
        self.text(out, "\n")?;
        self.has_transcript_block = true;
        out.flush()
    }

    /// Print only the result row for an operation whose header was emitted at start.
    pub fn operation_result(
        &mut self,
        out: &mut impl Write,
        entry: &crate::domain::services::chat::OperationTranscriptEntry,
    ) -> io::Result<()> {
        let outcome = operation_outcome(entry);
        self.text(out, "    └ ")?;
        if self.colour {
            queue!(
                out,
                SetForegroundColor(operation_outcome_color(entry, terminal_theme()))
            )?;
        }
        self.text(out, &outcome)?;
        if self.colour {
            queue!(out, ResetColor)?;
        }
        self.text(out, "\n")?;
        if self.committed_operations.len() == 256 {
            self.committed_operations.remove(0);
        }
        self.committed_operations.push(entry.clone());
        self.has_transcript_block = true;
        out.flush()
    }

    /// Advance the expanded output page. Positive moves toward earlier output.
    pub fn scroll_details(&mut self, pages: isize) {
        if pages > 0 {
            self.detail_page = self.detail_page.saturating_add(pages as usize).min(10_000);
        } else {
            self.detail_page = self.detail_page.saturating_sub(pages.unsigned_abs());
        }
    }

    /// Show the exact validated action proposal; this method has no authority effects.
    pub fn approval(
        &mut self,
        out: &mut impl Write,
        action: &crate::domain::services::chat::PendingOutputAction,
        child: bool,
    ) -> io::Result<()> {
        use crate::domain::models::tools::ToolName;

        if !action.receipt.matches(&action.request) || action.receipt.status != "pending" {
            self.text(out, "\n  • Approval details unavailable\n")?;
            return Ok(());
        }
        if self.message_band {
            queue!(out, ResetColor)?;
            self.message_band = false;
        }
        self.message_indent.clear();
        let question = match action.request.name {
            ToolName::RunCommand => "Run this command?",
            ToolName::ReplaceFileContent => "Apply this file change?",
            _ => "Allow this action?",
        };
        self.text(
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
                SetForegroundColor(terminal_theme().map_or(Color::Yellow, |theme| theme.pending))
            )?;
        }
        if child {
            self.text(out, "Child · ")?;
        }
        self.text(out, question)?;
        if self.colour {
            queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        }
        match action.request.name {
            ToolName::RunCommand => {
                let cwd = action.request.arguments["cwd"].as_str().unwrap_or(".");
                let argv = action.request.arguments["argv"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                self.approval_line(out, 4, &format!("Directory: {}", visible_literal(cwd)))?;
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
                            terminal_theme().map_or(Color::Cyan, |theme| theme.path)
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
            _ => self.text(out, "\n    Unsupported action details")?,
        }
        self.text(out, "\n")?;
        self.awaiting_approval = true;
        self.has_transcript_block = true;
        out.flush()
    }

    /// A view hint only. The controller still owns the actual Y/N decision.
    pub fn set_awaiting_approval(&mut self, pending: bool) {
        self.awaiting_approval = pending;
    }

    fn approval_line(&mut self, out: &mut impl Write, indent: usize, text: &str) -> io::Result<()> {
        self.text(out, "\n")?;
        self.message_indent = " ".repeat(indent.min(self.columns.saturating_sub(2)));
        let result = self.text(out, text);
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
            terminal_theme().map_or(Color::Green, |theme| theme.success)
        } else {
            terminal_theme().map_or(Color::Red, |theme| theme.failure)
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
                            terminal_theme(),
                            |theme| theme.chrome,
                            Color::Reset
                        ))
                    )?;
                }
                self.message_indent = " ".repeat(8.min(self.columns.saturating_sub(2)));
                let result = self.text(out, "  \\n");
                self.message_indent.clear();
                result?;
                if self.colour {
                    queue!(out, ResetColor)?;
                }
            }
        }
        if fragment.is_empty() {
            self.text(out, "\n      (empty fragment)")?;
        }
        Ok(())
    }

    pub fn begin_assistant_turn(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.flush_responses(out)?;
        self.response = Markdown::default();
        self.begin_turn(out, "•", false, false)
    }

    pub fn begin_phone_turn(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.begin_turn(out, "• Phone", false, true)
    }

    pub fn begin_child_turn(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.flush_responses(out)?;
        self.child_response = Markdown::default();
        self.begin_turn(out, "• Child", false, true)
    }

    fn begin_turn(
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
        self.flush_responses(out)?;
        if self.has_transcript_block {
            write!(out, "\r\n\r\n")?;
        } else {
            write!(out, "\r\n")?;
        }
        let theme = if self.colour { terminal_theme() } else { None };
        let user_style = user_band_style(self.colour && user_band, theme);
        if let Some((background, foreground)) = user_style {
            self.begin_user_band_row(out, background, foreground, false)?;
            self.message_band = true;
        } else {
            write!(out, "  ")?;
        }
        if marker.starts_with('›') && self.colour {
            if let Some(theme) = theme {
                queue!(out, SetForegroundColor(theme.prompt))?;
            }
        } else if self.colour && marker.starts_with('•') {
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
        self.message_indent = "    ".to_owned();
        if labelled {
            write!(out, "\r\n    ")?;
            self.line = "    ".to_owned();
        } else {
            write!(out, " ")?;
            self.line = format!("{marker} ");
            self.line.insert_str(0, "  ");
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
        queue!(out, SetBackgroundColor(Color::Reset))?;
        if new_line {
            write!(out, "\r\n")?;
        }
        queue!(out, MoveToColumn(0))?;
        write!(out, "  ")?;
        queue!(out, SetBackgroundColor(background))?;
        if let Some(foreground) = foreground {
            queue!(out, SetForegroundColor(foreground))?;
        }
        write!(out, "{}", " ".repeat(self.columns.saturating_sub(4)))?;
        queue!(
            out,
            MoveToColumn(if new_line { 4 } else { 2 }),
            SetBackgroundColor(background)
        )?;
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
        thinking_visible: bool,
    ) -> io::Result<()> {
        if state.complete || editor.is_some() {
            self.flush_responses(out)?;
        }
        self.clear(out)?;
        let theme = if self.colour { terminal_theme() } else { None };
        let mut lines = activity_lines_scrolled(
            state,
            expanded,
            elapsed,
            self.height,
            self.columns.saturating_sub(1),
            self.detail_page,
            &self.committed_operations,
            thinking_visible,
        );
        let controls = lines
            .last()
            .filter(|line| line.trim_start().starts_with("Ctrl+"))
            .cloned();
        if controls.is_some() {
            lines.pop();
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
            format!(
                "  {} {}  {}",
                if index == selected_visible {
                    '›'
                } else {
                    ' '
                },
                item.command,
                item.description
            )
        }));
        let suggestion_range = suggestion_start..lines.len();
        let footer_start = lines.len();
        if let Some(controls) = controls {
            lines.push(clipped(&controls, self.columns.saturating_sub(1)));
        }
        if self.awaiting_approval {
            if self.height >= 8 {
                lines.push(String::new());
            }
            if self.columns < 24 {
                lines.push("Y yes".into());
                lines.push("N no".into());
            } else if self.height < 12 {
                lines.push("    [Y] Allow once".into());
                lines.push("    [N] Reject".into());
            } else {
                lines.push("    Your choice (Y or N)".into());
                lines.push("    [Y] Yes, allow once".into());
                lines.push("    [N] No, reject".into());
            }
            lines.push(String::new());
        }
        let mut cursor: Option<(u16, u16)> = None;
        let mut composer_band: Option<std::ops::Range<usize>> = None;
        let mut composer_draft: Option<std::ops::Range<usize>> = None;
        let mut composer_start = None;
        if let Some(status) = voice_status {
            lines.push(clipped(
                &format!("  {status}"),
                self.columns.saturating_sub(1),
            ));
        }
        if let Some(editor) = editor {
            self.panel_composer_start = None;
            let tinted = theme.is_some();
            let spacious_empty = editor.text.is_empty() && self.height >= 18 && tinted;
            if tinted {
                let start = lines.len();
                composer_start = Some(start);
                if spacious_empty {
                    lines.push("  ".to_owned());
                }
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
                let draft_start = lines.len();
                lines.extend(draft_lines.iter().map(|line| format!("  {line}")));
                composer_draft = Some(draft_start..lines.len());
                if spacious_empty {
                    lines.push("  ".to_owned());
                }
                composer_band = Some(start..lines.len());
                cursor = Some((column, row + start as u16 + u16::from(spacious_empty)));
            } else {
                composer_start = Some(lines.len());
                let rule_width = self.columns.saturating_sub(4).max(1);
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
                let draft_start = lines.len();
                lines.extend(draft_lines.iter().map(|line| format!("  {line}")));
                composer_draft = Some(draft_start..lines.len());
                cursor = Some((column, row + draft_start as u16));
                lines.push(format!("  {}", "─".repeat(rule_width)));
            }
            let hint = if suggestion_count > 0 {
                if self.columns >= 64 {
                    "    ↑↓ choose · Enter run · Tab complete · Esc close"
                } else if self.columns >= 36 {
                    "    ↑↓ run · Tab complete · Esc close"
                } else {
                    "    ↑↓ run · Tab · Esc"
                }
            } else if editor.text.contains('\n') || self.columns < 64 || cfg!(target_os = "android")
            {
                "    Enter send   Ctrl+J newline"
            } else {
                "    Enter send   Ctrl+J newline   Hold Space dictate"
            };
            lines.push(clipped(hint, self.columns.saturating_sub(1)));
        }
        let cursor_logical_row = cursor.map(|(_, row)| usize::from(row));
        let mut physical_widths = Vec::new();
        let mut rendered_rows = Vec::with_capacity(lines.len());
        let mut physical = Vec::new();
        for (index, line) in lines.iter().enumerate() {
            let banded = composer_band
                .as_ref()
                .is_some_and(|range| range.contains(&index))
                && theme.is_some();
            let chunks = if banded {
                vec![line.clone()]
            } else {
                let chunks = wrapped_indented(line, self.columns.saturating_sub(1));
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
        let physical_composer_start = composer_start
            .and_then(|start| keep.iter().position(|index| physical[*index].2 >= start));
        for index in &keep {
            let (chunk, banded, _) = &physical[*index];
            let logical = physical[*index].2;
            if suggestion_range.contains(&logical) {
                self.paint_command_suggestion(
                    out,
                    chunk,
                    theme,
                    logical - suggestion_start == selected_visible,
                )?;
                physical_widths.push(chunk.width());
            } else if *banded {
                self.paint_composer_line(out, chunk, theme, command_token)?;
                physical_widths.push(self.columns.saturating_sub(1));
            } else if composer_draft
                .as_ref()
                .is_some_and(|range| range.contains(&logical))
                && command_token.is_some()
            {
                self.paint_composer_line(out, chunk, None, command_token)?;
                physical_widths.push(chunk.width());
            } else {
                write!(out, "\r\n")?;
                render_activity_line(out, chunk, state, theme, self.colour)?;
                physical_widths.push(chunk.width());
            }
        }
        let cursor_physical_row =
            cursor_physical_row.and_then(|row| keep.iter().position(|index| *index == row));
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
        self.panel_composer_start = physical_composer_start;
        if cursor.is_none() {
            self.panel_cursor_row = self.panel_rows.saturating_sub(1);
            self.panel_cursor_column = 0;
        }
        self.panel_line_widths = physical_widths;
        out.flush()
    }

    fn paint_composer_line(
        &self,
        out: &mut impl Write,
        line: &str,
        theme: Option<ThemeColors>,
        command_token: Option<&str>,
    ) -> io::Result<()> {
        let width = self.columns.saturating_sub(5);
        let body = line.strip_prefix("  ").unwrap_or(line);
        let body = clipped(body, width);
        write!(out, "\r\n  ")?;
        if let Some(theme) = theme {
            queue!(out, SetBackgroundColor(theme.composer))?;
        }
        if body == "› Message Cortex" {
            if let Some(theme) = theme.filter(|_| self.colour) {
                queue!(out, SetForegroundColor(theme.prompt))?;
            }
            write!(out, "› ")?;
            if let Some(theme) = theme.filter(|_| self.colour) {
                queue!(out, SetForegroundColor(theme.placeholder))?;
            }
            write!(out, "Message Cortex")?;
        } else if let Some(draft) = body.strip_prefix("› ") {
            if let Some(theme) = theme.filter(|_| self.colour) {
                queue!(out, SetForegroundColor(theme.prompt))?;
            }
            write!(out, "› ")?;
            if let Some(token) = command_token.filter(|token| {
                draft.strip_prefix(token).is_some_and(|rest| {
                    rest.is_empty() || rest.chars().next().is_some_and(char::is_whitespace)
                })
            }) {
                if self.colour {
                    queue!(
                        out,
                        SetForegroundColor(theme.map_or(Color::Magenta, |theme| theme.command))
                    )?;
                }
                write!(out, "{token}")?;
                if self.colour {
                    queue!(out, SetForegroundColor(Color::Reset))?;
                }
                write!(out, "{}", &draft[token.len()..])?;
            } else {
                if self.colour {
                    queue!(out, SetForegroundColor(Color::Reset))?;
                }
                write!(out, "{draft}")?;
            }
        } else {
            if self.colour {
                queue!(out, SetForegroundColor(Color::Reset))?;
            }
            write!(out, "{body}")?;
        }
        let remaining = width.saturating_sub(body.width());
        if theme.is_some() {
            write!(out, "{}", " ".repeat(remaining))?;
            queue!(out, ResetColor)?;
            write!(out, "  ")?;
        } else if self.colour {
            queue!(out, ResetColor)?;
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
            let color = if selected {
                theme.map_or(Color::Magenta, |theme| theme.command)
            } else {
                semantic_color(theme, |theme| theme.chrome, Color::DarkGrey)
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
        let mut surface = Surface::new(24, 5, false);
        let mut output = Vec::new();
        surface.stats(&mut output, &lines).unwrap();
        let rendered = String::from_utf8(output).unwrap();
        assert!(!rendered.contains('\u{1b}'));
        assert!(rendered.contains("  Mode  入力"));
        assert!(rendered.contains("  web"));
        assert!(rendered.contains("Input share:"));
        assert!(rendered.contains("12 / 20"));
        assert!(!rendered.contains("Inpu\nt"));
        assert!(!rendered.contains("12 /\n20"));
        assert!(rendered.contains("123456789 tokens"));
        assert!(
            rendered
                .lines()
                .all(|line| UnicodeWidthStr::width(line) <= 24)
        );
    }

    #[test]
    fn command_accent_requires_a_registered_exact_token_and_respects_no_color() {
        let colored = Surface::new(42, 8, true);
        let theme = terminal_theme();
        let mut valid = Vec::new();
        colored
            .paint_composer_line(&mut valid, "› /status now", theme, Some("/status"))
            .unwrap();
        let mut unknown = Vec::new();
        colored
            .paint_composer_line(&mut unknown, "› /statusx", theme, Some("/status"))
            .unwrap();
        assert_ne!(valid, unknown);

        let plain = Surface::new(42, 8, false);
        let mut no_color = Vec::new();
        plain
            .paint_composer_line(&mut no_color, "› /status now", theme, Some("/status"))
            .unwrap();
        let plain_output = String::from_utf8_lossy(&no_color);
        assert!(!plain_output.contains("38;"));
        assert!(plain_output.contains("/status now"));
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
        assert!(text.contains("## Result"));
        assert!(text.contains("```rust"));
        assert!(text.contains("let x = 1;"));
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
            assert!(rendered.contains("[Y]") || rendered.contains("Y yes"));
            assert!(rendered.contains("[N]") || rendered.contains("N no"));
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
            }],
            ..Default::default()
        };
        let collapsed = activity_lines(&state, false, Some(Duration::from_secs(2)), 24).join("\n");
        assert!(collapsed.contains("• Read example.txt · 1.2s"));
        assert!(collapsed.contains("└ 2 lines"));
        assert!(!collapsed.contains("2: second line"));
        let expanded = activity_lines(&state, true, Some(Duration::from_secs(2)), 24).join("\n");
        assert!(expanded.contains("• Read example.txt · 1.2s"));
        assert!(expanded.contains("└ 2 lines"));
        assert!(expanded.contains("1: first line"));
        assert!(expanded.contains("2: second line"));
        assert!(!expanded.contains("1: 1: first line"));
    }

    #[test]
    fn explicit_turn_markers_keep_user_text_literal_and_stream_chunking_stable() {
        let mut user = Surface::new(42, 16, false);
        let mut user_output = Vec::new();
        user.begin_user_turn(&mut user_output).unwrap();
        user.text(&mut user_output, "\nCortex\n is literal user content\n")
            .unwrap();
        let user_output = String::from_utf8(user_output).unwrap();
        assert!(user_output.contains("› You"));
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
                .find("› You What changed?")
                .unwrap_or_else(|| panic!("{width}x{height}: {rendered:?}"));
            let answer = rendered
                .find("• The file was")
                .unwrap_or_else(|| panic!("{width}x{height}: {rendered:?}"));
            assert!(user < answer, "{width}x{height}: {rendered:?}");
            assert!(rendered[user..answer].contains("\r\n\r\n"));
            assert!(!rendered[answer..].contains("› You"));
        }
    }

    #[test]
    fn user_band_fallback_is_contrasting_and_no_color_stays_plain() {
        let (background, foreground) = user_band_style(true, None).unwrap();
        assert_eq!(
            background,
            Color::Rgb {
                r: 54,
                g: 54,
                b: 64
            }
        );
        assert_eq!(foreground, Some(Color::White));
        assert_eq!(user_band_style(false, None), None);

        let mut no_color = Surface::new(24, 5, false);
        let mut output = Vec::new();
        no_color.begin_user_turn(&mut output).unwrap();
        no_color.text(&mut output, "Question\n").unwrap();
        no_color.begin_assistant_turn(&mut output).unwrap();
        no_color.assistant_text(&mut output, "Answer\n").unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("› You Question"));
        assert!(output.contains("• Answer"));
        assert!(!output.contains('\u{1b}'));
    }

    #[test]
    fn operation_start_tracks_wrapped_target_and_result_has_no_duplicate_header() {
        let mut surface = Surface::new(24, 8, false);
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
                },
            )
            .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert_eq!(output.matches("• Read").count(), 1);
        assert!(output.replace("\r\n", "").contains(target));
        assert!(output.contains("└ 2 lines"));
        assert!(surface.line.is_empty());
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
        assert!(output.contains("Your choice (Y or N)"));
        assert!(output.contains("[Y] Yes, allow once"));
        assert!(output.contains("[N] No, reject"));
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
            .skip(2)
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
        };
        let state = ChatState {
            operations: vec![entry.clone()],
            ..Default::default()
        };
        let line = format!("    └ {}", operation_outcome(&entry));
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
        };
        let state = ChatState {
            operations: vec![entry.clone()],
            activity: vec!["accept: started".into(), "answer: started".into()],
            ..Default::default()
        };
        let collapsed = activity_lines_scrolled(
            &state,
            false,
            Some(Duration::from_secs(1)),
            24,
            80,
            0,
            std::slice::from_ref(&entry),
            true,
        )
        .join("\n");
        assert!(!collapsed.contains("Read src/main.rs"));
        assert!(!collapsed.contains("Accepted"));
        assert!(!collapsed.contains("answer"));
        let expanded = activity_lines_scrolled(
            &state,
            true,
            Some(Duration::from_secs(1)),
            24,
            80,
            0,
            std::slice::from_ref(&entry),
            true,
        )
        .join("\n");
        assert!(!expanded.contains("• Read src/main.rs"));
        assert!(!expanded.contains("└ 1 line"));
        assert!(expanded.contains("Output · src/main.rs"));
        assert!(expanded.contains("1: actual line"));
        assert!(!expanded.contains("Accepted"));
    }

    #[test]
    fn model_thinking_uses_a_separate_muted_panel_and_can_be_hidden() {
        let state = ChatState {
            answer: "final answer".into(),
            thinking: "actual server reasoning delta".into(),
            ..Default::default()
        };
        let visible = activity_lines_scrolled(&state, false, None, 24, 80, 0, &[], true).join("\n");
        let hidden = activity_lines_scrolled(&state, false, None, 24, 80, 0, &[], false).join("\n");
        assert!(visible.contains("Thinking  actual server reasoning delta"));
        assert!(visible.contains("Ctrl+T hide thinking"));
        assert!(!hidden.contains("actual server reasoning delta"));
        assert!(hidden.contains("Ctrl+T show thinking"));
        assert!(!visible.contains("final answer"));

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
        };
        let state = ChatState {
            operations: vec![entry],
            ..Default::default()
        };
        let older_page =
            activity_lines_scrolled(&state, true, None, 12, 36, 1, &[], true).join("\n");
        assert!(older_page.contains("• Read src/main.rs"));
        assert!(older_page.contains("└ 8 lines"));
        assert!(older_page.contains("Output lines"));
        assert!(older_page.contains("PageUp"));
        assert!(older_page.contains("PageDown"));
        assert!(!older_page.contains("8: line 8"));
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
        assert!(!current.contains("3/10"));
        state.task = Some("Generating response");
        let history = activity_lines(&state, true, Some(Duration::from_secs(2)), 24).join("\n");
        assert!(history.contains("Attachment example.txt · pages 3/10"));
    }

    #[test]
    fn native_notice_is_default_but_raw_backend_activity_is_details_only() {
        let state = ChatState {
            notices: vec!["1201 · Context was shortened".into()],
            activity: vec!["answer (provider.reasoning) thinking hard".into()],
            ..Default::default()
        };
        let collapsed = activity_lines(&state, false, None, 24).join("\n");
        assert!(collapsed.contains("Notice 1201 · Context was shortened"));
        assert!(!collapsed.contains("provider.reasoning"));
        let expanded = activity_lines(&state, true, None, 24).join("\n");
        assert!(expanded.contains("provider.reasoning"));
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
        };
        let state = ChatState {
            pending_action: Some(action),
            stage: "gather".into(),
            ..Default::default()
        };
        let pending =
            activity_lines(&state, false, Some(Duration::from_millis(350)), 24).join("\n");
        assert!(pending.contains("Waiting for approval · Run"));
        assert!(pending.contains("python3"));
        assert!(!pending.contains("Working"));

        let failed = crate::domain::services::chat::OperationTranscriptEntry {
            kind: "Read".into(),
            target: "missing.txt".into(),
            status: "Failed".into(),
            elapsed_ms: 10,
            output: "File not found".into(),
        };
        assert_eq!(operation_outcome(&failed), "Failed · File not found");
        assert_eq!(operation_outcome_color(&failed, None), Color::Red);
    }
}
