//! Small, truthful command registry for the inline prompt.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatsGroup {
    Overview,
    Session,
    Usage,
    Runs,
    Timing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlashCommand {
    Help,
    Tasks(String),
    Logs,
    Attach(String),
    Stats(StatsGroup),
    Models,
    Connect(bool),
    SelectModel(String),
    WebStatus,
    SetWeb {
        enabled: bool,
        mode: Option<String>,
    },
    MemoryStatus,
    SetMemory(bool),
    SetMemoryScope(String),
    EffortStatus,
    SetEffort(String),
    SetTopic(Option<String>),
    SetThinking(bool),
    Update,
    AutoUpdateStatus,
    SetAutoUpdate(bool),
    Settings,
    /// Changes one account default for new chats: `(field, value)`, where
    /// field is effort, memory, web or thinking.
    SetDefault(&'static str, String),
    RemoteOn,
    RemoteOff,
    RemoteStatus,
    Steer {
        replan: bool,
        text: String,
    },
    ThinkingStatus,
    Resume(Option<String>),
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
        command: "/connect",
        description: "connect a model provider with a hidden device key and choose a model",
        remote_safe: false,
    },
    CommandSuggestion {
        command: "/connect openrouter",
        description: "connect OpenRouter with a hidden device key",
        remote_safe: false,
    },
    CommandSuggestion {
        command: "/task",
        description: "background Cortex answers: start <question>, list, inspect <id>, cancel <id>; no local tools",
        remote_safe: false,
    },
    CommandSuggestion {
        command: "/attach",
        description: "attach a local image, document, audio or video file by path to the next prompt",
        remote_safe: false,
    },
    CommandSuggestion {
        command: "/help",
        description: "show available commands",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/logs",
        description: "open session work and connection diagnostics",
        remote_safe: false,
    },
    CommandSuggestion {
        command: "/stats",
        description: "overview or group: session, usage, runs, timing",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/resume",
        description: "choose a saved conversation by number, ID, or title",
        remote_safe: false,
    },
    CommandSuggestion {
        command: "/settings",
        description: "current chat and defaults for new chats; change a default: /settings effort|memory|web|thinking <value>",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/effort",
        description: "show or set reasoning effort: low, medium, high",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/effort low",
        description: "set effort level to low (fast single-pass response)",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/effort medium",
        description: "set effort level to medium (map-reduce and critic checks)",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/effort high",
        description: "set effort level to high (thorough harness and web gap search)",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/model",
        description: "show available model profiles",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/web",
        description: "show web search setting; accepts on, off, fast, medium, or deep",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/web on",
        description: "enable web search using the current mode",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/web off",
        description: "disable web search for the next prompt",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/web fast",
        description: "enable fast web search for the next prompt",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/web medium",
        description: "enable medium web search for the next prompt",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/web deep",
        description: "enable deep web search for the next prompt",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/memory on",
        description: "enable memory for the next prompt",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/memory",
        description: "show the current memory setting",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/memory off",
        description: "disable memory for the next prompt",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/memory local",
        description: "limit memory recall to this conversation",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/memory global",
        description: "enable full account memory recall",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/update",
        description: "install the latest stable Cortex CLI release",
        remote_safe: false,
    },
    CommandSuggestion {
        command: "/auto-update",
        description: "show or set automatic CLI updates: on or off",
        remote_safe: false,
    },
    CommandSuggestion {
        command: "/topic",
        description: "show the current memory topic",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/thinking",
        description: "show the current generation setting",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/thinking on",
        description: "enable thinking for the next prompt",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/thinking off",
        description: "disable thinking for the next prompt",
        remote_safe: true,
    },
    CommandSuggestion {
        command: "/rc",
        description: "show remote-control status; use /rc on to enable phone control",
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
        command: "/rc off",
        description: "disable phone control for this session",
        remote_safe: false,
    },
    CommandSuggestion {
        command: "/steer",
        description: "send a steering instruction to an active run (use --replan to replan)",
        remote_safe: false,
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

#[derive(Clone, Debug, PartialEq, Eq)]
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
        "/attach" => SlashCommand::Attach(String::new()),
        _ if input.starts_with("/attach ") => SlashCommand::Attach(input[8..].trim().to_owned()),
        "/help" => SlashCommand::Help,
        "/task" => SlashCommand::Tasks(String::new()),
        _ if input.starts_with("/task ") => SlashCommand::Tasks(input[6..].trim().into()),
        "/logs" => SlashCommand::Logs,
        "/stats" => SlashCommand::Stats(StatsGroup::Overview),
        "/stats session" => SlashCommand::Stats(StatsGroup::Session),
        "/stats usage" => SlashCommand::Stats(StatsGroup::Usage),
        "/stats runs" => SlashCommand::Stats(StatsGroup::Runs),
        "/stats timing" => SlashCommand::Stats(StatsGroup::Timing),
        "/model" => SlashCommand::Models,
        "/connect" => SlashCommand::Connect(false),
        "/connect openrouter" => SlashCommand::Connect(true),
        "/web" => SlashCommand::WebStatus,
        "/web on" => SlashCommand::SetWeb {
            enabled: true,
            mode: None,
        },
        "/web off" => SlashCommand::SetWeb {
            enabled: false,
            mode: None,
        },
        "/web fast" | "/web medium" | "/web deep" => SlashCommand::SetWeb {
            enabled: true,
            mode: Some(input[5..].trim().to_owned()),
        },
        "/memory on" => SlashCommand::SetMemory(true),
        "/memory off" => SlashCommand::SetMemory(false),
        "/memory local" => SlashCommand::SetMemoryScope("local".into()),
        "/memory global" => SlashCommand::SetMemoryScope("global".into()),
        "/memory" => SlashCommand::MemoryStatus,
        "/effort" => SlashCommand::EffortStatus,
        "/effort low" => SlashCommand::SetEffort("low".into()),
        "/effort medium" => SlashCommand::SetEffort("medium".into()),
        "/effort high" => SlashCommand::SetEffort("high".into()),
        "/settings" => SlashCommand::Settings,
        _ if input.starts_with("/settings ") => {
            let mut words = input[10..].split_whitespace();
            let (field, value) = (words.next(), words.next());
            if words.next().is_some() {
                return Err(ParseError);
            }
            match (field, value) {
                (Some("effort"), Some(v @ ("low" | "medium" | "high"))) => {
                    SlashCommand::SetDefault("effort", v.to_owned())
                }
                (Some("memory"), Some(v @ ("off" | "local" | "global"))) => {
                    SlashCommand::SetDefault("memory", v.to_owned())
                }
                (Some("web"), Some(v @ ("off" | "fast" | "medium" | "deep"))) => {
                    SlashCommand::SetDefault("web", v.to_owned())
                }
                (Some("thinking"), Some(v @ ("on" | "off"))) => {
                    SlashCommand::SetDefault("thinking", v.to_owned())
                }
                _ => return Err(ParseError),
            }
        }
        "/update" => SlashCommand::Update,
        "/auto-update" | "/auto-update status" => SlashCommand::AutoUpdateStatus,
        "/auto-update on" => SlashCommand::SetAutoUpdate(true),
        "/auto-update off" => SlashCommand::SetAutoUpdate(false),
        "/topic" => SlashCommand::SetTopic(None),
        "/topic clear" => SlashCommand::SetTopic(Some(String::new())),
        "/thinking" => SlashCommand::ThinkingStatus,
        "/thinking on" => SlashCommand::SetThinking(true),
        "/thinking off" => SlashCommand::SetThinking(false),
        "/resume" => SlashCommand::Resume(None),
        "/rc" | "/rc status" => SlashCommand::RemoteStatus,
        "/rc on" => SlashCommand::RemoteOn,
        "/rc off" => SlashCommand::RemoteOff,
        "/quit" | "/exit" => SlashCommand::Quit,
        _ if input.starts_with("/steer ") => {
            let body = input[7..].trim();
            if let Some(rest) = body.strip_prefix("--replan") {
                let text = rest.trim();
                if text.is_empty() {
                    return Err(ParseError);
                }
                SlashCommand::Steer {
                    replan: true,
                    text: text.to_owned(),
                }
            } else if body.is_empty() {
                return Err(ParseError);
            } else {
                SlashCommand::Steer {
                    replan: false,
                    text: body.to_owned(),
                }
            }
        }
        _ if input
            .strip_prefix("/model ")
            .is_some_and(|id| !id.trim().is_empty()) =>
        {
            SlashCommand::SelectModel(input[7..].trim().to_owned())
        }
        _ if input
            .strip_prefix("/topic ")
            .is_some_and(|topic| !topic.trim().is_empty()) =>
        {
            SlashCommand::SetTopic(Some(input[7..].trim().to_owned()))
        }
        _ if input
            .strip_prefix("/resume ")
            .is_some_and(|selector| !selector.trim().is_empty()) =>
        {
            SlashCommand::Resume(Some(input[8..].trim().to_owned()))
        }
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
            "/attach" => "/attach",
            "/help" => "/help",
            "/logs" => "/logs",
            "/stats" => "/stats",
            "/resume" => "/resume",
            "/model" => "/model",
            "/connect" => "/connect",
            "/web" => "/web",
            "/memory" => "/memory",
            "/effort" => "/effort",
            "/settings" => "/settings",
            "/update" => "/update",
            "/auto-update" => "/auto-update",
            "/topic" => "/topic",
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
    if ["/model ", "/topic ", "/stats ", "/settings "]
        .iter()
        .any(|prefix| input.starts_with(prefix))
    {
        return parse(input).is_ok_and(|command| command.is_some());
    }
    if let Some(id) = input.strip_prefix("/resume ") {
        return !id.trim().is_empty();
    }
    COMMANDS
        .iter()
        .any(|entry| entry.remote_safe && entry.command == input)
}

/// The phone command picker receives the same registry used by local dispatch.
pub fn remote_catalog() -> serde_json::Value {
    const CATALOG_COMMANDS: &[&str] = &[
        "/help",
        "/settings",
        "/stats",
        "/model",
        "/effort",
        "/web",
        "/memory",
        "/topic",
        "/thinking",
        "/rc",
        "/resume",
    ];
    // The phone resumes a chat that it picks in its own list, by ID. The
    // arrow-key picker of a bare /resume needs a terminal and stays local, so
    // the phone hides /resume from its command picker.
    let entry_for_phone = |entry: &CommandSuggestion| match entry.command {
        "/resume" => ("resume a saved chat by ID", true),
        _ => (entry.description, entry.remote_safe),
    };
    serde_json::json!({
        "version": 1,
        "commands": COMMANDS
            .iter()
            .filter(|entry| entry_for_phone(entry).1 && CATALOG_COMMANDS.contains(&entry.command))
            .take(16)
            .map(|entry| {
                let (description, remote_safe) = entry_for_phone(entry);
                serde_json::json!({
                    "name": entry.command,
                    "description": description,
                    "remote_safe": remote_safe,
                })
            })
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
        assert_eq!(parse("/rc off"), Ok(Some(SlashCommand::RemoteOff)));
        assert_eq!(
            parse("/stats"),
            Ok(Some(SlashCommand::Stats(StatsGroup::Overview)))
        );
        assert_eq!(parse("/resume"), Ok(Some(SlashCommand::Resume(None))));
        assert_eq!(
            parse("/resume 2"),
            Ok(Some(SlashCommand::Resume(Some("2".into()))))
        );
        assert_eq!(parse("/model"), Ok(Some(SlashCommand::Models)));
        assert_eq!(
            parse("/model cortex-t0"),
            Ok(Some(SlashCommand::SelectModel("cortex-t0".into())))
        );
        assert_eq!(
            parse("/web on"),
            Ok(Some(SlashCommand::SetWeb {
                enabled: true,
                mode: None
            }))
        );
        assert_eq!(
            parse("/web medium"),
            Ok(Some(SlashCommand::SetWeb {
                enabled: true,
                mode: Some("medium".into())
            }))
        );
        assert_eq!(parse("/web"), Ok(Some(SlashCommand::WebStatus)));
        assert_eq!(parse("/memory"), Ok(Some(SlashCommand::MemoryStatus)));
        assert_eq!(
            parse("/memory off"),
            Ok(Some(SlashCommand::SetMemory(false)))
        );
        assert_eq!(
            parse("/topic clear"),
            Ok(Some(SlashCommand::SetTopic(Some(String::new()))))
        );
        assert_eq!(
            parse("/topic project notes"),
            Ok(Some(SlashCommand::SetTopic(Some("project notes".into()))))
        );
        assert_eq!(
            parse("/thinking on"),
            Ok(Some(SlashCommand::SetThinking(true)))
        );
        assert_eq!(parse("/thinking"), Ok(Some(SlashCommand::ThinkingStatus)));
        assert_eq!(classify("ordinary prompt"), InputIntent::Prompt);
        assert_eq!(classify("/not-registered"), InputIntent::UnknownCommand);
        assert_eq!(classify("/help\nextra text"), InputIntent::Prompt);
        assert_eq!(valid_token("/help\nextra text"), None);
    }

    #[test]
    fn suggestions_filter_and_complete_only_registered_commands() {
        assert_eq!(suggestions("/r").len(), 5);
        assert_eq!(suggestions("/rc ").len(), 3);
        assert_eq!(suggestions("/bogus").len(), 0);
        assert_eq!(complete(suggestions("/rc o")[0]), "/rc on ");
        assert_eq!(complete(suggestions("/rc o")[1]), "/rc off ");
        assert_eq!(valid_token("/help extra"), Some("/help"));
        assert_eq!(valid_token("/helpful"), None);
        assert_eq!(valid_token("/resume 2"), Some("/resume"));
        // The arrow-key picker (bare /resume) stays local; the phone resumes
        // a chat by ID (cortex#93).
        assert!(!remote_safe("/resume"));
        assert!(remote_safe("/resume 10000000-0000-4000-8000-000000000001"));
        assert!(remote_safe("/settings effort high"));
        assert_eq!(
            parse("/settings web deep").unwrap(),
            Some(SlashCommand::SetDefault("web", "deep".into()))
        );
        assert!(parse("/settings web always").is_err());
        assert!(parse("/settings effort high now").is_err());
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
        assert_eq!(selection.visible(&suggestions("/rc o"), 8).len(), 2);
        assert!(selection.visible(&suggestions("/rc o"), 5).is_empty());
    }

    #[test]
    fn remote_catalog_is_bounded_and_derived_from_remote_safe_registry_entries() {
        assert!(parse("/status").is_err());
        assert_eq!(valid_token("/status"), None);
        assert!(!remote_safe("/status"));
        let catalog = remote_catalog();
        let commands = catalog["commands"].as_array().unwrap();
        assert_eq!(catalog["version"], 1);
        assert_eq!(
            commands
                .iter()
                .filter_map(|command| command["name"].as_str())
                .collect::<Vec<_>>(),
            [
                "/help",
                "/stats",
                "/resume",
                "/settings",
                "/effort",
                "/model",
                "/web",
                "/memory",
                "/topic",
                "/thinking",
                "/rc",
            ]
        );
        assert!(commands.len() <= 16);
        let mut names = std::collections::HashSet::new();
        for command in commands {
            assert_eq!(command["remote_safe"], true);
            let name = command["name"].as_str().unwrap();
            let description = command["description"].as_str().unwrap();
            assert!(!name.chars().any(char::is_whitespace));
            assert!(name.len() <= 32);
            assert!(description.len() <= 120);
            assert!(names.insert(name));
            // /resume is the one phone-only entry: resume by ID.
            assert!(
                name == "/resume"
                    || COMMANDS.iter().any(|entry| {
                        entry.remote_safe
                            && name == entry.command
                            && description == entry.description
                    })
            );
        }
        assert!(commands.iter().all(|entry| entry["name"] != "/quit"));
        assert!(commands.iter().all(|entry| entry["name"] != "/rc on"));
        assert!(commands.iter().all(|entry| entry["name"] != "/rc off"));
        assert!(commands.iter().all(|entry| entry["name"] != "/web on"));
    }

    #[test]
    fn remote_command_allowlist_excludes_local_exit_controls() {
        assert!(remote_safe("/help"));
        assert!(remote_safe("/rc on"));
        assert!(!remote_safe("/rc off"));
        assert!(!remote_safe("/quit"));
        assert!(!remote_safe("/exit"));
        assert!(!remote_safe("/unknown"));
        assert!(remote_safe("/stats"));
        assert!(remote_safe("/model cortex-t0"));
        assert!(remote_safe("/web off"));
        assert!(remote_safe("/web on"));
        assert!(remote_safe("/web deep"));
        assert!(remote_safe("/memory on"));
        assert!(remote_safe("/topic project notes"));
        assert!(remote_safe("/thinking on"));
        assert!(!remote_safe("/update"));
        assert!(!remote_safe("/auto-update on"));
        assert_eq!(parse("/update"), Ok(Some(SlashCommand::Update)));
        assert_eq!(
            parse("/auto-update on"),
            Ok(Some(SlashCommand::SetAutoUpdate(true)))
        );
        assert_eq!(valid_token("/update"), Some("/update"));
        assert_eq!(valid_token("/auto-update off"), Some("/auto-update"));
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
        let remote_off = suggestions("/rc off");
        assert_eq!(
            enter_intent("/rc off", &remote_off, 0),
            InputIntent::Command(SlashCommand::RemoteOff)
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

#[cfg(test)]
mod connect_tests {
    use super::*;
    #[test]
    fn connect_is_discoverable_local_only_and_accepts_no_key_argument() {
        assert_eq!(
            parse("/connect").unwrap(),
            Some(SlashCommand::Connect(false))
        );
        assert_eq!(
            parse("/connect openrouter").unwrap(),
            Some(SlashCommand::Connect(true))
        );
        assert!(parse("/connect openrouter sk-or-synthetic-secret").is_err());
        assert!(suggestions("/").iter().any(|x| x.command == "/connect"));
        assert!(!remote_safe("/connect"));
        assert!(!remote_safe("/connect openrouter"));
    }
}
