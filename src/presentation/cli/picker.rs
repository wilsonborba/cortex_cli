//! Unified inline transient picker for /resume, /model, /settings, permissions, and /rc.
//! Preserves native terminal scrollback when height >= 12; falls back to alternate screen only
//! on ultra-short terminals (< 12 rows).

use crate::core::terminal_text::clean;
use chrono::Datelike;
use crossterm::{
    cursor::{MoveTo, MoveToColumn, MoveUp},
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute, queue,
    style::{Attribute, Color, ResetColor, SetAttribute, SetForegroundColor},
    terminal::{Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::io::{self, Write};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerItem<T> {
    pub title: String,
    pub right_label: String,
    pub preview: String,
    pub search_text: String,
    pub section: Option<String>,
    pub active: bool,
    pub value: T,
}

pub struct PickerConfig<T> {
    pub title: String,
    pub count_label: Option<String>,
    pub searchable: bool,
    pub pinned_first: Option<PickerItem<T>>,
    pub empty_message: String,
    pub hint_wide: String,
    pub hint_narrow: String,
    pub colour: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerOutcome<T> {
    Selected(T),
    Secondary(T, char),
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerLine {
    pub text: String,
    pub kind: PickerLineKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerLineKind {
    Header,
    Rule,
    Search,
    Section,
    Pinned { selected: bool },
    Item { selected: bool, active: bool },
    Preview,
    Hint,
}

pub fn format_relative_timestamp(
    raw: &str,
    now: chrono::DateTime<chrono::Local>,
    narrow: bool,
) -> String {
    let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(raw) else {
        return "Date unavailable".to_owned();
    };
    let dt = parsed.with_timezone(&chrono::Local);
    let today = now.date_naive();
    let date = dt.date_naive();
    if date == today {
        if narrow {
            dt.format("Today %H:%M").to_string()
        } else {
            dt.format("Today, %H:%M").to_string()
        }
    } else if today.pred_opt() == Some(date) {
        if narrow {
            "Yesterday".to_owned()
        } else {
            dt.format("Yesterday, %H:%M").to_string()
        }
    } else if dt.year() == now.year() {
        if narrow {
            dt.format("%b %-d").to_string()
        } else {
            dt.format("%b %-d, %H:%M").to_string()
        }
    } else {
        dt.format("%b %-d, %Y").to_string()
    }
}

pub fn filter_indices<T>(items: &[PickerItem<T>], query: &str) -> Vec<usize> {
    let trimmed = query.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return (0..items.len()).collect();
    }
    let mut ranked = items
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            let hay = format!("{} {}", item.title, item.search_text).to_ascii_lowercase();
            let pos = hay.find(&trimmed)?;
            let word_start = pos == 0 || !hay.as_bytes()[pos - 1].is_ascii_alphanumeric();
            let title_match = item.title.to_ascii_lowercase().contains(&trimmed);
            let score = (usize::from(!title_match), usize::from(!word_start), pos, idx);
            Some((score, idx))
        })
        .collect::<Vec<_>>();
    ranked.sort_by_key(|(score, _)| *score);
    ranked.into_iter().map(|(_, idx)| idx).collect()
}

pub struct PickerState<T> {
    pub config: PickerConfig<T>,
    pub items: Vec<PickerItem<T>>,
    pub query: String,
    pub selected: usize,
    pub scroll_offset: usize,
    pub navigated: bool,
    pub secondary_keys: Vec<char>,
}

impl<T: Clone> PickerState<T> {
    pub fn new(config: PickerConfig<T>, items: Vec<PickerItem<T>>) -> Self {
        Self {
            config,
            items,
            query: String::new(),
            selected: 0,
            scroll_offset: 0,
            navigated: false,
            secondary_keys: Vec::new(),
        }
    }

    pub fn filtered_indices(&self) -> Vec<usize> {
        filter_indices(&self.items, &self.query)
    }

    pub fn total_rows(&self, filtered: &[usize]) -> usize {
        filtered.len() + usize::from(self.config.pinned_first.is_some())
    }

    fn visible_window(width: u16, height: u16) -> usize {
        if width < 64 {
            usize::from(height).saturating_sub(7).clamp(3, 6)
        } else if width < 100 {
            usize::from(height).saturating_sub(8).clamp(5, 10)
        } else {
            usize::from(height).saturating_sub(9).clamp(5, 12)
        }
    }

    pub fn render_lines(&mut self, width: u16, height: u16) -> Vec<PickerLine> {
        let cols = usize::from(width.max(20));
        let margin = if cols >= 24 { "  " } else { "" };
        let content_width = if cols >= 24 {
            cols.saturating_sub(margin.len() + 2).min(144).max(16)
        } else {
            cols.saturating_sub(margin.len() + 2).max(16)
        };
        let narrow = cols < 64;
        let filtered = self.filtered_indices();
        let total = self.total_rows(&filtered);
        if total == 0 {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(total - 1);
        }

        let visible_rows = Self::visible_window(width, height);
        let list_selected = if self.config.pinned_first.is_some() {
            self.selected.saturating_sub(1)
        } else {
            self.selected
        };
        if filtered.is_empty() {
            self.scroll_offset = 0;
        } else {
            if list_selected < self.scroll_offset {
                self.scroll_offset = list_selected;
            } else if list_selected >= self.scroll_offset + visible_rows {
                self.scroll_offset = list_selected + 1 - visible_rows;
            }
            self.scroll_offset = self
                .scroll_offset
                .min(filtered.len().saturating_sub(visible_rows));
        }

        let mut lines = Vec::new();
        // Header
        let title_clean = clean(&self.config.title);
        let range_suffix = if filtered.len() > visible_rows {
            let start_n = self.scroll_offset + 1;
            let end_n = (self.scroll_offset + visible_rows).min(filtered.len());
            format!("{start_n}-{end_n} of {}", filtered.len())
        } else {
            self.config.count_label.clone().unwrap_or_default()
        };
        let header_line = if !range_suffix.is_empty() && !narrow {
            let left = clip(&title_clean, content_width.saturating_sub(range_suffix.width() + 2));
            let gap = content_width.saturating_sub(left.width() + range_suffix.width());
            format!("{margin}{left}{}{range_suffix}", " ".repeat(gap))
        } else if !range_suffix.is_empty() {
            format!(
                "{margin}{}",
                clip(&format!("{title_clean} ({range_suffix})"), content_width)
            )
        } else {
            format!("{margin}{}", clip(&title_clean, content_width))
        };
        lines.push(PickerLine {
            text: header_line,
            kind: PickerLineKind::Header,
        });
        lines.push(PickerLine {
            text: format!("{margin}{}", "─".repeat(content_width)),
            kind: PickerLineKind::Rule,
        });

        if self.config.searchable {
            let search_text = if self.query.is_empty() {
                "Search: _".to_owned()
            } else {
                format!("Search: {}_", clean(&self.query))
            };
            lines.push(PickerLine {
                text: format!("{margin}{}", clip(&search_text, content_width)),
                kind: PickerLineKind::Search,
            });
        }

        if let Some(pinned) = &self.config.pinned_first {
            let is_sel = self.selected == 0;
            let marker = if is_sel { "›" } else { "+" };
            let text = format!("{margin}{marker}  {}", clean(&pinned.title));
            lines.push(PickerLine {
                text: clip(&text, margin.len() + content_width),
                kind: PickerLineKind::Pinned { selected: is_sel },
            });
        }

        let pin_offset = usize::from(self.config.pinned_first.is_some());
        let mut last_section: Option<&str> = None;
        for (idx, item_idx) in filtered
            .iter()
            .enumerate()
            .skip(self.scroll_offset)
            .take(visible_rows)
        {
            let item = &self.items[*item_idx];
            if let Some(section) = item.section.as_deref()
                && last_section != Some(section)
            {
                last_section = Some(section);
                lines.push(PickerLine {
                    text: format!("{margin}{}", clip(&clean(section), content_width)),
                    kind: PickerLineKind::Section,
                });
            }
            let row_idx = idx + pin_offset;
            let is_sel = self.selected == row_idx;
            let marker = if is_sel { '›' } else { ' ' };
            let active_mark = if item.active { " ✓" } else { "" };
            let right = clean(&item.right_label);
            let row_text = if narrow || right.is_empty() {
                let prefix = format!("{margin}{marker} ");
                let avail = (margin.len() + content_width).saturating_sub(prefix.len() + active_mark.len());
                format!("{prefix}{}{active_mark}", clip(&clean(&item.title), avail))
            } else {
                let right_clipped = clip(&right, 18);
                let prefix = format!("{margin}{marker}  ");
                let title_avail = content_width
                    .saturating_sub(3 + active_mark.width() + right_clipped.width() + 2);
                let title = clip(&clean(&item.title), title_avail);
                let used = 3 + title.width() + active_mark.width();
                let pad = content_width.saturating_sub(used + right_clipped.width());
                format!("{prefix}{title}{active_mark}{}{right_clipped}", " ".repeat(pad))
            };
            lines.push(PickerLine {
                text: row_text,
                kind: PickerLineKind::Item {
                    selected: is_sel,
                    active: item.active,
                },
            });
        }

        if filtered.is_empty() && self.config.pinned_first.is_none() {
            lines.push(PickerLine {
                text: format!("{margin}{}", clip(&self.config.empty_message, content_width)),
                kind: PickerLineKind::Preview,
            });
        } else if filtered.is_empty() && !self.query.is_empty() {
            lines.push(PickerLine {
                text: format!("{margin}   {}", clip(&self.config.empty_message, content_width.saturating_sub(3))),
                kind: PickerLineKind::Preview,
            });
        }

        // Selected item secondary preview / metadata footer
        let selected_item = if self.config.pinned_first.is_some() && self.selected == 0 {
            self.config.pinned_first.as_ref()
        } else {
            filtered
                .get(self.selected.saturating_sub(pin_offset))
                .map(|i| &self.items[*i])
        };
        if let Some(sel) = selected_item {
            let preview_text = if narrow {
                if !sel.preview.is_empty() {
                    sel.preview.clone()
                } else if !sel.right_label.is_empty() {
                    sel.right_label.clone()
                } else {
                    String::new()
                }
            } else {
                sel.preview.clone()
            };
            if !preview_text.is_empty() {
                lines.push(PickerLine {
                    text: format!("{margin}   {}", clip(&clean(&preview_text), content_width.saturating_sub(3))),
                    kind: PickerLineKind::Preview,
                });
            }
        }

        lines.push(PickerLine {
            text: format!("{margin}{}", "─".repeat(content_width)),
            kind: PickerLineKind::Rule,
        });
        let hint = if narrow {
            &self.config.hint_narrow
        } else {
            &self.config.hint_wide
        };
        lines.push(PickerLine {
            text: format!("{margin}{}", clip(hint, content_width)),
            kind: PickerLineKind::Hint,
        });
        lines
    }

    pub fn handle_key(&mut self, key: KeyEvent, page_step: usize) -> Option<PickerOutcome<T>> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') => return Some(PickerOutcome::Cancelled),
                KeyCode::Char('p') => {
                    let total = self.total_rows(&self.filtered_indices());
                    if total > 0 {
                        self.selected = self.selected.checked_sub(1).unwrap_or(total - 1);
                        self.navigated = true;
                    }
                }
                KeyCode::Char('n') => {
                    let total = self.total_rows(&self.filtered_indices());
                    if total > 0 {
                        self.selected = (self.selected + 1) % total;
                        self.navigated = true;
                    }
                }
                _ => {}
            }
            return None;
        }
        if key.modifiers.contains(KeyModifiers::ALT) {
            return None;
        }
        let filtered = self.filtered_indices();
        let total = self.total_rows(&filtered);
        let pin_offset = usize::from(self.config.pinned_first.is_some());

        match key.code {
            KeyCode::Esc => return Some(PickerOutcome::Cancelled),
            KeyCode::Home => {
                self.selected = 0;
                self.navigated = true;
            }
            KeyCode::End => {
                self.selected = total.saturating_sub(1);
                self.navigated = true;
            }
            KeyCode::PageUp => {
                self.selected = self.selected.saturating_sub(page_step.max(1));
                self.navigated = true;
            }
            KeyCode::PageDown => {
                self.selected = (self.selected + page_step.max(1)).min(total.saturating_sub(1));
                self.navigated = true;
            }
            KeyCode::Up => {
                if total > 0 {
                    self.selected = self.selected.checked_sub(1).unwrap_or(total - 1);
                    self.navigated = true;
                }
            }
            KeyCode::Down => {
                if total > 0 {
                    self.selected = (self.selected + 1) % total;
                    self.navigated = true;
                }
            }
            KeyCode::Enter => {
                if !self.navigated
                    && self.config.pinned_first.is_some()
                    && self.selected == 0
                    && !self.query.is_empty()
                    && self.query != "0"
                {
                    return None;
                }
                if self.config.pinned_first.is_some() && self.selected == 0 {
                    return Some(PickerOutcome::Selected(
                        self.config.pinned_first.as_ref().unwrap().value.clone(),
                    ));
                }
                let item = filtered
                    .get(self.selected.saturating_sub(pin_offset))
                    .map(|idx| self.items[*idx].value.clone())?;
                return Some(PickerOutcome::Selected(item));
            }
            KeyCode::Backspace if self.config.searchable => {
                self.query.pop();
                self.navigated = false;
                self.update_selection_after_query();
            }
            KeyCode::Char(c)
                if !self.config.searchable && self.secondary_keys.contains(&c.to_ascii_lowercase()) =>
            {
                let item = if self.config.pinned_first.is_some() && self.selected == 0 {
                    self.config.pinned_first.as_ref().map(|p| p.value.clone())
                } else {
                    filtered
                        .get(self.selected.saturating_sub(pin_offset))
                        .map(|idx| self.items[*idx].value.clone())
                };
                if let Some(val) = item {
                    return Some(PickerOutcome::Secondary(val, c.to_ascii_lowercase()));
                }
            }
            KeyCode::Char(c) if self.config.searchable && !c.is_control() => {
                if self.query.len() < 200 {
                    self.query.push(c);
                    self.navigated = false;
                    self.update_selection_after_query();
                }
            }
            _ => {}
        }
        None
    }

    fn update_selection_after_query(&mut self) {
        let filtered = self.filtered_indices();
        let pin_offset = usize::from(self.config.pinned_first.is_some());
        let trimmed = self.query.trim();
        if trimmed.is_empty() {
            self.selected = 0;
        } else if trimmed.bytes().all(|b| b.is_ascii_digit()) {
            let num = trimmed.parse::<usize>().ok();
            if self.config.pinned_first.is_some() {
                self.selected = num.filter(|n| *n <= filtered.len()).unwrap_or(0);
            } else {
                self.selected = num
                    .and_then(|n| n.checked_sub(1))
                    .filter(|n| *n < filtered.len())
                    .unwrap_or(0);
            }
        } else if !filtered.is_empty() {
            self.selected = pin_offset;
        } else {
            self.selected = 0;
        }
    }
}

