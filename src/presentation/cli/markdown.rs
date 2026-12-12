//! Streaming and document Markdown renderer for inline terminal output.

use super::highlight::{Language, TokenKind, detect_language, wrap_highlighted_tokens_with_prefix};
use super::terminal::ThemeColors;
use crate::core::terminal_text::clean;
use crossterm::{
    queue,
    style::{Attribute, Color, ResetColor, SetAttribute, SetForegroundColor},
};
use std::io::Write;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Style {
    #[default]
    Body,
    Heading,
    Code,
    Fence,
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct Markdown {
    prefix: String,
    kind: Option<Style>,
    fence: Option<(char, usize)>,
    fence_line: Option<FenceLine>,
    inline: Option<usize>,
    ticks: usize,
}

#[cfg(test)]
struct FenceLine {
    marker: char,
    run: usize,
    tail: bool,
    invalid_close: bool,
}

#[cfg(test)]
impl Markdown {
    pub fn push(&mut self, text: &str) -> Vec<(Style, String)> {
        let mut output = Vec::new();
        for c in text.chars() {
            if self.kind.is_none() {
                self.prefix.push(c);
                let prefix = self.prefix.trim_start_matches(' ');
                let spaces = self.prefix.len() - prefix.len();
                if c != '\n'
                    && spaces <= 3
                    && (prefix.is_empty()
                        || (prefix.chars().all(|c| c == '#') && prefix.len() <= 6)
                        || (matches!(prefix.chars().next(), Some('`' | '~'))
                            && prefix.chars().all(|c| prefix.starts_with(c))
                            && prefix.len() < 3))
                {
                    continue;
                }
                let hashes = prefix.chars().take_while(|c| *c == '#').count();
                let fence = prefix.chars().next().filter(|c| matches!(c, '`' | '~'));
                let run = fence.map_or(0, |marker| {
                    prefix.chars().take_while(|c| *c == marker).count()
                });
                let style = if spaces <= 3 && run >= 3 {
                    self.fence_line = Some(FenceLine {
                        marker: fence.unwrap(),
                        run,
                        tail: false,
                        invalid_close: false,
                    });
                    Style::Fence
                } else if self.fence.is_some() {
                    Style::Code
                } else if spaces <= 3
                    && (1..=6).contains(&hashes)
                    && prefix[hashes..].starts_with([' ', '\t'])
                {
                    Style::Heading
                } else {
                    Style::Body
                };
                self.kind = Some(style);
                let prefix = std::mem::take(&mut self.prefix);
                for character in prefix.chars() {
                    self.emit(&mut output, style, character);
                }
            } else {
                let style = self.kind.unwrap();
                if style == Style::Fence
                    && c != '\n'
                    && let Some(line) = self.fence_line.as_mut()
                {
                    if !line.tail && c == line.marker {
                        line.run += 1;
                    } else {
                        line.tail = true;
                    }
                }
                self.emit(&mut output, style, c);
            }
        }
        output
    }

    fn emit(&mut self, output: &mut Vec<(Style, String)>, style: Style, c: char) {
        if style == Style::Fence
            && c != '\n'
            && let Some(line) = self.fence_line.as_mut()
            && c != line.marker
            && !c.is_whitespace()
        {
            line.invalid_close = true;
        }
        if style == Style::Body {
            if c == '`' {
                self.ticks += 1;
            } else if self.ticks > 0 {
                if self.inline == Some(self.ticks) {
                    self.inline = None;
                } else if self.inline.is_none() {
                    self.inline = Some(self.ticks);
                }
                self.ticks = 0;
            }
        }
        let effective = if style == Style::Body && (c == '`' || self.inline.is_some()) {
            Style::Code
        } else {
            style
        };
        if let Some((previous, text)) = output
            .last_mut()
            .filter(|(previous, _)| *previous == effective)
        {
            let _ = previous;
            text.push(c);
        } else {
            output.push((effective, c.to_string()));
        }
        if c == '\n' {
            if let Some(FenceLine {
                marker,
                run,
                invalid_close,
                ..
            }) = self.fence_line.take()
            {
                match self.fence {
                    None => self.fence = Some((marker, run)),
                    Some((open, length)) if open == marker && run >= length && !invalid_close => {
                        self.fence = None
                    }
                    _ => {}
                }
            }
            self.kind = None;
        }
    }

    pub fn flush(&mut self) -> Vec<(Style, String)> {
        if self.prefix.is_empty() {
            return Vec::new();
        }
        vec![(
            if self.fence.is_some() {
                Style::Code
            } else {
                Style::Body
            },
            std::mem::take(&mut self.prefix),
        )]
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct MarkdownRenderOptions {
    pub available_width: usize,
    pub code_width: usize,
    pub first_line_prefix_width: usize,
    pub indent: &'static str,
    pub colour: bool,
    pub osc8: bool,
    pub theme: Option<ThemeColors>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SpanStyle {
    bold: bool,
    italic: bool,
    strikethrough: bool,
    code: bool,
    subdued: bool,
    fg_override: Option<Color>,
    link_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct InlineSpan {
    text: String,
    style: SpanStyle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColAlign {
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ListKind {
    Bullet(usize),
    Checkbox(usize, bool),
    Ordered(usize, String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Block {
    Blank,
    Heading {
        level: u8,
        text: String,
    },
    Rule,
    Blockquote {
        depth: usize,
        text: String,
    },
    ListItem {
        kind: ListKind,
        text: String,
    },
    CodeBlock {
        lang_label: String,
        lang: Language,
        lines: Vec<String>,
        closed: bool,
    },
    Table {
        alignments: Vec<ColAlign>,
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    Paragraph {
        text: String,
    },
}

fn push_span(out: &mut Vec<InlineSpan>, text: &str, style: SpanStyle) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.style == style
    {
        last.text.push_str(text);
    } else {
        out.push(InlineSpan {
            text: text.to_owned(),
            style,
        });
    }
}

fn find_matching_backticks(s: &str, from: usize, count: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            if i - start == count {
                return Some(start);
            }
        } else {
            i += 1;
        }
    }
    None
}

fn parse_markdown_link(s: &str, start: usize) -> Option<(String, String, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'[') {
        return None;
    }
    let mut i = start + 1;
    let mut bracket_depth = 1usize;
    while i < bytes.len() {
        let ch = s[i..].chars().next()?;
        if ch == '\\' {
            i += 1;
            if let Some(next_ch) = s[i..].chars().next() {
                i += next_ch.len_utf8();
            }
            continue;
        }
        if ch == '`' {
            let tick_start = i;
            let mut ticks = 0usize;
            while bytes.get(tick_start + ticks) == Some(&b'`') {
                ticks += 1;
            }
            if let Some(end) = find_matching_backticks(s, tick_start + ticks, ticks) {
                i = end + ticks;
                continue;
            }
        }
        if ch == '[' {
            bracket_depth += 1;
        } else if ch == ']' {
            bracket_depth -= 1;
            if bracket_depth == 0 {
                break;
            }
        }
        i += ch.len_utf8();
    }
    if bracket_depth != 0 {
        return None;
    }
    let label = s[start + 1..i].to_owned();
    let after_bracket = i + 1;
    if bytes.get(after_bracket) != Some(&b'(') {
        return None;
    }
    let mut j = after_bracket + 1;
    let mut paren_depth = 1usize;
    while j < bytes.len() {
        let ch = s[j..].chars().next()?;
        if ch == '\\' {
            j += 1;
            if let Some(next_ch) = s[j..].chars().next() {
                j += next_ch.len_utf8();
            }
            continue;
        }
        if ch == '(' {
            paren_depth += 1;
        } else if ch == ')' {
            paren_depth -= 1;
            if paren_depth == 0 {
                let raw_target = s[after_bracket + 1..j].trim();
                let url = raw_target
                    .strip_prefix('<')
                    .and_then(|u| u.strip_suffix('>'))
                    .unwrap_or(raw_target)
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_owned();
                if url.is_empty() {
                    return None;
                }
                return Some((label, url, j + 1));
            }
        }
        j += ch.len_utf8();
    }
    None
}

fn scan_bare_url(s: &str, start: usize) -> Option<usize> {
    let rest = &s[start..];
    if !rest.starts_with("https://") && !rest.starts_with("http://") {
        return None;
    }
    let mut end = start;
    let mut paren_balance = 0usize;
    for (rel, ch) in rest.char_indices() {
        if ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\'') {
            break;
        }
        if ch == '(' {
            paren_balance += 1;
        } else if ch == ')' {
            if paren_balance == 0 {
                break;
            }
            paren_balance -= 1;
        }
        end = start + rel + ch.len_utf8();
    }
    while end > start {
        let last = s[start..end].chars().next_back()?;
        if matches!(last, '.' | ',' | ';' | ':' | '!' | '?') {
            end -= last.len_utf8();
        } else if last == ']' && !s[start..end].contains('[') {
            end -= 1;
        } else {
            break;
        }
    }
    (end > start + "http://".len()).then_some(end)
}

fn prev_char(s: &str, idx: usize) -> Option<char> {
    s[..idx].chars().next_back()
}

fn is_word_char(ch: Option<char>) -> bool {
    ch.is_some_and(|c| c.is_alphanumeric())
}

fn find_closing_delimiter(s: &str, from: usize, delim: &str, underscore_safe: bool) -> Option<usize> {
    let bytes = s.as_bytes();
    let dlen = delim.len();
    let mut i = from;
    while i + dlen <= bytes.len() {
        if bytes[i] == b'\\' {
            i += 1;
            if let Some(ch) = s[i..].chars().next() {
                i += ch.len_utf8();
            }
            continue;
        }
        if bytes[i] == b'`' {
            let mut ticks = 0usize;
            while bytes.get(i + ticks) == Some(&b'`') {
                ticks += 1;
            }
            if let Some(end) = find_matching_backticks(s, i + ticks, ticks) {
                i = end + ticks;
                continue;
            }
        }
        if s[i..].starts_with(delim) {
            let prev = prev_char(s, i);
            let next = s[i + dlen..].chars().next();
            let valid_close = !prev.is_some_and(char::is_whitespace)
                && (!underscore_safe || !is_word_char(next));
            if valid_close {
                return Some(i);
            }
        }
        i += s[i..].chars().next()?.len_utf8();
    }
    None
}

fn parse_inline_with_base(s: &str, base: &SpanStyle) -> Vec<InlineSpan> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && let Some(next_ch) = s[i + 1..].chars().next()
            && matches!(
                next_ch,
                '\\' | '*' | '_' | '`' | '[' | ']' | '(' | ')' | '~' | '#' | '>' | '|' | '-' | '+'
            )
        {
            let mut buf = [0u8; 4];
            push_span(&mut out, next_ch.encode_utf8(&mut buf), base.clone());
            i += 1 + next_ch.len_utf8();
            continue;
        }
        if bytes[i] == b'`' {
            let mut ticks = 0usize;
            while bytes.get(i + ticks) == Some(&b'`') {
                ticks += 1;
            }
            if let Some(end) = find_matching_backticks(s, i + ticks, ticks) {
                let mut code_text = &s[i + ticks..end];
                if code_text.len() >= 2
                    && code_text.starts_with(' ')
                    && code_text.ends_with(' ')
                    && !code_text.trim().is_empty()
                {
                    code_text = &code_text[1..code_text.len() - 1];
                }
                let mut style = base.clone();
                style.code = true;
                push_span(&mut out, code_text, style);
                i = end + ticks;
                continue;
            }
            push_span(&mut out, &s[i..i + ticks], base.clone());
            i += ticks;
            continue;
        }
        if bytes[i] == b'['
            && let Some((label, url, end)) = parse_markdown_link(s, i)
        {
            let mut style = base.clone();
            style.link_url = Some(url.clone());
            let clean_label = clean(&label);
            if clean_label.trim() == url.trim() {
                push_span(&mut out, &url, style);
            } else {
                push_span(&mut out, &clean_label, style);
            }
            i = end;
            continue;
        }
        if (s[i..].starts_with("https://") || s[i..].starts_with("http://"))
            && let Some(end) = scan_bare_url(s, i)
        {
            let url = &s[i..end];
            let mut style = base.clone();
            style.link_url = Some(url.to_owned());
            push_span(&mut out, url, style);
            i = end;
            continue;
        }
        if s[i..].starts_with("***")
            && !s[i + 3..].chars().next().is_some_and(char::is_whitespace)
            && let Some(end) = find_closing_delimiter(s, i + 3, "***", false)
            && end > i + 3
        {
            let mut inner = base.clone();
            inner.bold = true;
            inner.italic = true;
            out.extend(parse_inline_with_base(&s[i + 3..end], &inner));
            i = end + 3;
            continue;
        }
        if s[i..].starts_with("**")
            && !s[i + 2..].chars().next().is_some_and(char::is_whitespace)
            && let Some(end) = find_closing_delimiter(s, i + 2, "**", false)
            && end > i + 2
        {
            let mut inner = base.clone();
            inner.bold = true;
            out.extend(parse_inline_with_base(&s[i + 2..end], &inner));
            i = end + 2;
            continue;
        }
        if s[i..].starts_with("__")
            && !is_word_char(prev_char(s, i))
            && !s[i + 2..].chars().next().is_some_and(char::is_whitespace)
            && let Some(end) = find_closing_delimiter(s, i + 2, "__", true)
            && end > i + 2
        {
            let mut inner = base.clone();
            inner.bold = true;
            out.extend(parse_inline_with_base(&s[i + 2..end], &inner));
            i = end + 2;
            continue;
        }
        if s[i..].starts_with("~~")
            && !s[i + 2..].chars().next().is_some_and(char::is_whitespace)
            && let Some(end) = find_closing_delimiter(s, i + 2, "~~", false)
            && end > i + 2
        {
            let mut inner = base.clone();
            inner.strikethrough = true;
            out.extend(parse_inline_with_base(&s[i + 2..end], &inner));
            i = end + 2;
            continue;
        }
        if bytes[i] == b'*'
            && bytes.get(i + 1) != Some(&b'*')
            && !s[i + 1..].chars().next().is_some_and(char::is_whitespace)
            && let Some(end) = find_closing_delimiter(s, i + 1, "*", false)
            && end > i + 1
        {
            let mut inner = base.clone();
            inner.italic = true;
            out.extend(parse_inline_with_base(&s[i + 1..end], &inner));
            i = end + 1;
            continue;
        }
        if bytes[i] == b'_'
            && bytes.get(i + 1) != Some(&b'_')
            && !is_word_char(prev_char(s, i))
            && !s[i + 1..].chars().next().is_some_and(char::is_whitespace)
            && let Some(end) = find_closing_delimiter(s, i + 1, "_", true)
            && end > i + 1
        {
            let mut inner = base.clone();
            inner.italic = true;
            out.extend(parse_inline_with_base(&s[i + 1..end], &inner));
            i = end + 1;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        push_span(&mut out, &s[i..i + ch.len_utf8()], base.clone());
        i += ch.len_utf8();
    }
    out
}

fn parse_fence_open(line: &str) -> Option<(char, usize, String)> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let marker = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let run = trimmed.chars().take_while(|c| *c == marker).count();
    if run < 3 {
        return None;
    }
    let rest = trimmed[run..].trim();
    if marker == '`' && rest.contains('`') {
        return None;
    }
    Some((marker, run, rest.to_owned()))
}

fn is_fence_close(line: &str, marker: char, min_run: usize) -> bool {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return false;
    }
    let run = trimmed.chars().take_while(|c| *c == marker).count();
    run >= min_run && trimmed[run..].trim().is_empty()
}

fn is_horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    if !matches!(first, '-' | '*' | '_') {
        return false;
    }
    let mut count = 0usize;
    for ch in trimmed.chars() {
        if ch == first {
            count += 1;
        } else if !ch.is_whitespace() {
            return false;
        }
    }
    count >= 3
}

fn parse_atx_heading(line: &str) -> Option<(u8, String)> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let hashes = trimmed.chars().take_while(|c| *c == '#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    let body = rest.trim().trim_end_matches('#').trim_end().to_owned();
    (!body.is_empty()).then_some((hashes as u8, body))
}

fn parse_blockquote(line: &str) -> Option<(usize, String)> {
    let mut rest = line.trim_start_matches(' ');
    if line.len() - rest.len() > 3 || !rest.starts_with('>') {
        return None;
    }
    let mut depth = 0usize;
    while let Some(after) = rest.strip_prefix('>') {
        depth += 1;
        rest = after.strip_prefix(' ').unwrap_or(after);
        if !rest.starts_with('>') {
            break;
        }
    }
    Some((depth, rest.to_owned()))
}

fn parse_list_item(line: &str) -> Option<(ListKind, String)> {
    let no_indent = line.trim_start_matches(' ');
    let spaces = line.len() - no_indent.len();
    let depth = spaces / 2;
    for prefix in ["- ", "* ", "+ "] {
        if let Some(after) = no_indent.strip_prefix(prefix) {
            if let Some(rest) = after.strip_prefix("[ ] ") {
                return Some((ListKind::Checkbox(depth, false), rest.to_owned()));
            }
            if let Some(rest) = after.strip_prefix("[x] ").or_else(|| after.strip_prefix("[X] ")) {
                return Some((ListKind::Checkbox(depth, true), rest.to_owned()));
            }
            return Some((ListKind::Bullet(depth), after.to_owned()));
        }
    }
    let digits = no_indent.chars().take_while(|c| c.is_ascii_digit()).count();
    if (1..=4).contains(&digits) {
        let after_digits = &no_indent[digits..];
        if let Some(sep) = after_digits.chars().next().filter(|c| matches!(c, '.' | ')')) {
            let after_sep = &after_digits[1..];
            if after_sep.starts_with(' ') {
                let num = format!("{}{}", &no_indent[..digits], sep);
                return Some((ListKind::Ordered(depth, num), after_sep[1..].to_owned()));
            }
        }
    }
    None
}

fn split_table_cells(line: &str) -> Vec<String> {
    let mut trimmed = line.trim();
    if let Some(stripped) = trimmed.strip_prefix('|') {
        trimmed = stripped;
    }
    if let Some(stripped) = trimmed.strip_suffix('|')
        && !stripped.ends_with('\\')
    {
        trimmed = stripped;
    }
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut chars = trimmed.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(&'|') = chars.peek()
        {
            current.push('|');
            chars.next();
            continue;
        }
        if ch == '|' {
            cells.push(current.trim().to_owned());
            current.clear();
        } else {
            current.push(ch);
        }
    }
    cells.push(current.trim().to_owned());
    cells
}

