//! Provider key setup and one-shot API requests.

use crate::{
    core::terminal_text::clean,
    dal::{local::provider_key, remote::provider::ProviderClient},
    domain::models::provider::Provider,
    presentation::cli::commands::{ChatOptions, ProviderCommand},
};
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    terminal,
};
use std::io::{self, IsTerminal, Write};
use zeroize::Zeroizing;

struct RawInput(bool);

impl RawInput {
    fn enter() -> io::Result<Self> {
        let was_raw = terminal::is_raw_mode_enabled()?;
        if !was_raw {
            terminal::enable_raw_mode()?;
        }
        Ok(Self(was_raw))
    }
}

impl Drop for RawInput {
    fn drop(&mut self) {
        if !self.0 {
            let _ = terminal::disable_raw_mode();
        }
    }
}

pub(crate) fn read_key_into(out: &mut impl Write) -> io::Result<Option<Zeroizing<String>>> {
    if !io::stdin().is_terminal() {
        return Err(io::Error::other(
            "Provider keys require an interactive terminal.",
        ));
    }
    let _raw = RawInput::enter()?;
    let mut value = Zeroizing::new(String::new());
    loop {
        match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Enter if !value.trim().is_empty() => return Ok(Some(value)),
                KeyCode::Esc => return Ok(None),
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(None);
                }
                KeyCode::Backspace => {
                    if value.pop().is_some() {
                        write!(out, "\x08 \x08")?;
                    }
                }
                KeyCode::Char(c)
                    if printable_key_char(key).is_some()
                        && !c.is_control()
                        && value.len() < 512 =>
                {
                    value.push(c);
                    write!(out, "*")?;
                }
                _ => {}
            },
            Event::Paste(text) => {
                let text = Zeroizing::new(text);
                if text.len() <= 512
                    && text.bytes().all(|b| b.is_ascii_graphic())
                    && value.len() + text.len() <= 512
                {
                    value.push_str(&text);
                    write!(out, "{}", "*".repeat(text.len()))?;
                }
            }
            _ => {}
        }
        out.flush()?;
    }
}

fn read_key() -> io::Result<Zeroizing<String>> {
    read_key_into(&mut io::stderr().lock())?
        .ok_or_else(|| io::Error::other("Provider key entry cancelled."))
}

fn printable_key_char(key: KeyEvent) -> Option<char> {
    let disallowed = KeyModifiers::CONTROL
        | KeyModifiers::ALT
        | KeyModifiers::SUPER
        | KeyModifiers::HYPER
        | KeyModifiers::META;
    match key.code {
        KeyCode::Char(c) if !key.modifiers.intersects(disallowed) => Some(c),
        _ => None,
    }
}

fn write_provider_answer(out: &mut impl Write, answer: &str) -> io::Result<()> {
    writeln!(out, "{}", clean(answer))
}

pub fn manage(command: ProviderCommand, out: &mut impl Write) -> io::Result<()> {
    match command {
        ProviderCommand::Set(provider) => {
            write!(
                io::stderr().lock(),
                "Enter {} API key (hidden): ",
                provider.display_name()
            )?;
            io::stderr().flush()?;
            let key = read_key()?;
            writeln!(io::stderr().lock())?;
            provider_key::write(provider, key.as_str()).map_err(io::Error::other)?;
            writeln!(
                out,
                "{} API key saved in the OS keyring.",
                provider.display_name()
            )
        }
        ProviderCommand::Remove(provider) => {
            provider_key::delete(provider).map_err(io::Error::other)?;
            writeln!(
                out,
                "{} API key removed from the OS keyring.",
                provider.display_name()
            )
        }
        ProviderCommand::List => {
            for provider in Provider::ALL {
                let state = if provider_key::configured(provider).map_err(io::Error::other)? {
                    "set"
                } else {
                    "not set"
                };
                writeln!(out, "{}: {state}", provider.id())?;
            }
            Ok(())
        }
    }
}

pub fn complete(options: ChatOptions, out: &mut impl Write) -> io::Result<()> {
    let provider = options
        .provider
        .ok_or_else(|| io::Error::other("Provider is required."))?;
    let model = options
        .model
        .ok_or_else(|| io::Error::other("Model is required."))?;
    let prompt = options
        .prompt
        .ok_or_else(|| io::Error::other("Prompt is required."))?;
    let key = provider_key::read(provider)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("Set this provider key first with cortex provider set."))?;
    let client = ProviderClient::new().map_err(io::Error::other)?;
    let answer = client
        .complete(provider, key.as_str(), &model, &prompt)
        .map_err(io::Error::other)?;
    write_provider_answer(out, &answer)
}

#[cfg(test)]
mod tests {
    use super::{printable_key_char, write_provider_answer};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn shifted_characters_are_kept_and_control_modifiers_are_ignored() {
        assert_eq!(
            printable_key_char(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT)),
            Some('A')
        );
        assert_eq!(
            printable_key_char(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
            Some('a')
        );
        for modifier in [
            KeyModifiers::CONTROL,
            KeyModifiers::ALT,
            KeyModifiers::SUPER,
        ] {
            assert_eq!(
                printable_key_char(KeyEvent::new(KeyCode::Char('c'), modifier)),
                None
            );
        }
        assert_eq!(
            printable_key_char(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            None
        );
    }

    #[test]
    fn provider_answer_strips_terminal_controls_and_preserves_unicode() {
        let mut output = Vec::new();
        write_provider_answer(&mut output, "safe\x1b]52;c;secret\x07 สวัสดี\x1b[31m!").unwrap();
        assert_eq!(String::from_utf8(output).unwrap(), "safe สวัสดี!\n");
    }
}