#[derive(Default)]
pub struct InlinePickerRenderer {
    rendered_rows: u16,
    last_lines: Vec<String>,
    last_geometry: (u16, u16),
    use_alt_screen: bool,
}

impl InlinePickerRenderer {
    pub fn paint(
        &mut self,
        out: &mut impl Write,
        lines: &[PickerLine],
        width: u16,
        height: u16,
        colour: bool,
    ) -> io::Result<()> {
        let max_rows = usize::from(height.saturating_sub(1)).max(1);
        let shown: Vec<&PickerLine> = lines.iter().take(max_rows).collect();
        let plain: Vec<String> = shown.iter().map(|l| l.text.clone()).collect();
        if self.last_geometry == (width, height) && self.last_lines == plain {
            return Ok(());
        }
        let mut frame = Vec::new();
        if self.use_alt_screen {
            queue!(frame, Clear(ClearType::All), MoveTo(0, 0))?;
            for (idx, line) in shown.iter().enumerate() {
                if idx > 0 {
                    write!(frame, "\r\n")?;
                }
                write_picker_line(&mut frame, line, colour)?;
            }
        } else {
            if self.rendered_rows > 0 {
                queue!(
                    frame,
                    MoveUp(self.rendered_rows),
                    MoveToColumn(0),
                    Clear(ClearType::FromCursorDown)
                )?;
            }
            for line in &shown {
                write!(frame, "\r\n")?;
                write_picker_line(&mut frame, line, colour)?;
            }
        }
        out.write_all(b"\x1b[?2026h")?;
        out.write_all(&frame)?;
        out.write_all(b"\x1b[?2026l")?;
        out.flush()?;
        self.rendered_rows = shown.len() as u16;
        self.last_lines = plain;
        self.last_geometry = (width, height);
        Ok(())
    }