fn parse_table_separator(line: &str) -> Option<Vec<ColAlign>> {
    if !line.contains('|') {
        return None;
    }
    let cells = split_table_cells(line);
    if cells.is_empty() {
        return None;
    }
    let mut aligns = Vec::with_capacity(cells.len());
    for cell in cells {
        let trimmed = cell.trim();
        if trimmed.is_empty() {
            return None;
        }
        let left = trimmed.starts_with(':');
        let right = trimmed.ends_with(':');
        let core = trimmed
            .strip_prefix(':')
            .unwrap_or(trimmed)
            .strip_suffix(':')
            .unwrap_or(trimmed.strip_prefix(':').unwrap_or(trimmed));
        if core.is_empty() || !core.chars().all(|c| c == '-') {
            return None;
        }
        aligns.push(match (left, right) {
            (true, true) => ColAlign::Center,
            (false, true) => ColAlign::Right,
            _ => ColAlign::Left,
        });
    }
    Some(aligns)
}

fn parse_blocks(raw: &str) -> Vec<Block> {
    let lines: Vec<&str> = raw.split('\n').collect();
    let mut blocks = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i].trim_end_matches('\r');
        if let Some((marker, run, label)) = parse_fence_open(line) {
            let lang_label = label.clone();
            let lang = if label.is_empty() {
                Language::Plain
            } else {
                detect_language(&label)
            };
            i += 1;
            let mut code_lines = Vec::new();
            let mut closed = false;
            while i < lines.len() {
                let code_line = lines[i].trim_end_matches('\r');
                if is_fence_close(code_line, marker, run) {
                    closed = true;
                    i += 1;
                    break;
                }
                code_lines.push(code_line.to_owned());
                i += 1;
            }
            blocks.push(Block::CodeBlock {
                lang_label,
                lang,
                lines: code_lines,
                closed,
            });
            continue;
        }
        if line.trim().is_empty() {
            if !matches!(blocks.last(), Some(Block::Blank) | None) {
                blocks.push(Block::Blank);
            }
            i += 1;
            continue;
        }
        if line.contains('|')
            && i + 1 < lines.len()
            && let Some(alignments) = parse_table_separator(lines[i + 1].trim_end_matches('\r'))
        {
            let mut headers = split_table_cells(line);
            let cols = alignments.len().max(headers.len());
            headers.resize(cols, String::new());
            let mut aligns = alignments;
            aligns.resize(cols, ColAlign::Left);
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() {
                let row_line = lines[i].trim_end_matches('\r');
                if row_line.trim().is_empty() || !row_line.contains('|') {
                    break;
                }
                let mut cells = split_table_cells(row_line);
                cells.resize(cols, String::new());
                rows.push(cells);
                i += 1;
            }
            blocks.push(Block::Table {
                alignments: aligns,
                headers,
                rows,
            });
            continue;
        }
        if let Some((level, text)) = parse_atx_heading(line) {
            blocks.push(Block::Heading { level, text });
            i += 1;
            continue;
        }
        if is_horizontal_rule(line) {
            blocks.push(Block::Rule);
            i += 1;
            continue;
        }
        if let Some((depth, text)) = parse_blockquote(line) {
            blocks.push(Block::Blockquote { depth, text });
            i += 1;
            continue;
        }
        if let Some((kind, text)) = parse_list_item(line) {
            blocks.push(Block::ListItem { kind, text });
            i += 1;
            continue;
        }
        let mut para = line.trim().to_owned();
        i += 1;
        while i < lines.len() {
            let next = lines[i].trim_end_matches('\r');
            if next.trim().is_empty()
                || parse_fence_open(next).is_some()
                || parse_atx_heading(next).is_some()
                || is_horizontal_rule(next)
                || parse_blockquote(next).is_some()
                || parse_list_item(next).is_some()
                || (next.contains('|')
                    && i + 1 < lines.len()
                    && parse_table_separator(lines[i + 1].trim_end_matches('\r')).is_some())
            {
                break;
            }
            if !para.is_empty() {
                para.push(' ');
            }
            para.push_str(next.trim());
            i += 1;
        }
        blocks.push(Block::Paragraph { text: para });
    }
    while matches!(blocks.last(), Some(Block::Blank)) {
        blocks.pop();
    }
    blocks
}

