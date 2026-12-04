//! Welcome identity derived from the original Asodya image, never hand-drawn.
//!
//! The checked-in 16x8 grids were prepared from `assets/asodya-logo.png` with
//! Chafa: --format=symbols --symbols=half --size=16x8 --animate=off --threads=1
//! --work=7 --optimize=0 --polite=on, using --colors=full or --colors=256.
//! Building and running Cortex require no image converter. These trusted assets
//! contain SGR color instructions only; model and service text never uses this
//! path. Pixel protocols need emulator-specific verification before adoption.

use crate::core::settings;
use std::io::{self, Write};

const TRUECOLOR: &str = include_str!("../../../assets/asodya-logo-truecolor.ansi");
const INDEXED: &str = include_str!("../../../assets/asodya-logo-256.ansi");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogoMode {
    Text,
    Truecolor,
    Indexed,
}

fn logo_mode(
    columns: u16,
    height: u16,
    colour: bool,
    term: &str,
    colorterm: &str,
    locale: &str,
) -> LogoMode {
    let locale = locale.to_ascii_lowercase();
    if !colour
        || columns < 64
        || height < 16
        || term.is_empty()
        || term == "dumb"
        || (!locale.is_empty() && !locale.contains("utf-8") && !locale.contains("utf8"))
    {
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
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.is_empty())
        .unwrap_or_default();
    let mode = logo_mode(
        columns,
        height,
        colour,
        &std::env::var("TERM").unwrap_or_default(),
        &std::env::var("COLORTERM").unwrap_or_default(),
        &locale,
    );
    render(out, columns, mode)
}

fn render(out: &mut impl Write, columns: u16, mode: LogoMode) -> io::Result<()> {
    match mode {
        LogoMode::Text => {
            let name = format!("{} {}", settings::APP_NAME, settings::VERSION);
            let gutter = if columns >= 20 { "  " } else { "" };
            let width = usize::from(columns.saturating_sub(gutter.len() as u16 + 1).max(1));
            let text: String = name.chars().take(width).collect();
            write!(out, "\r{gutter}{text}\r\n\r\n")?;
        }
        LogoMode::Truecolor | LogoMode::Indexed => {
            let image = if mode == LogoMode::Truecolor {
                TRUECOLOR
            } else {
                INDEXED
            };
            for (row, pixels) in image.lines().enumerate() {
                write!(out, "\r  {pixels}\x1b[0m")?;
                if row == 3 {
                    write!(
                        out,
                        "  \x1b[1m{}\x1b[0m {}",
                        settings::APP_NAME,
                        settings::VERSION
                    )?;
                }
                write!(out, "\r\n")?;
            }
            write!(out, "\r\n")?;
        }
    }
    out.flush()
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
        for grid in [TRUECOLOR, INDEXED] {
            let plain = strip_sgr(grid);
            assert_eq!(plain.lines().count(), 8);
            assert!(plain.lines().all(|line| line.width() == 16));
        }
    }

    #[test]
    fn welcome_respects_geometry_color_preference_and_terminal_capabilities() {
        for (columns, height, colour, term, palette, locale) in [
            (42, 16, true, "xterm-256color", "truecolor", "en_US.UTF-8"),
            (80, 12, true, "xterm-256color", "truecolor", "en_US.UTF-8"),
            (80, 24, false, "xterm-256color", "truecolor", "en_US.UTF-8"),
            (80, 24, true, "dumb", "truecolor", "en_US.UTF-8"),
            (80, 24, true, "xterm", "", "en_US.UTF-8"),
            (80, 24, true, "xterm-256color", "truecolor", "C"),
        ] {
            assert_eq!(
                logo_mode(columns, height, colour, term, palette, locale),
                LogoMode::Text
            );
        }
        assert_eq!(
            logo_mode(80, 24, true, "xterm-256color", "truecolor", "th_TH.UTF-8"),
            LogoMode::Truecolor
        );
        assert_eq!(
            logo_mode(80, 24, true, "xterm-256color", "", "C.UTF-8"),
            LogoMode::Indexed
        );
    }

    #[test]
    fn rendered_identity_is_compact_and_plain_mode_has_no_escape_sequences() {
        for mode in [LogoMode::Text, LogoMode::Truecolor, LogoMode::Indexed] {
            let mut output = Vec::new();
            render(&mut output, 80, mode).unwrap();
            let text = String::from_utf8(output).unwrap();
            assert_eq!(text.matches(settings::APP_NAME).count(), 1);
            assert!(strip_sgr(&text).lines().all(|line| line.width() < 80));
            if mode == LogoMode::Text {
                assert!(!text.contains('\x1b'));
            } else {
                assert_eq!(text.lines().count(), 9);
            }
        }
        let mut output = Vec::new();
        render(&mut output, 4, LogoMode::Text).unwrap();
        assert!(
            String::from_utf8(output)
                .unwrap()
                .lines()
                .all(|line| line.width() < 4)
        );
    }
}
