//! Lightweight zero-dependency syntax tokenizer for code fences and diff hunks.
//! Deterministic O(n) line-by-line lexer; respects NO_COLOR and sanitizes control sequences.

use crate::core::terminal_text::clean;
use crossterm::{
    queue,
    style::{Color, ResetColor, SetBackgroundColor, SetForegroundColor},
};
use std::io::{self, Write};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    Rust,
    Python,
    JavaScript,
    Json,
    YamlToml,
    Bash,
    Sql,
    Markdown,
    Plain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Plain,
    Keyword,
    Type,
    StringLit,
    Comment,
    Number,
}

pub fn detect_language(hint: &str) -> Language {
    let trimmed = hint.trim().to_ascii_lowercase();
    let tag = trimmed
        .rsplit('/')
        .next()
        .unwrap_or(&trimmed)
        .rsplit('.')
        .next()
        .unwrap_or(&trimmed);
    match tag {
        "rs" | "rust" => Language::Rust,
        "py" | "python" | "pyi" => Language::Python,
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "javascript" | "typescript" => {
            Language::JavaScript
        }
        "json" | "jsonc" => Language::Json,
        "yml" | "yaml" | "toml" | "ini" | "cfg" => Language::YamlToml,
        "sh" | "bash" | "zsh" | "shell" => Language::Bash,
        "sql" => Language::Sql,
        "md" | "markdown" => Language::Markdown,
        _ => Language::Plain,
    }
}

pub fn tokenize_line(line: &str, lang: Language) -> Vec<(TokenKind, String)> {
    let sanitized = clean(line);
    if lang == Language::Plain || sanitized.is_empty() {
        return vec![(TokenKind::Plain, sanitized)];
    }
    if lang == Language::Markdown {
        let trimmed = sanitized.trim_start();
        if trimmed.starts_with('#') {
            return vec![(TokenKind::Keyword, sanitized)];
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            return vec![(TokenKind::Comment, sanitized)];
        }
    }

    let bytes = sanitized.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;

    let push_token = |tokens: &mut Vec<(TokenKind, String)>, kind: TokenKind, slice: &str| {
        if slice.is_empty() {
            return;
        }
        if let Some((last_kind, last_text)) = tokens.last_mut()
            && *last_kind == kind
        {
            last_text.push_str(slice);
        } else {
            tokens.push((kind, slice.to_owned()));
        }
    };

    while i < bytes.len() {
        let rest = &sanitized[i..];

        // Line comments by language
        let is_comment = match lang {
            Language::Rust | Language::JavaScript => rest.starts_with("//"),
            Language::Python | Language::YamlToml | Language::Bash => rest.starts_with('#'),
            Language::Sql => rest.starts_with("--"),
            _ => false,
        };
        if is_comment {
            push_token(&mut tokens, TokenKind::Comment, rest);
            break;
        }

        // Quoted strings
        let b = bytes[i];
        if b == b'"' || b == b'\'' || (b == b'`' && matches!(lang, Language::JavaScript | Language::Bash | Language::Markdown)) {
            let quote = b;
            let start = i;
            i += 1;
            let mut escaped = false;
            while i < bytes.len() {
                let cur = bytes[i];
                if escaped {
                    escaped = false;
                } else if cur == b'\\' && quote != b'`' {
                    escaped = true;
                } else if cur == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            while i < bytes.len() && !sanitized.is_char_boundary(i) {
                i += 1;
            }
            push_token(&mut tokens, TokenKind::StringLit, &sanitized[start..i]);
            continue;
        }

        // Numbers (start at non-identifier boundary)
        if b.is_ascii_digit()
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'.' | b'_'))
            {
                i += 1;
            }
            push_token(&mut tokens, TokenKind::Number, &sanitized[start..i]);
            continue;
        }

        // Identifiers / keywords
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-')
            {
                if bytes[i] == b'-' && !matches!(lang, Language::YamlToml | Language::Bash) {
                    break;
                }
                i += 1;
            }
            let ident = &sanitized[start..i];
            let kind = classify_identifier(ident, lang, &sanitized[i..]);
            push_token(&mut tokens, kind, ident);
            continue;
        }

        // Single UTF-8 char of punctuation/whitespace
        let ch_len = rest.chars().next().map_or(1, char::len_utf8);
        push_token(&mut tokens, TokenKind::Plain, &sanitized[i..i + ch_len]);
        i += ch_len;
    }

    if tokens.is_empty() {
        tokens.push((TokenKind::Plain, sanitized));
    }
    tokens
}