fn expand_plain_links(spans: Vec<InlineSpan>, keep_link_url_in_plain: bool) -> Vec<InlineSpan> {
    if !keep_link_url_in_plain {
        return spans;
    }
    let mut out = Vec::with_capacity(spans.len());
    for span in spans {
        if let Some(url) = span.style.link_url.clone()
            && span.text.trim() != url.trim()
        {
            let label = span.text.clone();
            out.push(span);
            out.push(InlineSpan {
                text: format!(" ({url})"),
                style: SpanStyle::default(),
            });
            let _ = label;
        } else {
            out.push(span);
        }
    }
    out
}

#[derive(Clone)]
struct StyledToken {
    text: String,
    is_space: bool,
    style: SpanStyle,
}

fn tokenize_spans(spans: &[InlineSpan]) -> Vec<StyledToken> {
    let mut tokens = Vec::new();
    for span in spans {
        let mut cur = String::new();
        let mut cur_space = None;
        for ch in span.text.chars() {
            let space = ch == ' ' || ch == '\t';
            if cur_space.is_some_and(|s| s != space) {
                tokens.push(StyledToken {
                    text: std::mem::take(&mut cur),
                    is_space: cur_space.unwrap(),
                    style: span.style.clone(),
                });
            }
            cur_space = Some(space);
            cur.push(if space { ' ' } else { ch });
        }
        if let Some(space) = cur_space
            && !cur.is_empty()
        {
            tokens.push(StyledToken {
                text: cur,
                is_space: space,
                style: span.style.clone(),
            });
        }
    }
    tokens
}

