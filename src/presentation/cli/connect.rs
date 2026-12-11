//! Interactive provider configuration uses existing catalogs, account settings
//! and the device keyring. Secret input never enters the composer or a prompt.
use super::{
    picker::{PickerConfig, PickerItem, PickerOutcome, PickerState, run_inline_picker},
    providers, terminal,
};
use crate::{
    core::terminal_text::clean,
    dal::local::provider_key,
    domain::{models::provider::Provider, services::chat::ChatApi},
};
use crossterm::{
    cursor::MoveTo,
    terminal::{Clear, ClearType},
};
use std::io::{self, Write};

pub enum Outcome {
    Cancelled,
    Selected(String),
    DefaultSaved(String),
    Disconnected,
}

fn picker_colour() -> bool {
    std::env::var_os("NO_COLOR").is_none()
}

fn choose(out: &mut impl Write, title: &str, labels: &[String]) -> io::Result<Option<usize>> {
    let items = labels
        .iter()
        .enumerate()
        .map(|(idx, label)| PickerItem {
            title: label.clone(),
            right_label: String::new(),
            preview: String::new(),
            search_text: label.clone(),
            section: None,
            active: false,
            value: idx,
        })
        .collect();
    let state = PickerState::new(
        PickerConfig {
            title: title.to_owned(),
            count_label: None,
            searchable: false,
            pinned_first: None,
            empty_message: "No options available.".to_owned(),
            hint_wide: "↑↓ choose · Enter confirm · Esc cancel".to_owned(),
            hint_narrow: "↑↓ · Enter · Esc".to_owned(),
            colour: picker_colour(),
        },
        items,
    );
    match run_inline_picker(out, state)? {
        PickerOutcome::Selected(idx) => Ok(Some(idx)),
        PickerOutcome::Secondary(_, _) | PickerOutcome::Cancelled => Ok(None),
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
    let default_id = value["data"]["default_model_id"].as_str();
    let items = all
        .iter()
        .filter_map(|v| {
            let id = v["id"].as_str()?.to_owned();
            let name = v["name"].as_str().unwrap_or(&id).to_owned();
            let ctx = v["context_tokens"]
                .as_u64()
                .map(|t| format!("{t} ctx"))
                .unwrap_or_default();
            let caps = v["capabilities"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|c| c.as_str())
                        .collect::<Vec<_>>()
                        .join(" · ")
                })
                .unwrap_or_default();
            let preview = [clean(&name), caps]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            Some(PickerItem {
                title: id.clone(),
                right_label: ctx,
                preview,
                search_text: format!("{id} {name}"),
                section: None,
                active: default_id == Some(id.as_str()),
                value: id,
            })
        })
        .collect::<Vec<_>>();
    let state = PickerState::new(
        PickerConfig {
            title: format!(
                "Choose {} model",
                if external { "OpenRouter" } else { "Cortex" }
            ),
            count_label: None,
            searchable: true,
            pinned_first: None,
            empty_message: "No matching models. Edit search.".to_owned(),
            hint_wide: "Type to filter · ↑↓ choose · Enter select · Esc cancel".to_owned(),
            hint_narrow: "Filter · ↑↓ · Enter · Esc".to_owned(),
            colour: picker_colour(),
        },
        items,
    );
    match run_inline_picker(out, state)? {
        PickerOutcome::Selected(id) => Ok(Some(id)),
        PickerOutcome::Secondary(_, _) | PickerOutcome::Cancelled => Ok(None),
    }
}

pub fn run(out: &mut impl Write, api: &dyn ChatApi, shortcut: bool) -> io::Result<Outcome> {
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
            let key = terminal::modal(out, |out| {
                crossterm::execute!(out, MoveTo(0, 0), Clear(ClearType::All))?;
                writeln!(
                    out,
                    "OpenRouter API key · hidden input\r\nSaved only in this device's OS keyring. Esc cancels.\r\nNever put a key in a slash command.\r"
                )?;
                out.flush()?;
                let Some(key) = providers::read_key_into(out)? else {
                    return Ok(None);
                };
                writeln!(
                    out,
                    "\r\nVerifying key through Cortex; no model is started...\r"
                )?;
                out.flush()?;
                Ok(Some(key))
            })?;
            let Some(key) = key else {
                return Ok(Outcome::Cancelled);
            };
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
