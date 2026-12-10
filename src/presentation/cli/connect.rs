//! Interactive provider configuration uses existing catalogs, account settings
//! and the device keyring. Secret input never enters the composer or a prompt.
use super::{
    choice::{ChoiceOutcome, ChoicePrompt},
    providers, terminal,
};
use crate::{
    core::terminal_text::clean,
    dal::local::provider_key,
    domain::{models::provider::Provider, services::chat::ChatApi},
};
use crossterm::{
    cursor::MoveTo,
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    terminal::{Clear, ClearType},
};
use std::io::{self, Write};

pub enum Outcome {
    Cancelled,
    Selected(String),
    DefaultSaved(String),
    Disconnected,
}

fn choose(out: &mut impl Write, title: &str, labels: &[String]) -> io::Result<Option<usize>> {
    let mut prompt = ChoicePrompt::new(labels.to_vec(), None);
    let mut frame = terminal::ModalFrame::default();
    loop {
        let (width, height) = crossterm::terminal::size().unwrap_or((80, 24));
        let mut lines = vec![title.into()];
        lines.extend(prompt.lines(width as usize, height as usize));
        lines.push("  Esc cancels".into());
        frame.paint(out, lines, width, height)?;
        match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if key.code == KeyCode::Esc
                    || (key.modifiers.contains(KeyModifiers::CONTROL)
                        && key.code == KeyCode::Char('c'))
                {
                    return Ok(None);
                }
                if let Some(ChoiceOutcome::Chosen(index)) = prompt.key(key) {
                    return Ok(Some(index));
                }
            }
            _ => {}
        }
    }
}

fn models(out: &mut impl Write, api: &dyn ChatApi, external: bool) -> io::Result<Option<String>> {
    let value = if external {
        api.provider_model_catalog()
    } else {
        api.model_catalog()
    }
    .map_err(|error| io::Error::other(error.to_string()))?;
    let all = value["data"]["models"].as_array().ok_or_else(|| {
        io::Error::other("Cortex returned an invalid model catalog; no selection changed.")
    })?;
    let items = all
        .iter()
        .filter_map(|v| {
            Some((
                v["id"].as_str()?.to_owned(),
                v["name"].as_str().unwrap_or(v["id"].as_str()?).to_owned(),
            ))
        })
        .collect::<Vec<_>>();
    let mut query = String::new();
    let mut selected = 0usize;
    let mut frame = terminal::ModalFrame::default();
    loop {
        let filtered = items
            .iter()
            .filter(|(id, name)| {
                format!("{id} {name}")
                    .to_lowercase()
                    .contains(&query.to_lowercase())
            })
            .collect::<Vec<_>>();
        selected = selected.min(filtered.len().saturating_sub(1));
        let (width, height) = crossterm::terminal::size().unwrap_or((80, 24));
        let rows = usize::from(height.saturating_sub(5)).max(1);
        let start = selected.saturating_sub(rows - 1);
        let mut lines = vec![
            format!(
                "Choose {} model",
                if external { "OpenRouter" } else { "Cortex" }
            ),
            format!("Search: {}", clean(&query)),
        ];
        for (index, (id, _)) in filtered.iter().enumerate().skip(start).take(rows) {
            lines.push(format!(
                "{} {id}",
                if index == selected { ">" } else { " " }
            ));
        }
        if filtered.is_empty() {
            lines.push("No matching models. Edit search.".into());
        }
        lines.push("↑↓ / PgUp PgDn · Enter choose · Esc cancel".into());
        frame.paint(out, lines, width, height)?;
        if let Event::Key(key) = event::read()? {
            if key.kind == KeyEventKind::Release {
                continue;
            }
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                if key.code == KeyCode::Char('c') {
                    return Ok(None);
                }
                continue;
            }
            match key.code {
                KeyCode::Esc => return Ok(None),
                KeyCode::Enter => {
                    if let Some((id, _)) = filtered.get(selected) {
                        return Ok(Some(id.clone()));
                    }
                }
                KeyCode::Up => selected = selected.saturating_sub(1),
                KeyCode::Down => selected = (selected + 1).min(filtered.len().saturating_sub(1)),
                KeyCode::PageUp => selected = selected.saturating_sub(rows),
                KeyCode::PageDown => {
                    selected = (selected + rows).min(filtered.len().saturating_sub(1))
                }
                KeyCode::Home => selected = 0,
                KeyCode::End => selected = filtered.len().saturating_sub(1),
                KeyCode::Backspace => {
                    query.pop();
                    selected = 0
                }
                KeyCode::Char(c) if !c.is_control() && query.len() < 200 => {
                    query.push(c);
                    selected = 0
                }
                _ => {}
            }
        }
    }
}

