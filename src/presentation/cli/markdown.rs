//! Streaming presentation only: retain every character, including Markdown.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Style {
    #[default]
    Body,
    Heading,
    Code,
    Fence,
}

#[derive(Default)]
pub(super) struct Markdown {
    prefix: String,
    kind: Option<Style>,
    fence: Option<(char, usize)>,
    fence_line: Option<FenceLine>,
    inline: Option<usize>,
    ticks: usize,
}

struct FenceLine {
    marker: char,
    run: usize,
    tail: bool,
    invalid_close: bool,
}

impl Markdown {
    pub fn push(&mut self, text: &str) -> Vec<(Style, String)> {
        let mut output = Vec::new();
        for c in text.chars() {
            if self.kind.is_none() {
                self.prefix.push(c);
                let prefix = self.prefix.trim_start_matches(' ');
                let spaces = self.prefix.len() - prefix.len();
                if c != '\n' && spaces <= 3 {
                    if prefix.is_empty()
                        || (prefix.chars().all(|c| c == '#') && prefix.len() <= 6)
                        || (matches!(prefix.chars().next(), Some('`' | '~'))
                            && prefix.chars().all(|c| Some(c) == prefix.chars().next())
                            && prefix.len() < 3)
                    {
                        continue;
                    }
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
}