    pub fn clear(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.use_alt_screen {
            execute!(out, LeaveAlternateScreen)?;
            self.use_alt_screen = false;
            self.rendered_rows = 0;
            self.last_lines.clear();
            return Ok(());
        }
        if self.rendered_rows > 0 {
            queue!(
                out,
                MoveUp(self.rendered_rows),
                MoveToColumn(0),
                Clear(ClearType::FromCursorDown)
            )?;
            out.flush()?;
            self.rendered_rows = 0;
            self.last_lines.clear();
        }
        Ok(())
    }
}

fn write_picker_line(out: &mut impl Write, line: &PickerLine, colour: bool) -> io::Result<()> {
    if !colour {
        return write!(out, "{}", line.text);
    }
    match line.kind {
        PickerLineKind::Header => {
            queue!(out, SetAttribute(Attribute::Bold), SetForegroundColor(Color::Cyan))?;
            write!(out, "{}", line.text)?;
            queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        }
        PickerLineKind::Rule | PickerLineKind::Hint => {
            queue!(out, SetAttribute(Attribute::Dim))?;
            write!(out, "{}", line.text)?;
            queue!(out, SetAttribute(Attribute::Reset))?;
        }
        PickerLineKind::Search => {
            queue!(out, SetForegroundColor(Color::Magenta))?;
            write!(out, "{}", line.text)?;
            queue!(out, ResetColor)?;
        }
        PickerLineKind::Section => {
            queue!(out, SetAttribute(Attribute::Bold), SetForegroundColor(Color::Blue))?;
            write!(out, "{}", line.text)?;
            queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        }
        PickerLineKind::Pinned { selected } => {
            if selected {
                queue!(out, SetAttribute(Attribute::Bold), SetForegroundColor(Color::Cyan))?;
            } else {
                queue!(out, SetForegroundColor(Color::Green))?;
            }
            write!(out, "{}", line.text)?;
            queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        }
        PickerLineKind::Item { selected, active } => {
            if selected {
                queue!(out, SetAttribute(Attribute::Bold), SetForegroundColor(Color::Cyan))?;
            } else if active {
                queue!(out, SetForegroundColor(Color::Green))?;
            }
            write!(out, "{}", line.text)?;
            queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        }
        PickerLineKind::Preview => {
            queue!(out, SetAttribute(Attribute::Dim))?;
            write!(out, "{}", line.text)?;
            queue!(out, SetAttribute(Attribute::Reset))?;
        }
    }
    Ok(())
}

