//! Welcome identity derived from the original Asodya image, never hand-drawn.
//!
//! The owner selected the dense, foreground-only ASCII32 and ASCII40 studies.
//! Both come from `assets/asodya-logo.png`, using Chafa --format=symbols
//! --symbols=ascii --fill=ascii --fg-only --colors=full --size=32x16 (or 40x20)
//! --animate=off --threads=1 --work=9 --optimize=0 --polite=on --preprocess=on.
//! Indexed assets preserve every glyph, mapping RGB instructions to the nearest
//! xterm color cube/grayscale entry. The rejected solid and coarse variants are
//! not shipped.
//! Building and running Cortex require no image converter. These trusted assets
//! contain SGR color instructions only; model and service text never uses this
//! path. Pixel protocols need emulator-specific verification before adoption.

use crate::core::settings;
use crate::core::terminal_text::clean;
use std::io::{self, Write};
use unicode_width::UnicodeWidthStr;

const TRUECOLOR: &str = include_str!("../../../assets/asodya-logo-32x16-truecolor.ansi");
const INDEXED: &str = include_str!("../../../assets/asodya-logo-32x16-256.ansi");
const LARGE_TRUECOLOR: &str = include_str!("../../../assets/asodya-logo-40x20-truecolor.ansi");
const LARGE_INDEXED: &str = include_str!("../../../assets/asodya-logo-40x20-256.ansi");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogoMode {
    Text,
    Truecolor,
    Indexed,
}

fn logo_mode(columns: u16, height: u16, colour: bool, term: &str, colorterm: &str) -> LogoMode {
    if !colour || columns < 56 || height < 22 || term.is_empty() || term == "dumb" {
        return LogoMode::Text;
    }
    if matches!(colorterm, "truecolor" | "24bit") {
        LogoMode::Truecolor
    } else if term.contains("256color") || term == "xterm-kitty" {
        LogoMode::Indexed
    } else {
        LogoMode::Text
    }
}

/// A compact welcome which leaves room for the first editable prompt.
///
/// The caller supplies the existing color preference, including NO_COLOR. No
/// graphics-protocol query consumes keys from the controller's event reader.
pub fn welcome(out: &mut impl Write, columns: u16, height: u16, colour: bool) -> io::Result<()> {
    welcome_with_metadata(out, columns, height, colour, None)
}

pub fn welcome_with_metadata(
    out: &mut impl Write,
    columns: u16,
    height: u16,
    colour: bool,
    permissions: Option<&str>,
) -> io::Result<()> {
    let mode = logo_mode(
        columns,
        height,
        colour,
        &std::env::var("TERM").unwrap_or_default(),
        &std::env::var("COLORTERM").unwrap_or_default(),
    );
    render(out, columns, height, mode, permissions)
}

fn render(
    out: &mut impl Write,
    columns: u16,
    height: u16,
    mode: LogoMode,
    permissions: Option<&str>,
) -> io::Result<()> {
    match mode {
        LogoMode::Text => {
            let name = format!("{} {}", settings::APP_NAME, settings::VERSION);
            let gutter = if columns >= 20 { "  " } else { "" };
            let width = usize::from(columns.saturating_sub(gutter.len() as u16 + 1).max(1));
            let text: String = name.chars().take(width).collect();
            write!(out, "\r{gutter}{text}\r\n")?;
            if let Some(permissions) = permissions {
                let mode = clipped_cells(&format!("Permissions  {}", clean(permissions)), width);
                write!(out, "{gutter}{mode}\r\n")?;
            }
            write!(out, "\r\n")?;
        }
        LogoMode::Truecolor | LogoMode::Indexed => {
            let large = columns >= 80 && height >= 32;
            let image_columns = if large { 40 } else { 32 };
            let image = match (mode, large) {
                (LogoMode::Truecolor, false) => TRUECOLOR,
                (LogoMode::Truecolor, true) => LARGE_TRUECOLOR,
                (_, false) => INDEXED,
                (_, true) => LARGE_INDEXED,
            };
            let middle = image.lines().count() / 2 - 1;
            for (row, pixels) in image.lines().enumerate() {
                write!(out, "\r  {pixels}\x1b[0m")?;
                if row == middle {
                    write!(out, "  \x1b[1m{}\x1b[0m", settings::APP_NAME)?;
                    write!(out, " \x1b[2mv{}\x1b[0m", settings::VERSION)?;
                } else if row == middle + 1 {
                    write!(out, "  ")?;
                    write_metadata(out, columns, 2 + image_columns + 2, &current_directory())?;
                } else if row == middle + 2
                    && let Some(permissions) = permissions
                {
                    write!(out, "  ")?;
                    write_metadata(
                        out,
                        columns,
                        2 + image_columns + 2,
                        &format!("Permissions  {permissions}"),
                    )?;
                }
                write!(out, "\r\n")?;
            }
            write!(out, "\r\n")?;
        }
    }
    out.flush()
}

