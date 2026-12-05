//! Small, truthful command registry for the inline prompt.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlashCommand {
    Help,
    Status,
    RemoteOn,
    RemoteStatus,
    ToggleThinking,
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandSuggestion {
    pub command: &'static str,
    pub description: &'static str,
    pub remote_safe: bool,
}

pub const COMMANDS: &[CommandSuggestion] = &[
    CommandSuggestion {
        command: "/help",
        description: "show available commands",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/status",
        description: "show this CLI session status",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/rc",
        description: "show remote-control status",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/rc status",
        description: "show remote-control status",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/rc on",
        description: "enable phone control for this session",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/thinking",
        description: "toggle display of server-provided thinking",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/quit",
        description: "end this CLI session",
        remote_safe: false,
    },
    CommandSuggestion {
        command: "/exit",
        description: "end this CLI session",
        remote_safe: false,
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputIntent {
    Prompt,
    Command(SlashCommand),
    UnknownCommand,
}

pub fn classify(input: &str) -> InputIntent {
    match parse(input) {
        Ok(Some(command)) => InputIntent::Command(command),
        Ok(None) => InputIntent::Prompt,
        Err(_) => InputIntent::UnknownCommand,
    }
}

pub fn parse(input: &str) -> Result<Option<SlashCommand>, ParseError> {
    if input.contains('\n') || input.contains('\r') {
        return Ok(None);
    }
    let input = input.trim();
    if !input.starts_with('/') {
        return Ok(None);
    }
    let command = match input {
        "/help" => SlashCommand::Help,
        "/status" => SlashCommand::Status,
        "/rc" | "/rc status" => SlashCommand::RemoteStatus,
        "/rc on" => SlashCommand::RemoteOn,
        "/thinking" => SlashCommand::ToggleThinking,
        "/quit" | "/exit" => SlashCommand::Quit,
        _ => return Err(ParseError),
    };
    Ok(Some(command))
}

/// Enter dispatches an exact command or the highlighted visible suggestion.
pub fn enter_intent(
    input: &str,
    visible_suggestions: &[&'static CommandSuggestion],
    selected: usize,
) -> InputIntent {
    let select_highlighted = || {
        visible_suggestions
            .get(selected.min(visible_suggestions.len().saturating_sub(1)))
            .and_then(|entry| parse(entry.command).ok().flatten())
            .map(InputIntent::Command)
    };
    match classify(input) {
        InputIntent::UnknownCommand if !visible_suggestions.is_empty() => {
            select_highlighted().unwrap_or(InputIntent::UnknownCommand)
        }
        InputIntent::Command(_) if selected > 0 && !visible_suggestions.is_empty() => {
            select_highlighted().unwrap_or_else(|| classify(input))
        }
        intent => intent,
    }
}

/// The exact first token is colored; partial and unknown tokens stay plain.
pub fn valid_token(input: &str) -> Option<&'static str> {
    if input.contains('\n') || input.contains('\r') {
        return None;
    }
    let token = input.split_whitespace().next()?;
    COMMANDS
        .iter()
        .any(|entry| entry.command.split_whitespace().next() == Some(token))
        .then_some(match token {
            "/help" => "/help",
            "/status" => "/status",
            "/rc" => "/rc",
            "/thinking" => "/thinking",
            "/quit" => "/quit",
            "/exit" => "/exit",
            _ => return None,
        })
}

pub fn suggestions(input: &str) -> Vec<&'static CommandSuggestion> {
    if !input.starts_with('/') || input.contains('\n') || input.contains('\r') {
        return Vec::new();
    }
    COMMANDS
        .iter()
        .filter(|entry| entry.command.starts_with(input))
        .collect()
}

pub fn complete(suggestion: &CommandSuggestion) -> String {
    format!("{} ", suggestion.command)
}

pub fn remote_safe(input: &str) -> bool {
    let input = input.trim();
    COMMANDS
        .iter()
        .any(|entry| entry.remote_safe && entry.command == input)
}

/// The phone command picker receives the same registry used by local dispatch.
pub fn remote_catalog() -> serde_json::Value {
    serde_json::json!({
        "version": 1,
        "commands": COMMANDS
            .iter()
            .filter(|entry| entry.remote_safe)
            .take(16)
            .map(|entry| serde_json::json!({
                "name": entry.command,
                "description": entry.description,
                "remote_safe": entry.remote_safe,
            }))
            .collect::<Vec<_>>(),
    })
}

#[derive(Default)]
pub struct Selection {
    selected: usize,
    dismissed: bool,
    last_input: String,
}

impl Selection {
    pub fn update(&mut self, input: &str) {
        if self.last_input != input {
            self.last_input.clear();
            self.last_input.push_str(input);
            self.selected = 0;
            self.dismissed = false;
        }
    }

    pub fn selected(&self, count: usize) -> usize {
        self.selected.min(count.saturating_sub(1))
    }

    pub fn visible<'a>(
        &self,
        suggestions: &'a [&'static CommandSuggestion],
        terminal_height: usize,
    ) -> &'a [&'static CommandSuggestion] {
        if self.dismissed || terminal_height < 8 {
            &[]
        } else {
            suggestions
        }
    }

    pub fn move_by(&mut self, delta: isize, count: usize) {
        if count == 0 {
            self.selected = 0;
        } else {
            self.selected = (self.selected as isize + delta).rem_euclid(count as isize) as usize;
        }
    }

    pub fn dismiss(&mut self) {
        self.dismissed = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_implemented_commands_parse() {
        assert_eq!(parse("/help"), Ok(Some(SlashCommand::Help)));
        assert_eq!(parse(" /rc on "), Ok(Some(SlashCommand::RemoteOn)));
        assert_eq!(parse("/exit"), Ok(Some(SlashCommand::Quit)));
        assert_eq!(parse("ordinary prompt"), Ok(None));
        assert_eq!(parse("/helpful"), Err(ParseError));
        assert_eq!(parse("/unknown"), Err(ParseError));
        assert_eq!(parse("/rc off"), Err(ParseError));
        assert_eq!(classify("ordinary prompt"), InputIntent::Prompt);
        assert_eq!(classify("/not-registered"), InputIntent::UnknownCommand);
        assert_eq!(classify("/help\nextra text"), InputIntent::Prompt);
        assert_eq!(valid_token("/help\nextra text"), None);
    }

    #[test]
    fn suggestions_filter_and_complete_only_registered_commands() {
        assert_eq!(suggestions("/r").len(), 3);
        assert_eq!(suggestions("/rc ").len(), 2);
        assert_eq!(suggestions("/bogus").len(), 0);
        assert_eq!(complete(suggestions("/rc o")[0]), "/rc on ");
        assert_eq!(valid_token("/help extra"), Some("/help"));
        assert_eq!(valid_token("/helpful"), None);
    }

    #[test]
    fn selection_cycles_and_dismisses_until_the_editor_changes() {
        let mut selection = Selection::default();
        selection.update("/rc");
        selection.move_by(-1, 3);
        assert_eq!(selection.selected(3), 2);
        selection.dismiss();
        assert!(selection.visible(&suggestions("/rc"), 8).is_empty());
        selection.update("/rc o");
        assert_eq!(selection.selected(2), 0);
        assert_eq!(selection.visible(&suggestions("/rc o"), 8).len(), 1);
        assert!(selection.visible(&suggestions("/rc o"), 5).is_empty());
    }

    #[test]
    fn remote_catalog_is_bounded_and_derived_from_remote_safe_registry_entries() {
        let catalog = remote_catalog();
        let commands = catalog["commands"].as_array().unwrap();
        assert_eq!(catalog["version"], 1);
        assert!(commands.len() <= 16);
        for command in commands {
            assert_eq!(command["remote_safe"], true);
            assert!(COMMANDS.iter().any(|entry| {
                entry.remote_safe
                    && command["name"] == entry.command
                    && command["description"] == entry.description
            }));
        }
        assert!(commands.iter().all(|entry| entry["name"] != "/quit"));
    }

    #[test]
    fn remote_command_allowlist_excludes_local_exit_controls() {
        assert!(remote_safe("/help"));
        assert!(remote_safe("/rc on"));
        assert!(!remote_safe("/quit"));
        assert!(!remote_safe("/exit"));
        assert!(!remote_safe("/unknown"));
    }

    #[test]
    fn enter_runs_the_highlighted_prefix_match_but_not_unknown_or_multiline_text() {
        let help = suggestions("/he");
        assert_eq!(
            enter_intent("/he", &help, 0),
            InputIntent::Command(SlashCommand::Help)
        );
        let remote_on = suggestions("/rc o");
        assert_eq!(
            enter_intent("/rc o", &remote_on, 0),
            InputIntent::Command(SlashCommand::RemoteOn)
        );
        let remote_prefix = suggestions("/rc");
        assert_eq!(
            enter_intent("/rc", &remote_prefix, 1),
            InputIntent::Command(SlashCommand::RemoteStatus)
        );
        assert_eq!(
            enter_intent("/unknown", &[], 0),
            InputIntent::UnknownCommand
        );
        assert_eq!(
            enter_intent("/help\npasted prompt", &[], 0),
            InputIntent::Prompt
        );
    }
}