pub fn run_inline_picker<T: Clone>(
    out: &mut impl Write,
    mut state: PickerState<T>,
) -> io::Result<PickerOutcome<T>> {
    let (_, initial_h) = crossterm::terminal::size().unwrap_or((80, 24));
    let mut renderer = InlinePickerRenderer::default();
    if initial_h < 12 {
        execute!(out, EnterAlternateScreen, Clear(ClearType::All), MoveTo(0, 0))?;
        renderer.use_alt_screen = true;
    }
    let result = (|| {
        loop {
            let (width, height) = crossterm::terminal::size().unwrap_or((80, 24));
            let lines = state.render_lines(width, height);
            renderer.paint(out, &lines, width, height, state.config.colour)?;
            let page_step = PickerState::<T>::visible_window(width, height);
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if let Some(outcome) = state.handle_key(key, page_step) {
                return Ok(outcome);
            }
        }
    })();
    let cleared = renderer.clear(out);
    match result {
        Ok(outcome) => {
            cleared?;
            Ok(outcome)
        }
        Err(err) => {
            let _ = cleared;
            Err(err)
        }
    }
}

fn clip(text: &str, max_cells: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    if text.width() <= max_cells {
        return text.to_owned();
    }
    if max_cells == 0 {
        return String::new();
    }
    let target = max_cells.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > target {
            break;
        }
        used += w;
        out.push(ch);
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_items() -> Vec<PickerItem<String>> {
        vec![
            PickerItem {
                title: "hello".into(),
                right_label: "Dec 5, 2026".into(),
                preview: "bonsai25-uncensored · 4 turns".into(),
                search_text: "s1 hello".into(),
                section: None,
                active: false,
                value: "s1".into(),
            },
            PickerItem {
                title: "Inspect /tmp storage usage".into(),
                right_label: "Today, 14:22".into(),
                preview: "gpt-4.1-mini · 2 turns".into(),
                search_text: "s2 inspect tmp".into(),
                section: None,
                active: false,
                value: "s2".into(),
            },
        ]
    }

    #[test]
    fn inline_picker_uses_no_alt_screen_at_standard_and_narrow_sizes() {
        let config = PickerConfig {
            title: "Resume a conversation".into(),
            count_label: Some("2 conversations".into()),
            searchable: true,
            pinned_first: Some(PickerItem {
                title: "New conversation".into(),
                right_label: String::new(),
                preview: "Start a fresh conversation".into(),
                search_text: String::new(),
                section: None,
                active: false,
                value: String::new(),
            }),
            empty_message: "No matching conversations.".into(),
            hint_wide: "↑↓ Navigate   PgUp/PgDn Page   Enter Select   Esc Cancel".into(),
            hint_narrow: "↑↓ Move   Enter Open   Esc Cancel".into(),
            colour: false,
        };
        let mut state = PickerState::new(config, sample_items());
        for (w, h) in [(40, 16), (80, 24), (120, 40)] {
            let lines = state.render_lines(w, h);
            let joined = lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n");
            assert!(joined.contains("New conversation"));
            assert!(joined.contains("Search:"));
            for l in &lines {
                assert!(
                    l.text.width() <= usize::from(w),
                    "overflow at {w}x{h}: {}",
                    l.text
                );
            }
            let mut buf = Vec::new();
            let mut renderer = InlinePickerRenderer::default();
            renderer.paint(&mut buf, &lines, w, h, false).unwrap();
            renderer.clear(&mut buf).unwrap();
            let ansi = String::from_utf8(buf).unwrap();
            assert!(!ansi.contains("?1049"), "no alt screen at {w}x{h}");
        }
    }

    #[test]
    fn relative_calendar_timestamps_format_today_yesterday_year_and_prior() {
        use chrono::TimeZone;
        let now = chrono::Local.with_ymd_and_hms(2026, 12, 11, 16, 0, 0).unwrap();
        let today_iso = chrono::Local
            .with_ymd_and_hms(2026, 12, 11, 14, 22, 0)
            .unwrap()
            .to_rfc3339();
        let yest_iso = chrono::Local
            .with_ymd_and_hms(2026, 12, 10, 19, 5, 0)
            .unwrap()
            .to_rfc3339();
        let same_yr = chrono::Local
            .with_ymd_and_hms(2026, 12, 5, 9, 10, 0)
            .unwrap()
            .to_rfc3339();
        let old_yr = chrono::Local
            .with_ymd_and_hms(2025, 11, 2, 8, 0, 0)
            .unwrap()
            .to_rfc3339();
        assert_eq!(format_relative_timestamp(&today_iso, now, false), "Today, 14:22");
        assert_eq!(format_relative_timestamp(&today_iso, now, true), "Today 14:22");
        assert_eq!(format_relative_timestamp(&yest_iso, now, false), "Yesterday, 19:05");
        assert_eq!(format_relative_timestamp(&yest_iso, now, true), "Yesterday");
        assert_eq!(format_relative_timestamp(&same_yr, now, false), "Dec 5, 09:10");
        assert_eq!(format_relative_timestamp(&same_yr, now, true), "Dec 5");
        assert_eq!(format_relative_timestamp(&old_yr, now, false), "Nov 2, 2025");
    }

    #[test]
    fn picker_search_and_navigation_select_expected_item() {
        let config = PickerConfig {
            title: "Resume".into(),
            count_label: None,
            searchable: true,
            pinned_first: Some(PickerItem {
                title: "New conversation".into(),
                right_label: String::new(),
                preview: String::new(),
                search_text: String::new(),
                section: None,
                active: false,
                value: "NEW".into(),
            }),
            empty_message: "Empty".into(),
            hint_wide: "hint".into(),
            hint_narrow: "hint".into(),
            colour: false,
        };
        let mut state = PickerState::new(config, sample_items());
        for c in "inspect".chars() {
            state.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), 5);
        }
        assert_eq!(
            state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), 5),
            Some(PickerOutcome::Selected("s2".into()))
        );
    }
}