fn write_metadata(
    out: &mut impl Write,
    columns: u16,
    start_column: usize,
    value: &str,
) -> io::Result<()> {
    let available = usize::from(columns).saturating_sub(start_column + 1);
    let value = clipped_cells(&clean(value), available);
    if !value.is_empty() {
        write!(out, "\x1b[2m{value}\x1b[0m")?;
    }
    Ok(())
}

fn clipped_cells(text: &str, cells: usize) -> String {
    let mut output = String::new();
    for character in text.chars() {
        let mut next = output.clone();
        next.push(character);
        if next.width() > cells {
            break;
        }
        output = next;
    }
    output
}

fn current_directory() -> String {
    let Ok(directory) = std::env::current_dir() else {
        return String::new();
    };
    let path = directory.to_string_lossy();
    if let Ok(home) = std::env::var("HOME") {
        if path == home {
            return "~".to_owned();
        }
        if let Some(suffix) = path.strip_prefix(&home)
            && (suffix.starts_with('/') || suffix.is_empty())
        {
            return format!("~{suffix}");
        }
    }
    path.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use unicode_width::UnicodeWidthStr;

    fn strip_sgr(value: &str) -> String {
        let mut plain = String::new();
        let mut chars = value.chars();
        while let Some(character) = chars.next() {
            // CR returns the terminal cursor to column zero; it occupies no cell.
            if character == '\r' {
                continue;
            }
            if character != '\x1b' {
                plain.push(character);
                continue;
            }
            assert_eq!(chars.next(), Some('['));
            loop {
                match chars.next() {
                    Some('m') => break,
                    Some(c) if c.is_ascii_digit() || c == ';' => {}
                    other => panic!("Only trusted SGR instructions are allowed: {other:?}"),
                }
            }
        }
        plain
    }

    #[test]
    fn embedded_brand_retains_the_original_image_and_bounded_color_grids() {
        let png = include_bytes!("../../../assets/asodya-logo.png");
        assert_eq!(
            format!("{:x}", Sha256::digest(png)),
            "6bd9b1d281521245729728dc815957d451d8c10b3cc1882e131f2eee36148d54"
        );
        for (rgb, indexed, width, height) in [
            (TRUECOLOR, INDEXED, 32, 16),
            (LARGE_TRUECOLOR, LARGE_INDEXED, 40, 20),
        ] {
            let plain = strip_sgr(rgb);
            assert_eq!(plain, strip_sgr(indexed));
            assert!(plain.is_ascii());
            assert_eq!(plain.lines().count(), height);
            assert!(plain.lines().all(|line| line.width() == width));
        }
    }

    #[test]
    fn welcome_respects_geometry_color_preference_and_terminal_capabilities() {
        for (columns, height, colour, term, palette) in [
            (42, 16, true, "xterm-256color", "truecolor"),
            (80, 12, true, "xterm-256color", "truecolor"),
            (80, 24, false, "xterm-256color", "truecolor"),
            (80, 24, true, "dumb", "truecolor"),
            (80, 24, true, "xterm", ""),
        ] {
            assert_eq!(
                logo_mode(columns, height, colour, term, palette),
                LogoMode::Text
            );
        }
        assert_eq!(
            logo_mode(80, 24, true, "xterm-256color", "truecolor"),
            LogoMode::Truecolor
        );
        assert_eq!(
            logo_mode(80, 24, true, "xterm-256color", ""),
            LogoMode::Indexed
        );
    }

    #[test]
    fn compact_plain_header_keeps_execution_mode_visible() {
        let mut output = Vec::new();
        render(&mut output, 42, 16, LogoMode::Text, Some("full access")).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("Permissions  full access"));
        assert!(!text.contains('\x1b'));
        assert!(text.lines().all(|line| line.width() < 42));
    }

    #[test]
    fn rendered_identity_is_compact_and_plain_mode_has_no_escape_sequences() {
        for mode in [LogoMode::Text, LogoMode::Truecolor, LogoMode::Indexed] {
            let mut output = Vec::new();
            render(&mut output, 80, 24, mode, None).unwrap();
            let text = String::from_utf8(output).unwrap();
            assert_eq!(text.matches(settings::APP_NAME).count(), 1);
            assert!(strip_sgr(&text).lines().all(|line| line.width() < 80));
            if mode == LogoMode::Text {
                assert!(!text.contains('\x1b'));
            } else {
                assert_eq!(text.lines().count(), 17);
            }
        }
        let mut output = Vec::new();
        render(&mut output, 4, 8, LogoMode::Text, None).unwrap();
        assert!(
            strip_sgr(&String::from_utf8(output).unwrap())
                .lines()
                .all(|line| line.width() < 4)
        );
        let mut output = Vec::new();
        render(&mut output, 120, 40, LogoMode::Truecolor, None).unwrap();
        assert_eq!(String::from_utf8(output).unwrap().lines().count(), 21);
    }
}