pub fn run(out: &mut impl Write, api: &dyn ChatApi, shortcut: bool) -> io::Result<Outcome> {
    terminal::modal(out, |out| {
        let external = if shortcut {
            true
        } else {
            match choose(
                out,
                "Connect a model provider",
                &[
                    "Cortex · hosted models".into(),
                    "OpenRouter · your device API key".into(),
                    "Clear default model for new chats".into(),
                ],
            )? {
                Some(0) => false,
                Some(1) => true,
                Some(2) => {
                    api.update_account_settings(&serde_json::json!({"model_id":null}))
                        .map_err(|error| io::Error::other(error.to_string()))?;
                    return Ok(Outcome::DefaultSaved("server default".into()));
                }
                _ => return Ok(Outcome::Cancelled),
            }
        };
        if external {
            let configured = provider_key::configured(Provider::OpenRouter)
                .map_err(|error| io::Error::other(error.to_string()))?;
            let replace = if configured {
                match choose(
                    out,
                    "OpenRouter · key saved on this device",
                    &[
                        "Use saved key and choose a model".into(),
                        "Replace device key".into(),
                        "Disconnect device key".into(),
                    ],
                )? {
                    Some(0) => false,
                    Some(1) => true,
                    Some(2) => {
                        if choose(
                            out,
                            "Remove the OpenRouter key from this device?",
                            &["Keep key".into(), "Remove key".into()],
                        )? != Some(1)
                        {
                            return Ok(Outcome::Cancelled);
                        }
                        provider_key::delete(Provider::OpenRouter)
                            .map_err(|error| io::Error::other(error.to_string()))?;
                        return Ok(Outcome::Disconnected);
                    }
                    _ => return Ok(Outcome::Cancelled),
                }
            } else {
                true
            };
            if replace {
                crossterm::execute!(out, MoveTo(0, 0), Clear(ClearType::All))?;
                writeln!(
                    out,
                    "OpenRouter API key · hidden input\r\nSaved only in this device's OS keyring. Esc cancels.\r\nNever put a key in a slash command.\r"
                )?;
                out.flush()?;
                let key = match providers::read_key_into(out)? {
                    Some(key) => key,
                    None => return Ok(Outcome::Cancelled),
                };
                writeln!(
                    out,
                    "\r\nVerifying key through Cortex; no model is started...\r"
                )?;
                out.flush()?;
                // Commit only a verified replacement; the old working credential
                // survives cancellation, network failures and rejected input.
                api.validate_provider_key(key.as_str())
                    .map_err(|error| io::Error::other(error.to_string()))?;
                provider_key::write(Provider::OpenRouter, key.as_str())
                    .map_err(|error| io::Error::other(error.to_string()))?;
            }
        }
        let Some(model) = models(out, api, external)? else {
            return Ok(Outcome::Cancelled);
        };
        match choose(
            out,
            "Where should this model apply?",
            &[
                "Use in this chat".into(),
                "Default for new chats · account preference".into(),
            ],
        )? {
            Some(0) => Ok(Outcome::Selected(model)),
            Some(1) => {
                api.update_account_settings(&serde_json::json!({"model_id":model}))
                    .map_err(|error| io::Error::other(error.to_string()))?;
                Ok(Outcome::DefaultSaved(model))
            }
            _ => Ok(Outcome::Cancelled),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn modal_updates_only_changed_rows_and_skips_identical_frames() {
        let mut frame = terminal::ModalFrame::default();
        let mut out = vec![];
        frame
            .paint(
                &mut out,
                vec!["Fixed title".into(), "Search: a".into()],
                80,
                24,
            )
            .unwrap();
        out.clear();
        frame
            .paint(
                &mut out,
                vec!["Fixed title".into(), "Search: ab".into()],
                80,
                24,
            )
            .unwrap();
        let text = String::from_utf8(out.clone()).unwrap();
        assert!(text.contains("Search: ab"));
        assert!(!text.contains("Fixed title"));
        assert!(!text.contains("\x1b[2J"));
        out.clear();
        frame
            .paint(
                &mut out,
                vec!["Fixed title".into(), "Search: ab".into()],
                80,
                24,
            )
            .unwrap();
        assert!(out.is_empty());
    }
}
