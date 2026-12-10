//! Model text cannot execute terminal control sequences, including split OSC data.

#[derive(Default)]
enum Escape {
    #[default]
    Text,
    Start,
    Csi,
    Osc,
    OscEnd,
}

#[derive(Default)]
pub struct TerminalText {
    state: Escape,
}

impl TerminalText {
    pub fn push(&mut self, text: &str) -> String {
        let mut output = String::new();
        for character in text.chars() {
            match self.state {
                Escape::Text => match character {
                    '\x1b' => self.state = Escape::Start,
                    '\n' => output.push('\n'),
                    '\t' => output.push('\t'),
                    c if c.is_control()
                        || matches!(c,'\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}') =>
                        {}
                    c => output.push(c),
                },
                Escape::Start => {
                    self.state = match character {
                        '[' => Escape::Csi,
                        ']' | 'P' | '_' | '^' => Escape::Osc,
                        _ => Escape::Text,
                    }
                }
                Escape::Csi => {
                    if ('\u{40}'..='\u{7e}').contains(&character) {
                        self.state = Escape::Text;
                    }
                }
                Escape::Osc => match character {
                    '\x07' => self.state = Escape::Text,
                    '\x1b' => self.state = Escape::OscEnd,
                    _ => {}
                },
                Escape::OscEnd => {
                    self.state = if character == '\\' {
                        Escape::Text
                    } else {
                        Escape::Osc
                    }
                }
            }
        }
        output
    }
}

pub fn clean(text: &str) -> String {
    TerminalText::default().push(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strips_split_clipboard_and_colour_controls_but_keeps_thai() {
        let mut cleaner = TerminalText::default();
        assert_eq!(cleaner.push("hello\x1b]52;c;"), "hello");
        assert_eq!(cleaner.push("hidden\x07 สวัสดี\x1b["), " สวัสดี");
        assert_eq!(cleaner.push("31mworld\x1b[0m\n"), "world\n");
        assert_eq!(clean("\u{202e}text\r\n\t"), "text\n\t");
    }
}

/// Presentation-only masking. Never changes argv, approval authority, file
/// contents, or the tool result submitted to Cortex.
fn redact_authorization_headers(mut value: String) -> String {
    let mut offset = 0;
    loop {
        let lower = value.to_ascii_lowercase();
        let Some(at) = lower[offset..].find("authorization").map(|n| offset + n) else {
            break;
        };
        let mut colon = at + "authorization".len();
        while value
            .as_bytes()
            .get(colon)
            .is_some_and(|c| matches!(c, b' ' | b'\t' | b'"' | b'\'' | b'\\'))
        {
            colon += 1;
        }
        if value.as_bytes().get(colon) != Some(&b':') {
            offset = colon;
            continue;
        }
        let start = colon + 1;
        let end = value[start..].find('\n').map_or(value.len(), |n| start + n);
        // Display only: the entire header value can contain multiple Digest
        // parameters or escaped JSON. Mask before token/key replacement so an
        // opaque credential never loses only its recognizable scheme prefix.
        value.replace_range(start..end, " [redacted]");
        offset = start + " [redacted]".len();
    }
    value
}

pub fn tool_display(text: &str) -> String {
    let mut value = redact_authorization_headers(clean(text));
    let markers = [
        "authorization:",
        "authorization\":",
        "x-api-key:",
        "x-api-key\":",
        "api_key=",
        "api_key\":",
        "api-key=",
        "--api-key",
        "--token",
        "password=",
        "password\":",
        "access_token=",
        "access_token\":",
    ];
    let mut offset = 0;
    while offset < value.len() {
        let lower = value.to_ascii_lowercase();
        let next = markers
            .iter()
            .filter_map(|marker| {
                lower[offset..]
                    .find(marker)
                    .map(|at| (offset + at, marker.len()))
            })
            .min_by_key(|x| x.0);
        let Some((at, length)) = next else { break };
        let mut start = at + length;
        while value
            .as_bytes()
            .get(start)
            .is_some_and(|c| matches!(c, b' ' | b'\t' | b'"' | b'\'' | b':' | b'=' | b','))
        {
            start += 1;
        }
        for scheme in ["bearer ", "basic "] {
            if lower[start..].starts_with(scheme) {
                start += scheme.len();
                break;
            }
        }
        let end = value[start..]
            .char_indices()
            .find(|(_, c)| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '}' | ']'))
            .map(|(index, _)| start + index)
            .unwrap_or(value.len());
        if end > start {
            value.replace_range(start..end, "[redacted]");
            offset = start + "[redacted]".len();
        } else {
            offset = start;
        }
    }
    value
}

#[cfg(test)]
mod tool_display_tests {
    use super::tool_display;
    #[test]
    fn whole_opaque_authorization_values_are_hidden_in_live_and_expanded_tool_text() {
        for raw in [
            "Authorization: Digest username=OPAQUE-DIGEST-SECRET, nonce=SECOND-OPAQUE-SECRET\nfiles: 12",
            "Proxy-Authorization: Bearer OPAQUE-BEARER-SECRET\nfiles: 12",
            r#"{"Authorization":"Basic OPAQUE-JSON-SECRET"}"#,
            r#"["curl","-H","Authorization: Digest opaque=OPAQUE-CURL-SECRET"]"#,
            r#"{\"proxy-authorization\":\"Bearer OPAQUE-ESCAPED-SECRET\"}"#,
        ] {
            let visible = tool_display(raw);
            assert!(
                !visible.contains("OPAQUE-"),
                "opaque header credential leaked"
            );
            assert!(visible.contains("[redacted]"));
            if raw.contains("files: 12") {
                assert!(visible.contains("files: 12"));
            }
        }
    }

    #[test]
    fn masks_credentials_in_output_and_json_argv_without_altering_observations() {
        let raw = "exit code: 1\nstdout:\nAPI_KEY=fixture-api-secret\nAuthorization: Bearer fixture-bearer-secret\nfiles: 12\nstderr:\nfailed password=fixture-password";
        let display = tool_display(raw);
        for secret in [
            "fixture-api-secret",
            "fixture-bearer-secret",
            "fixture-password",
        ] {
            assert!(!display.contains(secret));
        }
        assert!(display.contains("files: 12"));
        assert!(raw.contains("fixture-api-secret"));
        let argv =
            r#"["curl","-H","Authorization: Bearer fixture-token","--api-key","fixture-key"]"#;
        let display = tool_display(argv);
        assert!(!display.contains("fixture-token"));
        assert!(!display.contains("fixture-key"));
    }
}