fn classify_identifier(ident: &str, lang: Language, trailing: &str) -> TokenKind {
    match lang {
        Language::Rust => {
            if matches!(
                ident,
                "fn" | "let"
                    | "mut"
                    | "pub"
                    | "struct"
                    | "enum"
                    | "impl"
                    | "trait"
                    | "for"
                    | "in"
                    | "while"
                    | "loop"
                    | "if"
                    | "else"
                    | "match"
                    | "return"
                    | "use"
                    | "mod"
                    | "crate"
                    | "const"
                    | "static"
                    | "async"
                    | "await"
                    | "where"
                    | "type"
                    | "self"
                    | "Self"
                    | "true"
                    | "false"
            ) {
                TokenKind::Keyword
            } else if matches!(
                ident,
                "Option"
                    | "Result"
                    | "Vec"
                    | "String"
                    | "str"
                    | "bool"
                    | "usize"
                    | "isize"
                    | "u8"
                    | "u16"
                    | "u32"
                    | "u64"
                    | "i8"
                    | "i16"
                    | "i32"
                    | "i64"
                    | "f32"
                    | "f64"
            ) || ident.starts_with(|c: char| c.is_ascii_uppercase())
            {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Language::Python => {
            if matches!(
                ident,
                "def"
                    | "class"
                    | "import"
                    | "from"
                    | "as"
                    | "if"
                    | "elif"
                    | "else"
                    | "for"
                    | "while"
                    | "in"
                    | "return"
                    | "yield"
                    | "with"
                    | "try"
                    | "except"
                    | "finally"
                    | "raise"
                    | "pass"
                    | "break"
                    | "continue"
                    | "and"
                    | "or"
                    | "not"
                    | "is"
                    | "async"
                    | "await"
                    | "lambda"
                    | "True"
                    | "False"
                    | "None"
            ) {
                TokenKind::Keyword
            } else if matches!(
                ident,
                "int" | "str" | "float" | "bool" | "list" | "dict" | "set" | "tuple" | "Path"
            ) {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Language::JavaScript => {
            if matches!(
                ident,
                "function"
                    | "const"
                    | "let"
                    | "var"
                    | "if"
                    | "else"
                    | "for"
                    | "while"
                    | "return"
                    | "import"
                    | "export"
                    | "from"
                    | "default"
                    | "async"
                    | "await"
                    | "try"
                    | "catch"
                    | "finally"
                    | "throw"
                    | "new"
                    | "class"
                    | "extends"
                    | "interface"
                    | "type"
                    | "true"
                    | "false"
                    | "null"
                    | "undefined"
            ) {
                TokenKind::Keyword
            } else if matches!(ident, "string" | "number" | "boolean" | "Promise" | "Array") {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Language::Json => {
            if matches!(ident, "true" | "false" | "null") {
                TokenKind::Keyword
            } else {
                TokenKind::Plain
            }
        }
        Language::YamlToml => {
            if matches!(ident, "true" | "false" | "null") {
                TokenKind::Keyword
            } else if trailing.trim_start().starts_with([':', '=']) {
                TokenKind::Type
            } else {
                TokenKind::Plain
            }
        }
        Language::Bash => {
            if matches!(
                ident,
                "if" | "then"
                    | "else"
                    | "elif"
                    | "fi"
                    | "for"
                    | "while"
                    | "do"
                    | "done"
                    | "case"
                    | "esac"
                    | "in"
                    | "function"
                    | "export"
                    | "local"
                    | "return"
                    | "exit"
                    | "true"
                    | "false"
            ) {
                TokenKind::Keyword
            } else {
                TokenKind::Plain
            }
        }
        Language::Sql => {
            let upper = ident.to_ascii_uppercase();
            if matches!(
                upper.as_str(),
                "SELECT"
                    | "FROM"
                    | "WHERE"
                    | "INSERT"
                    | "INTO"
                    | "VALUES"
                    | "UPDATE"
                    | "SET"
                    | "DELETE"
                    | "CREATE"
                    | "ALTER"
                    | "DROP"
                    | "TABLE"
                    | "INDEX"
                    | "JOIN"
                    | "LEFT"
                    | "INNER"
                    | "ON"
                    | "AND"
                    | "OR"
                    | "NOT"
                    | "NULL"
                    | "AS"
                    | "ORDER"
                    | "BY"
                    | "GROUP"
                    | "LIMIT"
                    | "RETURNING"
            ) {
                TokenKind::Keyword
            } else {
                TokenKind::Plain
            }
        }
        Language::Markdown | Language::Plain => TokenKind::Plain,
    }
}

fn token_color(kind: TokenKind) -> Option<Color> {
    match kind {
        TokenKind::Plain => None,
        TokenKind::Keyword => Some(Color::Magenta),
        TokenKind::Type => Some(Color::Cyan),
        TokenKind::StringLit => Some(Color::Green),
        TokenKind::Comment => Some(Color::DarkGrey),
        TokenKind::Number => Some(Color::Yellow),
    }
}

pub fn render_token_runs(
    out: &mut impl Write,
    runs: &[(TokenKind, String)],
    colour: bool,
) -> io::Result<()> {
    for (kind, slice) in runs {
        if !colour {
            write!(out, "{slice}")?;
            continue;
        }
        if let Some(color) = token_color(*kind) {
            queue!(out, SetForegroundColor(color))?;
            write!(out, "{slice}")?;
            queue!(out, ResetColor)?;
        } else {
            write!(out, "{slice}")?;
        }
    }
    Ok(())
}

/// Soft-wraps a single syntax-tokenized line into display rows up to `max_cols`,
/// preserving token kinds across wrapped boundaries and breaking at whitespace
/// when a clean break point exists.
#[cfg_attr(not(test), allow(dead_code))]
pub fn wrap_highlighted_tokens(
    line: &str,
    lang: Language,
    max_cols: usize,
) -> Vec<Vec<(TokenKind, String)>> {
    wrap_highlighted_tokens_with_prefix("", line, lang, max_cols, max_cols)
}

pub fn wrap_highlighted_tokens_with_prefix(
    prefix: &str,
    suffix: &str,
    lang: Language,
    first_row_remaining: usize,
    max_cols: usize,
) -> Vec<Vec<(TokenKind, String)>> {
    let cont_limit = max_cols.max(1);
    let first_limit = first_row_remaining;
    let combined = if prefix.is_empty() {
        std::borrow::Cow::Borrowed(suffix)
    } else {
        std::borrow::Cow::Owned(format!("{prefix}{suffix}"))
    };
    let tokens = tokenize_line(&combined, lang);
    let prefix_bytes = prefix.len();
    let mut byte_pos = 0usize;
    let mut graphemes: Vec<(TokenKind, String, usize, bool)> = Vec::new();
    for (kind, text) in tokens {
        let tok_start = byte_pos;
        let tok_end = byte_pos + text.len();
        byte_pos = tok_end;
        if tok_end <= prefix_bytes {
            continue;
        }
        let slice = if tok_start < prefix_bytes {
            &text[prefix_bytes - tok_start..]
        } else {
            &text
        };
        for g in slice.graphemes(true) {
            let w = g.width();
            let ws = g.chars().all(char::is_whitespace);
            graphemes.push((kind, g.to_owned(), w, ws));
        }
    }
    if graphemes.is_empty() {
        return vec![Vec::new()];
    }

    let push_runs = |slice: &[(TokenKind, String, usize, bool)]| -> Vec<(TokenKind, String)> {
        let mut runs: Vec<(TokenKind, String)> = Vec::new();
        for (kind, g, _, _) in slice {
            if let Some((last_kind, last_text)) = runs.last_mut()
                && *last_kind == *kind
            {
                last_text.push_str(g);
            } else {
                runs.push((*kind, g.clone()));
            }
        }
        runs
    };

    let mut rows = Vec::new();
    let mut start = 0usize;
    let first_word_width: usize = graphemes
        .iter()
        .take_while(|(_, _, _, ws)| !*ws)
        .map(|(_, _, w, _)| *w)
        .sum();
    if first_limit < first_word_width && first_word_width <= cont_limit && !prefix.is_empty() {
        // Current row cannot fit the next non-whitespace word; start it on a new line.
        rows.push(Vec::new());
    }

    while start < graphemes.len() {
        let limit = if rows.is_empty() {
            first_limit.max(1)
        } else {
            cont_limit
        };
        let mut col = 0usize;
        let mut end = start;
        let mut last_ws_end: Option<usize> = None;
        while end < graphemes.len() {
            let (_, _, w, ws) = &graphemes[end];
            if col + *w > limit && end > start {
                break;
            }
            col += *w;
            end += 1;
            if *ws {
                last_ws_end = Some(end);
            }
        }
        let split_at = if end < graphemes.len() {
            if let Some(ws_end) = last_ws_end
                && ws_end > start
            {
                ws_end
            } else {
                end
            }
        } else {
            end
        };
        rows.push(push_runs(&graphemes[start..split_at]));
        start = split_at;
    }
    rows
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn render_highlighted(
    out: &mut impl Write,
    line: &str,
    lang: Language,
    colour: bool,
) -> io::Result<()> {
    if !colour {
        return write!(out, "{}", clean(line));
    }
    render_token_runs(out, &tokenize_line(line, lang), true)
}

pub fn render_diff_code(
    out: &mut impl Write,
    code: &str,
    lang: Language,
    colour: bool,
    line_fg: Option<Color>,
    line_bg: Option<Color>,
) -> io::Result<()> {
    if !colour {
        return write!(out, "{}", clean(code));
    }
    if let Some(bg) = line_bg {
        queue!(out, SetBackgroundColor(bg))?;
    }
    for (kind, slice) in tokenize_line(code, lang) {
        let fg = match (line_fg, kind) {
            (Some(base), TokenKind::Plain) => Some(base),
            (Some(_), TokenKind::Keyword | TokenKind::Type) => line_fg,
            (Some(_), TokenKind::Comment) => Some(Color::DarkGrey),
            (Some(base), _) => Some(base),
            (None, _) => token_color(kind),
        };
        if let Some(fg) = fg {
            queue!(out, SetForegroundColor(fg))?;
        } else {
            queue!(out, SetForegroundColor(Color::Reset))?;
        }
        write!(out, "{slice}")?;
    }
    queue!(out, ResetColor)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_supported_languages_from_paths_and_fences() {
        assert_eq!(detect_language("src/main.rs"), Language::Rust);
        assert_eq!(detect_language("validate.py"), Language::Python);
        assert_eq!(detect_language("index.tsx"), Language::JavaScript);
        assert_eq!(detect_language("Cargo.toml"), Language::YamlToml);
        assert_eq!(detect_language("schema.json"), Language::Json);
        assert_eq!(detect_language("install.sh"), Language::Bash);
        assert_eq!(detect_language("026_work.sql"), Language::Sql);
        assert_eq!(detect_language("README.md"), Language::Markdown);
        assert_eq!(detect_language("notes.txt"), Language::Plain);
    }

    #[test]
    fn tokenizes_rust_and_respects_no_color() {
        let tokens = tokenize_line("pub fn count() -> usize { 42 } // ok", Language::Rust);
        assert!(tokens.iter().any(|(k, t)| *k == TokenKind::Keyword && t == "pub"));
        assert!(tokens.iter().any(|(k, t)| *k == TokenKind::Type && t == "usize"));
        assert!(tokens.iter().any(|(k, t)| *k == TokenKind::Number && t == "42"));
        assert!(tokens.iter().any(|(k, t)| *k == TokenKind::Comment && t == "// ok"));

        let mut plain = Vec::new();
        render_highlighted(&mut plain, "let x = \"hi\";", Language::Rust, false).unwrap();
        let text = String::from_utf8(plain).unwrap();
        assert!(!text.contains("\x1b["));
        assert_eq!(text, "let x = \"hi\";");
    }

    #[test]
    fn strips_raw_ansi_from_untrusted_code_lines() {
        let mut out = Vec::new();
        render_highlighted(
            &mut out,
            "let x = \"\x1b[31mred\x1b[0m\";",
            Language::Rust,
            false,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("\x1b[31m"));
    }

    #[test]
    fn soft_wraps_long_highlighted_lines_preserving_token_kinds() {
        let line = "pub fn very_long_function_name_for_layout_check(alpha: String, beta: usize) -> Result<Vec<String>, usize> { Ok(vec![alpha]) } // trailing comment that wraps across multiple terminal rows cleanly";
        let rows = wrap_highlighted_tokens(line, Language::Rust, 60);
        assert!(rows.len() >= 4);
        let joined: String = rows
            .iter()
            .flat_map(|row| row.iter().map(|(_, s)| s.as_str()))
            .collect();
        assert_eq!(joined, line);
        assert!(rows.iter().all(|row| {
            let width: usize = row.iter().map(|(_, s)| s.width()).sum();
            width <= 60
        }));
        assert!(rows.last().unwrap().iter().all(|(k, _)| *k == TokenKind::Comment));
    }
}