fn split_token_to_width(text: &str, style: &SpanStyle, width: usize) -> Vec<InlineSpan> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for g in text.graphemes(true) {
        let gw = g.width();
        if cur_w + gw > width && !cur.is_empty() {
            out.push(InlineSpan {
                text: std::mem::take(&mut cur),
                style: style.clone(),
            });
            cur_w = 0;
        }
        cur.push_str(g);
        cur_w += gw;
    }
    if !cur.is_empty() {
        out.push(InlineSpan {
            text: cur,
            style: style.clone(),
        });
    }
    out
}

fn wrap_spans(spans: &[InlineSpan], first_width: usize, rest_width: usize) -> Vec<Vec<InlineSpan>> {
    let first_width = first_width.max(1);
    let rest_width = rest_width.max(1);
    let tokens = tokenize_spans(spans);
    let mut lines: Vec<Vec<InlineSpan>> = Vec::new();
    let mut current: Vec<InlineSpan> = Vec::new();
    let mut current_w = 0usize;
    let mut pending_spaces: Vec<StyledToken> = Vec::new();

    for token in tokens {
        if token.is_space {
            if !current.is_empty() {
                pending_spaces.push(token);
            }
            continue;
        }
        let max_w = if lines.is_empty() {
            first_width
        } else {
            rest_width
        };
        let spaces_w: usize = pending_spaces.iter().map(|t| t.text.width()).sum();
        let tok_w = token.text.width();
        if current_w + spaces_w + tok_w <= max_w {
            for sp in pending_spaces.drain(..) {
                current_w += sp.text.width();
                push_span(&mut current, &sp.text, sp.style);
            }
            current_w += tok_w;
            push_span(&mut current, &token.text, token.style);
            continue;
        }
        pending_spaces.clear();
        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            current_w = 0;
        }
        let next_w = if lines.is_empty() {
            first_width
        } else {
            rest_width
        };
        if tok_w <= next_w {
            current_w = tok_w;
            push_span(&mut current, &token.text, token.style);
        } else {
            let mut pieces = split_token_to_width(&token.text, &token.style, next_w);
            if let Some(last) = pieces.pop() {
                for piece in pieces {
                    lines.push(vec![piece]);
                }
                current_w = last.text.width();
                current.push(last);
            }
        }
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

fn spans_display_width(spans: &[InlineSpan]) -> usize {
    spans.iter().map(|s| s.text.width()).sum()
}

fn link_color(theme: Option<ThemeColors>) -> Color {
    theme.map_or(Color::Blue, |t| t.command)
}

fn code_color(theme: Option<ThemeColors>) -> Color {
    theme.map_or(Color::Cyan, |t| t.path)
}

fn chrome_color(theme: Option<ThemeColors>) -> Color {
    theme.map_or(Color::DarkGrey, |t| t.chrome)
}

fn heading_color(level: u8, theme: Option<ThemeColors>) -> Option<Color> {
    let t = theme?;
    Some(match level {
        1 | 2 => t.command,
        _ => t.prompt,
    })
}

fn render_styled_spans(
    spans: &[InlineSpan],
    colour: bool,
    osc8: bool,
    theme: Option<ThemeColors>,
) -> String {
    if !colour {
        let mut plain = String::new();
        for s in spans {
            plain.push_str(&s.text);
        }
        return plain;
    }
    let mut out = Vec::new();
    for span in spans {
        let st = &span.style;
        let has_attrs = st.bold
            || st.italic
            || st.strikethrough
            || st.code
            || st.subdued
            || st.fg_override.is_some()
            || st.link_url.is_some();
        if let Some(url) = st.link_url.as_deref().filter(|_| osc8) {
            let _ = write!(out, "\x1b]8;;{url}\x07");
        }
        if has_attrs {
            if st.bold {
                let _ = queue!(out, SetAttribute(Attribute::Bold));
            }
            if st.italic {
                let _ = queue!(out, SetAttribute(Attribute::Italic));
            }
            if st.strikethrough {
                let _ = queue!(out, SetAttribute(Attribute::CrossedOut));
            }
            if st.subdued {
                let _ = queue!(out, SetAttribute(Attribute::Dim));
            }
            if let Some(fg) = st.fg_override {
                let _ = queue!(out, SetForegroundColor(fg));
            } else if st.link_url.is_some() {
                let _ = queue!(
                    out,
                    SetForegroundColor(link_color(theme)),
                    SetAttribute(Attribute::Underlined)
                );
            } else if st.code {
                let _ = queue!(out, SetForegroundColor(code_color(theme)));
            }
        }
        out.extend_from_slice(span.text.as_bytes());
        if has_attrs {
            let _ = queue!(out, ResetColor, SetAttribute(Attribute::Reset));
        }
        if st.link_url.is_some() && osc8 {
            let _ = write!(out, "\x1b]8;;\x07");
        }
    }
    String::from_utf8(out).unwrap_or_default()
}

fn colorize_literal(text: &str, color: Color, bold: bool, colour: bool) -> String {
    if !colour {
        return text.to_owned();
    }
    let mut out = Vec::new();
    if bold {
        let _ = queue!(out, SetAttribute(Attribute::Bold));
    }
    let _ = queue!(out, SetForegroundColor(color));
    out.extend_from_slice(text.as_bytes());
    let _ = queue!(out, ResetColor, SetAttribute(Attribute::Reset));
    String::from_utf8(out).unwrap_or_default()
}

fn render_code_tokens(runs: &[(TokenKind, String)], colour: bool) -> String {
    let mut out = Vec::new();
    for (kind, piece) in runs {
        if colour {
            let color = match kind {
                TokenKind::Plain => None,
                TokenKind::Keyword => Some(Color::Magenta),
                TokenKind::Type => Some(Color::Cyan),
                TokenKind::StringLit => Some(Color::Green),
                TokenKind::Comment => Some(Color::DarkGrey),
                TokenKind::Number => Some(Color::Yellow),
            };
            if let Some(fg) = color {
                let _ = queue!(out, SetForegroundColor(fg));
            }
            out.extend_from_slice(piece.as_bytes());
            if color.is_some() {
                let _ = queue!(out, ResetColor);
            }
        } else {
            out.extend_from_slice(piece.as_bytes());
        }
    }
    String::from_utf8(out).unwrap_or_default()
}

fn parse_cell_spans(raw: &str, bold: bool, opts: MarkdownRenderOptions) -> Vec<InlineSpan> {
    let base = SpanStyle {
        bold,
        ..Default::default()
    };
    expand_plain_links(
        parse_inline_with_base(&clean(raw), &base),
        !opts.colour && !opts.osc8,
    )
}

fn compute_table_column_widths(
    headers: &[String],
    rows: &[Vec<String>],
    max_table_width: usize,
    opts: MarkdownRenderOptions,
) -> Vec<usize> {
    let cols = headers.len().max(1);
    let mut natural = vec![1usize; cols];
    for (idx, h) in headers.iter().enumerate() {
        let w = spans_display_width(&parse_cell_spans(h, true, opts));
        natural[idx] = natural[idx].max(w);
    }
    for row in rows {
        for (idx, cell) in row.iter().take(cols).enumerate() {
            let w = spans_display_width(&parse_cell_spans(cell, false, opts));
            natural[idx] = natural[idx].max(w);
        }
    }
    // Box borders: 1 left border + cols * (col_w + 3 for " | ")
    let overhead = 1 + cols * 3;
    let budget = max_table_width.saturating_sub(overhead).max(cols * 2);
    let total: usize = natural.iter().sum();
    if total <= budget {
        return natural;
    }
    let min_col = if budget >= cols * 6 { 6 } else { (budget / cols).max(2) };
    let mut widths = natural;
    while widths.iter().sum::<usize>() > budget {
        let Some((idx, &max_val)) = widths.iter().enumerate().max_by_key(|(_, w)| **w) else {
            break;
        };
        if max_val <= min_col {
            break;
        }
        widths[idx] -= 1;
    }
    while widths.iter().sum::<usize>() > budget {
        let Some((idx, &max_val)) = widths.iter().enumerate().max_by_key(|(_, w)| **w) else {
            break;
        };
        if max_val <= 2 {
            break;
        }
        widths[idx] -= 1;
    }
    widths
}

fn pad_aligned(rendered: &str, plain_w: usize, target_w: usize, align: ColAlign) -> String {
    let pad = target_w.saturating_sub(plain_w);
    match align {
        ColAlign::Left => format!("{rendered}{}", " ".repeat(pad)),
        ColAlign::Right => format!("{}{rendered}", " ".repeat(pad)),
        ColAlign::Center => {
            let left = pad / 2;
            let right = pad - left;
            format!("{}{rendered}{}", " ".repeat(left), " ".repeat(right))
        }
    }
}

fn render_table_lines(
    alignments: &[ColAlign],
    headers: &[String],
    rows: &[Vec<String>],
    indent: &str,
    max_width: usize,
    opts: MarkdownRenderOptions,
) -> Vec<String> {
    let cols = headers.len().max(1);
    let avail = max_width.saturating_sub(indent.width()).max(1 + cols * 4);
    let col_widths = compute_table_column_widths(headers, rows, avail, opts);
    let border_c = chrome_color(opts.theme);
    let box_seg = |left: &str, mid: &str, right: &str| {
        let mut s = String::from(left);
        for (idx, w) in col_widths.iter().enumerate() {
            s.push_str(&"─".repeat(w + 2));
            s.push_str(if idx + 1 == col_widths.len() { right } else { mid });
        }
        format!("{indent}{}", colorize_literal(&s, border_c, false, opts.colour))
    };
    let bar = colorize_literal("│", border_c, false, opts.colour);

    let mut out = Vec::new();
    out.push(box_seg("┌", "┬", "┐"));

    let emit_row = |cells: &[String], is_header: bool| -> Vec<String> {
        let mut row_lines = Vec::new();
        let mut wrapped_cols: Vec<Vec<Vec<InlineSpan>>> = Vec::with_capacity(cols);
        let mut row_height = 1usize;
        for col in 0..cols {
            let raw = cells.get(col).map(String::as_str).unwrap_or("");
            let spans = parse_cell_spans(raw, is_header, opts);
            let lines = wrap_spans(&spans, col_widths[col], col_widths[col]);
            row_height = row_height.max(lines.len());
            wrapped_cols.push(lines);
        }
        for r in 0..row_height {
            let mut line = format!("{indent}{bar}");
            for col in 0..cols {
                let align = alignments.get(col).copied().unwrap_or(ColAlign::Left);
                let cell_spans = wrapped_cols[col].get(r).map(Vec::as_slice).unwrap_or(&[]);
                let plain_w = spans_display_width(cell_spans);
                let styled = render_styled_spans(cell_spans, opts.colour, opts.osc8, opts.theme);
                let padded = pad_aligned(&styled, plain_w, col_widths[col], align);
                line.push(' ');
                line.push_str(&padded);
                line.push(' ');
                line.push_str(&bar);
            }
            row_lines.push(line);
        }
        row_lines
    };

    out.extend(emit_row(headers, true));
    out.push(box_seg("├", "┼", "┤"));
    for row in rows {
        out.extend(emit_row(row, false));
    }
    out.push(box_seg("└", "┴", "┘"));
    out
}

fn render_block(block: &Block, first_line_used: usize, opts: MarkdownRenderOptions) -> Vec<String> {
    let indent = opts.indent;
    let indent_w = indent.width();
    let max_line_w = opts.available_width.max(indent_w + 1);
    let plain_links = !opts.colour && !opts.osc8;
    let chrome = chrome_color(opts.theme);
    let mut lines = Vec::new();
    let line_prefix = |line_idx: usize| -> &str {
        if line_idx == 0 && first_line_used > 0 {
            ""
        } else {
            indent
        }
    };
    let line_budget = |line_idx: usize| -> usize {
        let used = if line_idx == 0 && first_line_used > 0 {
            first_line_used
        } else {
            indent_w
        };
        max_line_w.saturating_sub(used).max(1)
    };

    match block {
        Block::Blank => {
            lines.push(String::new());
        }
        Block::Rule => {
            if first_line_used > 0 {
                lines.push(String::new());
            }
            let rule_w = max_line_w.saturating_sub(indent_w).max(1);
            lines.push(format!(
                "{indent}{}",
                colorize_literal(&"─".repeat(rule_w), chrome, false, opts.colour)
            ));
        }
        Block::Heading { level, text } => {
            let base = SpanStyle {
                bold: true,
                fg_override: heading_color(*level, opts.theme),
                ..Default::default()
            };
            let spans = expand_plain_links(parse_inline_with_base(&clean(text), &base), plain_links);
            let wrapped = wrap_spans(&spans, line_budget(0), line_budget(1));
            for (idx, row) in wrapped.into_iter().enumerate() {
                let pfx = line_prefix(idx);
                let rendered = render_styled_spans(&row, opts.colour, opts.osc8, opts.theme);
                lines.push(format!("{pfx}{rendered}"));
            }
        }
        Block::Paragraph { text } => {
            let leading_space = first_line_used > 0 && text.starts_with(' ');
            let trimmed = text.trim();
            let spans = expand_plain_links(
                parse_inline_with_base(&clean(trimmed), &SpanStyle::default()),
                plain_links,
            );
            let first_w = line_budget(0).saturating_sub(usize::from(leading_space)).max(1);
            let wrapped = wrap_spans(&spans, first_w, line_budget(1));
            for (idx, row) in wrapped.into_iter().enumerate() {
                let pfx = line_prefix(idx);
                let sp = if idx == 0 && leading_space { " " } else { "" };
                let rendered = render_styled_spans(&row, opts.colour, opts.osc8, opts.theme);
                lines.push(format!("{pfx}{sp}{rendered}"));
            }
        }
        Block::Blockquote { depth, text } => {
            let bar_plain = "│ ".repeat((*depth).max(1));
            let bar_w = bar_plain.width();
            let bar_styled = colorize_literal(&bar_plain, chrome, false, opts.colour);
            let base = SpanStyle {
                italic: true,
                subdued: true,
                ..Default::default()
            };
            let spans = expand_plain_links(parse_inline_with_base(&clean(text), &base), plain_links);
            let first_w = line_budget(0).saturating_sub(bar_w).max(1);
            let rest_w = line_budget(1).saturating_sub(bar_w).max(1);
            let wrapped = wrap_spans(&spans, first_w, rest_w);
            for (idx, row) in wrapped.into_iter().enumerate() {
                let pfx = line_prefix(idx);
                let rendered = render_styled_spans(&row, opts.colour, opts.osc8, opts.theme);
                lines.push(format!("{pfx}{bar_styled}{rendered}"));
            }
        }
        Block::ListItem { kind, text } => {
            let (depth, marker_plain, marker_color, marker_bold) = match kind {
                ListKind::Bullet(depth) => {
                    let sym = match depth {
                        0 => "• ",
                        1 => "◦ ",
                        _ => "▪ ",
                    };
                    (*depth, sym.to_owned(), chrome, false)
                }
                ListKind::Checkbox(depth, checked) => {
                    if *checked {
                        let c = opts.theme.map_or(Color::Green, |t| t.success);
                        (*depth, "☑ ".to_owned(), c, true)
                    } else {
                        (*depth, "☐ ".to_owned(), chrome, false)
                    }
                }
                ListKind::Ordered(depth, num) => {
                    (*depth, format!("{num} "), opts.theme.map_or(Color::Cyan, |t| t.prompt), false)
                }
            };
            let sub_pad = "  ".repeat(depth);
            let marker_styled = colorize_literal(&marker_plain, marker_color, marker_bold, opts.colour);
            let marker_w = sub_pad.width() + marker_plain.width();
            let spans = expand_plain_links(
                parse_inline_with_base(&clean(text), &SpanStyle::default()),
                plain_links,
            );
            let first_w = line_budget(0).saturating_sub(marker_w).max(1);
            let rest_w = line_budget(1).saturating_sub(marker_w).max(1);
            let wrapped = wrap_spans(&spans, first_w, rest_w);
            let hanging = " ".repeat(marker_w);
            for (idx, row) in wrapped.into_iter().enumerate() {
                let rendered = render_styled_spans(&row, opts.colour, opts.osc8, opts.theme);
                if idx == 0 {
                    let pfx = line_prefix(0);
                    lines.push(format!("{pfx}{sub_pad}{marker_styled}{rendered}"));
                } else {
                    lines.push(format!("{indent}{hanging}{rendered}"));
                }
            }
        }
        Block::CodeBlock {
            lang_label,
            lang,
            lines: code_lines,
            closed,
        } => {
            if first_line_used > 0 {
                lines.push(String::new());
            }
            let header_text = if lang_label.trim().is_empty() {
                "┌─".to_owned()
            } else {
                format!("┌ {}", clean(lang_label.trim()))
            };
            lines.push(format!(
                "{indent}{}",
                colorize_literal(&header_text, chrome, false, opts.colour)
            ));
            let bar = colorize_literal("│ ", chrome, false, opts.colour);
            let inner_code_w = opts.code_width.saturating_sub(indent_w + 2).max(16);
            for raw_code in code_lines {
                let clean_code = clean(raw_code);
                if clean_code.is_empty() {
                    lines.push(format!("{indent}{bar}"));
                    continue;
                }
                let wrapped = wrap_highlighted_tokens_with_prefix(
                    "",
                    &clean_code,
                    *lang,
                    inner_code_w,
                    inner_code_w,
                );
                for runs in wrapped {
                    let styled = render_code_tokens(&runs, opts.colour);
                    lines.push(format!("{indent}{bar}{styled}"));
                }
            }
            if *closed {
                lines.push(format!(
                    "{indent}{}",
                    colorize_literal("└─", chrome, false, opts.colour)
                ));
            }
        }
        Block::Table {
            alignments,
            headers,
            rows,
        } => {
            if first_line_used > 0 {
                lines.push(String::new());
            }
            lines.extend(render_table_lines(
                alignments,
                headers,
                rows,
                indent,
                opts.available_width,
                opts,
            ));
        }
    }
    lines
}

pub(super) fn render_document(markdown: &str, opts: MarkdownRenderOptions) -> Vec<String> {
    let blocks = parse_blocks(markdown);
    if blocks.is_empty() {
        return Vec::new();
    }
    let mut all_lines = Vec::new();
    let mut first_used = opts.first_line_prefix_width;
    for block in &blocks {
        let block_lines = render_block(block, first_used, opts);
        all_lines.extend(block_lines);
        first_used = 0;
    }
    all_lines
}

#[derive(Default)]
pub(super) struct MarkdownStream {
    pending_line: String,
    table_lines: Vec<String>,
    fence: Option<(char, usize, Language)>,
    emitted_any: bool,
}

impl MarkdownStream {
    pub fn reset(&mut self) {
        self.pending_line.clear();
        self.table_lines.clear();
        self.fence = None;
        self.emitted_any = false;
    }

    pub fn emitted_any_line(&self) -> bool {
        self.emitted_any
    }

    fn effective_first_used(&self, opts: MarkdownRenderOptions) -> usize {
        if self.emitted_any {
            0
        } else {
            opts.first_line_prefix_width
        }
    }

    fn flush_table(&mut self, opts: MarkdownRenderOptions) -> Vec<String> {
        if self.table_lines.is_empty() {
            return Vec::new();
        }
        let joined = self.table_lines.join("\n");
        self.table_lines.clear();
        let blocks = parse_blocks(&joined);
        let mut out = Vec::new();
        for block in &blocks {
            let lines = render_block(block, self.effective_first_used(opts), opts);
            if !lines.is_empty() {
                self.emitted_any = true;
            }
            out.extend(lines);
        }
        out
    }

    fn commit_line(&mut self, raw_line: &str, opts: MarkdownRenderOptions) -> Vec<String> {
        let line = raw_line.trim_end_matches('\r');
        let mut out = Vec::new();
        if let Some((marker, run, lang)) = self.fence {
            if is_fence_close(line, marker, run) {
                self.fence = None;
                let chrome = chrome_color(opts.theme);
                out.push(format!(
                    "{}{}",
                    opts.indent,
                    colorize_literal("└─", chrome, false, opts.colour)
                ));
                self.emitted_any = true;
                return out;
            }
            let chrome = chrome_color(opts.theme);
            let bar = colorize_literal("│ ", chrome, false, opts.colour);
            let indent_w = opts.indent.width();
            let inner_code_w = opts.code_width.saturating_sub(indent_w + 2).max(16);
            let clean_code = clean(line);
            if clean_code.is_empty() {
                out.push(format!("{}{bar}", opts.indent));
            } else {
                let wrapped = wrap_highlighted_tokens_with_prefix(
                    "",
                    &clean_code,
                    lang,
                    inner_code_w,
                    inner_code_w,
                );
                for runs in wrapped {
                    let styled = render_code_tokens(&runs, opts.colour);
                    out.push(format!("{}{bar}{styled}", opts.indent));
                }
            }
            self.emitted_any = true;
            return out;
        }

        if let Some((marker, run, label)) = parse_fence_open(line) {
            out.extend(self.flush_table(opts));
            if self.effective_first_used(opts) > 0 {
                out.push(String::new());
            }
            let lang = if label.is_empty() {
                Language::Plain
            } else {
                detect_language(&label)
            };
            let chrome = chrome_color(opts.theme);
            let header_text = if label.trim().is_empty() {
                "┌─".to_owned()
            } else {
                format!("┌ {}", clean(label.trim()))
            };
            out.push(format!(
                "{}{}",
                opts.indent,
                colorize_literal(&header_text, chrome, false, opts.colour)
            ));
            self.fence = Some((marker, run, lang));
            self.emitted_any = true;
            return out;
        }

        if !self.table_lines.is_empty() {
            if self.table_lines.len() == 1 && parse_table_separator(line).is_none() {
                out.extend(self.flush_table(opts));
            } else if line.contains('|') && self.table_lines.len() < 200 {
                self.table_lines.push(line.to_owned());
                return out;
            } else {
                out.extend(self.flush_table(opts));
            }
        } else if line.trim_start().starts_with('|') && line.contains('|') {
            self.table_lines.push(line.to_owned());
            return out;
        }

        if line.trim().is_empty() {
            out.push(String::new());
            self.emitted_any = true;
            return out;
        }

        let preserve_lead = self.effective_first_used(opts) > 0 && line.starts_with(' ');
        for (b_idx, block) in parse_blocks(line).into_iter().enumerate() {
            let block = match block {
                Block::Paragraph { text } if preserve_lead && b_idx == 0 => Block::Paragraph {
                    text: format!(" {text}"),
                },
                other => other,
            };
            let lines = render_block(&block, self.effective_first_used(opts), opts);
            if !lines.is_empty() {
                self.emitted_any = true;
            }
            out.extend(lines);
        }
        out
    }

    pub fn push_chunk(&mut self, chunk: &str, opts: MarkdownRenderOptions) -> Vec<String> {
        let mut out = Vec::new();
        for ch in chunk.chars() {
            if ch == '\n' {
                let line = std::mem::take(&mut self.pending_line);
                out.extend(self.commit_line(&line, opts));
            } else if ch != '\r' {
                self.pending_line.push(ch);
            }
        }
        out
    }

    pub fn flush(&mut self, opts: MarkdownRenderOptions) -> Vec<String> {
        let mut out = Vec::new();
        if !self.pending_line.is_empty() {
            let tail = std::mem::take(&mut self.pending_line);
            if !self.table_lines.is_empty() && tail.contains('|') {
                self.table_lines.push(tail);
                out.extend(self.flush_table(opts));
                return out;
            }
            out.extend(self.flush_table(opts));
            out.extend(self.commit_line(&tail, opts));
        } else {
            out.extend(self.flush_table(opts));
        }
        if self.fence.take().is_some() {
            let chrome = chrome_color(opts.theme);
            out.push(format!(
                "{}{}",
                opts.indent,
                colorize_literal("└─", chrome, false, opts.colour)
            ));
            self.emitted_any = true;
        }
        out
    }

    pub fn preview_lines(&self, opts: MarkdownRenderOptions) -> Vec<String> {
        if self.pending_line.is_empty() && self.table_lines.is_empty() {
            return Vec::new();
        }
        let mut preview = Vec::new();
        for raw in self.table_lines.iter().rev().take(4).rev() {
            preview.push(format!(
                "{}{}",
                opts.indent,
                clean(raw.trim())
            ));
        }
        if !self.pending_line.is_empty() {
            if let Some((_, _, lang)) = self.fence {
                let chrome = chrome_color(opts.theme);
                let bar = colorize_literal("│ ", chrome, false, opts.colour);
                let inner_code_w = opts.code_width.saturating_sub(opts.indent.width() + 2).max(16);
                let clean_code = clean(&self.pending_line);
                let wrapped = wrap_highlighted_tokens_with_prefix(
                    "",
                    &clean_code,
                    lang,
                    inner_code_w,
                    inner_code_w,
                );
                for runs in wrapped {
                    let styled = render_code_tokens(&runs, opts.colour);
                    preview.push(format!("{}{bar}{styled}", opts.indent));
                }
            } else {
                let base_opt = MarkdownRenderOptions {
                    first_line_prefix_width: 0,
                    ..opts
                };
                for block in &parse_blocks(&self.pending_line) {
                    preview.extend(render_block(block, 0, base_opt));
                }
            }
        }
        preview
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn render(chunks: &[&str]) -> Vec<(Style, char)> {
        let mut parser = Markdown::default();
        let mut result = Vec::new();
        for chunk in chunks {
            for (style, text) in parser.push(chunk) {
                result.extend(text.chars().map(|c| (style, c)));
            }
        }
        for (style, text) in parser.flush() {
            result.extend(text.chars().map(|c| (style, c)));
        }
        result
    }
    #[test]
    fn streamed_markdown_retains_exact_text_and_style_across_every_split() {
        let text = "## Result\nA `value` and ``two ` ticks``.\n```rust\nlet x = 1;\n```\nDone.\n";
        let expected = render(&[text]);
        assert_eq!(expected.iter().map(|(_, c)| c).collect::<String>(), text);
        assert!(
            expected
                .iter()
                .any(|(s, c)| *s == Style::Heading && *c == 'R')
        );
        assert!(expected.iter().any(|(s, c)| *s == Style::Code && *c == 'x'));
        for (offset, _) in text.char_indices() {
            assert_eq!(render(&[&text[..offset], &text[offset..]]), expected);
        }
    }
    #[test]
    fn fences_require_matching_marker_and_length_and_no_closing_info_string() {
        let result = render(&["````rust\n```\n~~~\n````not-a-close\nstill code\n````\nbody\n"]);
        let body = result.iter().position(|(_, c)| *c == 'b').unwrap();
        assert_eq!(result[body].0, Style::Body);
        let still = result
            .windows(5)
            .position(|w| w.iter().map(|(_, c)| c).collect::<String>() == "still")
            .unwrap();
        assert_eq!(result[still].0, Style::Code);
    }
    #[test]
    fn incomplete_prefix_is_visible_and_does_not_grow_without_bound() {
        assert_eq!(
            render(&["##"]).iter().map(|(_, c)| c).collect::<String>(),
            "##"
        );
        let mut p = Markdown::default();
        let text = "#".repeat(10000);
        assert!(!p.push(&text).is_empty());
        assert!(p.prefix.len() <= 6);
    }

    fn opts(colour: bool, width: usize) -> MarkdownRenderOptions {
        MarkdownRenderOptions {
            available_width: width,
            code_width: width.saturating_sub(2),
            first_line_prefix_width: 0,
            indent: "    ",
            colour,
            osc8: colour,
            theme: colour.then(|| super::super::terminal::dark_theme_colors(true)),
        }
    }

    #[test]
    fn renders_headings_bold_italic_strikethrough_code_and_preserves_snake_case() {
        let md = "## Overview\n\nUse **bold**, *italic*, ***both***, ~~old~~, `inline_code`, and `snake_case_name` with normal_snake_case_var.";
        let styled = render_document(md, opts(true, 100)).join("\n");
        let plain = clean(&styled);
        assert!(!plain.contains("##"), "heading hashes remained: {plain}");
        assert!(!plain.contains("**"), "bold markers remained: {plain}");
        assert!(!plain.contains("~~"), "strike markers remained: {plain}");
        assert!(!plain.contains('`'), "backticks remained: {plain}");
        assert!(plain.contains("Overview"));
        assert!(plain.contains("normal_snake_case_var"), "snake_case mangled: {plain}");
        assert!(plain.contains("inline_code"));
        assert!(styled.contains("\x1b[1m"), "missing ANSI bold");
        assert!(styled.contains("\x1b[3m"), "missing ANSI italic");
        assert!(styled.contains("\x1b[9m"), "missing ANSI strikethrough");
    }

    #[test]
    fn renders_links_once_when_label_matches_url_and_uses_blue_underline_osc8() {
        let md = "Visit [https://asodya.com/docs](https://asodya.com/docs) or [Asodya](https://asodya.com) or https://example.org/path.";
        let styled = render_document(md, opts(true, 120)).join("\n");
        let plain = clean(&styled);
        assert_eq!(plain.matches("https://asodya.com/docs").count(), 1, "duplicated URL: {plain}");
        assert!(!plain.contains("[https://"), "raw markdown link remained: {plain}");
        assert!(styled.contains("\x1b[4m"), "missing underline SGR: {styled:?}");
        assert!(styled.contains("\x1b]8;;https://asodya.com\x07"), "missing OSC 8: {styled:?}");

        let no_color = render_document(md, opts(false, 120)).join("\n");
        assert!(!no_color.contains('\x1b'), "NO_COLOR emitted escape sequence: {no_color:?}");
        assert_eq!(no_color.matches("https://asodya.com/docs").count(), 1);
        assert!(no_color.contains("Asodya (https://asodya.com)"));
    }

    #[test]
    fn renders_nested_lists_checkboxes_blockquotes_rules_fenced_code_and_tables() {
        let md = "\
- Top item
  - Nested bullet
- [ ] Pending task
- [x] Done task
1. Ordered step

> Quoted insight

---

```rust
let value = 42;
```

| Name | Align | Score |
| :--- | :---: | ---: |
| **Alpha** | center | 10 |
| `beta_col` | mid | 200 |
";
        let styled = render_document(md, opts(true, 80)).join("\n");
        let plain = clean(&styled);
        assert!(plain.contains("• Top item"));
        assert!(plain.contains("◦ Nested bullet"));
        assert!(plain.contains("☐ Pending task"));
        assert!(plain.contains("☑ Done task"));
        assert!(plain.contains("1. Ordered step"));
        assert!(plain.contains("│ Quoted insight"));
        assert!(plain.contains("────────"));
        assert!(plain.contains("┌ rust"));
        assert!(plain.contains("│ let value = 42;"));
        assert!(plain.contains("└─"));
        assert!(plain.contains("┌"));
        assert!(plain.contains("┬"));
        assert!(plain.contains("├"));
        assert!(plain.contains("┴"));
        assert!(plain.contains("Alpha"));
        assert!(plain.contains("beta_col"));
        for line in plain.lines() {
            assert!(line.width() <= 80, "line overflowed 80 cols: {line:?}");
        }
    }

    #[test]
    fn streaming_markdown_buffers_table_until_complete_and_flushes_cleanly() {
        let mut stream = MarkdownStream::default();
        let o = opts(true, 80);
        let chunks = [
            "Intro line with **bold**\n\n",
            "| Col A | Col B |\n",
            "| --- | --- |\n",
            "| one | two |\n",
            "\nAfter table.",
        ];
        let mut out = Vec::new();
        for c in chunks {
            out.extend(stream.push_chunk(c, o));
        }
        out.extend(stream.flush(o));
        let plain = clean(&out.join("\n"));
        assert!(plain.contains("Intro line with bold"));
        assert!(!plain.contains("**bold**"));
        assert!(plain.contains("┌"));
        assert!(plain.contains("│ one"));
        assert!(plain.contains("After table."));
    }
}
